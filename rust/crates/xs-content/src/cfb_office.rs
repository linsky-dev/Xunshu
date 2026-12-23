//! 纯 Rust MS-CFB（OLE2 复合文档）只读解析器与旧版 Office/WPS 正文抽取。
//!
//! 支持 512 字节（v3）与 4096 字节（v4）扇区、FAT、DIFAT、MiniFAT 与目录树解析，
//! 全程带有循环链检测、越界检查与内存上限保护，确保畸形或恶意构造文件不会死循环或崩溃。
//! 覆盖 `.doc`（FIB + Piece Table）、`.ppt`（`TextCharsAtom`/`TextBytesAtom`）
//! 及老版 `.wps`/`.et`/`.dps` 复合流抽取。

use anyhow::{bail, ensure, Context, Result};
use std::collections::HashSet;

/// OLE2 / MS-CFB 文件头魔数。
pub(crate) const CFB_MAGIC: [u8; 8] = [0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];

const MAX_REG_SECT: u32 = 0xFFFF_FFFA;
const END_OF_CHAIN: u32 = 0xFFFF_FFFE;
const FREE_SECT: u32 = 0xFFFF_FFFF;

const MAX_CFB_STREAM_BYTES: usize = 64 * 1024 * 1024;
const MAX_FAT_SECTORS: usize = 131_072;
const MAX_DIR_ENTRIES: usize = 32_768;
const MAX_PPT_RECORDS: usize = 200_000;
const MAX_PPT_DEPTH: usize = 64;
const MAX_EXTRACTED_CHARS: usize = 2 * 1024 * 1024;

/// 检测字节流是否为 ZIP（OOXML / ODF / 新版 WPS）容器。
pub(crate) fn is_zip_magic(bytes: &[u8]) -> bool {
    bytes.len() >= 4
        && (bytes.starts_with(b"PK\x03\x04")
            || bytes.starts_with(b"PK\x05\x06")
            || bytes.starts_with(b"PK\x07\x08"))
}

/// 检测字节流是否为 OLE2 / MS-CFB 复合文档。
pub(crate) fn is_cfb_magic(bytes: &[u8]) -> bool {
    bytes.len() >= 8 && bytes[..8] == CFB_MAGIC
}

/// 检测 OLE2 / MS-CFB 容器是否为加密的 OOXML 文档（含 `EncryptedPackage` 或 `EncryptionInfo` 流）。
pub(crate) fn is_encrypted_ooxml_cfb(bytes: &[u8]) -> bool {
    if !is_cfb_magic(bytes) {
        return false;
    }
    let Ok(cfb) = CfbContainer::parse(bytes) else {
        return false;
    };
    cfb.find_stream("EncryptedPackage").is_some() || cfb.find_stream("EncryptionInfo").is_some()
}

/// 检测字节流是否为 RTF 富文本格式。
pub(crate) fn is_rtf_magic(bytes: &[u8]) -> bool {
    let trimmed = bytes
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .map_or(&[][..], |idx| &bytes[idx..]);
    trimmed.starts_with(b"{\\rtf")
}

/// CFB 目录项。
#[derive(Clone, Debug)]
pub(crate) struct DirEntry {
    pub name: String,
    pub object_type: u8,
    pub start_sector: u32,
    pub stream_size: u64,
}

/// 只读内存 MS-CFB 复合文档容器。
pub(crate) struct CfbContainer<'a> {
    data: &'a [u8],
    sector_size: usize,
    mini_sector_size: usize,
    mini_stream_cutoff: u64,
    fat: Vec<u32>,
    mini_fat: Vec<u32>,
    entries: Vec<DirEntry>,
    mini_stream: Vec<u8>,
}

impl<'a> CfbContainer<'a> {
    /// 从内存字节切片解析 MS-CFB 容器。
    pub(crate) fn parse(data: &'a [u8]) -> Result<Self> {
        ensure!(data.len() >= 512, "CFB 文件长度不足 512 字节");
        ensure!(data[..8] == CFB_MAGIC, "无效的 OLE2/CFB 文件签名");

        let major_version = read_u16_le(data, 26)?;
        let byte_order = read_u16_le(data, 28)?;
        ensure!(byte_order == 0xFFFE, "不支持的 CFB 字节序");
        let sector_shift = read_u16_le(data, 30)?;
        let mini_sector_shift = read_u16_le(data, 32)?;

        let sector_size = match (major_version, sector_shift) {
            (3, 9) => 512_usize,
            (4, 12) => 4096_usize,
            (_, 9) => 512_usize,
            (_, 12) => 4096_usize,
            _ => bail!("不支持的 CFB 扇区位移: {sector_shift}"),
        };
        ensure!(
            (4..=12).contains(&mini_sector_shift),
            "不支持的 CFB Mini 扇区位移: {mini_sector_shift}"
        );
        let mini_sector_size = 1_usize << mini_sector_shift;
        ensure!(mini_sector_size < sector_size, "Mini 扇区大于主扇区");
        ensure!(data.len() >= sector_size, "CFB 头部长度小于扇区大小");

        let num_fat_sectors = read_u32_le(data, 44)? as usize;
        let first_dir_sector = read_u32_le(data, 48)?;
        let mini_stream_cutoff = u64::from(read_u32_le(data, 56)?);
        let first_mini_fat_sector = read_u32_le(data, 60)?;
        let num_mini_fat_sectors = read_u32_le(data, 64)? as usize;
        let first_difat_sector = read_u32_le(data, 68)?;
        let num_difat_sectors = read_u32_le(data, 72)? as usize;

        ensure!(
            num_fat_sectors <= MAX_FAT_SECTORS && num_difat_sectors <= MAX_FAT_SECTORS,
            "CFB FAT/DIFAT 扇区数量超出安全预算"
        );

        // 1. 收集 DIFAT 中的全部 FAT 扇区编号（109 个内联 + 链式 DIFAT 扇区）
        let mut fat_sectors = Vec::with_capacity(num_fat_sectors.min(1024));
        for i in 0..109 {
            let sid = read_u32_le(data, 76 + i * 4)?;
            if sid != FREE_SECT && sid <= MAX_REG_SECT {
                fat_sectors.push(sid);
            }
        }

        let mut difat_sid = first_difat_sector;
        let mut visited_difat = HashSet::new();
        let entries_per_difat = (sector_size / 4).saturating_sub(1);
        for _ in 0..num_difat_sectors {
            if difat_sid == END_OF_CHAIN || difat_sid == FREE_SECT || difat_sid > MAX_REG_SECT {
                break;
            }
            ensure!(visited_difat.insert(difat_sid), "CFB DIFAT 扇区链存在循环");
            let slice = sector_slice(data, sector_size, difat_sid)?;
            for i in 0..entries_per_difat {
                let sid = read_u32_le(slice, i * 4)?;
                if sid != FREE_SECT && sid <= MAX_REG_SECT {
                    fat_sectors.push(sid);
                }
            }
            difat_sid = read_u32_le(slice, entries_per_difat * 4)?;
        }

        if num_fat_sectors > 0 && fat_sectors.len() > num_fat_sectors {
            fat_sectors.truncate(num_fat_sectors);
        }

        // 2. 构建主 FAT 表
        let u32_per_sector = sector_size / 4;
        let mut fat = Vec::with_capacity(fat_sectors.len().saturating_mul(u32_per_sector));
        for &sid in &fat_sectors {
            let slice = sector_slice(data, sector_size, sid)?;
            for chunk in slice.as_chunks::<4>().0 {
                fat.push(u32::from_le_bytes(*chunk));
            }
        }

        // 3. 构建 MiniFAT 表（带循环检测）
        let mut mini_fat = Vec::new();
        if first_mini_fat_sector <= MAX_REG_SECT && num_mini_fat_sectors > 0 {
            let chain = follow_chain(
                &fat,
                first_mini_fat_sector,
                num_mini_fat_sectors.min(MAX_FAT_SECTORS),
            )?;
            for sid in chain {
                let slice = sector_slice(data, sector_size, sid)?;
                for chunk in slice.as_chunks::<4>().0 {
                    mini_fat.push(u32::from_le_bytes(*chunk));
                }
            }
        }

        // 4. 读取目录流并解析 128 字节目录项
        let dir_bytes = read_fat_stream(
            data,
            sector_size,
            &fat,
            first_dir_sector,
            None,
            MAX_DIR_ENTRIES * 128,
        )?;
        let mut entries = Vec::new();
        for chunk in dir_bytes.as_chunks::<128>().0.iter().take(MAX_DIR_ENTRIES) {
            let object_type = chunk[66];
            if object_type == 0 {
                continue;
            }
            let name_len = usize::from(read_u16_le(chunk, 64)?);
            let name = if (2..=64).contains(&name_len) && name_len % 2 == 0 {
                let raw_name = &chunk[..name_len - 2];
                decode_utf16le(raw_name)
            } else {
                String::new()
            };
            let start_sector = read_u32_le(chunk, 116)?;
            let stream_size = if major_version == 3 {
                u64::from(read_u32_le(chunk, 120)?)
            } else {
                u64::from_le_bytes(chunk[120..128].try_into()?)
            };
            entries.push(DirEntry {
                name,
                object_type,
                start_sector,
                stream_size,
            });
        }

        // 5. 读取 Root Entry 的 MiniStream（用于小流读取）
        let mini_stream = if let Some(root) = entries.iter().find(|e| e.object_type == 5) {
            if root.start_sector <= MAX_REG_SECT && root.stream_size > 0 {
                let limit = (root.stream_size as usize).min(MAX_CFB_STREAM_BYTES);
                read_fat_stream(
                    data,
                    sector_size,
                    &fat,
                    root.start_sector,
                    Some(limit),
                    MAX_CFB_STREAM_BYTES,
                )
                .unwrap_or_default()
            } else {
                Vec::new()
            }
        } else {
            Vec::new()
        };

        Ok(Self {
            data,
            sector_size,
            mini_sector_size,
            mini_stream_cutoff,
            fat,
            mini_fat,
            entries,
            mini_stream,
        })
    }

    /// 按不区分大小写的名称查找流目录项。
    pub(crate) fn find_stream(&self, name: &str) -> Option<&DirEntry> {
        self.entries
            .iter()
            .find(|e| e.object_type == 2 && e.name.eq_ignore_ascii_case(name))
    }

    /// 列出所有类型为流（object_type == 2）的目录项。
    pub(crate) fn streams(&self) -> impl Iterator<Item = &DirEntry> {
        self.entries.iter().filter(|e| e.object_type == 2)
    }

    /// 读取指定目录项对应的完整流字节。
    pub(crate) fn read_entry(&self, entry: &DirEntry) -> Result<Vec<u8>> {
        ensure!(entry.object_type == 2, "目录项不是流对象");
        let size = usize::try_from(entry.stream_size).context("CFB 流长度溢出")?;
        ensure!(size <= MAX_CFB_STREAM_BYTES, "CFB 流大小超出安全预算");
        if size == 0 || entry.start_sector > MAX_REG_SECT {
            return Ok(Vec::new());
        }
        if entry.stream_size < self.mini_stream_cutoff && !self.mini_stream.is_empty() {
            read_mini_stream(
                &self.mini_stream,
                self.mini_sector_size,
                &self.mini_fat,
                entry.start_sector,
                size,
            )
        } else {
            read_fat_stream(
                self.data,
                self.sector_size,
                &self.fat,
                entry.start_sector,
                Some(size),
                MAX_CFB_STREAM_BYTES,
            )
        }
    }

    /// 按名称读取流字节。
    pub(crate) fn read_stream(&self, name: &str) -> Result<Option<Vec<u8>>> {
        match self.find_stream(name) {
            Some(entry) => Ok(Some(self.read_entry(entry)?)),
            None => Ok(None),
        }
    }
}

fn read_u16_le(buf: &[u8], offset: usize) -> Result<u16> {
    let slice = buf.get(offset..offset + 2).context("CFB 读取 u16 越界")?;
    Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32_le(buf: &[u8], offset: usize) -> Result<u32> {
    let slice = buf.get(offset..offset + 4).context("CFB 读取 u32 越界")?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn sector_slice(data: &[u8], sector_size: usize, sid: u32) -> Result<&[u8]> {
    let offset = (sid as usize)
        .checked_add(1)
        .and_then(|n| n.checked_mul(sector_size))
        .context("CFB 扇区偏移溢出")?;
    let end = offset
        .checked_add(sector_size)
        .context("CFB 扇区结束偏移溢出")?;
    data.get(offset..end).context("CFB 扇区越界")
}

fn follow_chain(table: &[u32], start: u32, max_sectors: usize) -> Result<Vec<u32>> {
    let mut chain = Vec::new();
    let mut visited = HashSet::new();
    let mut current = start;
    while current != END_OF_CHAIN && current != FREE_SECT {
        ensure!(current <= MAX_REG_SECT, "CFB 扇区链包含非法保留扇区号");
        ensure!(visited.insert(current), "CFB FAT 扇区链存在循环");
        ensure!(chain.len() < max_sectors, "CFB 扇区链长度超出预算");
        chain.push(current);
        let next = *table.get(current as usize).context("CFB FAT 链索引越界")?;
        current = next;
    }
    Ok(chain)
}

fn read_fat_stream(
    data: &[u8],
    sector_size: usize,
    fat: &[u32],
    start: u32,
    expected_len: Option<usize>,
    max_bytes: usize,
) -> Result<Vec<u8>> {
    if start == END_OF_CHAIN || start == FREE_SECT {
        return Ok(Vec::new());
    }
    let max_sectors = (max_bytes / sector_size).saturating_add(2);
    let chain = follow_chain(fat, start, max_sectors)?;
    let cap = expected_len
        .unwrap_or(chain.len() * sector_size)
        .min(max_bytes);
    let mut out = Vec::with_capacity(cap);
    for sid in chain {
        // 部分旧版 Office/WPS 省略物理尾扇区的填充。只允许已知流长度的
        // 最后一块少填充字节，目录、FAT 等仍需整扇区，绝不补造正文。
        let needed = expected_len.map_or(sector_size, |n| {
            n.saturating_sub(out.len()).min(sector_size)
        });
        let offset = (sid as usize)
            .checked_add(1)
            .and_then(|n| n.checked_mul(sector_size))
            .context("CFB 扇区偏移溢出")?;
        let slice = data
            .get(offset..)
            .and_then(|tail| tail.get(..needed))
            .context("CFB 扇区越界")?;
        out.extend_from_slice(slice);
        if let Some(target) = expected_len {
            if out.len() >= target {
                out.truncate(target);
                break;
            }
        }
        ensure!(out.len() <= max_bytes, "CFB 流展开超出大小上限");
    }
    ensure!(
        expected_len.is_none_or(|n| out.len() == n),
        "CFB 流实际长度不足"
    );
    Ok(out)
}

fn read_mini_stream(
    mini_stream: &[u8],
    mini_sector_size: usize,
    mini_fat: &[u32],
    start: u32,
    expected_len: usize,
) -> Result<Vec<u8>> {
    let max_sectors = (expected_len / mini_sector_size).saturating_add(4);
    let chain = follow_chain(mini_fat, start, max_sectors)?;
    let mut out = Vec::with_capacity(expected_len);
    for sid in chain {
        let offset = (sid as usize)
            .checked_mul(mini_sector_size)
            .context("MiniStream 偏移溢出")?;
        let end = offset
            .checked_add(mini_sector_size)
            .context("MiniStream 结束偏移溢出")?;
        let slice = mini_stream
            .get(offset..end)
            .context("MiniStream 扇区越界")?;
        out.extend_from_slice(slice);
        if out.len() >= expected_len {
            out.truncate(expected_len);
            break;
        }
    }
    Ok(out)
}

fn decode_utf16le(bytes: &[u8]) -> String {
    let units = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_le_bytes(*pair));
    char::decode_utf16(units)
        .map(|r| r.unwrap_or('\u{FFFD}'))
        .collect()
}

/// 智能解码 8-bit 字节片段：若包含高字节且为合法 GB18030 中文序列则用 GB18030，否则用 CP1252。
fn decode_8bit_text(bytes: &[u8]) -> String {
    if bytes.is_ascii() {
        return String::from_utf8_lossy(bytes).into_owned();
    }
    if let Some(gb) =
        encoding_rs::GB18030.decode_without_bom_handling_and_without_replacement(bytes)
    {
        if gb.chars().any(is_cjk_or_punct) {
            return gb.into_owned();
        }
    }
    encoding_rs::WINDOWS_1252.decode(bytes).0.into_owned()
}

fn is_cjk_or_punct(ch: char) -> bool {
    matches!(
        ch,
        '\u{3000}'..='\u{303f}'
            | '\u{3400}'..='\u{4dbf}'
            | '\u{4e00}'..='\u{9fff}'
            | '\u{ff00}'..='\u{ffef}'
    )
}

/// 清理 Word 二进制正文中的域代码与控制符，按段落拆分为非空字符串列表。
fn clean_word_text(raw: &str) -> Vec<String> {
    let mut cleaned = String::with_capacity(raw.len());
    let mut field_depth: usize = 0;
    let mut in_field_code = false;

    for ch in raw.chars() {
        match ch {
            '\u{0013}' => {
                // 域指令开始：隐藏域代码内容，直到遇到 \u{0014} 显示段或 \u{0015} 结束
                field_depth += 1;
                in_field_code = true;
            }
            '\u{0014}' => {
                if field_depth > 0 {
                    in_field_code = false;
                }
            }
            '\u{0015}' => {
                field_depth = field_depth.saturating_sub(1);
                if field_depth == 0 {
                    in_field_code = false;
                }
            }
            _ if in_field_code => {}
            '\r' | '\u{0007}' | '\u{000B}' | '\u{000C}' => cleaned.push('\n'),
            '\t' | '\n' => cleaned.push(ch),
            c if c.is_control() => {}
            c => cleaned.push(c),
        }
        if cleaned.len() >= MAX_EXTRACTED_CHARS {
            break;
        }
    }

    cleaned
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect()
}

/// 从旧版 `.doc`（OLE2/CFB）字节流抽取段落文本。
///
/// 优先解析 `WordDocument` FIB 与 `0Table`/`1Table` 中的 CLX Piece Table，
/// 遇到非标准或历史遗留结构时安全回退提取有效文本块。
pub(crate) fn extract_doc(bytes: &[u8]) -> Result<Vec<String>> {
    let cfb = CfbContainer::parse(bytes)?;
    let Some(word_doc) = cfb.read_stream("WordDocument")? else {
        let fallback = extract_cfb_streams_fallback(&cfb);
        ensure!(!fallback.is_empty(), "DOC 容器缺少 WordDocument 流");
        return Ok(fallback);
    };

    ensure!(word_doc.len() >= 32, "WordDocument 流长度不足 FIB 头部");
    let flags = read_u16_le(&word_doc, 10)?;
    ensure!(flags & 0x0100 == 0, "不支持加密 DOC 文档的正文抽取");

    let table_name = if flags & 0x0200 != 0 {
        "1Table"
    } else {
        "0Table"
    };

    if let Some(table) = cfb.read_stream(table_name)? {
        if let Ok(Some(raw)) = extract_doc_piece_table(&word_doc, &table) {
            let paras = clean_word_text(&raw);
            if !paras.is_empty() {
                return Ok(paras);
            }
        }
    }

    // 结构异常时安全回退扫描 WordDocument 中的有效 UTF-16LE / GB18030 文本块
    let fallback = extract_text_runs_fallback(&word_doc);
    if !fallback.is_empty() {
        return Ok(fallback);
    }
    Ok(extract_cfb_streams_fallback(&cfb))
}

/// 解析 FIB 定位 CLX（`fcClx` / `lcbClx`）并按 Piece Table 拼接文本。
fn extract_doc_piece_table(word_doc: &[u8], table: &[u8]) -> Result<Option<String>> {
    let n_fib = read_u16_le(word_doc, 2)?;
    let (fc_clx, lcb_clx) = if n_fib >= 193 {
        // Word 97+ 可变长 FIB：FibBase(32) + csw + FibRgW + cslw + FibRgLw + cbRgFcLcb + FibRgFcLcb
        let mut pos = 32_usize;
        let csw = usize::from(read_u16_le(word_doc, pos)?);
        pos = pos.checked_add(2 + csw * 2).context("FIB csw 越界")?;
        let cslw = usize::from(read_u16_le(word_doc, pos)?);
        pos = pos.checked_add(2 + cslw * 4).context("FIB cslw 越界")?;
        let cb_rg_fc_lcb = usize::from(read_u16_le(word_doc, pos)?);
        pos += 2;
        if cb_rg_fc_lcb <= 33 {
            return Ok(None);
        }
        let clx_offset = pos + 33 * 8;
        let fc = read_u32_le(word_doc, clx_offset)? as usize;
        let lcb = read_u32_le(word_doc, clx_offset + 4)? as usize;
        (fc, lcb)
    } else if word_doc.len() >= 0x01AA {
        // Word 6/95 固定偏移
        let fc = read_u32_le(word_doc, 0x01A2)? as usize;
        let lcb = read_u32_le(word_doc, 0x01A6)? as usize;
        (fc, lcb)
    } else {
        return Ok(None);
    };

    if lcb_clx == 0 {
        return Ok(None);
    }
    let Some(clx) = table.get(fc_clx..fc_clx.saturating_add(lcb_clx)) else {
        return Ok(None);
    };

    // 跳过可选的 Prc (0x01) 记录，定位 Pcdt (0x02)
    let mut pos = 0_usize;
    while pos < clx.len() {
        let clxt = clx[pos];
        pos += 1;
        if clxt == 0x01 {
            let cb_grpprl = usize::from(read_u16_le(clx, pos)?);
            pos = pos.checked_add(2 + cb_grpprl).context("CLX Prc 越界")?;
        } else if clxt == 0x02 {
            let lcb = read_u32_le(clx, pos)? as usize;
            pos += 4;
            let Some(plc_pcd) = clx.get(pos..pos.saturating_add(lcb)) else {
                return Ok(None);
            };
            if lcb < 16 || !(lcb - 4).is_multiple_of(12) {
                return Ok(None);
            }
            let piece_count = (lcb - 4) / 12;
            let pcd_base = (piece_count + 1) * 4;
            let mut text = String::new();

            for i in 0..piece_count {
                let cp_start = read_u32_le(plc_pcd, i * 4)?;
                let cp_end = read_u32_le(plc_pcd, (i + 1) * 4)?;
                if cp_end <= cp_start {
                    continue;
                }
                let char_count = (cp_end - cp_start) as usize;
                let fc_raw = read_u32_le(plc_pcd, pcd_base + i * 8 + 2)?;
                let compressed = (fc_raw & 0x4000_0000) != 0;
                if compressed {
                    let byte_offset = ((fc_raw & !0x4000_0000) / 2) as usize;
                    if let Some(slice) =
                        word_doc.get(byte_offset..byte_offset.saturating_add(char_count))
                    {
                        text.push_str(&decode_8bit_text(slice));
                    }
                } else {
                    let byte_offset = fc_raw as usize;
                    let byte_len = char_count.saturating_mul(2);
                    if let Some(slice) =
                        word_doc.get(byte_offset..byte_offset.saturating_add(byte_len))
                    {
                        text.push_str(&decode_utf16le(slice));
                    }
                }
                if text.len() >= MAX_EXTRACTED_CHARS {
                    break;
                }
            }
            return Ok(Some(text));
        } else {
            break;
        }
    }
    Ok(None)
}

/// 从旧版 `.ppt`（OLE2/CFB）字节流抽取每页幻灯片文本。
///
/// 解析 `PowerPoint Document` 流中的记录树，抽取 `TextCharsAtom` (0x0FA0)
/// 与 `TextBytesAtom` (0x0FA8)，并按幻灯片容器分组。
pub(crate) fn extract_ppt(bytes: &[u8]) -> Result<Vec<String>> {
    let cfb = CfbContainer::parse(bytes)?;
    ensure!(
        cfb.find_stream("EncryptedSummary").is_none(),
        "不支持加密 PPT 文档的正文抽取"
    );
    let Some(stream) = cfb.read_stream("PowerPoint Document")? else {
        let fallback = extract_cfb_streams_fallback(&cfb);
        ensure!(!fallback.is_empty(), "PPT 容器缺少 PowerPoint Document 流");
        return Ok(fallback);
    };

    let mut slides: Vec<Vec<String>> = Vec::new();
    let mut current_slide: Option<usize> = None;
    let mut ungrouped: Vec<String> = Vec::new();
    let mut record_count = 0_usize;
    let mut total_bytes = 0_usize;

    walk_ppt_records(
        &stream,
        0,
        &mut slides,
        &mut current_slide,
        &mut ungrouped,
        &mut record_count,
        &mut total_bytes,
    )?;

    let mut result: Vec<String> = slides
        .into_iter()
        .map(|parts| parts.join("\n"))
        .filter(|s| !s.trim().is_empty())
        .collect();
    if !ungrouped.is_empty() {
        let joined = ungrouped.join("\n");
        if !joined.trim().is_empty() {
            result.push(joined);
        }
    }
    Ok(result)
}

#[allow(clippy::too_many_arguments)]
fn walk_ppt_records(
    slice: &[u8],
    depth: usize,
    slides: &mut Vec<Vec<String>>,
    current_slide: &mut Option<usize>,
    ungrouped: &mut Vec<String>,
    record_count: &mut usize,
    total_bytes: &mut usize,
) -> Result<()> {
    ensure!(depth <= MAX_PPT_DEPTH, "PPT 记录嵌套过深");
    let mut pos = 0_usize;
    while pos + 8 <= slice.len() {
        *record_count += 1;
        ensure!(*record_count <= MAX_PPT_RECORDS, "PPT 记录数超出预算");
        let ver_inst = read_u16_le(slice, pos)?;
        let rec_type = read_u16_le(slice, pos + 2)?;
        let rec_len = read_u32_le(slice, pos + 4)? as usize;
        pos += 8;

        // CryptSession10Container 表示加密演示文稿
        ensure!(rec_type != 0x2F14, "不支持加密 PPT 文档的正文抽取");

        let end = pos.saturating_add(rec_len).min(slice.len());
        let payload = &slice[pos..end];
        pos = end;

        let is_container = (ver_inst & 0x000F) == 0x000F;
        if is_container {
            let entered_slide = matches!(rec_type, 0x03EE | 0x03F0);
            let prev = *current_slide;
            if entered_slide {
                slides.push(Vec::new());
                *current_slide = Some(slides.len() - 1);
            }
            walk_ppt_records(
                payload,
                depth + 1,
                slides,
                current_slide,
                ungrouped,
                record_count,
                total_bytes,
            )?;
            if entered_slide {
                *current_slide = prev;
            }
        } else {
            let decoded = match rec_type {
                0x0FA0 => Some(decode_utf16le(payload)),
                0x0FA8 => Some(decode_8bit_text(payload)),
                _ => None,
            };
            if let Some(raw) = decoded {
                let normalized = raw
                    .replace(['\r', '\u{000B}'], "\n")
                    .chars()
                    .filter(|c| !c.is_control() || *c == '\n' || *c == '\t')
                    .collect::<String>();
                let trimmed = normalized.trim();
                if !trimmed.is_empty() && *total_bytes < MAX_EXTRACTED_CHARS {
                    *total_bytes += trimmed.len();
                    if let Some(idx) = *current_slide {
                        slides[idx].push(trimmed.to_owned());
                    } else {
                        ungrouped.push(trimmed.to_owned());
                    }
                }
            }
        }
    }
    Ok(())
}

/// 从老版 CFB `.wps` 抽取正文段落。
/// 无 `WordDocument` 流时采用增强噪声过滤的回退抽取，并尝试恢复文档首行有效中文标题。
pub(crate) fn extract_wps_cfb(bytes: &[u8]) -> Result<Vec<String>> {
    let cfb = CfbContainer::parse(bytes)?;
    ensure!(
        cfb.find_stream("EncryptedPackage").is_none()
            && cfb.find_stream("EncryptionInfo").is_none(),
        "加密 WPS 文档需要密码，正文未收录"
    );
    if cfb.find_stream("WordDocument").is_some() {
        return extract_doc(bytes);
    }
    let summary_title = extract_cfb_summary_title(&cfb);
    for stream_name in ["Text", "Contents", "WpsContent", "WpsCustomData"] {
        if let Some(stream) = cfb.read_stream(stream_name)? {
            let runs = extract_wps_text_runs(&stream);
            if !runs.is_empty() {
                return Ok(finalize_wps_paragraphs(runs, summary_title));
            }
        }
    }
    let fallback = extract_wps_cfb_streams_fallback(&cfb);
    Ok(finalize_wps_paragraphs(fallback, summary_title))
}

fn is_ole_boilerplate_line(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "root entry"
            | "compobj"
            | "objinfo"
            | "worddocument"
            | "summaryinformation"
            | "documentsummaryinformation"
            | "normal"
            | "normal.dot"
            | "normal.dotm"
            | "default paragraph font"
            | "table normal"
            | "no list"
            | "hyperlink"
            | "followedhyperlink"
            | "heading 1"
            | "heading 2"
            | "heading 3"
            | "times new roman"
            | "calibri"
            | "cambria"
            | "arial"
            | "simsun"
            | "simhei"
            | "fangsong"
            | "kaiti"
            | "microsoft yahei"
            | "wps office"
            | "kingsoft"
            | "msworddoc"
    ) {
        return true;
    }
    matches!(
        trimmed,
        "宋体"
            | "黑体"
            | "仿宋"
            | "仿宋_GB2312"
            | "楷体"
            | "楷体_GB2312"
            | "微软雅黑"
            | "正文"
            | "标题"
    )
}

fn is_common_cjk(ch: char) -> bool {
    matches!(ch, '\u{4e00}'..='\u{9fa5}')
}

fn is_cjk_punctuation(ch: char) -> bool {
    matches!(
        ch,
        '，' | '。'
            | '、'
            | '；'
            | '：'
            | '（'
            | '）'
            | '《'
            | '》'
            | '〔'
            | '〕'
            | '“'
            | '”'
            | '‘'
            | '’'
            | '！'
            | '？'
            | '—'
            | '…'
            | '·'
            | '【'
            | '】'
    )
}

/// 过滤明显二进制噪声串（如随机 u16 命中的生僻扩展区汉字、高密度符号乱码或样式字体名）。
fn is_clean_wps_line(line: &str) -> bool {
    let trimmed = line.trim();
    if is_ole_boilerplate_line(trimmed) {
        return false;
    }
    let char_count = trimmed.chars().count();
    if char_count < 2 {
        return false;
    }
    let mut common_cjk = 0_usize;
    let mut rare_cjk = 0_usize;
    let mut ascii_alnum = 0_usize;
    let mut noise_symbols = 0_usize;
    for ch in trimmed.chars() {
        if is_common_cjk(ch) {
            common_cjk += 1;
        } else if matches!(ch, '\u{3400}'..='\u{4dbf}' | '\u{ff00}'..='\u{ffef}') {
            rare_cjk += 1;
        } else if ch.is_ascii_alphanumeric() {
            ascii_alnum += 1;
        } else if matches!(
            ch,
            '~' | '^'
                | '`'
                | '{'
                | '}'
                | '|'
                | '\\'
                | '$'
                | '@'
                | '<'
                | '>'
                | '#'
                | '*'
                | '+'
                | '='
        ) {
            noise_symbols += 1;
        }
    }
    // 纯生僻扩展区字符或高符号密度通常是二进制表格/偏移的随机投影
    if rare_cjk > 0 && common_cjk == 0 && ascii_alnum < 4 {
        return false;
    }
    if noise_symbols * 4 > char_count {
        return false;
    }
    let signal = common_cjk + ascii_alnum;
    if common_cjk > 0 {
        // 含中文时要求有效中文/数字字母占比较高，且不能由大量生僻扩展字构成
        signal * 2 >= char_count && rare_cjk * 3 <= common_cjk
    } else {
        // 纯 ASCII 文本要求至少 4 个字符且无高比例标点杂音
        char_count >= 4 && ascii_alnum * 3 >= char_count * 2 && noise_symbols == 0
    }
}

/// 从 `\x05SummaryInformation` 属性集流安全尝试提取 `PIDSI_TITLE` (ID=2) 标题。
fn extract_cfb_summary_title(cfb: &CfbContainer<'_>) -> Option<String> {
    let stream = cfb
        .read_stream("\u{0005}SummaryInformation")
        .ok()
        .flatten()?;
    if stream.len() < 48 {
        return None;
    }
    // PropertySetStream 头部：偏移 44 为首节偏移量
    let section_offset = read_u32_le(&stream, 44).ok()? as usize;
    let section = stream.get(section_offset..)?;
    if section.len() < 8 {
        return None;
    }
    let prop_count = (read_u32_le(section, 4).ok()? as usize).min(64);
    let mut codepage = 936_u32;
    let mut title_rel: Option<usize> = None;
    for i in 0..prop_count {
        let entry_off = 8 + i * 8;
        let prop_id = read_u32_le(section, entry_off).ok()?;
        let prop_off = read_u32_le(section, entry_off + 4).ok()? as usize;
        if prop_id == 1 {
            // PIDSI_CODEPAGE
            if let Ok(vt) = read_u32_le(section, prop_off) {
                if vt == 2 {
                    if let Some(cp_off) = prop_off.checked_add(4) {
                        if let Ok(cp) = read_u16_le(section, cp_off) {
                            codepage = u32::from(cp);
                        }
                    }
                }
            }
        } else if prop_id == 2 {
            // PIDSI_TITLE
            title_rel = Some(prop_off);
        }
    }
    let off = title_rel?;
    let vt = read_u32_le(section, off).ok()?;
    let len_off = off.checked_add(4)?;
    let data_off = off.checked_add(8)?;
    let raw = match vt {
        30 => {
            // VT_LPSTR
            let len = (read_u32_le(section, len_off).ok()? as usize).min(1024);
            let end_off = data_off.checked_add(len)?;
            let bytes = section.get(data_off..end_off)?;
            let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
            let slice = &bytes[..end];
            if codepage == 65001 {
                String::from_utf8_lossy(slice).into_owned()
            } else {
                decode_8bit_text(slice)
            }
        }
        31 => {
            // VT_LPWSTR
            let chars = (read_u32_le(section, len_off).ok()? as usize).min(512);
            let end_off = data_off.checked_add(chars * 2)?;
            let bytes = section.get(data_off..end_off)?;
            let decoded = decode_utf16le(bytes);
            decoded.trim_end_matches('\0').to_owned()
        }
        _ => return None,
    };
    let trimmed = raw.trim();
    if !trimmed.is_empty() && is_clean_wps_line(trimmed) {
        Some(trimmed.to_owned())
    } else {
        None
    }
}

fn scan_utf16le_runs(bytes: &[u8], start_offset: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut total = 0_usize;
    let mut buf = String::new();
    let mut i = start_offset;
    while i + 1 < bytes.len() {
        let code = u16::from_le_bytes([bytes[i], bytes[i + 1]]);
        let ch = char::from_u32(u32::from(code));
        let good = ch.is_some_and(|c| {
            matches!(c, '\n' | '\r' | '\t' | ' '..='~') || is_common_cjk(c) || is_cjk_punctuation(c)
        });
        if good {
            let c = ch.expect("checked");
            buf.push(if c == '\r' { '\n' } else { c });
        } else {
            flush_wps_lines(&mut buf, &mut out, &mut total);
        }
        i += 2;
        if total >= MAX_EXTRACTED_CHARS {
            break;
        }
    }
    flush_wps_lines(&mut buf, &mut out, &mut total);
    out
}

fn flush_wps_lines(buf: &mut String, out: &mut Vec<String>, total: &mut usize) {
    if !buf.is_empty() {
        for raw_line in buf.lines() {
            let trimmed = raw_line.trim();
            if is_clean_wps_line(trimmed) {
                *total += trimmed.len();
                out.push(trimmed.to_owned());
                if *total >= MAX_EXTRACTED_CHARS {
                    break;
                }
            }
        }
        buf.clear();
    }
}

fn wps_runs_quality_score(runs: &[String]) -> usize {
    runs.iter()
        .map(|line| {
            let cjk = line.chars().filter(|&c| is_common_cjk(c)).count();
            let ascii = line.chars().filter(|c| c.is_ascii_alphanumeric()).count();
            cjk * 3 + ascii
        })
        .sum()
}

/// 面向老版无 `WordDocument` 流 `.wps` 的增强文本回退扫描：
/// 兼容奇偶字节对齐的 UTF-16LE 与 GB18030，并过滤二进制/字体/样式噪声。
fn extract_wps_text_runs(bytes: &[u8]) -> Vec<String> {
    let even = scan_utf16le_runs(bytes, 0);
    let odd = if bytes.len() > 1 {
        scan_utf16le_runs(bytes, 1)
    } else {
        Vec::new()
    };
    let best_utf16 = if wps_runs_quality_score(&odd) > wps_runs_quality_score(&even) {
        odd
    } else {
        even
    };
    if !best_utf16.is_empty() {
        return best_utf16;
    }

    // 回退扫描 GB18030 / ASCII 连续文本段并按行清洗
    let raw_fallback = extract_text_runs_fallback(bytes);
    let mut cleaned = Vec::new();
    let mut total = 0_usize;
    for mut block in raw_fallback {
        flush_wps_lines(&mut block, &mut cleaned, &mut total);
        if total >= MAX_EXTRACTED_CHARS {
            break;
        }
    }
    cleaned
}

fn extract_wps_cfb_streams_fallback(cfb: &CfbContainer<'_>) -> Vec<String> {
    let mut results = Vec::new();
    let mut total_bytes = 0_usize;
    for entry in cfb.streams() {
        if entry.name.starts_with('\u{0005}')
            || entry.name.eq_ignore_ascii_case("CompObj")
            || entry.name.eq_ignore_ascii_case("ObjInfo")
            || entry.name.eq_ignore_ascii_case("Current User")
            || entry.name.eq_ignore_ascii_case("Pictures")
        {
            continue;
        }
        if let Ok(stream) = cfb.read_entry(entry) {
            for para in extract_wps_text_runs(&stream) {
                total_bytes += para.len();
                results.push(para);
                if total_bytes >= MAX_EXTRACTED_CHARS {
                    return results;
                }
            }
        }
    }
    results
}

fn looks_like_chinese_title(line: &str) -> bool {
    let len = line.chars().count();
    let cjk = line.chars().filter(|&c| is_common_cjk(c)).count();
    (4..=80).contains(&len)
        && cjk >= 4
        && !line.ends_with('。')
        && !line.ends_with('；')
        && !line.ends_with('，')
}

/// 去重连续垃圾重复并将有效中文标题提升至首段，改善公文标题元数据提取与 BM25 相关性。
fn finalize_wps_paragraphs(mut runs: Vec<String>, summary_title: Option<String>) -> Vec<String> {
    runs.retain(|line| is_clean_wps_line(line));
    // 若存在有效中文标题行而前部仍混有纯 ASCII/短噪声头，则将首个有效中文标题提升至首行
    if let Some(first) = runs.first() {
        if !looks_like_chinese_title(first) {
            if let Some(title_idx) = runs
                .iter()
                .take(8)
                .position(|l| looks_like_chinese_title(l))
            {
                let title = runs.remove(title_idx);
                runs.insert(0, title);
            }
        }
    }
    if let Some(title) = summary_title {
        let already_present = runs
            .first()
            .is_some_and(|first| first == &title || first.contains(&title));
        if !already_present {
            runs.insert(0, title);
        }
    }
    runs
}

/// 从老版 CFB `.dps` 抽取幻灯片文本。
pub(crate) fn extract_dps_cfb(bytes: &[u8]) -> Result<Vec<String>> {
    let cfb = CfbContainer::parse(bytes)?;
    if cfb.find_stream("PowerPoint Document").is_some() {
        return extract_ppt(bytes);
    }
    Ok(extract_cfb_streams_fallback(&cfb))
}

/// 老版 CFB 容器通用文本回退抽取（用于 `.et` 异常回退或非标流）。
pub(crate) fn extract_cfb_fallback_text(bytes: &[u8]) -> Result<Vec<String>> {
    let cfb = CfbContainer::parse(bytes)?;
    Ok(extract_cfb_streams_fallback(&cfb))
}

fn extract_cfb_streams_fallback(cfb: &CfbContainer<'_>) -> Vec<String> {
    let mut results = Vec::new();
    let mut total_bytes = 0_usize;
    for entry in cfb.streams() {
        if entry.name.starts_with('\u{0005}')
            || entry.name.eq_ignore_ascii_case("CompObj")
            || entry.name.eq_ignore_ascii_case("ObjInfo")
        {
            continue;
        }
        if let Ok(stream) = cfb.read_entry(entry) {
            for para in extract_text_runs_fallback(&stream) {
                total_bytes += para.len();
                results.push(para);
                if total_bytes >= MAX_EXTRACTED_CHARS {
                    return results;
                }
            }
        }
    }
    results
}

/// 扫描二进制流中连续的可打印 UTF-16LE 与 UTF-8/GB18030 文本段，过滤二进制噪声。
fn extract_text_runs_fallback(bytes: &[u8]) -> Vec<String> {
    let mut out = Vec::new();
    let mut total = 0_usize;

    // 扫描 UTF-16LE 文本段（至少 4 个有效字符）
    let mut buf = String::new();
    let mut i = 0_usize;
    while i + 1 < bytes.len() {
        let code = u16::from_le_bytes([bytes[i], bytes[i + 1]]);
        let ch = char::from_u32(u32::from(code));
        let good = ch.is_some_and(is_plausible_text_char);
        if good {
            let c = ch.expect("checked");
            buf.push(if c == '\r' { '\n' } else { c });
            i += 2;
        } else {
            flush_candidate(&mut buf, &mut out, &mut total);
            i += 2;
        }
        if total >= MAX_EXTRACTED_CHARS {
            break;
        }
    }
    flush_candidate(&mut buf, &mut out, &mut total);

    if !out.is_empty() {
        return out;
    }

    // 若未提取到 UTF-16LE 文本，尝试扫描连续 ASCII/GB18030 可打印片段
    let mut raw_run = Vec::new();
    let mut idx = 0_usize;
    while idx < bytes.len() {
        let b = bytes[idx];
        if (0x20..=0x7E).contains(&b) || b == b'\t' || b == b'\n' || b == b'\r' {
            raw_run.push(b);
            idx += 1;
        } else if (0x81..=0xFE).contains(&b) && idx + 1 < bytes.len() {
            let b2 = bytes[idx + 1];
            if (0x40..=0xFE).contains(&b2) && b2 != 0x7F {
                raw_run.push(b);
                raw_run.push(b2);
                idx += 2;
                continue;
            }
            flush_raw_run(&mut raw_run, &mut out, &mut total);
            idx += 1;
        } else {
            flush_raw_run(&mut raw_run, &mut out, &mut total);
            idx += 1;
        }
        if total >= MAX_EXTRACTED_CHARS {
            break;
        }
    }
    flush_raw_run(&mut raw_run, &mut out, &mut total);
    out
}

fn is_plausible_text_char(ch: char) -> bool {
    matches!(ch, '\n' | '\r' | '\t' | ' '..='~') || is_cjk_or_punct(ch)
}

fn flush_candidate(buf: &mut String, out: &mut Vec<String>, total: &mut usize) {
    let trimmed = buf.trim();
    let char_count = trimmed.chars().count();
    let meaningful = trimmed
        .chars()
        .filter(|c| c.is_alphanumeric() || is_cjk_or_punct(*c))
        .count();
    if char_count >= 4 && meaningful * 2 >= char_count {
        *total += trimmed.len();
        out.push(trimmed.to_owned());
    }
    buf.clear();
}

fn flush_raw_run(raw: &mut Vec<u8>, out: &mut Vec<String>, total: &mut usize) {
    if raw.len() >= 6 {
        let decoded = decode_8bit_text(raw);
        let mut s = decoded;
        flush_candidate(&mut s, out, total);
    }
    raw.clear();
}

/// 构造一个最小但符合 MS-CFB v3 规范的内存复合文档（512 字节扇区，仅供单元测试使用）。
#[cfg(test)]
pub(crate) fn build_minimal_cfb(streams: &[(&str, &[u8])]) -> Vec<u8> {
    const SEC: usize = 512;
    // 布局：
    // Sector 0: FAT
    // Sector 1: Directory (4 个 128B 目录项：Root + 最多 3 个流)
    // Sector 2+: 各流数据（全部按 >= 4096 阈值或者设置 mini_stream_cutoff=0 直接走主 FAT）
    assert!(streams.len() <= 3);
    let mut fat = vec![FREE_SECT; SEC / 4];
    fat[0] = 0xFFFF_FFFD; // FATSECT
    fat[1] = END_OF_CHAIN; // Directory

    let mut next_sector: u32 = 2;
    let mut dir_entries: Vec<(&str, u8, u32, u32)> = vec![("Root Entry", 5, END_OF_CHAIN, 0)];
    let mut data_sectors: Vec<[u8; SEC]> = Vec::new();

    for (name, content) in streams {
        if content.is_empty() {
            dir_entries.push((name, 2, END_OF_CHAIN, 0));
            continue;
        }
        let start = next_sector;
        let chunks: Vec<&[u8]> = content.chunks(SEC).collect();
        for (idx, chunk) in chunks.iter().enumerate() {
            let sid = next_sector;
            next_sector += 1;
            let mut block = [0_u8; SEC];
            block[..chunk.len()].copy_from_slice(chunk);
            data_sectors.push(block);
            fat[sid as usize] = if idx + 1 == chunks.len() {
                END_OF_CHAIN
            } else {
                sid + 1
            };
        }
        dir_entries.push((name, 2, start, content.len() as u32));
    }

    // Header (512 bytes)
    let mut out = vec![0_u8; SEC];
    out[0..8].copy_from_slice(&CFB_MAGIC);
    out[24..26].copy_from_slice(&0x003E_u16.to_le_bytes()); // minor
    out[26..28].copy_from_slice(&0x0003_u16.to_le_bytes()); // major v3
    out[28..30].copy_from_slice(&0xFFFE_u16.to_le_bytes()); // little-endian
    out[30..32].copy_from_slice(&9_u16.to_le_bytes()); // sector shift = 512
    out[32..34].copy_from_slice(&6_u16.to_le_bytes()); // mini shift = 64
    out[44..48].copy_from_slice(&1_u32.to_le_bytes()); // 1 FAT sector
    out[48..52].copy_from_slice(&1_u32.to_le_bytes()); // first dir sector = 1
    out[56..60].copy_from_slice(&0_u32.to_le_bytes()); // mini stream cutoff = 0（全部走主 FAT）
    out[60..64].copy_from_slice(&END_OF_CHAIN.to_le_bytes());
    out[68..72].copy_from_slice(&END_OF_CHAIN.to_le_bytes());
    for i in 0..109 {
        let val = if i == 0 { 0_u32 } else { FREE_SECT };
        out[76 + i * 4..80 + i * 4].copy_from_slice(&val.to_le_bytes());
    }

    // Sector 0: FAT
    for &entry in &fat {
        out.extend_from_slice(&entry.to_le_bytes());
    }

    // Sector 1: Directory
    let mut dir_sec = [0_u8; SEC];
    for (idx, (name, obj_type, start, size)) in dir_entries.iter().enumerate() {
        let base = idx * 128;
        let utf16: Vec<u16> = name.encode_utf16().collect();
        for (k, unit) in utf16.iter().enumerate() {
            dir_sec[base + k * 2..base + k * 2 + 2].copy_from_slice(&unit.to_le_bytes());
        }
        let name_bytes = ((utf16.len() + 1) * 2) as u16;
        dir_sec[base + 64..base + 66].copy_from_slice(&name_bytes.to_le_bytes());
        dir_sec[base + 66] = *obj_type;
        dir_sec[base + 116..base + 120].copy_from_slice(&start.to_le_bytes());
        dir_sec[base + 120..base + 124].copy_from_slice(&size.to_le_bytes());
    }
    out.extend_from_slice(&dir_sec);

    for block in data_sectors {
        out.extend_from_slice(&block);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_synthetic_doc_piece_table_utf16_and_compressed() {
        // 构造 WordDocument（FIB + 偏移 512 处 UTF-16LE 中文 + 偏移 600 处压缩 ASCII）与 1Table CLX
        let mut word_doc = vec![0_u8; 700];
        word_doc[0..2].copy_from_slice(&0xA5EC_u16.to_le_bytes());
        word_doc[2..4].copy_from_slice(&193_u16.to_le_bytes()); // Word 97+
        word_doc[10..12].copy_from_slice(&0x0200_u16.to_le_bytes()); // fWhichTblStm = 1Table
                                                                     // csw=0, cslw=0, cbRgFcLcb=34
        word_doc[32..34].copy_from_slice(&0_u16.to_le_bytes());
        word_doc[34..36].copy_from_slice(&0_u16.to_le_bytes());
        word_doc[36..38].copy_from_slice(&34_u16.to_le_bytes());

        let cn_text = "关于财政预算执行的通知\r";
        let cn_units: Vec<u16> = cn_text.encode_utf16().collect();
        let cn_offset = 512_usize;
        for (i, u) in cn_units.iter().enumerate() {
            word_doc[cn_offset + i * 2..cn_offset + i * 2 + 2].copy_from_slice(&u.to_le_bytes());
        }

        let ascii_text = b"Budget-2026\r";
        let ascii_offset = 600_usize;
        word_doc[ascii_offset..ascii_offset + ascii_text.len()].copy_from_slice(ascii_text);

        // 构造 1Table 的 CLX（Pcdt 0x02 + 2 个 Piece）
        let mut clx = Vec::new();
        clx.push(0x02);
        let lcb = (3 * 4 + 2 * 8) as u32;
        clx.extend_from_slice(&lcb.to_le_bytes());
        let cp0 = 0_u32;
        let cp1 = cn_units.len() as u32;
        let cp2 = cp1 + ascii_text.len() as u32;
        clx.extend_from_slice(&cp0.to_le_bytes());
        clx.extend_from_slice(&cp1.to_le_bytes());
        clx.extend_from_slice(&cp2.to_le_bytes());
        // Piece 0: UTF-16LE at cn_offset
        clx.extend_from_slice(&0_u16.to_le_bytes());
        clx.extend_from_slice(&(cn_offset as u32).to_le_bytes());
        clx.extend_from_slice(&0_u16.to_le_bytes());
        // Piece 1: Compressed at ascii_offset => fc = (ascii_offset * 2) | 0x4000_0000
        let fc_comp = ((ascii_offset as u32) * 2) | 0x4000_0000;
        clx.extend_from_slice(&0_u16.to_le_bytes());
        clx.extend_from_slice(&fc_comp.to_le_bytes());
        clx.extend_from_slice(&0_u16.to_le_bytes());

        // 写入 fcClx=0, lcbClx=clx.len() 到 pair 33
        let pair33 = 38 + 33 * 8;
        word_doc[pair33..pair33 + 4].copy_from_slice(&0_u32.to_le_bytes());
        word_doc[pair33 + 4..pair33 + 8].copy_from_slice(&(clx.len() as u32).to_le_bytes());

        let doc_bytes = build_minimal_cfb(&[("WordDocument", &word_doc), ("1Table", &clx)]);
        let paras = extract_doc(&doc_bytes).unwrap();
        assert_eq!(paras, vec!["关于财政预算执行的通知", "Budget-2026"]);
    }

    #[test]
    fn parses_synthetic_ppt_text_chars_and_bytes_atoms() {
        let mut slide_body = Vec::new();
        // TextCharsAtom (0x0FA0): UTF-16LE
        let title_utf16: Vec<u8> = "政务汇报幻灯片"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        slide_body.extend_from_slice(&0x0000_u16.to_le_bytes());
        slide_body.extend_from_slice(&0x0FA0_u16.to_le_bytes());
        slide_body.extend_from_slice(&(title_utf16.len() as u32).to_le_bytes());
        slide_body.extend_from_slice(&title_utf16);
        // TextBytesAtom (0x0FA8): 8-bit ASCII
        let sub = b"Quarterly Review";
        slide_body.extend_from_slice(&0x0000_u16.to_le_bytes());
        slide_body.extend_from_slice(&0x0FA8_u16.to_le_bytes());
        slide_body.extend_from_slice(&(sub.len() as u32).to_le_bytes());
        slide_body.extend_from_slice(sub);

        // Wrap inside SlideContainer (0x03EE, ver=0x0F)
        let mut ppt_stream = Vec::new();
        ppt_stream.extend_from_slice(&0x000F_u16.to_le_bytes());
        ppt_stream.extend_from_slice(&0x03EE_u16.to_le_bytes());
        ppt_stream.extend_from_slice(&(slide_body.len() as u32).to_le_bytes());
        ppt_stream.extend_from_slice(&slide_body);

        let ppt_bytes = build_minimal_cfb(&[("PowerPoint Document", &ppt_stream)]);
        let slides = extract_ppt(&ppt_bytes).unwrap();
        assert_eq!(slides.len(), 1);
        assert!(slides[0].contains("政务汇报幻灯片"));
        assert!(slides[0].contains("Quarterly Review"));
    }

    #[test]
    fn accepts_missing_padding_but_rejects_missing_stream_data() {
        let bytes = vec![42; 512 + 37];
        assert_eq!(
            read_fat_stream(&bytes, 512, &[END_OF_CHAIN], 0, Some(37), 512).unwrap(),
            vec![42; 37]
        );
        assert!(read_fat_stream(&bytes, 512, &[END_OF_CHAIN], 0, Some(38), 512).is_err());
        assert!(read_fat_stream(&bytes, 512, &[END_OF_CHAIN], 0, None, 512).is_err());
    }

    #[test]
    fn rejects_cyclic_fat_chain_without_infinite_loop() {
        let mut cfb_bytes = build_minimal_cfb(&[("WordDocument", b"dummy")]);
        // 在 Sector 0 (FAT，位于文件偏移 512) 制造目录扇区 1 指向自身的循环链
        cfb_bytes[512 + 4..512 + 8].copy_from_slice(&1_u32.to_le_bytes());
        let err = CfbContainer::parse(&cfb_bytes).err().unwrap();
        assert!(err.to_string().contains("循环"), "意外错误: {err}");
    }

    #[test]
    fn detects_encrypted_ooxml_cfb_and_cleans_wps_fallback_title() {
        // 1. 含 EncryptionInfo/EncryptedPackage 的 OLE2/CFB 必须识别为加密 OOXML
        let enc_ooxml = build_minimal_cfb(&[
            ("EncryptionInfo", b"\x04\x00\x04\x00"),
            ("EncryptedPackage", b"ciphertext"),
        ]);
        assert!(is_encrypted_ooxml_cfb(&enc_ooxml));
        let wps_enc_err = extract_wps_cfb(&enc_ooxml).unwrap_err();
        assert!(wps_enc_err.to_string().contains("加密"), "{wps_enc_err}");

        // 2. 无 WordDocument 流的 CFB .wps 回退：滤除字体/样式/符号噪声并提升有效中文标题至首行
        let mut wps_stream = Vec::new();
        // 前导二进制噪声 + 字体样板名（偶数偏移 + 奇数偏移兼容测试）
        let noise_header: Vec<u8> = "SimSun\r\nNormal\r\n~~~###$$$^^^\r\n"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        wps_stream.extend_from_slice(&noise_header);
        wps_stream.extend_from_slice(&[0x00, 0x00, 0x01, 0x00]);
        let real_text: Vec<u8> = "关于推进数字政务建设的通知\r\n第一条 严格落实数据安全责任。\r\n"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        wps_stream.extend_from_slice(&real_text);

        let wps_bytes = build_minimal_cfb(&[("WpsContent", &wps_stream)]);
        let paras = extract_wps_cfb(&wps_bytes).unwrap();
        assert!(!paras.is_empty());
        assert_eq!(paras[0], "关于推进数字政务建设的通知");
        assert!(paras.iter().any(|p| p.contains("严格落实数据安全责任")));
        assert!(!paras.iter().any(|p| p == "SimSun" || p == "Normal"));
        assert!(!paras.iter().any(|p| p.contains("###")));
    }
}
