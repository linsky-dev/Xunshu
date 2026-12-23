//! 从已授权的文档字节中抽取正文。解析器不读取任何路径或外部引用。
//!
//! 覆盖全政务、办公、归档、电子书、网页与开发格式（60+ 种）：
//! 纯文本/Markdown/HTML/XHTML/XML/SVG/CSV/TSV、OOXML（DOCX/PPTX/XLSX/XLSB）、
//! ODF（ODT/ODP/ODS）、旧版二进制 Office（DOC/PPT/XLS）与 WPS（WPS/ET/DPS）、
//! 国标版式文档 OFD（GB/T 33190）、RTF、EML/MHT/MHTML、EPUB 电子书、
//! ZIP/TAR/GZ/TGZ 混合嵌套压缩包、结构化配置/日志/主流源码、PDF（含 CCITT 传真件与可选 PDFium 加速）及 OCR 图片。

use crate::{archive, cfb_office};
use anyhow::{bail, ensure, Context, Result};
use calamine::{
    open_workbook_from_rs, Data, Ods, Range, Reader as WorkbookReader, Xls, Xlsb, Xlsx,
};
use quick_xml::{events::Event, Reader, XmlVersion};
use scraper::{Html, Node};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap},
    ffi::c_void,
    io::{Cursor, Read},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex, OnceLock,
    },
};
use xs_inference::{Assets, Ocr, TextLine};
use zip::ZipArchive;

pub(crate) const MAX_INPUT: usize = 128 * 1024 * 1024;
pub(crate) const MAX_WORKER_OUTPUT: usize = 32 * 1024 * 1024;
pub(crate) const MAX_EXPANDED: u64 = 128 * 1024 * 1024;
pub(crate) const MAX_TEXT: usize = 4 * 1024 * 1024;
pub(crate) const MAX_SEGMENTS: usize = 8192;
const LOCAL_TEXT_INPUT: usize = 16 * 1024 * 1024;
// 普通 UTF-8 文件的分段重叠约多占七分之一。解码结果仍受独立的传输预算限制。
const LOCAL_TEXT_STORED: usize = 19 * 1024 * 1024;
const LOCAL_TEXT_SEGMENTS: usize = 10_000;
const LOCAL_TEXT_WARNING: &str =
    "纯文本超出单文件收录预算（读取上限 16 MiB，另有分段与传输上限），仅已收录部分可检索";
pub(crate) const MAX_ARCHIVE_ENTRIES: usize = 4096;
pub(crate) const MAX_ZIP_NESTING: u8 = 2;
/// 单份扫描 PDF / OFD 单次抽取最多执行 OCR 的页数上限，防止数百页扫描件卡死工作进程。
const MAX_OCR_PAGES: usize = 64;
const CHUNK_CHARS: usize = 2048;
const OVERLAP_CHARS: usize = 256;

/// 正文片段在源文档中的精确定位信息。
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Location {
    Text {
        line: u32,
    },
    Paragraph {
        number: u32,
    },
    Slide {
        number: u32,
    },
    Page {
        number: u32,
    },
    PageRegion {
        number: u32,
        image: u32,
        x: u32,
        y: u32,
        width: u32,
        height: u32,
    },
    ImageRegion {
        x: u32,
        y: u32,
        width: u32,
        height: u32,
    },
    Cell {
        sheet: String,
        address: String,
    },
    /// 压缩包或邮件附件中的嵌套文档位置。
    ArchiveEntry {
        entry: String,
        inner: Box<Location>,
    },
    /// 电子邮件（EML）中的分区位置（如 `header`、`body`、`html`）。
    MailSection {
        section: String,
    },
}

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct Segment {
    pub location: Location,
    pub text: String,
}

/// 单文档正文抽取完整结果（包含分段正文、部分失败告警与是否需开启 OCR 标记）。
#[derive(Debug, Default, Deserialize, Serialize)]
pub(crate) struct ExtractionOutcome {
    pub segments: Vec<Segment>,
    #[serde(default)]
    pub warnings: Vec<String>,
    #[serde(default)]
    pub needs_ocr: bool,
}

const MAX_EXTRACTION_WARNINGS: usize = 32;

#[derive(Default)]
pub(crate) struct Segments {
    parts: Vec<Segment>,
    bytes: usize,
    warnings: Vec<String>,
    needs_ocr: bool,
}

impl Segments {
    pub(crate) fn mark_needs_ocr(&mut self) {
        self.needs_ocr = true;
    }

    pub(crate) fn add_warning(&mut self, warning: impl Into<String>) {
        if self.warnings.len() < MAX_EXTRACTION_WARNINGS {
            let msg = warning.into();
            let trimmed = msg.trim();
            if !trimmed.is_empty() && !self.warnings.iter().any(|w| w == trimmed) {
                self.warnings.push(trimmed.chars().take(256).collect());
            }
        }
    }

    pub(crate) fn add(&mut self, text: &str, mut location: Location) -> Result<()> {
        let mut tail = text;
        while !tail.is_empty() {
            let mut positions = tail.char_indices();
            let mut next = 0;
            let mut end = tail.len();
            for (count, (at, _)) in (&mut positions).enumerate().take(CHUNK_CHARS + 1) {
                if count == CHUNK_CHARS - OVERLAP_CHARS {
                    next = at;
                }
                if count == CHUNK_CHARS {
                    end = at;
                }
            }
            let chunk = tail[..end].trim();
            if !chunk.is_empty() {
                ensure!(
                    self.bytes + chunk.len() <= MAX_TEXT && self.parts.len() < MAX_SEGMENTS,
                    "文档正文超出抽取预算"
                );
                self.bytes += chunk.len();
                self.parts.push(Segment {
                    location: location.clone(),
                    text: chunk.to_owned(),
                });
            }
            if end == tail.len() {
                break;
            }
            if let Location::Text { line } = &mut location {
                *line += tail[..next].bytes().filter(|b| *b == b'\n').count() as u32;
            }
            tail = &tail[next..];
        }
        Ok(())
    }

    /// 触及正文、分段或序列化上限时保留已经抽取的片段，并记录部分收录。
    fn add_capped(
        &mut self,
        text: &str,
        stored_limits: (usize, usize),
        truncation_warning: &str,
        cancel: &AtomicBool,
    ) -> Result<()> {
        let (byte_limit, segment_limit) = stored_limits;
        let mut tail = text;
        let mut line = 1_u32;
        let mut wire_left = MAX_WORKER_OUTPUT - 64 * 1024;
        while !tail.is_empty() {
            ensure!(!cancel.load(Ordering::Acquire), "正文抽取已取消");
            let mut positions = tail.char_indices();
            let mut next = 0;
            let mut end = tail.len();
            for (count, (at, _)) in (&mut positions).enumerate().take(CHUNK_CHARS + 1) {
                if count == CHUNK_CHARS - OVERLAP_CHARS {
                    next = at;
                }
                if count == CHUNK_CHARS {
                    end = at;
                }
            }
            let untrimmed = &tail[..end];
            let left_trimmed = untrimmed.trim_start();
            let chunk = left_trimmed.trim_end();
            if !chunk.is_empty() {
                if self.parts.len() >= segment_limit {
                    self.add_warning(truncation_warning);
                    break;
                }
                let room = byte_limit.saturating_sub(self.bytes);
                let split = chunk.floor_char_boundary(room.min(chunk.len()));
                let kept = chunk[..split].trim_end();
                // JSON 会对控制字符扩展最多六倍。预留每段的字段、行号、引号及分隔符。
                let wire_bytes = 96
                    + kept
                        .bytes()
                        .map(|b| match b {
                            b'"' | b'\\' | 8 | 9 | 10 | 12 | 13 => 2,
                            0..=31 => 6,
                            _ => 1,
                        })
                        .sum::<usize>();
                if wire_bytes > wire_left {
                    self.add_warning(truncation_warning);
                    break;
                }
                if !kept.is_empty() {
                    let leading = &untrimmed[..untrimmed.len() - left_trimmed.len()];
                    let leading_lines = leading.bytes().filter(|b| *b == b'\n').count() as u32;
                    wire_left -= wire_bytes;
                    self.bytes += kept.len();
                    self.parts.push(Segment {
                        location: Location::Text {
                            line: line.saturating_add(leading_lines),
                        },
                        text: kept.to_owned(),
                    });
                }
                if split < chunk.len() {
                    self.add_warning(truncation_warning);
                    break;
                }
            }
            if end == tail.len() {
                break;
            }
            line = line.saturating_add(tail[..next].bytes().filter(|b| *b == b'\n').count() as u32);
            tail = &tail[next..];
        }
        Ok(())
    }

    pub(crate) fn push_wrapped(&mut self, entry: &str, inner_parts: Vec<Segment>) -> Result<()> {
        for part in inner_parts {
            if part.text.trim().is_empty() {
                continue;
            }
            ensure!(
                self.bytes + part.text.len() <= MAX_TEXT && self.parts.len() < MAX_SEGMENTS,
                "文档正文超出抽取预算"
            );
            self.bytes += part.text.len();
            self.parts.push(Segment {
                location: Location::ArchiveEntry {
                    entry: entry.to_owned(),
                    inner: Box::new(part.location),
                },
                text: part.text,
            });
        }
        Ok(())
    }
}

/// 独立纯文本读到预算外一个字节即可确认截断。其他格式仍按原规则传输。
pub(crate) fn worker_input_size(extension: &str, size: u64) -> u64 {
    if is_plain_text_or_code(extension) {
        size.min((LOCAL_TEXT_INPUT + 1) as u64)
    } else {
        size
    }
}

/// 判断给定小写扩展名是否为纯文本/配置/日志/标记/源码格式（按智能编码直接抽取）。
pub(crate) fn is_plain_text_or_code(extension: &str) -> bool {
    matches!(
        extension,
        "txt"
            | "md"
            | "markdown"
            | "json"
            | "jsonl"
            | "ndjson"
            | "yaml"
            | "yml"
            | "toml"
            | "ini"
            | "cfg"
            | "conf"
            | "properties"
            | "env"
            | "log"
            | "sql"
            | "tex"
            | "rst"
            | "org"
            | "adoc"
            | "rs"
            | "py"
            | "js"
            | "mjs"
            | "cjs"
            | "ts"
            | "tsx"
            | "jsx"
            | "java"
            | "kt"
            | "scala"
            | "c"
            | "cc"
            | "cpp"
            | "h"
            | "hpp"
            | "cs"
            | "go"
            | "rb"
            | "php"
            | "sh"
            | "bash"
            | "zsh"
            | "ps1"
            | "bat"
            | "cmd"
            | "css"
            | "scss"
            | "less"
            | "vue"
            | "svelte"
            | "lua"
            | "r"
            | "swift"
            | "dart"
    )
}

/// 只为政务、日常办公材料建立正文。归档是容器，每层成员和邮件附件都须重新判定。
pub(crate) const OFFICE: &[&str] = &[
    "doc", "docx", "docm", "dot", "dotx", "dotm", "wps", "wpt", "odt", "ott", "rtf", "xls", "xlsx",
    "xlsm", "xlsb", "xlt", "xltx", "xltm", "et", "ett", "ods", "ots", "csv", "tsv", "ppt", "pptx",
    "pptm", "pps", "ppsx", "ppsm", "pot", "potx", "potm", "dps", "dpt", "odp", "otp", "pdf", "ofd",
    "txt", "eml",
];
pub(crate) const SCANS: &[&str] = &["png", "jpg", "jpeg", "tif", "tiff", "webp"];
pub(crate) const CONTAINERS: &[&str] = &[
    "zip", "tar", "gz", "tgz", "7z", "rar", "xz", "bz2", "zst", "cab", "iso",
];

pub(crate) fn supports(extension: &str, ocr: bool) -> bool {
    OFFICE.contains(&extension)
        || archive::is_nested_archive(extension)
        || (ocr && is_image(extension))
}

/// 宏与模板只读取标准内容流，不加载或执行宏。
fn office_parser(ext: &str) -> &str {
    match ext {
        "docm" | "dotx" | "dotm" => "docx",
        "dot" => "doc",
        "wpt" => "wps",
        "ott" => "odt",
        "xlt" => "xls",
        "xltx" | "xltm" => "xlsx",
        "ett" => "et",
        "ots" => "ods",
        "pptm" | "ppsx" | "ppsm" | "potx" | "potm" => "pptx",
        "pps" | "pot" => "ppt",
        "dpt" => "dps",
        "otp" => "odp",
        _ => ext,
    }
}

pub(crate) fn is_image(extension: &str) -> bool {
    SCANS.contains(&extension)
}

/// 智能解码纯文本字节流：依次支持 BOM（UTF-8/UTF-16）、无 BOM UTF-8 与 GB18030。
pub(crate) fn decode(bytes: &[u8]) -> Result<std::borrow::Cow<'_, str>> {
    if let Some((encoding, skip)) = encoding_rs::Encoding::for_bom(bytes) {
        return encoding
            .decode_without_bom_handling_and_without_replacement(&bytes[skip..])
            .context("文档编码与字节顺序标记不一致");
    }
    if let Ok(value) = std::str::from_utf8(bytes) {
        return Ok(value.into());
    }
    encoding_rs::GB18030
        .decode_without_bom_handling_and_without_replacement(bytes)
        .context("正文不是有效的 UTF-8、UTF-16 BOM 或 GB18030")
}

/// 统计字节样本中的有效多字节 UTF-8 字符与非法 UTF-8 字节数，用于区分含个别坏字节的 UTF-8 与 GB18030。
fn probe_utf8_vs_gb18030_prefer_utf8(bytes: &[u8]) -> bool {
    let sample = &bytes[..bytes.len().min(64 * 1024)];
    let mut valid_multibyte = 0_usize;
    let mut invalid_bytes = 0_usize;
    let mut i = 0_usize;
    while i < sample.len() {
        let b = sample[i];
        if b < 0x80 {
            i += 1;
            continue;
        }
        let width = if b & 0xE0 == 0xC0 {
            2
        } else if b & 0xF0 == 0xE0 {
            3
        } else if b & 0xF8 == 0xF0 {
            4
        } else {
            invalid_bytes += 1;
            i += 1;
            continue;
        };
        if i + width <= sample.len() && std::str::from_utf8(&sample[i..i + width]).is_ok() {
            valid_multibyte += 1;
            i += width;
        } else {
            invalid_bytes += 1;
            i += 1;
        }
    }
    if valid_multibyte > 0 && valid_multibyte * 2 >= invalid_bytes {
        return true;
    }
    invalid_bytes * 20 <= sample.len()
}

/// 容错解码纯文本字节流：优先严格无损解码；遇个别坏字节时自动探测 UTF-8/GB18030 有损恢复并记录告警。
fn decode_text_resilient<'a>(bytes: &'a [u8], result: &mut Segments) -> std::borrow::Cow<'a, str> {
    if let Some((encoding, skip)) = encoding_rs::Encoding::for_bom(bytes) {
        if let Some(strict) =
            encoding.decode_without_bom_handling_and_without_replacement(&bytes[skip..])
        {
            return strict;
        }
        result.add_warning("文本包含个别非法字节，已按 BOM 编码有损恢复其余正文");
        return encoding.decode_without_bom_handling(&bytes[skip..]).0;
    }
    if let Ok(value) = std::str::from_utf8(bytes) {
        return std::borrow::Cow::Borrowed(value);
    }
    if let Some(strict_gb) =
        encoding_rs::GB18030.decode_without_bom_handling_and_without_replacement(bytes)
    {
        return strict_gb;
    }
    result.add_warning("文本存在个别非法字节，已按编码探测有损恢复其余正文");
    if probe_utf8_vs_gb18030_prefer_utf8(bytes) {
        String::from_utf8_lossy(bytes)
    } else {
        encoding_rs::GB18030.decode(bytes).0
    }
}

/// 抽取纯文本/代码/日志字节：超过 4 MiB 时保留前 4 MiB 正文并记 `partial_warning`，遇坏字节有损恢复。
pub(crate) fn add_plain_text_bytes(bytes: &[u8], result: &mut Segments) -> Result<()> {
    const TRUNC_WARN: &str = "纯文本超过 4 MiB 抽取上限，已保留前 4 MiB 正文";
    // 对超大文件先做安全前缀裁剪，避免在内存里整篇解码几十 MiB 日志后再截断
    let mut pre_truncated = false;
    let slice = if let Some((encoding, skip)) = encoding_rs::Encoding::for_bom(bytes) {
        let cap = if encoding == encoding_rs::UTF_16LE || encoding == encoding_rs::UTF_16BE {
            skip.saturating_add(MAX_TEXT.saturating_mul(2))
        } else {
            skip.saturating_add(MAX_TEXT).saturating_add(4096)
        };
        if bytes.len() > cap {
            pre_truncated = true;
            let mut end = cap;
            if (encoding == encoding_rs::UTF_16LE || encoding == encoding_rs::UTF_16BE)
                && (end - skip) % 2 == 1
            {
                end -= 1;
            }
            &bytes[..end]
        } else {
            bytes
        }
    } else if bytes.len() > MAX_TEXT + 4096 {
        pre_truncated = true;
        let mut end = MAX_TEXT + 4096;
        // 避免在 UTF-8 多字节字符中间硬截断制造伪坏字节
        let mut trim = 0_usize;
        while end > 0 && trim < 4 && (bytes[end - 1] & 0xC0) == 0x80 {
            end -= 1;
            trim += 1;
        }
        if end > 0 && bytes[end - 1] >= 0xC0 {
            end -= 1;
        }
        &bytes[..end]
    } else {
        bytes
    };

    let decoded = decode_text_resilient(slice, result);
    if pre_truncated {
        result.add_warning(TRUNC_WARN);
    }
    result.add_capped(
        &decoded,
        (MAX_TEXT, MAX_SEGMENTS),
        TRUNC_WARN,
        &AtomicBool::new(false),
    )
}

/// 独立本地日志、文本和源码使用较大的预算。归档成员仍走原有的 4 MiB 上限。
fn local_plain_text(bytes: &[u8], cancel: &AtomicBool) -> Result<ExtractionOutcome> {
    let mut result = Segments::default();
    let slice = if bytes.len() > LOCAL_TEXT_INPUT {
        result.add_warning(LOCAL_TEXT_WARNING);
        let prefix = &bytes[..LOCAL_TEXT_INPUT];
        let utf16 = encoding_rs::Encoding::for_bom(prefix).filter(|(encoding, _)| {
            *encoding == encoding_rs::UTF_16LE || *encoding == encoding_rs::UTF_16BE
        });
        if let Some((encoding, skip)) = utf16 {
            let end = prefix.len() - (prefix.len() - skip) % 2;
            let unit = [prefix[end - 2], prefix[end - 1]];
            let last = if encoding == encoding_rs::UTF_16LE {
                u16::from_le_bytes(unit)
            } else {
                u16::from_be_bytes(unit)
            };
            &prefix[..end - usize::from((0xd800..=0xdbff).contains(&last)) * 2]
        } else {
            match std::str::from_utf8(prefix) {
                // 不把截断的 UTF-8 字符误判成非法字节或 GB18030。
                Err(error) if error.error_len().is_none() => &prefix[..error.valid_up_to()],
                _ => prefix,
            }
        }
    } else {
        bytes
    };
    let decoded = decode_text_resilient(slice, &mut result);
    result.add_capped(
        &decoded,
        (LOCAL_TEXT_STORED, LOCAL_TEXT_SEGMENTS),
        LOCAL_TEXT_WARNING,
        cancel,
    )?;
    Ok(ExtractionOutcome {
        segments: result.parts,
        warnings: result.warnings,
        needs_ocr: false,
    })
}

fn reject_if_encrypted_ooxml(bytes: &[u8], extension: &str) -> Result<()> {
    if cfb_office::is_encrypted_ooxml_cfb(bytes) {
        bail!(
            "加密 {} 文档需要密码，正文未收录",
            extension.to_ascii_uppercase()
        );
    }
    Ok(())
}

fn decode_with_charset(bytes: &[u8], charset: Option<&str>) -> String {
    if let Some(label) = charset {
        if let Some(enc) = encoding_rs::Encoding::for_label(label.trim().as_bytes()) {
            return enc.decode(bytes).0.into_owned();
        }
    }
    if let Ok(s) = decode(bytes) {
        return s.into_owned();
    }
    encoding_rs::GB18030.decode(bytes).0.into_owned()
}

pub(crate) fn extract(
    extension: &str,
    bytes: &[u8],
    ocr: bool,
    recognizer: &mut Option<Ocr>,
) -> Result<Vec<Segment>> {
    let cancel = AtomicBool::new(false);
    extract_with_cancel(extension, bytes, ocr, recognizer, &cancel)
}

pub(crate) fn extract_with_cancel(
    extension: &str,
    bytes: &[u8],
    ocr: bool,
    recognizer: &mut Option<Ocr>,
    cancel: &AtomicBool,
) -> Result<Vec<Segment>> {
    Ok(extract_outcome_with_cancel(extension, bytes, ocr, recognizer, cancel)?.segments)
}

#[cfg(test)]
pub(crate) fn extract_outcome(
    extension: &str,
    bytes: &[u8],
    ocr: bool,
    recognizer: &mut Option<Ocr>,
) -> Result<ExtractionOutcome> {
    let cancel = AtomicBool::new(false);
    extract_outcome_with_cancel(extension, bytes, ocr, recognizer, &cancel)
}

pub(crate) fn extract_outcome_with_cancel(
    extension: &str,
    bytes: &[u8],
    ocr: bool,
    recognizer: &mut Option<Ocr>,
    cancel: &AtomicBool,
) -> Result<ExtractionOutcome> {
    ensure!(!cancel.load(Ordering::Acquire), "正文抽取已取消");
    if is_plain_text_or_code(extension) {
        return local_plain_text(bytes, cancel);
    }
    extract_archive_member_outcome(extension, bytes, ocr, recognizer, cancel)
}

pub(crate) fn extract_archive_member_outcome(
    extension: &str,
    bytes: &[u8],
    ocr: bool,
    recognizer: &mut Option<Ocr>,
    cancel: &AtomicBool,
) -> Result<ExtractionOutcome> {
    let mut budget = MAX_EXPANDED;
    extract_outcome_inner_with_cancel(extension, bytes, ocr, recognizer, 0, &mut budget, cancel)
}

pub(crate) fn extract_inner_with_cancel(
    extension: &str,
    bytes: &[u8],
    ocr: bool,
    recognizer: &mut Option<Ocr>,
    zip_depth: u8,
    zip_budget: &mut u64,
    cancel: &AtomicBool,
) -> Result<Vec<Segment>> {
    Ok(extract_outcome_inner_with_cancel(
        extension, bytes, ocr, recognizer, zip_depth, zip_budget, cancel,
    )?
    .segments)
}

pub(crate) fn extract_outcome_inner_with_cancel(
    extension: &str,
    bytes: &[u8],
    ocr: bool,
    recognizer: &mut Option<Ocr>,
    zip_depth: u8,
    zip_budget: &mut u64,
    cancel: &AtomicBool,
) -> Result<ExtractionOutcome> {
    ensure!(!cancel.load(Ordering::Acquire), "正文抽取已取消");
    ensure!(bytes.len() <= MAX_INPUT, "文档大小超出抽取预算");
    let mut result = Segments::default();
    let extension = office_parser(extension);
    match extension {
        ext if is_plain_text_or_code(ext) => add_plain_text_bytes(bytes, &mut result)?,
        "html" | "htm" | "xhtml" => html(&decode(bytes)?, &mut result)?,
        "xml" | "svg" => xml_or_plain_fallback(bytes, &mut result)?,
        "docx" | "pptx" | "odt" | "odp" => office(extension, bytes, &mut result)?,
        "xlsx" | "xlsm" => {
            reject_if_encrypted_ooxml(bytes, extension)?;
            check_archive(bytes)?;
            let book: Xlsx<_> = open_workbook_from_rs(Cursor::new(bytes))?;
            workbook(book, &mut result)?;
        }
        "xls" => {
            let book: Xls<_> = open_workbook_from_rs(Cursor::new(bytes))?;
            workbook(book, &mut result)?;
        }
        "xlsb" => {
            reject_if_encrypted_ooxml(bytes, extension)?;
            check_archive(bytes)?;
            let book: Xlsb<_> = open_workbook_from_rs(Cursor::new(bytes))?;
            workbook(book, &mut result)?;
        }
        "ods" => {
            check_archive(bytes)?;
            let book: Ods<_> = open_workbook_from_rs(Cursor::new(bytes))?;
            workbook(book, &mut result)?;
        }
        "doc" => extract_doc_auto(bytes, &mut result)?,
        "ppt" => extract_ppt_auto(bytes, &mut result)?,
        "wps" => extract_wps_auto(bytes, &mut result)?,
        "et" => extract_et_auto(bytes, &mut result)?,
        "dps" => extract_dps_auto(bytes, &mut result)?,
        "ofd" => ofd(bytes, ocr, recognizer, &mut result, cancel)?,
        "rtf" => rtf(bytes, &mut result)?,
        "csv" => delimited_table(&decode(bytes)?, ',', &mut result)?,
        "tsv" => delimited_table(&decode(bytes)?, '\t', &mut result)?,
        "eml" | "mht" | "mhtml" => eml(
            bytes,
            ocr,
            recognizer,
            zip_depth,
            zip_budget,
            &mut result,
            cancel,
        )?,
        "epub" => epub(bytes, &mut result)?,
        "zip" => {
            ensure!(zip_depth < MAX_ZIP_NESTING, "压缩包嵌套层数超出限制");
            extract_zip_archive(
                bytes,
                ocr,
                recognizer,
                zip_depth,
                zip_budget,
                &mut result,
                cancel,
            )?;
        }
        "tar" => {
            ensure!(zip_depth < MAX_ZIP_NESTING, "压缩包嵌套层数超出限制");
            archive::extract_tar_archive(
                bytes,
                ocr,
                recognizer,
                zip_depth,
                zip_budget,
                &mut result,
                cancel,
            )?;
        }
        "gz" | "tgz" => {
            ensure!(zip_depth < MAX_ZIP_NESTING, "压缩包嵌套层数超出限制");
            archive::extract_gz_archive(
                bytes,
                ocr,
                recognizer,
                zip_depth,
                zip_budget,
                &mut result,
                cancel,
            )?;
        }
        "pdf" => pdf(bytes, ocr, recognizer, &mut result, cancel)?,
        image if ocr && is_image(image) => {
            let recognizer = load_ocr(recognizer)?;
            let lines = recognizer.recognize(bytes, cancel)?;
            for TextLine {
                text,
                x,
                y,
                width,
                height,
                ..
            } in lines
            {
                result.add(
                    &text,
                    Location::ImageRegion {
                        x,
                        y,
                        width,
                        height,
                    },
                )?;
            }
        }
        _ => bail!("不支持的正文格式"),
    }
    Ok(ExtractionOutcome {
        segments: result.parts,
        warnings: result.warnings,
        needs_ocr: result.needs_ocr,
    })
}

fn extract_doc_auto(bytes: &[u8], result: &mut Segments) -> Result<()> {
    if cfb_office::is_rtf_magic(bytes) {
        return rtf(bytes, result);
    }
    if cfb_office::is_zip_magic(bytes) {
        return office("docx", bytes, result);
    }
    if cfb_office::is_cfb_magic(bytes) {
        for (idx, para) in cfb_office::extract_doc(bytes)?.into_iter().enumerate() {
            result.add(
                &para,
                Location::Paragraph {
                    number: idx as u32 + 1,
                },
            )?;
        }
        return Ok(());
    }
    bail!("无法识别的 DOC 文件头部格式")
}

fn extract_ppt_auto(bytes: &[u8], result: &mut Segments) -> Result<()> {
    if cfb_office::is_zip_magic(bytes) {
        return office("pptx", bytes, result);
    }
    if cfb_office::is_cfb_magic(bytes) {
        for (idx, slide) in cfb_office::extract_ppt(bytes)?.into_iter().enumerate() {
            result.add(
                &slide,
                Location::Slide {
                    number: idx as u32 + 1,
                },
            )?;
        }
        return Ok(());
    }
    bail!("无法识别的 PPT 文件头部格式")
}

fn extract_wps_auto(bytes: &[u8], result: &mut Segments) -> Result<()> {
    if cfb_office::is_rtf_magic(bytes) {
        return rtf(bytes, result);
    }
    if cfb_office::is_zip_magic(bytes) {
        if office("docx", bytes, result).is_ok() {
            return Ok(());
        }
        return office("odt", bytes, result);
    }
    if cfb_office::is_cfb_magic(bytes) {
        for (idx, para) in cfb_office::extract_wps_cfb(bytes)?.into_iter().enumerate() {
            result.add(
                &para,
                Location::Paragraph {
                    number: idx as u32 + 1,
                },
            )?;
        }
        return Ok(());
    }
    bail!("无法识别的 WPS 文件格式")
}

fn extract_et_auto(bytes: &[u8], result: &mut Segments) -> Result<()> {
    if cfb_office::is_zip_magic(bytes) {
        check_archive(bytes)?;
        if let Ok(book) = open_workbook_from_rs::<Xlsx<_>, _>(Cursor::new(bytes)) {
            return workbook(book, result);
        }
        let book: Ods<_> = open_workbook_from_rs(Cursor::new(bytes))?;
        return workbook(book, result);
    }
    if cfb_office::is_cfb_magic(bytes) {
        reject_if_encrypted_ooxml(bytes, "et")?;
        if let Ok(book) = open_workbook_from_rs::<Xls<_>, _>(Cursor::new(bytes)) {
            return workbook(book, result);
        }
        let fallback = cfb_office::extract_cfb_fallback_text(bytes)?;
        for (idx, line) in fallback.into_iter().enumerate() {
            result.add(
                &line,
                Location::Text {
                    line: idx as u32 + 1,
                },
            )?;
        }
        return Ok(());
    }
    bail!("无法识别的 ET 电子表格格式")
}

fn extract_dps_auto(bytes: &[u8], result: &mut Segments) -> Result<()> {
    if cfb_office::is_zip_magic(bytes) {
        if office("pptx", bytes, result).is_ok() {
            return Ok(());
        }
        return office("odp", bytes, result);
    }
    if cfb_office::is_cfb_magic(bytes) {
        reject_if_encrypted_ooxml(bytes, "dps")?;
        for (idx, slide) in cfb_office::extract_dps_cfb(bytes)?.into_iter().enumerate() {
            result.add(
                &slide,
                Location::Slide {
                    number: idx as u32 + 1,
                },
            )?;
        }
        return Ok(());
    }
    bail!("无法识别的 DPS 演示文稿格式")
}

/// 在 ZIP 内跳转时只读目标成员，支持嵌套路径（如 `inner.zip!/doc.docx`），并检查重名与加密。
pub(crate) fn preview_zip_member(
    bytes: &[u8],
    target: &str,
    cancel: &AtomicBool,
) -> Result<Vec<Segment>> {
    let chain: Vec<&str> = target
        .split("!/")
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect();
    ensure!(!chain.is_empty(), "归档目标成员路径为空");
    ensure!(
        chain.len() <= usize::from(MAX_ZIP_NESTING) + 1,
        "嵌套归档预览层数超出上限"
    );
    let mut budget = MAX_EXPANDED;
    preview_zip_member_chain(bytes, &chain, 0, &mut budget, cancel)
}

/// 扫描 ZIP 中央目录统计归一化后等于 `clean_head` 的成员出现次数。
/// `zip` crate 打开时会按名称去重覆盖同名条目，因此需直接核验中央目录以拦截重名歧义。
fn count_zip_cd_matches(bytes: &[u8], clean_head: &str) -> usize {
    if bytes.len() < 22 {
        return 0;
    }
    let min_eocd = bytes.len().saturating_sub(22 + 65_535);
    let mut eocd_pos = None;
    for pos in (min_eocd..=bytes.len() - 22).rev() {
        if bytes[pos..pos + 4] == [0x50, 0x4b, 0x05, 0x06] {
            let comment_len = u16::from_le_bytes([bytes[pos + 20], bytes[pos + 21]]) as usize;
            if pos + 22 + comment_len == bytes.len() {
                eocd_pos = Some(pos);
                break;
            }
        }
    }
    let Some(eocd) = eocd_pos else {
        return 0;
    };
    let mut cd_size = u32::from_le_bytes([
        bytes[eocd + 12],
        bytes[eocd + 13],
        bytes[eocd + 14],
        bytes[eocd + 15],
    ]) as u64;
    let mut cd_offset = u32::from_le_bytes([
        bytes[eocd + 16],
        bytes[eocd + 17],
        bytes[eocd + 18],
        bytes[eocd + 19],
    ]) as u64;
    if (cd_size == u32::MAX as u64 || cd_offset == u32::MAX as u64) && eocd >= 20 {
        let loc = eocd - 20;
        if bytes[loc..loc + 4] == [0x50, 0x4b, 0x06, 0x07] {
            let z64_off = u64::from_le_bytes(bytes[loc + 8..loc + 16].try_into().unwrap()) as usize;
            if z64_off + 56 <= bytes.len()
                && bytes[z64_off..z64_off + 4] == [0x50, 0x4b, 0x06, 0x06]
            {
                cd_size = u64::from_le_bytes(bytes[z64_off + 40..z64_off + 48].try_into().unwrap());
                cd_offset =
                    u64::from_le_bytes(bytes[z64_off + 48..z64_off + 56].try_into().unwrap());
            }
        }
    }
    let Ok(start) = usize::try_from(cd_offset) else {
        return 0;
    };
    let Ok(size) = usize::try_from(cd_size) else {
        return 0;
    };
    let Some(end) = start.checked_add(size) else {
        return 0;
    };
    if end > bytes.len() {
        return 0;
    }
    let mut cursor = start;
    let mut seen = 0usize;
    let mut matches = 0usize;
    while cursor + 46 <= end && seen < MAX_ARCHIVE_ENTRIES {
        if bytes[cursor..cursor + 4] != [0x50, 0x4b, 0x01, 0x02] {
            break;
        }
        seen += 1;
        let name_len = u16::from_le_bytes([bytes[cursor + 28], bytes[cursor + 29]]) as usize;
        let extra_len = u16::from_le_bytes([bytes[cursor + 30], bytes[cursor + 31]]) as usize;
        let comment_len = u16::from_le_bytes([bytes[cursor + 32], bytes[cursor + 33]]) as usize;
        let name_start = cursor + 46;
        let Some(name_end) = name_start.checked_add(name_len) else {
            break;
        };
        let Some(next) = name_end
            .checked_add(extra_len)
            .and_then(|v| v.checked_add(comment_len))
        else {
            break;
        };
        if next > end {
            break;
        }
        let raw_name = &bytes[name_start..name_end];
        let decoded = match std::str::from_utf8(raw_name) {
            Ok(s) => s.to_owned(),
            Err(_) => encoding_rs::GB18030.decode(raw_name).0.into_owned(),
        };
        if archive::sanitize_archive_entry_name(&decoded).as_deref() == Some(clean_head) {
            matches += 1;
            if matches > 1 {
                return matches;
            }
        }
        cursor = next;
    }
    matches
}

fn preview_zip_member_chain(
    bytes: &[u8],
    chain: &[&str],
    depth: u8,
    budget: &mut u64,
    cancel: &AtomicBool,
) -> Result<Vec<Segment>> {
    let head = chain[0];
    let tail = &chain[1..];
    let Some(clean_head) = archive::sanitize_archive_entry_name(head) else {
        bail!("归档成员路径非法：{head}");
    };
    ensure!(
        count_zip_cd_matches(bytes, &clean_head) <= 1,
        "归档中存在重名成员「{clean_head}」，已拒绝歧义预览跳转"
    );
    let mut archive = ZipArchive::new(Cursor::new(bytes))?;
    let mut matched: Vec<(usize, u64, bool)> = Vec::new();
    for index in 0..archive.len().min(MAX_ARCHIVE_ENTRIES) {
        ensure!(!cancel.load(Ordering::Acquire), "预览已取消");
        let Ok(raw) = archive.by_index_raw(index) else {
            continue;
        };
        if raw.is_dir() {
            continue;
        }
        let Ok(name) = raw.name() else {
            continue;
        };
        if archive::sanitize_archive_entry_name(&name).as_deref() == Some(clean_head.as_str()) {
            matched.push((index, raw.size(), raw.encrypted()));
        }
    }
    ensure!(!matched.is_empty(), "未找到所选归档成员，请核对文件修订");
    ensure!(
        matched.len() == 1,
        "归档中存在重名成员「{clean_head}」，已拒绝歧义预览跳转"
    );
    let (index, size, encrypted) = matched[0];
    ensure!(
        !encrypted,
        "归档成员「{clean_head}」已加密，不支持密码压缩包预览"
    );
    ensure!(
        size <= *budget && size <= MAX_INPUT as u64,
        "成员超过预览预算"
    );
    let mut content = Vec::new();
    archive
        .by_index(index)?
        .take(size + 1)
        .read_to_end(&mut content)?;
    ensure!(content.len() as u64 == size, "归档成员长度不符");
    *budget = budget.saturating_sub(size);

    let ext = archive::entry_extension(&clean_head);
    let mut segments = if tail.is_empty() {
        extract_inner_with_cancel(&ext, &content, false, &mut None, depth + 1, budget, cancel)?
    } else if ext == "zip" {
        ensure!(depth + 1 < MAX_ZIP_NESTING, "嵌套归档预览层数超出上限");
        preview_zip_member_chain(&content, tail, depth + 1, budget, cancel)?
    } else if matches!(ext.as_str(), "tar" | "gz" | "tgz") {
        ensure!(depth + 1 < MAX_ZIP_NESTING, "嵌套归档预览层数超出上限");
        let inner_all =
            extract_inner_with_cancel(&ext, &content, false, &mut None, depth + 1, budget, cancel)?;
        let expected_tail: Vec<String> = tail
            .iter()
            .filter_map(|p| archive::sanitize_archive_entry_name(p))
            .collect();
        inner_all
            .into_iter()
            .filter(|seg| {
                crate::archive_member_key(&ext, &seg.location)
                    .is_some_and(|(key, _)| key == expected_tail)
            })
            .collect()
    } else {
        bail!("归档成员「{clean_head}」不是可展开的嵌套压缩包");
    };
    for part in &mut segments {
        part.location = Location::ArchiveEntry {
            entry: clean_head.clone(),
            inner: Box::new(part.location.clone()),
        };
    }
    Ok(segments)
}

/// 流式解析 ZIP 压缩包中的受支持文档；单条目损坏时跳过，不导致整个包失败。
fn extract_zip_archive(
    bytes: &[u8],
    ocr: bool,
    recognizer: &mut Option<Ocr>,
    zip_depth: u8,
    zip_budget: &mut u64,
    result: &mut Segments,
    cancel: &AtomicBool,
) -> Result<()> {
    let mut archive = ZipArchive::new(Cursor::new(bytes))?;
    let count = archive.len().min(MAX_ARCHIVE_ENTRIES);
    // 单文档和整包的预算分离。按真实序列化长度核算路径和定位开销，
    // 为后续成员名称与警告预留空间，某一篇失败不能吞掉后续名称。
    let mut remaining = MAX_WORKER_OUTPUT - 64 * 1024;
    let mut skipped = archive.len() - count;
    let mut names_only = 0usize;
    let mut limited = 0usize;
    let mut partial = 0usize;
    let mut any_needs_ocr = false;
    for index in 0..count {
        ensure!(!cancel.load(Ordering::Acquire), "归档抽取已取消");
        let (name, size, encrypted) = {
            let Ok(raw) = archive.by_index_raw(index) else {
                skipped += 1;
                continue;
            };
            if raw.is_dir() {
                continue;
            }
            let Ok(name) = raw.name() else {
                skipped += 1;
                continue;
            };
            (name.into_owned(), raw.size(), raw.encrypted())
        };
        let Some(entry) = archive::sanitize_archive_entry_name(&name) else {
            skipped += 1;
            continue;
        };
        if entry.len() > 4096 {
            skipped += 1;
            continue;
        }
        let ext = archive::entry_extension(&entry);
        let blocked = size > *zip_budget
            || size > MAX_INPUT as u64
            || (archive::is_nested_archive(&ext) && zip_depth + 1 >= MAX_ZIP_NESTING);
        let mut body = Vec::new();
        if blocked {
            limited += 1;
        } else if !encrypted && !ocr && is_image(&ext) {
            any_needs_ocr = true;
            partial += 1;
            result.add_warning(format!("归档成员「{entry}」为图片，需要开启 OCR 识别"));
        } else if !encrypted && supports(&ext, ocr) {
            if let Ok(file) = archive.by_index(index) {
                let mut buf = Vec::new();
                let read = file.take(size + 1).read_to_end(&mut buf);
                *zip_budget = zip_budget.saturating_sub(buf.len() as u64);
                if read.is_ok() && buf.len() as u64 == size {
                    match extract_outcome_inner_with_cancel(
                        &ext,
                        &buf,
                        ocr,
                        recognizer,
                        zip_depth + 1,
                        zip_budget,
                        cancel,
                    ) {
                        Ok(outcome) => {
                            if outcome.needs_ocr {
                                any_needs_ocr = true;
                            }
                            if outcome.needs_ocr || !outcome.warnings.is_empty() {
                                partial += 1;
                            }
                            for warn in outcome.warnings {
                                result.add_warning(format!("归档成员「{entry}」：{warn}"));
                            }
                            body = outcome.segments;
                        }
                        Err(err) if cancel.load(Ordering::Acquire) => return Err(err),
                        Err(err) => {
                            partial += 1;
                            result.add_warning(format!("归档成员「{entry}」未收录：{err}"));
                        }
                    }
                }
            }
        }
        let before = result.parts.len();
        let before_bytes = result.bytes;
        for part in body {
            let len = part.text.len();
            if result.parts.len() >= 65536 || result.bytes + len > 12 * 1024 * 1024 {
                limited += 1;
                break;
            }
            let part = Segment {
                location: Location::ArchiveEntry {
                    entry: entry.clone(),
                    inner: Box::new(part.location),
                },
                text: part.text,
            };
            let cost = serde_json::to_vec(&part)?.len() + 1;
            if cost + (count - index) * 512 > remaining {
                limited += 1;
                break;
            }
            remaining -= cost;
            result.bytes += len;
            result.parts.push(part);
        }
        if before == result.parts.len() {
            // 正文不可读也保留可公开列出的包内名称。空正文不伪造命中片段。
            let part = Segment {
                location: Location::ArchiveEntry {
                    entry,
                    inner: Box::new(Location::Text { line: 0 }),
                },
                text: String::new(),
            };
            let cost = serde_json::to_vec(&part)?.len() + 1;
            if cost > remaining {
                skipped += 1;
                continue;
            }
            remaining -= cost;
            // 范围外成员按设计只存名称，不应给正常办公压缩包增加失败数。
            if crate::supports_extension(&ext, true) {
                names_only += 1;
            }
            result.parts.push(part);
        } else if before_bytes == result.bytes {
            names_only += 1;
        }
    }
    if !ocr && any_needs_ocr {
        result.needs_ocr = true;
    }
    if skipped + limited + names_only + partial > 0 {
        result.add_warning(format!(
            "ZIP 部分收录：仅名称 {names_only} 项（空白、加密、不支持或解析失败等），跳过 {skipped} 项，触及预算 {limited} 项，内部部分收录 {partial} 项。"
        ));
    }
    Ok(())
}

/// EPUB 电子书解析：
/// 优先沿 `META-INF/container.xml` -> OPF `manifest`/`spine` 按阅读顺序抽取全部章节；
/// 若容器元数据缺失或异常，则自动降级按字母序扫描包内 `.xhtml`/`.html`/`.htm` 条目。
fn epub(bytes: &[u8], result: &mut Segments) -> Result<()> {
    let mut archive = check_archive(bytes)?;
    let mut budget = MAX_EXPANDED;

    let mut chapter_paths: Vec<String> = Vec::new();
    if let Ok(container_xml) =
        member_case_insensitive(&mut archive, "META-INF/container.xml", &mut budget)
    {
        if let Ok(Some(opf_rel)) = parse_epub_container(&container_xml) {
            if let Ok(opf_path) = normalize_zip_rel_path("", &opf_rel) {
                let opf_dir = parent_zip_dir(&opf_path);
                if let Ok(opf_xml) = member_case_insensitive(&mut archive, &opf_path, &mut budget) {
                    if let Ok((meta_text, spine_paths)) = parse_epub_opf(&opf_xml, &opf_dir) {
                        if !meta_text.trim().is_empty() {
                            result.add(&meta_text, Location::Paragraph { number: 0 })?;
                        }
                        chapter_paths = spine_paths;
                    }
                }
            }
        }
    }

    if chapter_paths.is_empty() {
        let mut fallback = Vec::new();
        for i in 0..archive.len() {
            if let Ok(raw) = archive.by_index_raw(i) {
                if raw.is_dir() {
                    continue;
                }
                if let Ok(name) = raw.name() {
                    if let Some(clean) = archive::sanitize_archive_entry_name(&name) {
                        let ext = archive::entry_extension(&clean);
                        if matches!(ext.as_str(), "xhtml" | "html" | "htm") {
                            fallback.push(clean);
                        }
                    }
                }
            }
        }
        fallback.sort();
        chapter_paths = fallback;
    }

    let mut chapter_num: u32 = 0;
    for path in chapter_paths {
        let Ok(raw) = member_case_insensitive(&mut archive, &path, &mut budget) else {
            continue;
        };
        let src = decode_with_charset(&raw, None);
        let visible = extract_html_visible(&src).unwrap_or_default();
        if visible.trim().is_empty() {
            continue;
        }
        chapter_num += 1;
        let loc = Location::ArchiveEntry {
            entry: path,
            inner: Box::new(Location::Page {
                number: chapter_num,
            }),
        };
        if result.add(&visible, loc).is_err() {
            break;
        }
    }
    Ok(())
}

fn parse_epub_container(xml: &[u8]) -> Result<Option<String>> {
    let mut reader = Reader::from_reader(xml);
    loop {
        match reader.read_event()? {
            Event::Start(tag) | Event::Empty(tag) if tag.local_name().as_ref() == b"rootfile" => {
                for attr in tag.attributes().flatten() {
                    if attr.key.local_name().as_ref() == b"full-path" {
                        let val = attr
                            .decoded_and_normalized_value(
                                XmlVersion::Implicit1_0,
                                reader.decoder(),
                            )?
                            .into_owned();
                        if !val.trim().is_empty() {
                            return Ok(Some(val));
                        }
                    }
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    Ok(None)
}

fn percent_decode_path(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| input.to_owned())
}

fn parse_epub_opf(xml: &[u8], opf_dir: &str) -> Result<(String, Vec<String>)> {
    let mut reader = Reader::from_reader(xml);
    let mut manifest: HashMap<String, (String, String)> = HashMap::new();
    let mut spine_ids: Vec<String> = Vec::new();
    let mut meta_parts: Vec<String> = Vec::new();
    let mut capture_meta = false;
    let mut buf = String::new();

    loop {
        match reader.read_event()? {
            Event::Start(tag) => match tag.local_name().as_ref() {
                b"title" | b"creator" | b"description" => {
                    capture_meta = true;
                    buf.clear();
                }
                b"item" => {
                    collect_opf_manifest_item(&tag, &reader, &mut manifest);
                }
                b"itemref" => {
                    collect_opf_spine_ref(&tag, &reader, &mut spine_ids);
                }
                _ => {}
            },
            Event::Empty(tag) => match tag.local_name().as_ref() {
                b"item" => {
                    collect_opf_manifest_item(&tag, &reader, &mut manifest);
                }
                b"itemref" => {
                    collect_opf_spine_ref(&tag, &reader, &mut spine_ids);
                }
                _ => {}
            },
            Event::Text(value) if capture_meta => {
                if let Ok(t) = value.xml10_content() {
                    buf.push_str(&t);
                }
            }
            Event::CData(value) if capture_meta => {
                if let Ok(t) = value.decode() {
                    buf.push_str(&t);
                }
            }
            Event::GeneralRef(value) if capture_meta => {
                if let Ok(ch) = entity(&value) {
                    buf.push(ch);
                }
            }
            Event::End(tag)
                if capture_meta
                    && matches!(
                        tag.local_name().as_ref(),
                        b"title" | b"creator" | b"description"
                    ) =>
            {
                let trimmed = buf.trim();
                if !trimmed.is_empty() {
                    meta_parts.push(trimmed.to_owned());
                }
                buf.clear();
                capture_meta = false;
            }
            Event::Eof => break,
            _ => {}
        }
    }

    let mut chapters = Vec::new();
    for idref in spine_ids {
        if let Some((href, media_type)) = manifest.get(&idref) {
            let ext = archive::entry_extension(href);
            let is_html = media_type.contains("html")
                || media_type.contains("xml")
                || matches!(ext.as_str(), "xhtml" | "html" | "htm" | "xml");
            if !is_html {
                continue;
            }
            let decoded_href = percent_decode_path(href);
            if let Ok(norm) = normalize_zip_rel_path(opf_dir, &decoded_href) {
                chapters.push(norm);
            }
        }
    }
    Ok((meta_parts.join("\n"), chapters))
}

fn collect_opf_manifest_item(
    tag: &quick_xml::events::BytesStart<'_>,
    reader: &Reader<&[u8]>,
    manifest: &mut HashMap<String, (String, String)>,
) {
    let mut id = None;
    let mut href = None;
    let mut media_type = String::new();
    for attr in tag.attributes().flatten() {
        let Ok(val) = attr.decoded_and_normalized_value(XmlVersion::Implicit1_0, reader.decoder())
        else {
            continue;
        };
        match attr.key.local_name().as_ref() {
            b"id" => id = Some(val.into_owned()),
            b"href" => href = Some(val.into_owned()),
            b"media-type" => media_type = val.to_ascii_lowercase(),
            _ => {}
        }
    }
    if let (Some(id), Some(href)) = (id, href) {
        manifest.insert(id, (href, media_type));
    }
}

fn collect_opf_spine_ref(
    tag: &quick_xml::events::BytesStart<'_>,
    reader: &Reader<&[u8]>,
    spine_ids: &mut Vec<String>,
) {
    for attr in tag.attributes().flatten() {
        if attr.key.local_name().as_ref() == b"idref" {
            if let Ok(val) =
                attr.decoded_and_normalized_value(XmlVersion::Implicit1_0, reader.decoder())
            {
                let v = val.trim();
                if !v.is_empty() {
                    spine_ids.push(v.to_owned());
                }
            }
        }
    }
}

/// 抽取 XML / SVG 中的有效文本节点（跳过 `<script>`/`<style>`）；遇到畸形 XML 时安全回退为纯文本抽取。
fn xml_or_plain_fallback(bytes: &[u8], result: &mut Segments) -> Result<()> {
    let decoded = decode(bytes)?;
    match extract_xml_visible(decoded.as_bytes()) {
        Ok(text) if !text.trim().is_empty() => result.add(&text, Location::Text { line: 1 }),
        _ => result.add(&decoded, Location::Text { line: 1 }),
    }
}

fn extract_xml_visible(bytes: &[u8]) -> Result<String> {
    let mut reader = Reader::from_reader(bytes);
    let mut out = String::new();
    let mut skip_depth: usize = 0;

    loop {
        match reader.read_event()? {
            Event::Start(tag) => {
                if skip_depth > 0
                    || matches!(
                        tag.local_name().as_ref(),
                        b"script" | b"style" | b"Script" | b"Style"
                    )
                {
                    skip_depth += 1;
                }
            }
            Event::End(_) => {
                if skip_depth > 0 {
                    skip_depth -= 1;
                } else if !out.is_empty() && !out.ends_with('\n') {
                    out.push('\n');
                }
            }
            Event::Text(value) if skip_depth == 0 => {
                let t = value.xml10_content()?;
                let trimmed = t.trim();
                if !trimmed.is_empty() {
                    if !out.is_empty() && !out.ends_with('\n') && !out.ends_with(' ') {
                        out.push(' ');
                    }
                    out.push_str(trimmed);
                }
            }
            Event::CData(value) if skip_depth == 0 => {
                let t = value.decode()?;
                let trimmed = t.trim();
                if !trimmed.is_empty() {
                    if !out.is_empty() && !out.ends_with('\n') && !out.ends_with(' ') {
                        out.push(' ');
                    }
                    out.push_str(trimmed);
                }
            }
            Event::GeneralRef(value) if skip_depth == 0 => {
                if let Ok(ch) = entity(&value) {
                    out.push(ch);
                }
            }
            Event::Eof => break,
            _ => {}
        }
        ensure!(out.len() <= MAX_TEXT, "XML 正文超出抽取预算");
    }
    Ok(out)
}

/// 判断 OFD 内嵌图像字节是否达到显著尺寸（与 PDF 保持同一阈值，过滤页眉小图标/印章装饰）。
fn is_significant_ofd_image_bytes(bytes: &[u8]) -> bool {
    if let Ok(reader) = image::ImageReader::new(Cursor::new(bytes)).with_guessed_format() {
        if let Ok((w, h)) = reader.into_dimensions() {
            return is_significant_image_dimensions(w, h);
        }
    }
    // 无法识别尺寸头时保守放行非极小流
    bytes.len() >= 4096
}

/// 国标 OFD（GB/T 33190）文档解析：
/// `OFD.xml` -> `DocInfo` + `DocRoot` -> `Document.xml` -> `Pages/*/Content.xml` 的 `<TextCode>` 与可选内嵌图片 OCR。
fn ofd(
    bytes: &[u8],
    ocr: bool,
    recognizer: &mut Option<Ocr>,
    result: &mut Segments,
    cancel: &AtomicBool,
) -> Result<()> {
    let mut archive = check_archive(bytes)?;
    let mut budget = MAX_EXPANDED;
    let ofd_xml = member_case_insensitive(&mut archive, "OFD.xml", &mut budget)
        .context("OFD 文档缺少 OFD.xml 入口")?;
    let (doc_roots, doc_info) = parse_ofd_root(&ofd_xml)?;
    if !doc_info.is_empty() {
        result.add(&doc_info, Location::Paragraph { number: 0 })?;
    }

    let mut page_number: u32 = 0;
    let mut has_page_text = false;
    let mut has_significant_images = false;
    let mut ocr_pages_done: usize = 0;
    let mut ocr_budget_exceeded = false;
    for doc_root in doc_roots {
        ensure!(!cancel.load(Ordering::Acquire), "OFD 抽取已取消");
        let doc_root_norm = normalize_zip_rel_path("", &doc_root)?;
        let doc_base_dir = parent_zip_dir(&doc_root_norm);
        let doc_xml = member_case_insensitive(&mut archive, &doc_root_norm, &mut budget)?;
        let (pages, res_paths) = parse_ofd_document(&doc_xml)?;

        // 按需解析资源表（ResourceID -> 图像文件相对路径），无论是否开启 OCR 均用于过滤小图标。
        let mut res_map: HashMap<String, String> = HashMap::new();
        let mut res_loaded = false;
        let mut img_sig_cache: HashMap<String, bool> = HashMap::new();

        for page_rel in pages {
            ensure!(!cancel.load(Ordering::Acquire), "OFD 抽取已取消");
            page_number += 1;
            ensure!(page_number as usize <= MAX_SEGMENTS, "OFD 页数超出抽取预算");
            let page_path = normalize_zip_rel_path(&doc_base_dir, &page_rel)?;
            let page_xml = member_case_insensitive(&mut archive, &page_path, &mut budget)?;
            let (text, image_ids) = parse_ofd_page(&page_xml)?;
            if !text.trim().is_empty() {
                has_page_text = true;
                result.add(
                    &text,
                    Location::Page {
                        number: page_number,
                    },
                )?;
            }
            if image_ids.is_empty() {
                continue;
            }
            if !res_loaded {
                res_loaded = true;
                for res_rel in &res_paths {
                    if let Ok(res_path) = normalize_zip_rel_path(&doc_base_dir, res_rel) {
                        if let Ok(res_xml) =
                            member_case_insensitive(&mut archive, &res_path, &mut budget)
                        {
                            let res_dir = parent_zip_dir(&res_path);
                            let _ = parse_ofd_resources(&res_xml, &res_dir, &mut res_map);
                        }
                    }
                }
            }

            if !ocr {
                let mut page_has_sig = false;
                for res_id in image_ids.into_iter().take(64) {
                    if let Some(img_path) = res_map.get(&res_id) {
                        let sig = if let Some(&cached) = img_sig_cache.get(img_path) {
                            cached
                        } else {
                            let val = member_case_insensitive(&mut archive, img_path, &mut budget)
                                .map(|b| is_significant_ofd_image_bytes(&b))
                                .unwrap_or(true);
                            img_sig_cache.insert(img_path.clone(), val);
                            val
                        };
                        if sig {
                            page_has_sig = true;
                            break;
                        }
                    } else {
                        // 无资源映射时保守视为可能含扫描图像
                        page_has_sig = true;
                        break;
                    }
                }
                if page_has_sig {
                    has_significant_images = true;
                    result.add_warning(format!("第 {page_number} 页含图像，可能需要开启 OCR 识别"));
                }
                continue;
            }

            if image_ids.len() > 64 {
                result.add_warning(format!("第 {page_number} 页图像超过 OCR 处理上限"));
            }
            let page_lines = compact_page_lines(&text);
            let mut img_idx: u32 = 0;
            let mut page_ran_ocr = false;
            for res_id in image_ids.into_iter().take(64) {
                ensure!(!cancel.load(Ordering::Acquire), "OCR 已取消");
                let Some(img_path) = res_map.get(&res_id) else {
                    result.add_warning(format!("第 {page_number} 页图像资源未找到"));
                    continue;
                };
                let ext = img_path
                    .rsplit('.')
                    .next()
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                if !is_image(&ext) {
                    result.add_warning(format!("第 {page_number} 页图像格式暂不支持 OCR"));
                    continue;
                }
                let img_bytes = match member_case_insensitive(&mut archive, img_path, &mut budget) {
                    Ok(b) => b,
                    Err(err) => {
                        result.add_warning(format!("第 {page_number} 页图像 OCR 未完成：{err}"));
                        continue;
                    }
                };
                // 过滤小图标，避免无意义模型推理
                if !is_significant_ofd_image_bytes(&img_bytes) {
                    continue;
                }
                has_significant_images = true;
                if !page_ran_ocr {
                    if ocr_pages_done >= MAX_OCR_PAGES {
                        ocr_budget_exceeded = true;
                        break;
                    }
                    ocr_pages_done += 1;
                    page_ran_ocr = true;
                }
                img_idx += 1;
                let single_result = (|| -> Result<()> {
                    let rec = load_ocr(recognizer)?;
                    let lines = rec.recognize(&img_bytes, cancel)?;
                    for TextLine {
                        text,
                        x,
                        y,
                        width,
                        height,
                        ..
                    } in lines
                    {
                        if ocr_line_duplicates_page_text(&text, &page_lines) {
                            continue;
                        }
                        result.add(
                            &text,
                            Location::PageRegion {
                                number: page_number,
                                image: img_idx,
                                x,
                                y,
                                width,
                                height,
                            },
                        )?;
                    }
                    Ok(())
                })();
                if let Err(err) = single_result {
                    if cancel.load(Ordering::Acquire) {
                        return Err(err);
                    }
                    result.add_warning(format!("第 {page_number} 页图像 OCR 未完成：{err}"));
                }
            }
        }
    }
    if ocr_budget_exceeded {
        result.add_warning(format!(
            "OFD OCR 页数超过单文档上限（{MAX_OCR_PAGES} 页），已保留前 {MAX_OCR_PAGES} 页识别结果及全部原生文字层"
        ));
    }
    // 仅根据正文页 `<TextCode>` 是否为空判断纯扫描 OFD，不因 `<DocInfo>` 元数据非空而漏标 needs_ocr。
    if !ocr && has_significant_images && !has_page_text {
        result.needs_ocr = true;
        result.add_warning("OFD 扫描页无文字层，需要开启 OCR 识别");
    }
    Ok(())
}

fn parse_ofd_root(xml: &[u8]) -> Result<(Vec<String>, String)> {
    let mut reader = Reader::from_reader(xml);
    let mut doc_roots = Vec::new();
    let mut info_parts = Vec::new();
    let mut current_tag: Option<String> = None;
    let mut buf = String::new();

    loop {
        match reader.read_event()? {
            Event::Start(tag) => {
                let local = String::from_utf8_lossy(tag.local_name().as_ref()).into_owned();
                if matches!(
                    local.as_str(),
                    "DocRoot"
                        | "Title"
                        | "DocID"
                        | "Author"
                        | "Creator"
                        | "CreationDate"
                        | "Keywords"
                        | "Keyword"
                        | "Abstract"
                ) {
                    current_tag = Some(local);
                    buf.clear();
                }
            }
            Event::Text(value) if current_tag.is_some() => {
                buf.push_str(&value.xml10_content()?);
            }
            Event::CData(value) if current_tag.is_some() => {
                buf.push_str(&value.decode()?);
            }
            Event::GeneralRef(value) if current_tag.is_some() => {
                buf.push(entity(&value)?);
            }
            Event::End(_) => {
                if let Some(tag_name) = current_tag.take() {
                    let trimmed = buf.trim();
                    if !trimmed.is_empty() {
                        if tag_name == "DocRoot" {
                            doc_roots.push(trimmed.to_owned());
                        } else {
                            info_parts.push(trimmed.to_owned());
                        }
                    }
                    buf.clear();
                }
            }
            Event::DocType(_) => bail!("OFD XML 禁止自定义实体"),
            Event::Eof => break,
            _ => {}
        }
    }
    Ok((doc_roots, info_parts.join("\n")))
}

fn parse_ofd_document(xml: &[u8]) -> Result<(Vec<String>, Vec<String>)> {
    let mut reader = Reader::from_reader(xml);
    let mut pages = Vec::new();
    let mut res_paths = Vec::new();
    let mut in_res_tag = false;
    let mut buf = String::new();

    loop {
        match reader.read_event()? {
            Event::Start(tag) | Event::Empty(tag) if tag.local_name().as_ref() == b"Page" => {
                for attr in tag.attributes() {
                    let attr = attr?;
                    if attr.key.local_name().as_ref() == b"BaseLoc" {
                        let val = attr
                            .decoded_and_normalized_value(
                                XmlVersion::Implicit1_0,
                                reader.decoder(),
                            )?
                            .into_owned();
                        if !val.trim().is_empty() {
                            pages.push(val);
                        }
                    }
                }
            }
            Event::Start(tag)
                if matches!(tag.local_name().as_ref(), b"PublicRes" | b"DocumentRes") =>
            {
                in_res_tag = true;
                buf.clear();
            }
            Event::Text(value) if in_res_tag => buf.push_str(&value.xml10_content()?),
            Event::End(tag)
                if in_res_tag
                    && matches!(tag.local_name().as_ref(), b"PublicRes" | b"DocumentRes") =>
            {
                let trimmed = buf.trim();
                if !trimmed.is_empty() {
                    res_paths.push(trimmed.to_owned());
                }
                in_res_tag = false;
                buf.clear();
            }
            Event::DocType(_) => bail!("OFD Document.xml 禁止自定义实体"),
            Event::Eof => break,
            _ => {}
        }
        ensure!(pages.len() <= MAX_SEGMENTS, "OFD 页面数量超出预算");
    }
    Ok((pages, res_paths))
}

fn parse_ofd_resources(xml: &[u8], res_dir: &str, map: &mut HashMap<String, String>) -> Result<()> {
    let mut reader = Reader::from_reader(xml);
    let mut base_loc = String::new();
    let mut current_media_id: Option<String> = None;
    let mut in_media_file = false;
    let mut buf = String::new();

    loop {
        match reader.read_event()? {
            Event::Start(tag) => match tag.local_name().as_ref() {
                b"Res" => {
                    for attr in tag.attributes().flatten() {
                        if attr.key.local_name().as_ref() == b"BaseLoc" {
                            if let Ok(v) = attr.decoded_and_normalized_value(
                                XmlVersion::Implicit1_0,
                                reader.decoder(),
                            ) {
                                base_loc = v.into_owned();
                            }
                        }
                    }
                }
                b"MultiMedia" => {
                    for attr in tag.attributes().flatten() {
                        if attr.key.local_name().as_ref() == b"ID" {
                            if let Ok(v) = attr.decoded_and_normalized_value(
                                XmlVersion::Implicit1_0,
                                reader.decoder(),
                            ) {
                                current_media_id = Some(v.into_owned());
                            }
                        }
                    }
                }
                b"MediaFile" if current_media_id.is_some() => {
                    in_media_file = true;
                    buf.clear();
                }
                _ => {}
            },
            Event::Text(value) if in_media_file => buf.push_str(&value.xml10_content()?),
            Event::End(tag) => match tag.local_name().as_ref() {
                b"MediaFile" if in_media_file => {
                    if let Some(id) = current_media_id.clone() {
                        let rel = if base_loc.is_empty() {
                            buf.trim().to_owned()
                        } else {
                            format!("{}/{}", base_loc.trim_end_matches('/'), buf.trim())
                        };
                        if let Ok(full) = normalize_zip_rel_path(res_dir, &rel) {
                            map.insert(id, full);
                        }
                    }
                    in_media_file = false;
                    buf.clear();
                }
                b"MultiMedia" => {
                    current_media_id = None;
                }
                _ => {}
            },
            Event::DocType(_) => bail!("OFD 资源表禁止自定义实体"),
            Event::Eof => break,
            _ => {}
        }
    }
    Ok(())
}

fn parse_ofd_page(xml: &[u8]) -> Result<(String, Vec<String>)> {
    let mut reader = Reader::from_reader(xml);
    let mut lines = Vec::new();
    let mut image_ids = Vec::new();
    let mut in_text_code = false;
    let mut current = String::new();
    let mut total = 0_usize;

    loop {
        match reader.read_event()? {
            Event::Start(tag) => match tag.local_name().as_ref() {
                b"TextCode" => {
                    in_text_code = true;
                    current.clear();
                }
                b"ImageObject" => {
                    for attr in tag.attributes().flatten() {
                        if attr.key.local_name().as_ref() == b"ResourceID" {
                            if let Ok(v) = attr.decoded_and_normalized_value(
                                XmlVersion::Implicit1_0,
                                reader.decoder(),
                            ) {
                                image_ids.push(v.into_owned());
                            }
                        }
                    }
                }
                _ => {}
            },
            Event::Empty(tag) if tag.local_name().as_ref() == b"ImageObject" => {
                for attr in tag.attributes().flatten() {
                    if attr.key.local_name().as_ref() == b"ResourceID" {
                        if let Ok(v) = attr
                            .decoded_and_normalized_value(XmlVersion::Implicit1_0, reader.decoder())
                        {
                            image_ids.push(v.into_owned());
                        }
                    }
                }
            }
            Event::Text(value) if in_text_code => current.push_str(&value.xml10_content()?),
            Event::CData(value) if in_text_code => current.push_str(&value.decode()?),
            Event::GeneralRef(value) if in_text_code => current.push(entity(&value)?),
            Event::End(tag) if tag.local_name().as_ref() == b"TextCode" => {
                if !current.trim().is_empty() {
                    total += current.len();
                    ensure!(total <= MAX_TEXT, "OFD 正文超出抽取预算");
                    lines.push(std::mem::take(&mut current));
                } else {
                    current.clear();
                }
                in_text_code = false;
            }
            Event::DocType(_) => bail!("OFD 页面 XML 禁止自定义实体"),
            Event::Eof => break,
            _ => {}
        }
    }
    Ok((lines.join("\n"), image_ids))
}

fn parent_zip_dir(path: &str) -> String {
    match path.rsplit_once('/') {
        Some((dir, _)) => dir.to_owned(),
        None => String::new(),
    }
}

fn normalize_zip_rel_path(base_dir: &str, rel: &str) -> Result<String> {
    let cleaned = rel.trim().replace('\\', "/");
    let combined = if let Some(abs) = cleaned.strip_prefix('/') {
        abs.to_owned()
    } else if base_dir.is_empty() {
        cleaned
    } else {
        format!("{base_dir}/{cleaned}")
    };
    let mut parts = Vec::new();
    for seg in combined.split('/') {
        match seg {
            "" | "." => {}
            ".." => bail!("压缩文档内部路径包含非法上跳"),
            other => parts.push(other),
        }
    }
    ensure!(!parts.is_empty(), "压缩文档内部路径为空");
    Ok(parts.join("/"))
}

fn member_case_insensitive(
    archive: &mut ZipArchive<Cursor<&[u8]>>,
    target: &str,
    budget: &mut u64,
) -> Result<Vec<u8>> {
    if let Ok(bytes) = member(archive, target, budget) {
        return Ok(bytes);
    }
    let mut found = None;
    for i in 0..archive.len() {
        if let Ok(entry) = archive.by_index_raw(i) {
            if let Ok(name) = entry.name() {
                if name.eq_ignore_ascii_case(target) {
                    found = Some(name.into_owned());
                    break;
                }
            }
        }
    }
    let exact = found.with_context(|| format!("压缩文档缺少条目: {target}"))?;
    member(archive, &exact, budget)
}

/// 纯 Rust RTF 富文本抽取，支持 `\'xx`（GB18030 / CP1252）与 `\uN`（含代理对）解码。
fn rtf(bytes: &[u8], result: &mut Segments) -> Result<()> {
    ensure!(cfb_office::is_rtf_magic(bytes), "无效的 RTF 文档头部");

    #[derive(Clone, Copy)]
    struct GroupState {
        uc: usize,
        skip: bool,
    }

    let mut stack = vec![GroupState { uc: 1, skip: false }];
    let mut codepage: u32 = 936;
    let mut out = String::new();
    let mut hex_buf: Vec<u8> = Vec::new();
    let mut pending_surrogate: Option<u16> = None;
    let mut skip_fallback: usize = 0;

    let flush_hex = |buf: &mut Vec<u8>, dst: &mut String, cp: u32| {
        if buf.is_empty() {
            return;
        }
        if cp == 936 || cp == 54936 {
            dst.push_str(&encoding_rs::GB18030.decode(buf).0);
        } else {
            // 某些中文 RTF 未显式声明 \ansicpg936，若高字节为合法 GB18030 则优先中文解码
            if let Some(gb) =
                encoding_rs::GB18030.decode_without_bom_handling_and_without_replacement(buf)
            {
                dst.push_str(&gb);
            } else {
                dst.push_str(&encoding_rs::WINDOWS_1252.decode(buf).0);
            }
        }
        buf.clear();
    };

    let mut i = 0_usize;
    let len = bytes.len();
    while i < len {
        ensure!(out.len() <= MAX_TEXT, "RTF 正文超出抽取预算");
        let b = bytes[i];
        match b {
            b'{' => {
                flush_hex(&mut hex_buf, &mut out, codepage);
                let top = *stack.last().unwrap_or(&GroupState { uc: 1, skip: false });
                ensure!(stack.len() <= 256, "RTF 分组嵌套过深");
                stack.push(top);
                i += 1;
            }
            b'}' => {
                flush_hex(&mut hex_buf, &mut out, codepage);
                if stack.len() > 1 {
                    stack.pop();
                }
                i += 1;
            }
            b'\\' => {
                i += 1;
                if i >= len {
                    break;
                }
                let next = bytes[i];
                let skipping = stack.last().is_some_and(|s| s.skip);
                match next {
                    b'\'' => {
                        // 十六进制字节转义 \'xx
                        if i + 2 < len {
                            if let (Some(hi), Some(lo)) =
                                (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2]))
                            {
                                let val = (hi << 4) | lo;
                                if skip_fallback > 0 {
                                    skip_fallback -= 1;
                                } else if !skipping {
                                    hex_buf.push(val);
                                }
                                i += 3;
                                continue;
                            }
                        }
                        i += 1;
                    }
                    b'*' => {
                        flush_hex(&mut hex_buf, &mut out, codepage);
                        if let Some(top) = stack.last_mut() {
                            top.skip = true;
                        }
                        i += 1;
                    }
                    b'\\' | b'{' | b'}' => {
                        flush_hex(&mut hex_buf, &mut out, codepage);
                        if skip_fallback > 0 {
                            skip_fallback -= 1;
                        } else if !skipping {
                            out.push(char::from(next));
                        }
                        i += 1;
                    }
                    b'~' => {
                        flush_hex(&mut hex_buf, &mut out, codepage);
                        if !skipping {
                            out.push(' ');
                        }
                        i += 1;
                    }
                    b'_' => {
                        flush_hex(&mut hex_buf, &mut out, codepage);
                        if !skipping {
                            out.push('-');
                        }
                        i += 1;
                    }
                    b'\r' | b'\n' => {
                        flush_hex(&mut hex_buf, &mut out, codepage);
                        if !skipping {
                            out.push('\n');
                        }
                        i += 1;
                    }
                    c if c.is_ascii_alphabetic() => {
                        flush_hex(&mut hex_buf, &mut out, codepage);
                        let word_start = i;
                        while i < len && bytes[i].is_ascii_alphabetic() {
                            i += 1;
                        }
                        let word = std::str::from_utf8(&bytes[word_start..i]).unwrap_or_default();
                        let mut param: Option<i32> = None;
                        if i < len && (bytes[i] == b'-' || bytes[i].is_ascii_digit()) {
                            let num_start = i;
                            if bytes[i] == b'-' {
                                i += 1;
                            }
                            while i < len && bytes[i].is_ascii_digit() {
                                i += 1;
                            }
                            param = std::str::from_utf8(&bytes[num_start..i])
                                .ok()
                                .and_then(|s| s.parse().ok());
                        }
                        // RTF 控制字后紧跟的单个空格属于分隔符，需消耗掉
                        if i < len && bytes[i] == b' ' {
                            i += 1;
                        }

                        match word {
                            "ansicpg" => {
                                if let Some(cp) = param.and_then(|v| u32::try_from(v).ok()) {
                                    codepage = cp;
                                }
                            }
                            "uc" => {
                                if let Some(uc) = param.and_then(|v| usize::try_from(v).ok()) {
                                    if let Some(top) = stack.last_mut() {
                                        top.uc = uc.min(16);
                                    }
                                }
                            }
                            "fonttbl" | "colortbl" | "stylesheet" | "info" | "pict" | "object"
                            | "fldinst" | "themedata" | "colorschememapping" | "latentstyles"
                            | "datastore" | "xmlnstbl" | "header" | "footer" | "headerl"
                            | "headerr" | "headerf" | "footerl" | "footerr" | "footerf" => {
                                if let Some(top) = stack.last_mut() {
                                    top.skip = true;
                                }
                            }
                            "u" if !skipping => {
                                if let Some(val) = param {
                                    let code_unit = if val < 0 {
                                        (val + 65536) as u16
                                    } else {
                                        val as u16
                                    };
                                    if (0xD800..=0xDBFF).contains(&code_unit) {
                                        pending_surrogate = Some(code_unit);
                                    } else if (0xDC00..=0xDFFF).contains(&code_unit) {
                                        if let Some(high) = pending_surrogate.take() {
                                            if let Some(ch) = char::decode_utf16([high, code_unit])
                                                .next()
                                                .and_then(std::result::Result::ok)
                                            {
                                                out.push(ch);
                                            }
                                        }
                                    } else {
                                        pending_surrogate = None;
                                        if let Some(ch) = char::from_u32(u32::from(code_unit)) {
                                            out.push(ch);
                                        }
                                    }
                                    skip_fallback = stack.last().map_or(1, |s| s.uc);
                                }
                            }
                            "par" | "line" | "row" if !skipping => out.push('\n'),
                            "tab" | "cell" if !skipping => out.push('\t'),
                            "emdash" if !skipping => out.push('—'),
                            "endash" if !skipping => out.push('–'),
                            "lquote" if !skipping => out.push('‘'),
                            "rquote" if !skipping => out.push('’'),
                            "ldblquote" if !skipping => out.push('“'),
                            "rdblquote" if !skipping => out.push('”'),
                            _ => {}
                        }
                    }
                    _ => {
                        i += 1;
                    }
                }
            }
            b'\r' | b'\n' => {
                // RTF 源码中的裸换行仅作折行排版，不产生正文换行
                i += 1;
            }
            other => {
                flush_hex(&mut hex_buf, &mut out, codepage);
                let skipping = stack.last().is_some_and(|s| s.skip);
                if skip_fallback > 0 {
                    skip_fallback -= 1;
                } else if !skipping {
                    out.push(char::from(other));
                }
                i += 1;
            }
        }
    }
    flush_hex(&mut hex_buf, &mut out, codepage);

    for (idx, para) in out
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .enumerate()
    {
        result.add(
            para,
            Location::Paragraph {
                number: idx as u32 + 1,
            },
        )?;
    }
    Ok(())
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// 解析 CSV / TSV 表格为结构化行文本（支持 RFC-4180 双引号转义与跨行单元格）。
fn delimited_table(text: &str, sep: char, result: &mut Segments) -> Result<()> {
    let mut formatted = String::with_capacity(text.len().min(MAX_TEXT));
    let mut cell = String::new();
    let mut row: Vec<String> = Vec::new();
    let mut in_quotes = false;
    let mut chars = text.chars().peekable();

    let flush_row = |row: &mut Vec<String>, out: &mut String| -> Result<()> {
        if row.iter().any(|c| !c.trim().is_empty()) {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&row.join("\t"));
            ensure!(out.len() <= MAX_TEXT, "表格正文超出抽取预算");
        }
        row.clear();
        Ok(())
    };

    while let Some(ch) = chars.next() {
        if in_quotes {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    cell.push('"');
                } else {
                    in_quotes = false;
                }
            } else if ch == '\n' || ch == '\r' {
                cell.push(' ');
            } else {
                cell.push(ch);
            }
        } else if ch == '"' && cell.is_empty() && sep == ',' {
            in_quotes = true;
        } else if ch == sep {
            row.push(std::mem::take(&mut cell).trim().to_owned());
        } else if ch == '\n' {
            row.push(std::mem::take(&mut cell).trim().to_owned());
            flush_row(&mut row, &mut formatted)?;
        } else if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            row.push(std::mem::take(&mut cell).trim().to_owned());
            flush_row(&mut row, &mut formatted)?;
        } else {
            cell.push(ch);
        }
    }
    if !cell.is_empty() || !row.is_empty() {
        row.push(cell.trim().to_owned());
        flush_row(&mut row, &mut formatted)?;
    }
    if !formatted.is_empty() {
        result.add(&formatted, Location::Text { line: 1 })?;
    }
    Ok(())
}

#[derive(Default)]
struct EmlScanState {
    has_text_content: bool,
    has_ocr_needed: bool,
}

/// 解析 EML 邮件（RFC-5322 头部 + RFC-2047 编码词 + 原始 GB18030 头 + MIME Multipart + Base64/QP + 内嵌附件）。
fn eml(
    bytes: &[u8],
    ocr: bool,
    recognizer: &mut Option<Ocr>,
    zip_depth: u8,
    zip_budget: &mut u64,
    result: &mut Segments,
    cancel: &AtomicBool,
) -> Result<()> {
    let (headers, body) = split_mime_headers_and_body(bytes);
    let mut header_lines = Vec::new();
    for key in ["subject", "from", "to", "cc", "date"] {
        if let Some(val) = headers.get(key) {
            let decoded = decode_rfc2047(val);
            if !decoded.trim().is_empty() {
                let label = match key {
                    "subject" => "主题",
                    "from" => "发件人",
                    "to" => "收件人",
                    "cc" => "抄送",
                    "date" => "日期",
                    _ => key,
                };
                header_lines.push(format!("{label}: {}", decoded.trim()));
            }
        }
    }
    if !header_lines.is_empty() {
        result.add(
            &header_lines.join("\n"),
            Location::MailSection {
                section: "header".to_owned(),
            },
        )?;
    }

    let mut state = EmlScanState::default();
    parse_mime_entity(
        &headers, body, 0, ocr, recognizer, zip_depth, zip_budget, result, &mut state, cancel,
    )?;
    // 空正文但含扫描件/图片附件的邮件在关闭 OCR 时正确标记 needs_ocr，避免仅因邮件头非空而漏标
    if !ocr && !state.has_text_content && state.has_ocr_needed {
        result.needs_ocr = true;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn parse_mime_entity(
    headers: &HashMap<String, String>,
    body: &[u8],
    mime_depth: u8,
    ocr: bool,
    recognizer: &mut Option<Ocr>,
    zip_depth: u8,
    zip_budget: &mut u64,
    result: &mut Segments,
    state: &mut EmlScanState,
    cancel: &AtomicBool,
) -> Result<()> {
    ensure!(!cancel.load(Ordering::Acquire), "邮件抽取已取消");
    if mime_depth >= 8 {
        return Ok(());
    }
    let ct_raw = headers
        .get("content-type")
        .map(String::as_str)
        .unwrap_or("text/plain; charset=utf-8");
    let (media_type, params) = parse_header_params(ct_raw);
    let cte = headers
        .get("content-transfer-encoding")
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let disposition = headers
        .get("content-disposition")
        .map(String::as_str)
        .unwrap_or_default();
    let (disp_type, disp_params) = parse_header_params(disposition);

    if media_type.starts_with("multipart/") {
        if let Some(boundary) = params.get("boundary") {
            let parts = split_multipart_body(body, boundary);
            for part in parts.into_iter().take(128) {
                let (part_headers, part_body) = split_mime_headers_and_body(part);
                if let Err(err) = parse_mime_entity(
                    &part_headers,
                    part_body,
                    mime_depth + 1,
                    ocr,
                    recognizer,
                    zip_depth,
                    zip_budget,
                    result,
                    state,
                    cancel,
                ) {
                    if cancel.load(Ordering::Acquire) {
                        return Err(err);
                    }
                    result.add_warning(format!("邮件子部件解析未完成：{err}"));
                }
            }
        }
        return Ok(());
    }

    let decoded_bytes = decode_transfer_encoding(body, &cte);

    // 内嵌转发邮件（message/rfc822）按子邮件递归解析
    if media_type == "message/rfc822" {
        let (inner_headers, inner_body) = split_mime_headers_and_body(&decoded_bytes);
        if let Err(err) = parse_mime_entity(
            &inner_headers,
            inner_body,
            mime_depth + 1,
            ocr,
            recognizer,
            zip_depth,
            zip_budget,
            result,
            state,
            cancel,
        ) {
            if cancel.load(Ordering::Acquire) {
                return Err(err);
            }
            result.add_warning(format!("邮件内嵌转发件解析未完成：{err}"));
        }
        return Ok(());
    }

    // 完整解析 MIME 附件名：支持 RFC 5987 / RFC 2231 filename*、分段参数 filename*0*、普通 filename 与 Content-Type name* / name
    let filename = resolve_mime_filename(&disp_params, &params);
    let is_attachment =
        disp_type == "attachment" || filename.is_some() || media_type.starts_with("image/");

    if is_attachment {
        let fname = filename
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| fallback_attachment_name(&media_type));
        let ext = archive::entry_extension(&fname);

        if decoded_bytes.len() > MAX_INPUT {
            result.add_warning(format!("邮件附件「{fname}」超出大小上限，未收录"));
            return Ok(());
        }
        if !ext.is_empty() && archive::is_nested_archive(&ext) && zip_depth >= MAX_ZIP_NESTING {
            result.add_warning(format!("邮件附件「{fname}」嵌套压缩层数超出限制，未收录"));
            return Ok(());
        }
        if ext.is_empty() || !supports(&ext, ocr) {
            if !ocr && is_image(&ext) {
                state.has_ocr_needed = true;
                result.add_warning(format!("邮件附件「{fname}」为图片，需要开启 OCR 识别"));
            }
            return Ok(());
        }

        match extract_outcome_inner_with_cancel(
            &ext,
            &decoded_bytes,
            ocr,
            recognizer,
            zip_depth,
            zip_budget,
            cancel,
        ) {
            Ok(outcome) => {
                for warn in outcome.warnings {
                    result.add_warning(format!("邮件附件「{fname}」：{warn}"));
                }
                if outcome.needs_ocr {
                    state.has_ocr_needed = true;
                }
                if outcome.segments.is_empty() && outcome.needs_ocr {
                    result.add_warning(format!("邮件附件「{fname}」无文字层，需要开启 OCR 识别"));
                } else {
                    if !outcome.segments.is_empty() {
                        state.has_text_content = true;
                    }
                    if let Err(err) = result.push_wrapped(&fname, outcome.segments) {
                        result.add_warning(format!("邮件附件「{fname}」超出正文预算：{err}"));
                    }
                }
            }
            Err(err) if cancel.load(Ordering::Acquire) => return Err(err),
            Err(err) => {
                // 单附件损坏/加密/解析失败严格隔离，绝不影响邮件正文和其他附件
                result.add_warning(format!("邮件附件「{fname}」未收录：{err}"));
            }
        }
        return Ok(());
    }

    let charset = params.get("charset").map(String::as_str);
    if media_type == "text/plain" || media_type.is_empty() {
        let text = decode_with_charset(&decoded_bytes, charset);
        if !text.trim().is_empty() {
            state.has_text_content = true;
            result.add(
                &text,
                Location::MailSection {
                    section: "body".to_owned(),
                },
            )?;
        }
    } else if media_type == "text/html" {
        let html_src = decode_with_charset(&decoded_bytes, charset);
        let visible = extract_html_visible(&html_src)?;
        if !visible.trim().is_empty() {
            state.has_text_content = true;
            result.add(
                &visible,
                Location::MailSection {
                    section: "html".to_owned(),
                },
            )?;
        }
    }
    Ok(())
}

fn fallback_attachment_name(media_type: &str) -> String {
    let ext = match media_type {
        "text/plain" => "txt",
        "text/html" => "html",
        "application/pdf" => "pdf",
        "application/zip" => "zip",
        "image/png" => "png",
        "image/jpeg" => "jpg",
        _ => "",
    };
    if ext.is_empty() {
        "未命名附件".to_owned()
    } else {
        format!("未命名附件.{ext}")
    }
}

/// 按 RFC 6266 / RFC 2231 / RFC 5987 / RFC 2047 优先级解析 MIME 附件文件名。
fn resolve_mime_filename(
    disp_params: &HashMap<String, String>,
    ct_params: &HashMap<String, String>,
) -> Option<String> {
    extract_rfc2231_param(disp_params, "filename")
        .or_else(|| {
            disp_params
                .get("filename")
                .map(|s| decode_rfc2047(s).trim().to_owned())
                .filter(|s| !s.is_empty())
        })
        .or_else(|| extract_rfc2231_param(ct_params, "name"))
        .or_else(|| {
            ct_params
                .get("name")
                .map(|s| decode_rfc2047(s).trim().to_owned())
                .filter(|s| !s.is_empty())
        })
}

/// 解析单个参数名的 RFC 2231 / RFC 5987 扩展参数（`base*=` 与分段参数 `base*0=` / `base*0*=`）。
fn extract_rfc2231_param(params: &HashMap<String, String>, base: &str) -> Option<String> {
    let star_key = format!("{base}*");
    if let Some(raw) = params.get(&star_key) {
        let decoded = decode_rfc2231_single(raw);
        let trimmed = decoded.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_owned());
        }
    }

    // 收集连续分段参数：`base*0`, `base*0*`, `base*1`, `base*1*`, ...
    let prefix = format!("{base}*");
    let mut sections: Vec<(u32, bool, &str)> = Vec::new();
    for (k, v) in params {
        let Some(rest) = k.strip_prefix(&prefix) else {
            continue;
        };
        if rest.is_empty() {
            continue;
        }
        let (num_part, encoded) = match rest.strip_suffix('*') {
            Some(n) => (n, true),
            None => (rest, false),
        };
        if !num_part.is_empty() && num_part.bytes().all(|b| b.is_ascii_digit()) {
            if let Ok(index) = num_part.parse::<u32>() {
                sections.push((index, encoded, v.as_str()));
            }
        }
    }
    if sections.is_empty() {
        return None;
    }
    sections.sort_by_key(|(idx, encoded, _)| (*idx, !*encoded));

    let mut charset: Option<String> = None;
    let mut raw_bytes: Vec<u8> = Vec::new();
    let mut any_encoded = false;
    let mut last_idx: Option<u32> = None;
    for (idx, encoded, val) in sections {
        // 同一序号若同时出现带 `*` 与不带 `*`，优先已排序在前的带 `*` 段
        if last_idx == Some(idx) {
            continue;
        }
        last_idx = Some(idx);
        if encoded {
            any_encoded = true;
            if idx == 0 {
                if let Some((cs, payload)) = split_rfc2231_charset_lang(val) {
                    if !cs.is_empty() {
                        charset = Some(cs.to_owned());
                    }
                    percent_decode_bytes(payload, &mut raw_bytes);
                } else {
                    percent_decode_bytes(val, &mut raw_bytes);
                }
            } else {
                percent_decode_bytes(val, &mut raw_bytes);
            }
        } else {
            raw_bytes.extend_from_slice(val.as_bytes());
        }
    }

    let assembled = if any_encoded {
        decode_with_charset(&raw_bytes, charset.as_deref())
    } else {
        decode_rfc2047(&String::from_utf8_lossy(&raw_bytes))
    };
    let trimmed = assembled.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn split_rfc2231_charset_lang(raw: &str) -> Option<(&str, &str)> {
    let first = raw.find('\'')?;
    let rest = &raw[first + 1..];
    let second = rest.find('\'')?;
    Some((raw[..first].trim(), &rest[second + 1..]))
}

fn decode_rfc2231_single(raw: &str) -> String {
    let (charset, payload) = match split_rfc2231_charset_lang(raw.trim()) {
        Some((cs, payload)) => ((!cs.is_empty()).then_some(cs), payload),
        None => (None, raw.trim()),
    };
    let mut bytes = Vec::with_capacity(payload.len());
    percent_decode_bytes(payload, &mut bytes);
    decode_with_charset(&bytes, charset)
}

fn percent_decode_bytes(input: &str, out: &mut Vec<u8>) {
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
}

fn split_mime_headers_and_body(raw: &[u8]) -> (HashMap<String, String>, &[u8]) {
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|p| (p, p + 4))
        .or_else(|| {
            raw.windows(2)
                .position(|w| w == b"\n\n")
                .map(|p| (p, p + 2))
        })
        .or_else(|| {
            // 兼容 Windows 文本写入器意外产生的 `\r\r\n\r\r\n` 空行分隔符
            let mut cursor = 0usize;
            let mut found = None;
            while cursor < raw.len() {
                let line_end = raw[cursor..]
                    .iter()
                    .position(|&b| b == b'\n')
                    .map(|off| cursor + off)
                    .unwrap_or(raw.len());
                let line = &raw[cursor..line_end];
                if line.iter().all(|&b| b == b'\r') {
                    let body_start = (line_end + 1).min(raw.len());
                    found = Some((cursor, body_start));
                    break;
                }
                cursor = (line_end + 1).min(raw.len());
            }
            found
        });
    let (header_bytes, body) = match split {
        Some((h_end, b_start)) => (&raw[..h_end], &raw[b_start..]),
        None => (raw, &[][..]),
    };

    // 支持未编码的原始 UTF-8 或 GB18030 中文邮件头（老式政务邮件客户端常见）
    let header_str = if let Ok(s) = std::str::from_utf8(header_bytes) {
        std::borrow::Cow::Borrowed(s)
    } else if let Some(gb) =
        encoding_rs::GB18030.decode_without_bom_handling_and_without_replacement(header_bytes)
    {
        gb
    } else {
        encoding_rs::GB18030.decode(header_bytes).0
    };
    let mut unfolded: Vec<String> = Vec::new();
    for line in header_str.lines() {
        let line = line.trim_end_matches('\r');
        if (line.starts_with(' ') || line.starts_with('\t')) && !unfolded.is_empty() {
            if let Some(last) = unfolded.last_mut() {
                last.push(' ');
                last.push_str(line.trim());
            }
        } else if !line.is_empty() {
            unfolded.push(line.to_owned());
        }
    }

    let mut map = HashMap::new();
    for line in unfolded {
        if let Some((name, value)) = line.split_once(':') {
            map.entry(name.trim().to_ascii_lowercase())
                .or_insert_with(|| value.trim().to_owned());
        }
    }
    (map, body)
}

/// 引号感知解析 MIME 头部参数：保留引号内分号与 RFC 2231 单引号分隔符。
fn parse_header_params(raw: &str) -> (String, HashMap<String, String>) {
    let mut segments: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut escaped = false;
    for ch in raw.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }
        if in_quotes && ch == '\\' {
            escaped = true;
            current.push(ch);
            continue;
        }
        if ch == '"' {
            in_quotes = !in_quotes;
            current.push(ch);
            continue;
        }
        if ch == ';' && !in_quotes {
            segments.push(std::mem::take(&mut current));
        } else {
            current.push(ch);
        }
    }
    if !current.is_empty() {
        segments.push(current);
    }

    let mut iter = segments.into_iter();
    let main = iter.next().unwrap_or_default().trim().to_ascii_lowercase();
    let mut params = HashMap::new();
    for param in iter {
        if let Some((k, v)) = param.split_once('=') {
            let key = k.trim().to_ascii_lowercase();
            let raw_val = v.trim();
            let val = if raw_val.len() >= 2 && raw_val.starts_with('"') && raw_val.ends_with('"') {
                unescape_quoted_mime_value(&raw_val[1..raw_val.len() - 1])
            } else {
                raw_val.to_owned()
            };
            if !key.is_empty() {
                params.insert(key, val);
            }
        }
    }
    (main, params)
}

fn unescape_quoted_mime_value(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut escaped = false;
    for ch in s.chars() {
        if escaped {
            out.push(ch);
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else {
            out.push(ch);
        }
    }
    if escaped {
        out.push('\\');
    }
    out
}

fn split_multipart_body<'a>(body: &'a [u8], boundary: &str) -> Vec<&'a [u8]> {
    if boundary.is_empty() {
        return Vec::new();
    }
    let delim = format!("--{boundary}");
    let delim_bytes = delim.as_bytes();
    let mut positions = Vec::new();
    let mut i = 0;
    while i + delim_bytes.len() <= body.len() {
        if &body[i..i + delim_bytes.len()] == delim_bytes {
            positions.push(i);
            i += delim_bytes.len();
        } else {
            i += 1;
        }
    }
    let mut parts = Vec::new();
    for pair in positions.windows(2) {
        let mut start = pair[0] + delim_bytes.len();
        if body.get(start..start + 2) == Some(b"--") {
            break;
        }
        if body.get(start..start + 2) == Some(b"\r\n") {
            start += 2;
        } else if body.get(start) == Some(&b'\n') {
            start += 1;
        }
        let mut end = pair[1];
        if end >= 2 && body.get(end - 2..end) == Some(b"\r\n") {
            end -= 2;
        } else if end >= 1 && body.get(end - 1) == Some(&b'\n') {
            end -= 1;
        }
        if start < end {
            parts.push(&body[start..end]);
        }
    }
    parts
}

fn decode_transfer_encoding(body: &[u8], cte: &str) -> Vec<u8> {
    match cte {
        "base64" => {
            let mut compact: Vec<u8> = body
                .iter()
                .copied()
                .filter(|b| !b.is_ascii_whitespace())
                .collect();
            if let Ok(decoded) = base64::decode(&compact) {
                return decoded;
            }
            while !compact.len().is_multiple_of(4) {
                compact.push(b'=');
            }
            base64::decode(&compact).unwrap_or_else(|_| body.to_vec())
        }
        "quoted-printable" => decode_quoted_printable(body, false),
        _ => body.to_vec(),
    }
}

fn decode_quoted_printable(input: &[u8], underscore_to_space: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        let b = input[i];
        if b == b'=' {
            if i + 2 < input.len() && input[i + 1] == b'\r' && input[i + 2] == b'\n' {
                i += 3;
                continue;
            }
            if i + 1 < input.len() && input[i + 1] == b'\n' {
                i += 2;
                continue;
            }
            if i + 2 < input.len() {
                if let (Some(hi), Some(lo)) = (hex_nibble(input[i + 1]), hex_nibble(input[i + 2])) {
                    out.push((hi << 4) | lo);
                    i += 3;
                    continue;
                }
            }
        }
        if underscore_to_space && b == b'_' {
            out.push(b' ');
        } else {
            out.push(b);
        }
        i += 1;
    }
    out
}

/// 解码 RFC-2047 邮件头部编码词（`=?charset?B?...?=` 与 `=?charset?Q?...?=`）。
fn decode_rfc2047(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    let mut last_was_encoded = false;

    while let Some(start) = rest.find("=?") {
        let prefix = &rest[..start];
        if !(last_was_encoded && prefix.trim().is_empty()) {
            out.push_str(prefix);
        }
        let after = &rest[start + 2..];
        let mut decoded_ok = false;
        if let Some(q1) = after.find('?') {
            let charset = &after[..q1];
            let after_cs = &after[q1 + 1..];
            if let Some(q2) = after_cs.find('?') {
                let enc = &after_cs[..q2];
                let after_enc = &after_cs[q2 + 1..];
                if let Some(end) = after_enc.find("?=") {
                    let payload = &after_enc[..end];
                    let bytes = match enc.to_ascii_uppercase().as_str() {
                        "B" => base64::decode(payload.trim()).ok(),
                        "Q" => Some(decode_quoted_printable(payload.as_bytes(), true)),
                        _ => None,
                    };
                    if let Some(raw) = bytes {
                        out.push_str(&decode_with_charset(&raw, Some(charset)));
                        rest = &after_enc[end + 2..];
                        last_was_encoded = true;
                        decoded_ok = true;
                    }
                }
            }
        }
        if !decoded_ok {
            out.push_str("=?");
            rest = after;
            last_was_encoded = false;
        }
    }
    out.push_str(rest);
    out
}

fn extract_html_visible(text: &str) -> Result<String> {
    let html = Html::parse_document(text);
    let mut visible = String::new();
    for node in html.root_element().descendants() {
        let hidden = node.ancestors().any(|parent| {
            parent.value().as_element().is_some_and(|element| {
                matches!(
                    element.name(),
                    "head" | "script" | "style" | "template" | "noscript" | "svg"
                ) || element.attr("hidden").is_some()
            })
        });
        if hidden {
            continue;
        }
        match node.value() {
            Node::Text(text) => visible.push_str(text.text.as_ref()),
            Node::Element(element)
                if matches!(
                    element.name(),
                    "address"
                        | "article"
                        | "blockquote"
                        | "br"
                        | "div"
                        | "h1"
                        | "h2"
                        | "h3"
                        | "h4"
                        | "h5"
                        | "h6"
                        | "li"
                        | "p"
                        | "pre"
                        | "section"
                        | "td"
                        | "th"
                        | "tr"
                ) =>
            {
                visible.push('\n');
            }
            _ => {}
        }
        ensure!(visible.len() <= MAX_TEXT, "HTML 正文超出抽取预算");
    }
    Ok(visible)
}

fn html(text: &str, result: &mut Segments) -> Result<()> {
    let visible = extract_html_visible(text)?;
    if visible.trim().is_empty() {
        // 仅有跳转脚本的页面仍可能有标题。只补入标题，脚本、样式和隐藏元素不参与检索。
        let doc = Html::parse_document(text);
        for node in doc.root_element().descendants() {
            if node
                .value()
                .as_element()
                .is_some_and(|e| e.name() == "title")
                && node
                    .ancestors()
                    .any(|a| a.value().as_element().is_some_and(|e| e.name() == "head"))
            {
                for child in node.children() {
                    if let Node::Text(title) = child.value() {
                        result.add(title.text.as_ref(), Location::Text { line: 1 })?;
                    }
                }
                break;
            }
        }
    }
    result.add(&visible, Location::Text { line: 1 })
}

#[cfg(test)]
#[test]
fn html_redirect_preserves_title_without_script_text() {
    let mut result = Segments::default();
    html(
        "<head><title>目录跳转</title><script>隐藏内容</script></head><body></body>",
        &mut result,
    )
    .unwrap();
    assert_eq!(result.parts.len(), 1);
    assert_eq!(result.parts[0].text, "目录跳转");
}

// ---------------------------------------------------------------------------
// 可选 PDFium 动态库加速（运行目录存在 pdfium.dll / libpdfium.so 时启用，缺失时静默回退）
// ---------------------------------------------------------------------------

type FpdfDocument = *mut c_void;
type FpdfPage = *mut c_void;
type FpdfTextPage = *mut c_void;
type FpdfBitmap = *mut c_void;

struct PdfiumApi {
    _lib: libloading::Library,
    load_mem_document:
        unsafe extern "C" fn(data: *const c_void, size: i32, password: *const i8) -> FpdfDocument,
    close_document: unsafe extern "C" fn(doc: FpdfDocument),
    get_page_count: unsafe extern "C" fn(doc: FpdfDocument) -> i32,
    load_page: unsafe extern "C" fn(doc: FpdfDocument, page_index: i32) -> FpdfPage,
    close_page: unsafe extern "C" fn(page: FpdfPage),
    text_load_page: unsafe extern "C" fn(page: FpdfPage) -> FpdfTextPage,
    text_close_page: unsafe extern "C" fn(text_page: FpdfTextPage),
    text_count_chars: unsafe extern "C" fn(text_page: FpdfTextPage) -> i32,
    text_get_text: unsafe extern "C" fn(
        text_page: FpdfTextPage,
        start: i32,
        count: i32,
        result: *mut u16,
    ) -> i32,
    get_page_width_f: unsafe extern "C" fn(page: FpdfPage) -> f32,
    get_page_height_f: unsafe extern "C" fn(page: FpdfPage) -> f32,
    bitmap_create: unsafe extern "C" fn(width: i32, height: i32, alpha: i32) -> FpdfBitmap,
    bitmap_fill_rect: unsafe extern "C" fn(
        bitmap: FpdfBitmap,
        left: i32,
        top: i32,
        width: i32,
        height: i32,
        color: u32,
    ) -> i32,
    render_page_bitmap: unsafe extern "C" fn(
        bitmap: FpdfBitmap,
        page: FpdfPage,
        start_x: i32,
        start_y: i32,
        size_x: i32,
        size_y: i32,
        rotate: i32,
        flags: i32,
    ),
    bitmap_get_buffer: unsafe extern "C" fn(bitmap: FpdfBitmap) -> *const u8,
    bitmap_get_stride: unsafe extern "C" fn(bitmap: FpdfBitmap) -> i32,
    bitmap_destroy: unsafe extern "C" fn(bitmap: FpdfBitmap),
}

// PDFium 并非线程安全，通过全局互斥锁串行访问。
unsafe impl Send for PdfiumApi {}
unsafe impl Sync for PdfiumApi {}

fn load_pdfium() -> Option<&'static Mutex<PdfiumApi>> {
    static PDFIUM: OnceLock<Option<Mutex<PdfiumApi>>> = OnceLock::new();
    PDFIUM
        .get_or_init(|| {
            let candidates = pdfium_candidate_paths();
            for path in candidates {
                if !path.is_file() {
                    continue;
                }
                if let Some(api) = unsafe { try_open_pdfium(&path) } {
                    return Some(Mutex::new(api));
                }
            }
            None
        })
        .as_ref()
}

fn pdfium_candidate_paths() -> Vec<PathBuf> {
    let lib_name = if cfg!(windows) {
        "pdfium.dll"
    } else if cfg!(target_os = "macos") {
        "libpdfium.dylib"
    } else {
        "libpdfium.so"
    };
    let mut paths = Vec::new();
    if let Ok(exe) = xs_runtime::application_exe() {
        if let Some(dir) = exe.parent() {
            paths.push(dir.join(lib_name));
            paths.push(dir.join("resources").join(lib_name));
        }
    }
    paths
}

unsafe fn try_open_pdfium(path: &std::path::Path) -> Option<PdfiumApi> {
    let lib = libloading::Library::new(path).ok()?;
    let init: unsafe extern "C" fn() = *lib.get(b"FPDF_InitLibrary\0").ok()?;
    let load_mem_document = *lib.get(b"FPDF_LoadMemDocument\0").ok()?;
    let close_document = *lib.get(b"FPDF_CloseDocument\0").ok()?;
    let get_page_count = *lib.get(b"FPDF_GetPageCount\0").ok()?;
    let load_page = *lib.get(b"FPDF_LoadPage\0").ok()?;
    let close_page = *lib.get(b"FPDF_ClosePage\0").ok()?;
    let text_load_page = *lib.get(b"FPDFText_LoadPage\0").ok()?;
    let text_close_page = *lib.get(b"FPDFText_ClosePage\0").ok()?;
    let text_count_chars = *lib.get(b"FPDFText_CountChars\0").ok()?;
    let text_get_text = *lib.get(b"FPDFText_GetText\0").ok()?;
    let get_page_width_f = *lib.get(b"FPDF_GetPageWidthF\0").ok()?;
    let get_page_height_f = *lib.get(b"FPDF_GetPageHeightF\0").ok()?;
    let bitmap_create = *lib.get(b"FPDFBitmap_Create\0").ok()?;
    let bitmap_fill_rect = *lib.get(b"FPDFBitmap_FillRect\0").ok()?;
    let render_page_bitmap = *lib.get(b"FPDF_RenderPageBitmap\0").ok()?;
    let bitmap_get_buffer = *lib.get(b"FPDFBitmap_GetBuffer\0").ok()?;
    let bitmap_get_stride = *lib.get(b"FPDFBitmap_GetStride\0").ok()?;
    let bitmap_destroy = *lib.get(b"FPDFBitmap_Destroy\0").ok()?;

    init();
    Some(PdfiumApi {
        _lib: lib,
        load_mem_document,
        close_document,
        get_page_count,
        load_page,
        close_page,
        text_load_page,
        text_close_page,
        text_count_chars,
        text_get_text,
        get_page_width_f,
        get_page_height_f,
        bitmap_create,
        bitmap_fill_rect,
        render_page_bitmap,
        bitmap_get_buffer,
        bitmap_get_stride,
        bitmap_destroy,
    })
}

fn compact_for_dedup(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_whitespace())
        .flat_map(char::to_lowercase)
        .collect()
}

/// 将页面原生文字按行规范化（去空白、小写化），用于混合页 OCR 行级精确去重。
fn compact_page_lines(text: &str) -> Vec<String> {
    text.lines()
        .map(compact_for_dedup)
        .filter(|line| !line.is_empty())
        .collect()
}

/// 判断 OCR 行是否重复了页面原生文字层。
///
/// 禁止无边界子串误删短人名（2–5 字）、独立数字与条款；仅当规范化后字符数 >= 6，
/// 且与原生某一行完全相等或单行重合度 >= 90% 时才判为重复原生文字层。
fn ocr_line_duplicates_page_text(line: &str, page_lines: &[String]) -> bool {
    if page_lines.is_empty() {
        return false;
    }
    let line_compact = compact_for_dedup(line);
    let line_chars = line_compact.chars().count();
    if line_chars < 6 {
        return false;
    }
    page_lines.iter().any(|native| {
        if native == &line_compact {
            return true;
        }
        let native_chars = native.chars().count();
        if native_chars < 6 {
            return false;
        }
        (native.contains(&line_compact) && line_chars * 10 >= native_chars * 9)
            || (line_compact.contains(native) && native_chars * 10 >= line_chars * 9)
    })
}

fn is_significant_image_dimensions(w: u32, h: u32) -> bool {
    w.min(h) >= 64 && w.max(h) >= 256 && u64::from(w) * u64::from(h) >= 65_536
}

/// 普通文字页不光栅化。存在大幅栅格图（扫描、截图、混合页）时，即使文字层已有页眉、
/// 水印或段落也需要补识别。排除小图标，避免文字 PDF 中每页的徽标触发整页推理。
fn has_significant_page_image(document: &lopdf::Document, page_id: lopdf::ObjectId) -> bool {
    let (images, errors) = collect_page_images(document, page_id);
    !errors.is_empty() || images.iter().any(|image| significant_pdf_image(image))
}

fn significant_pdf_image(image: &lopdf::Stream) -> bool {
    pdf_image_dimensions(&image.dict).is_ok_and(|(w, h)| is_significant_image_dimensions(w, h))
}

fn page_requires_ocr(page_text: &str, significant_image: bool) -> bool {
    significant_image
        || page_text
            .chars()
            .filter(|c| c.is_alphanumeric())
            .take(16)
            .count()
            < 16
}

fn try_extract_pdf_with_pdfium(
    bytes: &[u8],
    document: &lopdf::Document,
    ocr: bool,
    recognizer: &mut Option<Ocr>,
    result: &mut Segments,
    cancel: &AtomicBool,
) -> Option<Result<()>> {
    let lock = load_pdfium()?;
    let api = lock.lock().ok()?;
    let len = i32::try_from(bytes.len()).ok()?;
    let doc = unsafe { (api.load_mem_document)(bytes.as_ptr().cast(), len, std::ptr::null()) };
    if doc.is_null() {
        return None;
    }

    let run = (|| -> Result<()> {
        let count = unsafe { (api.get_page_count)(doc) };
        ensure!(
            count >= 0 && count as usize <= MAX_SEGMENTS,
            "PDF 页数超出抽取预算"
        );
        let mut ocr_failures: usize = 0;
        let mut first_ocr_error: Option<String> = None;
        let mut ocr_pages_done: usize = 0;
        let mut ocr_budget_exceeded = false;
        let pages = document.get_pages();
        let mut unrecognized_pages = 0_usize;

        for idx in 0..count {
            ensure!(!cancel.load(Ordering::Acquire), "PDF 抽取已取消");
            let number = (idx + 1) as u32;
            let page = unsafe { (api.load_page)(doc, idx) };
            if page.is_null() {
                result.add_warning(format!("第 {number} 页无法打开"));
                continue;
            }
            let page_res = (|| -> Result<()> {
                let text_page = unsafe { (api.text_load_page)(page) };
                let mut page_text = String::new();
                if !text_page.is_null() {
                    let chars = unsafe { (api.text_count_chars)(text_page) };
                    if chars > MAX_TEXT as i32 {
                        unsafe { (api.text_close_page)(text_page) };
                        bail!("PDF 单页文字超出抽取预算");
                    }
                    if chars > 0 {
                        let mut buf = vec![0_u16; chars as usize + 1];
                        let written =
                            unsafe { (api.text_get_text)(text_page, 0, chars, buf.as_mut_ptr()) };
                        if written > 1 && written as usize <= buf.len() {
                            page_text = String::from_utf16_lossy(&buf[..(written as usize - 1)]);
                        }
                    }
                    unsafe { (api.text_close_page)(text_page) };
                }

                let page_lines = compact_page_lines(&page_text);
                if !page_text.trim().is_empty() {
                    result.add(&join_pdf_glyphs(&page_text), Location::Page { number })?;
                }

                let significant_image = pages
                    .get(&number)
                    .is_some_and(|&id| has_significant_page_image(document, id));
                let needs_ocr = page_requires_ocr(&page_text, significant_image);
                if !ocr && (significant_image || page_lines.is_empty()) {
                    unrecognized_pages += 1;
                }
                if ocr && needs_ocr {
                    ensure!(!cancel.load(Ordering::Acquire), "OCR 已取消");
                    if ocr_pages_done >= MAX_OCR_PAGES {
                        ocr_budget_exceeded = true;
                        return Ok(());
                    }
                    ocr_pages_done += 1;
                    // 扫描件、混合页或稀疏文字页：以 150 DPI 光栅化，普通文字页不调用模型。
                    let ocr_res: Result<()> = (|| {
                        let w_pt = unsafe { (api.get_page_width_f)(page) };
                        let h_pt = unsafe { (api.get_page_height_f)(page) };
                        ensure!(
                            w_pt.is_finite() && h_pt.is_finite() && w_pt > 0.0 && h_pt > 0.0,
                            "PDF 页面尺寸无效"
                        );
                        // 对超大或非常规长宽比页面按比例限幅，位图和 RGB 转换的峰值有界。
                        let scale = (150.0_f32 / 72.0_f32).min(2400.0 / w_pt.max(h_pt));
                        let w = (w_pt * scale).round().clamp(1.0, 4096.0) as i32;
                        let h = (h_pt * scale).round().clamp(1.0, 4096.0) as i32;
                        let bitmap = unsafe { (api.bitmap_create)(w, h, 0) };
                        ensure!(!bitmap.is_null(), "PDFium 位图分配失败");
                        let rgb = unsafe {
                            if (api.bitmap_fill_rect)(bitmap, 0, 0, w, h, 0xFFFF_FFFF) == 0 {
                                (api.bitmap_destroy)(bitmap);
                                bail!("PDFium 位图初始化失败");
                            }
                            (api.render_page_bitmap)(bitmap, page, 0, 0, w, h, 0, 0);
                            let buf_ptr = (api.bitmap_get_buffer)(bitmap);
                            let stride = (api.bitmap_get_stride)(bitmap);
                            if buf_ptr.is_null() || stride < w * 4 {
                                (api.bitmap_destroy)(bitmap);
                                bail!("PDFium 位图数据不完整");
                            }
                            let stride = stride as usize;
                            let mut rgb = Vec::with_capacity((w as usize) * (h as usize) * 3);
                            for row in 0..(h as usize) {
                                let row_slice = std::slice::from_raw_parts(
                                    buf_ptr.add(row * stride),
                                    (w as usize) * 4,
                                );
                                for px in row_slice.as_chunks::<4>().0 {
                                    // PDFium FPDFBitmap_BGRx -> RGB
                                    rgb.push(px[2]);
                                    rgb.push(px[1]);
                                    rgb.push(px[0]);
                                }
                            }
                            (api.bitmap_destroy)(bitmap);
                            rgb
                        };
                        let img = image::RgbImage::from_raw(w as u32, h as u32, rgb)
                            .context("PDFium 渲染像素构造失败")?;
                        let rec = load_ocr(recognizer)?;
                        let lines =
                            rec.recognize_image(image::DynamicImage::ImageRgb8(img), cancel)?;
                        for TextLine {
                            text,
                            x,
                            y,
                            width,
                            height,
                            ..
                        } in lines
                        {
                            if ocr_line_duplicates_page_text(&text, &page_lines) {
                                continue;
                            }
                            result.add(
                                &text,
                                Location::PageRegion {
                                    number,
                                    image: 1,
                                    x,
                                    y,
                                    width,
                                    height,
                                },
                            )?;
                        }
                        Ok(())
                    })();
                    if let Err(err) = ocr_res {
                        if cancel.load(Ordering::Acquire) {
                            return Err(err);
                        }
                        ocr_failures += 1;
                        if first_ocr_error.is_none() {
                            first_ocr_error = Some(err.to_string());
                        }
                    }
                }
                Ok(())
            })();
            unsafe { (api.close_page)(page) };
            page_res?;
        }

        if ocr_budget_exceeded {
            result.add_warning(format!(
                "PDF OCR 页数超过单文档上限（{MAX_OCR_PAGES} 页），已保留前 {MAX_OCR_PAGES} 页识别结果及全部原生文字层"
            ));
        }
        if ocr && ocr_failures > 0 {
            let detail = first_ocr_error.unwrap_or_else(|| "未知错误".to_owned());
            if result.parts.is_empty() {
                bail!("扫描 PDF OCR 识别失败（{ocr_failures} 处）：{detail}");
            }
            result.add_warning(format!(
                "部分页面/图像 OCR 未完成({ocr_failures} 处)：{detail}"
            ));
        } else if !ocr && result.parts.is_empty() && count > 0 {
            result.needs_ocr = true;
        } else if !ocr && unrecognized_pages > 0 {
            result.add_warning(format!(
                "{unrecognized_pages} 页可能含图像正文，需要开启 OCR 识别"
            ));
        }
        Ok(())
    })();

    unsafe { (api.close_document)(doc) };
    Some(run)
}

fn load_lopdf_checked_encryption(bytes: &[u8]) -> Result<lopdf::Document> {
    match lopdf::Document::load_mem(bytes) {
        Ok(document) => {
            if document.is_encrypted()
                || document.was_encrypted()
                || document.trailer.get(b"Encrypt").is_ok()
            {
                bail!("加密 PDF 需要密码，正文未收录");
            }
            Ok(document)
        }
        Err(lopdf::Error::Decryption(_)) => {
            bail!("加密 PDF 需要密码，正文未收录");
        }
        Err(err) => Err(err.into()),
    }
}

/// 部分 PDF 将每个汉字作为独立定位对象，提取器会在字间插入空格与换行。
/// 仅在同一页内合并相邻汉字的排版空白，保留段落空行、数字列和英文分隔。
pub(crate) fn join_pdf_glyphs(text: &str) -> String {
    let han = |c: char| matches!(c,'\u{3400}'..='\u{9fff}'|'\u{f900}'..='\u{faff}'|'\u{20000}'..='\u{323af}');
    let mut out = String::with_capacity(text.len());
    let mut prev_han = false;
    let mut pending = 0;
    for (at, c) in text.char_indices() {
        if c.is_whitespace() {
            continue;
        }
        let gap = &text[pending..at];
        if !prev_han || !han(c) || gap.bytes().filter(|b| *b == b'\n').take(2).count() > 1 {
            out.push_str(gap);
        }
        out.push(c);
        pending = at + c.len_utf8();
        prev_han = han(c);
    }
    out.push_str(&text[pending..]);
    out
}

#[test]
fn pdf_rejoins_positioned_han_without_joining_words_or_paragraphs() {
    assert_eq!(
        join_pdf_glyphs("管 \n综 \r\n数 学\n\n公 式 A B 10 20"),
        "管综数学\n\n公式 A B 10 20"
    );
}

fn pdf(
    bytes: &[u8],
    ocr: bool,
    recognizer: &mut Option<Ocr>,
    result: &mut Segments,
    cancel: &AtomicBool,
) -> Result<()> {
    ensure!(!cancel.load(Ordering::Acquire), "PDF 抽取已取消");
    // 先检查加密状态，严禁绕过密码；加密 PDF 一律明确归因
    let document = load_lopdf_checked_encryption(bytes)?;

    // 两种解析器独立输出，避免主解析器空结果覆盖后备解析器能读出的文字。
    let mut primary = Segments::default();
    if let Some(outcome) =
        try_extract_pdf_with_pdfium(bytes, &document, ocr, recognizer, &mut primary, cancel)
    {
        if cancel.load(Ordering::Acquire) {
            return outcome;
        }
        if outcome.is_ok() && !primary.parts.is_empty() {
            *result = primary;
            return Ok(());
        }
        if let Err(error) = outcome {
            result.add_warning(format!("PDFium 提取未完成，改用备用解析器：{error}"));
        }
    }

    extract_pdf_lopdf_with_ocr(&document, ocr, result, cancel, |img_source| {
        let rec = load_ocr(recognizer)?;
        match img_source {
            PdfOcrInput::Jpeg(raw) => rec.recognize(raw, cancel),
            PdfOcrInput::Image(img) => rec.recognize_image(img, cancel),
        }
    })?;
    if result.parts.is_empty() {
        result.needs_ocr |= primary.needs_ocr;
        ensure!(
            result.needs_ocr,
            "PDF 未提取到可检索文字，请核查文字层或页面编码"
        );
    }
    Ok(())
}

enum PdfOcrInput<'a> {
    Jpeg(&'a [u8]),
    Image(image::DynamicImage),
}

fn extract_pdf_lopdf_with_ocr<F>(
    document: &lopdf::Document,
    ocr: bool,
    result: &mut Segments,
    cancel: &AtomicBool,
    mut run_ocr: F,
) -> Result<()>
where
    F: FnMut(PdfOcrInput<'_>) -> Result<Vec<TextLine>>,
{
    let pages = document.get_pages();
    ensure!(pages.len() <= MAX_SEGMENTS, "PDF 页数超出抽取预算");

    // 阶段 1：单调不减原则——先提取并保存全部页面的可靠文字层，绝不因后续 OCR 错误丢失文字层
    let mut page_texts: HashMap<u32, (String, Vec<String>)> = HashMap::with_capacity(pages.len());
    for &number in pages.keys() {
        ensure!(!cancel.load(Ordering::Acquire), "PDF 抽取已取消");
        let text = document.extract_text(&[number]).unwrap_or_default();
        if !text.trim().is_empty() {
            let lines = compact_page_lines(&text);
            page_texts.insert(number, (text.clone(), lines));
            result.add(&join_pdf_glyphs(&text), Location::Page { number })?;
        }
    }

    // 阶段 2：逐页、逐图像独立处理（关闭 OCR 时仅检测是否存在嵌入式图像以标记 needs_ocr）
    let mut has_any_image = false;
    let mut mixed_unrecognized_pages = 0_usize;
    let mut ocr_failures: usize = 0;
    let mut first_ocr_error: Option<String> = None;
    let mut ocr_pages_done: usize = 0;
    let mut ocr_budget_exceeded = false;

    for (number, page_id) in pages {
        ensure!(!cancel.load(Ordering::Acquire), "OCR 已取消");
        let (images, collect_errors) = collect_page_images(document, page_id);
        if !images.is_empty() {
            has_any_image = true;
        }
        if !ocr {
            if !collect_errors.is_empty() || images.iter().any(|image| significant_pdf_image(image))
            {
                mixed_unrecognized_pages += 1;
            }
            continue;
        }
        for err_msg in collect_errors {
            ocr_failures += 1;
            if first_ocr_error.is_none() {
                first_ocr_error = Some(err_msg);
            }
        }
        if images.is_empty() {
            continue;
        }

        let rotation = page_rotation(document, page_id);
        let (page_text, page_lines): (&str, &[String]) = page_texts
            .get(&number)
            .map_or(("", &[][..]), |(raw, lines)| {
                (raw.as_str(), lines.as_slice())
            });

        let mut page_ran_ocr = false;
        for (index, img_stream) in images.into_iter().enumerate() {
            ensure!(!cancel.load(Ordering::Acquire), "OCR 已取消");
            if !page_requires_ocr(page_text, significant_pdf_image(img_stream)) {
                continue;
            }
            if !page_ran_ocr {
                if ocr_pages_done >= MAX_OCR_PAGES {
                    ocr_budget_exceeded = true;
                    break;
                }
                ocr_pages_done += 1;
                page_ran_ocr = true;
            }
            let image_index = index as u32 + 1;
            let single_res: Result<()> = (|| {
                let filters = resolve_pdf_filters(document, &img_stream.dict);
                let lines =
                    if matches!(filters.as_slice(), [f] if f == "DCTDecode") && rotation == 0 {
                        // 未旋转的纯 JPEG 图像流可直接交由 OCR 解码
                        let (w, h) = pdf_image_dimensions(&img_stream.dict)?;
                        ensure!(
                            u64::from(w) * u64::from(h) <= 32 * 1024 * 1024,
                            "扫描 PDF 图像像素数超出预算"
                        );
                        run_ocr(PdfOcrInput::Jpeg(&img_stream.content))?
                    } else {
                        let decoded = decode_pdf_image_stream(document, img_stream, rotation)?;
                        run_ocr(PdfOcrInput::Image(decoded))?
                    };
                for TextLine {
                    text,
                    x,
                    y,
                    width,
                    height,
                    ..
                } in lines
                {
                    // 混合页 OCR 行与已提取文字层行级去重，保留短人名、条款和数字
                    if ocr_line_duplicates_page_text(&text, page_lines) {
                        continue;
                    }
                    result.add(
                        &text,
                        Location::PageRegion {
                            number,
                            image: image_index,
                            x,
                            y,
                            width,
                            height,
                        },
                    )?;
                }
                Ok(())
            })();

            if let Err(err) = single_res {
                if cancel.load(Ordering::Acquire) {
                    return Err(err);
                }
                ocr_failures += 1;
                if first_ocr_error.is_none() {
                    first_ocr_error = Some(err.to_string());
                }
            }
        }
    }

    if ocr_budget_exceeded {
        result.add_warning(format!(
            "PDF OCR 页数超过单文档上限（{MAX_OCR_PAGES} 页），已保留前 {MAX_OCR_PAGES} 页识别结果及全部原生文字层"
        ));
    }

    if !ocr && result.parts.is_empty() && has_any_image {
        result.needs_ocr = true;
    } else if !ocr && mixed_unrecognized_pages > 0 {
        result.add_warning(format!(
            "{mixed_unrecognized_pages} 页可能含图像正文，需要开启 OCR 识别"
        ));
    }

    if ocr && ocr_failures > 0 {
        let detail = first_ocr_error.unwrap_or_else(|| "未知错误".to_owned());
        if result.parts.is_empty() {
            bail!("扫描 PDF OCR 识别失败（{ocr_failures} 处）：{detail}");
        }
        result.add_warning(format!(
            "部分页面/图像 OCR 未完成({ocr_failures} 处)：{detail}"
        ));
    }
    Ok(())
}

fn load_ocr(recognizer: &mut Option<Ocr>) -> Result<&mut Ocr> {
    if recognizer.is_none() {
        // 仅校验 OCR 模型资源，缺失 bge.onnx 不影响内置 OCR
        *recognizer = Some(Ocr::new(&Assets::installed_ocr()?)?);
    }
    recognizer.as_mut().context("OCR 未就绪")
}

/// 递归解引用 PDF 对象（带深度上限防止自引用死循环）。
fn deref_pdf_object<'a>(
    document: &'a lopdf::Document,
    mut obj: &'a lopdf::Object,
) -> Result<&'a lopdf::Object> {
    for _ in 0..8 {
        match obj {
            lopdf::Object::Reference(id) => {
                obj = document.get_object(*id)?;
            }
            _ => return Ok(obj),
        }
    }
    bail!("PDF 对象间接引用层级过深")
}

/// 读取页面旋转角度（沿 `/Parent` 链继承，归一化为 0 / 90 / 180 / 270）。
fn page_rotation(document: &lopdf::Document, page_id: lopdf::ObjectId) -> i64 {
    let mut current = Some(page_id);
    for _ in 0..16 {
        let Some(id) = current else {
            break;
        };
        let Ok(dict) = document.get_dictionary(id) else {
            break;
        };
        if let Ok(rot_obj) = dict.get(b"Rotate") {
            if let Ok(resolved) = deref_pdf_object(document, rot_obj) {
                if let Ok(deg) = resolved.as_i64() {
                    return deg.rem_euclid(360);
                }
            }
        }
        current = dict.get(b"Parent").ok().and_then(|o| o.as_reference().ok());
    }
    0
}

fn apply_rotation(img: image::DynamicImage, rotation: i64) -> image::DynamicImage {
    match rotation.rem_euclid(360) {
        90 => img.rotate90(),
        180 => img.rotate180(),
        270 => img.rotate270(),
        _ => img,
    }
}

/// 收集单页（含父 `/Pages` 继承的 `/Resources` 以及嵌套 `/Subtype /Form` XObject）中的全部图像流。
fn collect_page_images<'a>(
    document: &'a lopdf::Document,
    page_id: lopdf::ObjectId,
) -> (Vec<&'a lopdf::Stream>, Vec<String>) {
    let mut images: Vec<&'a lopdf::Stream> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    let mut visited: std::collections::HashSet<lopdf::ObjectId> = std::collections::HashSet::new();

    // 沿 /Parent 链查找 /Resources
    let mut resources_dict: Option<&'a lopdf::Dictionary> = None;
    let mut current = Some(page_id);
    for _ in 0..16 {
        let Some(id) = current else {
            break;
        };
        let Ok(dict) = document.get_dictionary(id) else {
            break;
        };
        if let Ok(res_obj) = dict.get(b"Resources") {
            if let Ok(resolved) = deref_pdf_object(document, res_obj) {
                if let Ok(res) = resolved.as_dict() {
                    resources_dict = Some(res);
                    break;
                }
            }
        }
        current = dict.get(b"Parent").ok().and_then(|o| o.as_reference().ok());
    }

    if let Some(resources) = resources_dict {
        collect_xobject_images(
            document,
            resources,
            0,
            &mut visited,
            &mut images,
            &mut errors,
        );
    }
    (images, errors)
}

fn collect_xobject_images<'a>(
    document: &'a lopdf::Document,
    resources: &'a lopdf::Dictionary,
    depth: u8,
    visited: &mut std::collections::HashSet<lopdf::ObjectId>,
    images: &mut Vec<&'a lopdf::Stream>,
    errors: &mut Vec<String>,
) {
    if depth >= 4 || images.len() >= 64 {
        return;
    }
    let Ok(xobj_raw) = resources.get(b"XObject") else {
        return;
    };
    let xobj_dict = match deref_pdf_object(document, xobj_raw).and_then(|o| {
        o.as_dict()
            .map_err(|e| anyhow::anyhow!("PDF XObject 字典无效：{e}"))
    }) {
        Ok(d) => d,
        Err(err) => {
            errors.push(err.to_string());
            return;
        }
    };

    for (_, val) in xobj_dict.iter() {
        if images.len() >= 64 {
            errors.push("扫描 PDF 单页图像数量超过 64 张上限，其余图像已跳过".to_owned());
            break;
        }
        if let Ok(ref_id) = val.as_reference() {
            if !visited.insert(ref_id) {
                continue;
            }
        }
        let stream = match deref_pdf_object(document, val).and_then(|o| {
            o.as_stream()
                .map_err(|e| anyhow::anyhow!("PDF XObject 流无效：{e}"))
        }) {
            Ok(s) => s,
            Err(err) => {
                errors.push(err.to_string());
                continue;
            }
        };
        let subtype = stream
            .dict
            .get(b"Subtype")
            .ok()
            .and_then(|o| deref_pdf_object(document, o).ok())
            .and_then(|o| o.as_name().ok());
        match subtype {
            Some(b"Image") => images.push(stream),
            Some(b"Form") => {
                if let Ok(sub_res_raw) = stream.dict.get(b"Resources") {
                    if let Ok(sub_res) = deref_pdf_object(document, sub_res_raw)
                        .and_then(|o| o.as_dict().map_err(anyhow::Error::from))
                    {
                        collect_xobject_images(
                            document,
                            sub_res,
                            depth + 1,
                            visited,
                            images,
                            errors,
                        );
                    }
                }
            }
            _ => {}
        }
    }
}

fn pdf_image_dimensions(dict: &lopdf::Dictionary) -> Result<(u32, u32)> {
    let w = dict
        .get(b"Width")
        .context("PDF 图像缺少 Width")?
        .as_i64()
        .context("PDF 图像 Width 无效")?;
    let h = dict
        .get(b"Height")
        .context("PDF 图像缺少 Height")?
        .as_i64()
        .context("PDF 图像 Height 无效")?;
    let width = u32::try_from(w).context("PDF 图像宽度无效")?;
    let height = u32::try_from(h).context("PDF 图像高度无效")?;
    ensure!(width > 0 && height > 0, "PDF 图像尺寸为零");
    Ok((width, height))
}

fn resolve_pdf_filters(document: &lopdf::Document, dict: &lopdf::Dictionary) -> Vec<String> {
    let mut filters = Vec::new();
    let Ok(raw) = dict.get(b"Filter") else {
        return filters;
    };
    let Ok(resolved) = deref_pdf_object(document, raw) else {
        return filters;
    };
    match resolved {
        lopdf::Object::Name(name) => filters.push(String::from_utf8_lossy(name).into_owned()),
        lopdf::Object::Array(arr) => {
            for item in arr {
                if let Ok(lopdf::Object::Name(name)) = deref_pdf_object(document, item) {
                    filters.push(String::from_utf8_lossy(name).into_owned());
                }
            }
        }
        _ => {}
    }
    filters
}

/// 获取指定 filter 序号对应的 `DecodeParms` 字典（支持内联字典、数组和间接引用）。
fn resolve_decode_parms_at<'a>(
    document: &'a lopdf::Document,
    dict: &'a lopdf::Dictionary,
    filter_index: usize,
) -> Option<&'a lopdf::Dictionary> {
    let raw = dict.get(b"DecodeParms").ok()?;
    let resolved = deref_pdf_object(document, raw).ok()?;
    match resolved {
        lopdf::Object::Dictionary(d) => Some(d),
        lopdf::Object::Array(arr) => {
            let item = arr.get(filter_index)?;
            deref_pdf_object(document, item).ok()?.as_dict().ok()
        }
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BaseColorSpace {
    Gray,
    Rgb,
    Cmyk,
}

impl BaseColorSpace {
    fn components(self) -> usize {
        match self {
            Self::Gray => 1,
            Self::Rgb => 3,
            Self::Cmyk => 4,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ResolvedColorSpace {
    Base(BaseColorSpace),
    Indexed {
        base: BaseColorSpace,
        hival: usize,
        palette: Vec<u8>,
    },
}

impl ResolvedColorSpace {
    fn stream_components(&self) -> usize {
        match self {
            Self::Base(base) => base.components(),
            Self::Indexed { .. } => 1,
        }
    }
}

fn resolve_pdf_color_space(
    document: &lopdf::Document,
    dict: &lopdf::Dictionary,
) -> Result<ResolvedColorSpace> {
    let Ok(raw_cs) = dict.get(b"ColorSpace") else {
        // /ImageMask 为 true 或省略 ColorSpace 时默认按 1 通道灰度处理
        return Ok(ResolvedColorSpace::Base(BaseColorSpace::Gray));
    };
    resolve_color_space_obj(document, raw_cs, 0)
}

fn resolve_color_space_obj(
    document: &lopdf::Document,
    raw: &lopdf::Object,
    depth: u8,
) -> Result<ResolvedColorSpace> {
    ensure!(depth < 8, "PDF ColorSpace 递归引用层级过深");
    let obj = deref_pdf_object(document, raw)?;
    match obj {
        lopdf::Object::Name(name) => match name.as_slice() {
            b"DeviceGray" | b"G" => Ok(ResolvedColorSpace::Base(BaseColorSpace::Gray)),
            b"DeviceRGB" | b"RGB" => Ok(ResolvedColorSpace::Base(BaseColorSpace::Rgb)),
            b"DeviceCMYK" | b"CMYK" => Ok(ResolvedColorSpace::Base(BaseColorSpace::Cmyk)),
            other => bail!(
                "不支持的 PDF ColorSpace 名称：{}",
                String::from_utf8_lossy(other)
            ),
        },
        lopdf::Object::Array(arr) => {
            ensure!(!arr.is_empty(), "PDF ColorSpace 数组为空");
            let kind = deref_pdf_object(document, &arr[0])?
                .as_name()
                .context("PDF ColorSpace 数组首元素不是名称")?;
            match kind {
                b"DeviceGray" | b"G" | b"CalGray" => {
                    Ok(ResolvedColorSpace::Base(BaseColorSpace::Gray))
                }
                b"DeviceRGB" | b"RGB" | b"CalRGB" => {
                    Ok(ResolvedColorSpace::Base(BaseColorSpace::Rgb))
                }
                b"DeviceCMYK" | b"CMYK" => Ok(ResolvedColorSpace::Base(BaseColorSpace::Cmyk)),
                b"ICCBased" => {
                    ensure!(arr.len() >= 2, "PDF ICCBased 缺少流参数");
                    let icc_stream = deref_pdf_object(document, &arr[1])?
                        .as_stream()
                        .context("PDF ICCBased 参数不是流对象")?;
                    if let Ok(alt) = icc_stream.dict.get(b"Alternate") {
                        if let Ok(resolved_alt) = resolve_color_space_obj(document, alt, depth + 1)
                        {
                            return Ok(resolved_alt);
                        }
                    }
                    let n = icc_stream
                        .dict
                        .get(b"N")
                        .ok()
                        .and_then(|o| deref_pdf_object(document, o).ok())
                        .and_then(|o| o.as_i64().ok())
                        .unwrap_or(3);
                    match n {
                        1 => Ok(ResolvedColorSpace::Base(BaseColorSpace::Gray)),
                        3 => Ok(ResolvedColorSpace::Base(BaseColorSpace::Rgb)),
                        4 => Ok(ResolvedColorSpace::Base(BaseColorSpace::Cmyk)),
                        _ => bail!("不支持的 PDF ICCBased 通道数：{n}"),
                    }
                }
                b"Separation" => {
                    // 单专色按 1 通道灰度解码，确保 OCR 可读
                    Ok(ResolvedColorSpace::Base(BaseColorSpace::Gray))
                }
                b"DeviceN" => {
                    let count = arr
                        .get(1)
                        .and_then(|o| deref_pdf_object(document, o).ok())
                        .and_then(|o| o.as_array().ok())
                        .map(Vec::len);
                    match count {
                        Some(1) => Ok(ResolvedColorSpace::Base(BaseColorSpace::Gray)),
                        Some(3) => Ok(ResolvedColorSpace::Base(BaseColorSpace::Rgb)),
                        Some(4) => Ok(ResolvedColorSpace::Base(BaseColorSpace::Cmyk)),
                        _ => {
                            if let Some(alt) = arr.get(2) {
                                resolve_color_space_obj(document, alt, depth + 1)
                            } else {
                                Ok(ResolvedColorSpace::Base(BaseColorSpace::Gray))
                            }
                        }
                    }
                }
                b"Indexed" | b"I" => {
                    ensure!(arr.len() >= 4, "PDF Indexed ColorSpace 参数不足");
                    let base = match resolve_color_space_obj(document, &arr[1], depth + 1)? {
                        ResolvedColorSpace::Base(b) => b,
                        ResolvedColorSpace::Indexed { base, .. } => base,
                    };
                    let hival = deref_pdf_object(document, &arr[2])?
                        .as_i64()
                        .context("PDF Indexed hival 无效")?
                        .clamp(0, 255) as usize;
                    let lookup_obj = deref_pdf_object(document, &arr[3])?;
                    let palette = match lookup_obj {
                        lopdf::Object::String(bytes, _) => bytes.clone(),
                        lopdf::Object::Stream(stream) => {
                            decompress_pdf_stream_raw(document, stream)?
                        }
                        _ => bail!("PDF Indexed lookup 不是字节串或流"),
                    };
                    Ok(ResolvedColorSpace::Indexed {
                        base,
                        hival,
                        palette,
                    })
                }
                other => bail!(
                    "不支持的 PDF ColorSpace 类型：{}",
                    String::from_utf8_lossy(other)
                ),
            }
        }
        _ => bail!("PDF ColorSpace 对象类型无效"),
    }
}

/// 完整解码单个 PDF 图像 XObject 流（含全部压缩滤镜、Predictor 2/10-15、全颜色空间与页面旋转）。
fn decode_pdf_image_stream(
    document: &lopdf::Document,
    stream: &lopdf::Stream,
    rotation: i64,
) -> Result<image::DynamicImage> {
    let (width, height) = pdf_image_dimensions(&stream.dict)?;
    let pixels = u64::from(width) * u64::from(height);
    ensure!(pixels <= 32 * 1024 * 1024, "扫描 PDF 图像像素数超出预算");

    let filters = resolve_pdf_filters(document, &stream.dict);
    let image = if matches!(filters.as_slice(), [f] if f == "DCTDecode") {
        image::load_from_memory(&stream.content).context("扫描 PDF JPEG 图像解码失败")?
    } else if filters.iter().any(|f| f == "CCITTFaxDecode") {
        let ccitt_idx = filters
            .iter()
            .position(|f| f == "CCITTFaxDecode")
            .unwrap_or(0);
        let mut data = stream.content.clone();
        for (idx, filter) in filters[..ccitt_idx].iter().enumerate() {
            let parms = resolve_decode_parms_at(document, &stream.dict, idx);
            data = apply_single_pdf_filter(&data, filter, parms, width, 1, 1)?;
        }
        let ccitt_parms = resolve_decode_parms_at(document, &stream.dict, ccitt_idx);
        decode_ccitt_pdf_image(&data, width, height, &stream.dict, ccitt_parms)?
    } else if filters.last().is_some_and(|f| f == "DCTDecode") {
        let dct_idx = filters.len() - 1;
        let mut data = stream.content.clone();
        for (idx, filter) in filters[..dct_idx].iter().enumerate() {
            let parms = resolve_decode_parms_at(document, &stream.dict, idx);
            data = apply_single_pdf_filter(&data, filter, parms, width, 1, 8)?;
        }
        image::load_from_memory(&data).context("扫描 PDF 复合 JPEG 图像解码失败")?
    } else {
        let color_space = resolve_pdf_color_space(document, &stream.dict)?;
        let bpc = stream
            .dict
            .get(b"BitsPerComponent")
            .ok()
            .and_then(|o| deref_pdf_object(document, o).ok())
            .and_then(|o| o.as_i64().ok())
            .unwrap_or(8);
        let default_colors = color_space.stream_components();
        let default_bits = usize::try_from(bpc).unwrap_or(8).clamp(1, 16);

        let mut data = stream.content.clone();
        for (idx, filter) in filters.iter().enumerate() {
            let parms = resolve_decode_parms_at(document, &stream.dict, idx);
            data =
                apply_single_pdf_filter(&data, filter, parms, width, default_colors, default_bits)?;
        }
        let invert = pdf_decode_inverted(&stream.dict);
        decode_raw_pdf_image(&data, width, height, bpc, &color_space, invert)?
    };

    Ok(apply_rotation(image, rotation))
}

/// 通用解压 PDF 辅助流（如 Indexed 调色板流），支持 Flate/LZW/ASCII85 与 Predictor。
fn decompress_pdf_stream_raw(
    document: &lopdf::Document,
    stream: &lopdf::Stream,
) -> Result<Vec<u8>> {
    let filters = resolve_pdf_filters(document, &stream.dict);
    let mut data = stream.content.clone();
    for (idx, filter) in filters.iter().enumerate() {
        let parms = resolve_decode_parms_at(document, &stream.dict, idx);
        data = apply_single_pdf_filter(&data, filter, parms, 1, 1, 8)?;
    }
    Ok(data)
}

fn decompress_flate_raw_bounded(compressed: &[u8], max_bytes: usize) -> Result<Vec<u8>> {
    use flate2::read::{DeflateDecoder, ZlibDecoder};
    if compressed.is_empty() {
        return Ok(Vec::new());
    }
    let cap = compressed.len().saturating_mul(2).min(max_bytes);
    let mut output = Vec::with_capacity(cap);
    let mut decoder = ZlibDecoder::new(compressed).take((max_bytes as u64).saturating_add(1));
    let zlib_res = decoder.read_to_end(&mut output);
    ensure!(
        output.len() <= max_bytes,
        "PDF FlateDecode 流展开大小超出预算"
    );
    if zlib_res.is_err() && output.is_empty() && compressed.len() > 2 {
        let mut raw =
            DeflateDecoder::new(&compressed[2..]).take((max_bytes as u64).saturating_add(1));
        raw.read_to_end(&mut output)
            .context("FlateDecode 流解压失败")?;
        ensure!(
            output.len() <= max_bytes,
            "PDF FlateDecode 流展开大小超出预算"
        );
    } else {
        zlib_res.context("FlateDecode 流解压失败")?;
    }
    Ok(output)
}

fn decompress_flate_raw(compressed: &[u8]) -> Result<Vec<u8>> {
    decompress_flate_raw_bounded(compressed, MAX_EXPANDED as usize)
}

/// 带硬字节上限的 PDF MSB-first LZW 解码器（兼容 `EarlyChange = 1` 与 `EarlyChange = 0`），防压缩炸弹 OOM。
fn decode_lzw_bounded(input: &[u8], early_change: bool, max_bytes: usize) -> Result<Vec<u8>> {
    #[derive(Clone, Copy)]
    struct LzwEntry {
        prev: Option<u16>,
        byte: u8,
    }

    const CLEAR_CODE: usize = 256;
    const EOD_CODE: usize = 257;
    const MAX_TABLE: usize = 4096;

    let mut table: Vec<LzwEntry> = Vec::with_capacity(MAX_TABLE);
    for b in 0..=255_u8 {
        table.push(LzwEntry {
            prev: None,
            byte: b,
        });
    }
    // 占位 256 (Clear) 与 257 (EOD)
    table.push(LzwEntry {
        prev: None,
        byte: 0,
    });
    table.push(LzwEntry {
        prev: None,
        byte: 0,
    });

    let mut out = Vec::with_capacity(input.len().saturating_mul(2).min(max_bytes));
    let mut scratch: Vec<u8> = Vec::with_capacity(256);
    let mut code_size: u32 = 9;
    let mut bit_buf: u64 = 0;
    let mut bit_count: u32 = 0;
    let mut pos: usize = 0;
    let mut prev_code: Option<u16> = None;

    let expand = |table: &[LzwEntry], code: usize, buf: &mut Vec<u8>| -> Result<()> {
        buf.clear();
        let mut cur = code;
        for _ in 0..=MAX_TABLE {
            let entry = table.get(cur).context("LZWDecode 码表索引越界")?;
            buf.push(entry.byte);
            match entry.prev {
                Some(p) => cur = usize::from(p),
                None => {
                    buf.reverse();
                    return Ok(());
                }
            }
        }
        bail!("LZWDecode 码表存在异常循环")
    };

    loop {
        while bit_count < code_size && pos < input.len() {
            bit_buf = (bit_buf << 8) | u64::from(input[pos]);
            bit_count += 8;
            pos += 1;
        }
        if bit_count < code_size {
            break;
        }
        bit_count -= code_size;
        let code = ((bit_buf >> bit_count) & ((1_u64 << code_size) - 1)) as usize;
        if code == EOD_CODE {
            break;
        }
        if code == CLEAR_CODE {
            table.truncate(258);
            code_size = 9;
            prev_code = None;
            continue;
        }
        if code < table.len() {
            expand(&table, code, &mut scratch)?;
        } else if code == table.len() {
            let prev = prev_code.context("LZWDecode 首码非法")?;
            expand(&table, usize::from(prev), &mut scratch)?;
            let first = *scratch.first().context("LZWDecode 空条目")?;
            scratch.push(first);
        } else {
            bail!("LZWDecode 遇到越界码字：{code}");
        }
        ensure!(
            out.len().saturating_add(scratch.len()) <= max_bytes,
            "PDF LZWDecode 流展开大小超出预算"
        );
        out.extend_from_slice(&scratch);
        if let Some(prev) = prev_code {
            if table.len() < MAX_TABLE {
                table.push(LzwEntry {
                    prev: Some(prev),
                    byte: scratch[0],
                });
            }
            let threshold = if early_change {
                (1_usize << code_size) - 1
            } else {
                1_usize << code_size
            };
            if table.len() == threshold && code_size < 12 {
                code_size += 1;
            }
        }
        prev_code = Some(code as u16);
    }
    Ok(out)
}

/// 带硬字节上限的 PDF ASCII85 解码器，防止 `'z'` 零块扩展引发压缩炸弹 OOM。
fn decode_ascii85_bounded(input: &[u8], max_bytes: usize) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len().min(max_bytes));
    let mut group = [0_u8; 5];
    let mut count = 0_usize;
    let mut i = 0_usize;
    while i < input.len() {
        let b = input[i];
        i += 1;
        if matches!(b, b' ' | b'\t' | b'\r' | b'\n' | 0x0C | 0x00) {
            continue;
        }
        if b == b'~' {
            break;
        }
        if b == b'z' {
            ensure!(count == 0, "ASCII85Decode 遇到非法组内 z 标记");
            ensure!(
                out.len().saturating_add(4) <= max_bytes,
                "PDF ASCII85Decode 流展开大小超出预算"
            );
            out.extend_from_slice(&[0, 0, 0, 0]);
            continue;
        }
        ensure!((b'!'..=b'u').contains(&b), "ASCII85Decode 包含非法字符");
        group[count] = b - b'!';
        count += 1;
        if count == 5 {
            let mut val: u64 = 0;
            for &d in &group {
                val = val * 85 + u64::from(d);
            }
            ensure!(val <= u64::from(u32::MAX), "ASCII85Decode 数值溢出");
            ensure!(
                out.len().saturating_add(4) <= max_bytes,
                "PDF ASCII85Decode 流展开大小超出预算"
            );
            out.extend_from_slice(&(val as u32).to_be_bytes());
            count = 0;
        }
    }
    if count > 0 {
        ensure!(count >= 2, "ASCII85Decode 尾部长度无效");
        for slot in group.iter_mut().skip(count) {
            *slot = 84;
        }
        let mut val: u64 = 0;
        for &d in &group {
            val = val * 85 + u64::from(d);
        }
        ensure!(val <= u64::from(u32::MAX), "ASCII85Decode 尾部数值溢出");
        let emit = count - 1;
        ensure!(
            out.len().saturating_add(emit) <= max_bytes,
            "PDF ASCII85Decode 流展开大小超出预算"
        );
        let bytes = (val as u32).to_be_bytes();
        out.extend_from_slice(&bytes[..emit]);
    }
    Ok(out)
}

fn apply_single_pdf_filter(
    input: &[u8],
    filter: &str,
    parms: Option<&lopdf::Dictionary>,
    default_columns: u32,
    default_colors: usize,
    default_bits: usize,
) -> Result<Vec<u8>> {
    let max_expanded = MAX_EXPANDED as usize;
    let decoded = match filter {
        "FlateDecode" | "Fl" => decompress_flate_raw(input)?,
        "LZWDecode" | "LZW" => {
            let early_change = parms
                .and_then(|p| p.get(b"EarlyChange").ok())
                .and_then(|o| o.as_i64().ok())
                != Some(0);
            decode_lzw_bounded(input, early_change, max_expanded)?
        }
        "ASCII85Decode" | "A85" => decode_ascii85_bounded(input, max_expanded)?,
        "ASCIIHexDecode" | "AHx" => decode_ascii_hex(input),
        "RunLengthDecode" | "RL" => decode_run_length_bounded(input, max_expanded)?,
        other => bail!("不支持的 PDF 图像压缩滤镜：{other}"),
    };

    let Some(p) = parms else {
        return Ok(decoded);
    };
    let predictor = p
        .get(b"Predictor")
        .ok()
        .and_then(|o| o.as_i64().ok())
        .unwrap_or(1);
    if predictor <= 1 {
        return Ok(decoded);
    }
    let columns = p
        .get(b"Columns")
        .ok()
        .and_then(|o| o.as_i64().ok())
        .and_then(|v| usize::try_from(v).ok())
        .filter(|&v| v > 0)
        .unwrap_or(default_columns as usize);
    let colors = p
        .get(b"Colors")
        .ok()
        .and_then(|o| o.as_i64().ok())
        .and_then(|v| usize::try_from(v).ok())
        .filter(|&v| v > 0)
        .unwrap_or(default_colors);
    let bits = p
        .get(b"BitsPerComponent")
        .ok()
        .and_then(|o| o.as_i64().ok())
        .and_then(|v| usize::try_from(v).ok())
        .filter(|&v| matches!(v, 1 | 2 | 4 | 8 | 16))
        .unwrap_or(default_bits);

    match predictor {
        2 => unfilter_tiff_predictor2(&decoded, columns, colors, bits),
        10..=15 => unfilter_png_predictor(&decoded, columns, colors, bits),
        _ => bail!("不支持的 PDF Predictor 值：{predictor}"),
    }
}

fn decode_ascii_hex(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len() / 2);
    let mut hi: Option<u8> = None;
    for &b in input {
        if b == b'>' {
            break;
        }
        if let Some(nib) = hex_nibble(b) {
            if let Some(h) = hi.take() {
                out.push((h << 4) | nib);
            } else {
                hi = Some(nib);
            }
        }
    }
    if let Some(h) = hi {
        out.push(h << 4);
    }
    out
}

fn decode_run_length_bounded(input: &[u8], max_bytes: usize) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len().min(max_bytes));
    let mut i = 0;
    while i < input.len() {
        let len = input[i];
        i += 1;
        if len == 128 {
            break;
        } else if len < 128 {
            let count = usize::from(len) + 1;
            let end = (i + count).min(input.len());
            let chunk = &input[i..end];
            ensure!(
                out.len().saturating_add(chunk.len()) <= max_bytes,
                "PDF RunLengthDecode 流展开大小超出预算"
            );
            out.extend_from_slice(chunk);
            i = end;
        } else if i < input.len() {
            let count = 257 - usize::from(len);
            let val = input[i];
            i += 1;
            ensure!(
                out.len().saturating_add(count) <= max_bytes,
                "PDF RunLengthDecode 流展开大小超出预算"
            );
            out.resize(out.len() + count, val);
        }
    }
    Ok(out)
}

/// TIFF Predictor 2（水平差分）反滤波，支持 1/2/4/8/16 bits。
fn unfilter_tiff_predictor2(
    data: &[u8],
    columns: usize,
    colors: usize,
    bits: usize,
) -> Result<Vec<u8>> {
    let row_bytes = columns
        .checked_mul(colors)
        .and_then(|v| v.checked_mul(bits))
        .context("PDF TIFF Predictor 行尺寸溢出")?
        .div_ceil(8);
    ensure!(row_bytes > 0, "PDF TIFF Predictor 行宽度无效");
    let mut out = data.to_vec();
    match bits {
        8 => {
            for row in out.chunks_exact_mut(row_bytes) {
                for i in colors..row_bytes {
                    row[i] = row[i].wrapping_add(row[i - colors]);
                }
            }
        }
        16 => {
            let stride = colors * 2;
            for row in out.chunks_exact_mut(row_bytes) {
                let mut i = stride;
                while i + 1 < row_bytes {
                    let prev = u16::from_be_bytes([row[i - stride], row[i - stride + 1]]);
                    let cur = u16::from_be_bytes([row[i], row[i + 1]]);
                    let sum = cur.wrapping_add(prev).to_be_bytes();
                    row[i] = sum[0];
                    row[i + 1] = sum[1];
                    i += 2;
                }
            }
        }
        1 | 2 | 4 => {
            let mask = (1_u8 << bits) - 1;
            let samples_per_row = columns * colors;
            let mut unpacked = vec![0_u8; samples_per_row];
            for row in out.chunks_exact_mut(row_bytes) {
                unpack_row_samples(row, bits, &mut unpacked);
                for i in colors..samples_per_row {
                    unpacked[i] = unpacked[i].wrapping_add(unpacked[i - colors]) & mask;
                }
                row.fill(0);
                pack_row_samples(&unpacked, bits, row);
            }
        }
        _ => bail!("PDF TIFF Predictor 2 不支持的位深：{bits}"),
    }
    Ok(out)
}

/// PNG Predictor 10–15（None / Sub / Up / Average / Paeth）反滤波。
fn unfilter_png_predictor(
    data: &[u8],
    columns: usize,
    colors: usize,
    bits: usize,
) -> Result<Vec<u8>> {
    let row_bytes = columns
        .checked_mul(colors)
        .and_then(|v| v.checked_mul(bits))
        .context("PDF PNG Predictor 行尺寸溢出")?
        .div_ceil(8);
    ensure!(row_bytes > 0, "PDF PNG Predictor 行宽度无效");
    let bpp = (colors * bits).div_ceil(8).max(1);
    let stride = row_bytes + 1;
    let rows = data.len() / stride;
    ensure!(rows > 0, "PDF PNG Predictor 数据不足一行");
    let total_out = rows
        .checked_mul(row_bytes)
        .context("PDF PNG Predictor 输出尺寸溢出")?;
    ensure!(
        total_out <= MAX_EXPANDED as usize,
        "PDF PNG Predictor 输出大小超出预算"
    );

    let mut out = Vec::with_capacity(total_out);
    let mut prev = vec![0_u8; row_bytes];
    let mut curr = vec![0_u8; row_bytes];

    for r in 0..rows {
        let src = &data[r * stride..(r + 1) * stride];
        let filter_type = src[0];
        let raw = &src[1..];
        match filter_type {
            0 => curr.copy_from_slice(raw),
            1 => {
                for i in 0..row_bytes {
                    let left = if i >= bpp { curr[i - bpp] } else { 0 };
                    curr[i] = raw[i].wrapping_add(left);
                }
            }
            2 => {
                for i in 0..row_bytes {
                    curr[i] = raw[i].wrapping_add(prev[i]);
                }
            }
            3 => {
                for i in 0..row_bytes {
                    let left = if i >= bpp {
                        u16::from(curr[i - bpp])
                    } else {
                        0
                    };
                    let up = u16::from(prev[i]);
                    curr[i] = raw[i].wrapping_add(((left + up) / 2) as u8);
                }
            }
            4 => {
                for i in 0..row_bytes {
                    let a = if i >= bpp { curr[i - bpp] } else { 0 };
                    let b = prev[i];
                    let c = if i >= bpp { prev[i - bpp] } else { 0 };
                    curr[i] = raw[i].wrapping_add(paeth_predictor(a, b, c));
                }
            }
            other => bail!("不支持的 PDF PNG 滤波类型：{other}"),
        }
        out.extend_from_slice(&curr);
        prev.copy_from_slice(&curr);
    }
    Ok(out)
}

fn paeth_predictor(a: u8, b: u8, c: u8) -> u8 {
    let a = i32::from(a);
    let b = i32::from(b);
    let c = i32::from(c);
    let p = a + b - c;
    let pa = (p - a).abs();
    let pb = (p - b).abs();
    let pc = (p - c).abs();
    if pa <= pb && pa <= pc {
        a as u8
    } else if pb <= pc {
        b as u8
    } else {
        c as u8
    }
}

fn unpack_row_samples(row: &[u8], bits: usize, out: &mut [u8]) {
    let mask = (1_u16 << bits) - 1;
    let per_byte = 8 / bits;
    for (idx, dst) in out.iter_mut().enumerate() {
        let byte = row[idx / per_byte];
        let shift = 8 - bits - (idx % per_byte) * bits;
        *dst = ((u16::from(byte) >> shift) & mask) as u8;
    }
}

fn pack_row_samples(samples: &[u8], bits: usize, row: &mut [u8]) {
    let mask = (1_u8 << bits) - 1;
    let per_byte = 8 / bits;
    for (idx, &sample) in samples.iter().enumerate() {
        let shift = 8 - bits - (idx % per_byte) * bits;
        row[idx / per_byte] |= (sample & mask) << shift;
    }
}

fn pdf_decode_inverted(dict: &lopdf::Dictionary) -> bool {
    if let Ok(lopdf::Object::Array(arr)) = dict.get(b"Decode") {
        if arr.len() >= 2 {
            let first = match &arr[0] {
                lopdf::Object::Integer(v) => *v as f64,
                lopdf::Object::Real(v) => f64::from(*v),
                _ => return false,
            };
            let second = match &arr[1] {
                lopdf::Object::Integer(v) => *v as f64,
                lopdf::Object::Real(v) => f64::from(*v),
                _ => return false,
            };
            return first > second;
        }
    }
    false
}

/// 解码 PDF `CCITTFaxDecode` 黑白传真/扫描件为 8-bit 灰度图供 OCR 识别。
fn decode_ccitt_pdf_image(
    data: &[u8],
    width: u32,
    height: u32,
    dict: &lopdf::Dictionary,
    parms: Option<&lopdf::Dictionary>,
) -> Result<image::DynamicImage> {
    let k = parms
        .and_then(|d| d.get(b"K").ok())
        .and_then(|o| o.as_i64().ok())
        .unwrap_or(0);
    let cols = parms
        .and_then(|d| d.get(b"Columns").ok())
        .and_then(|o| o.as_i64().ok())
        .and_then(|v| u32::try_from(v).ok())
        .filter(|&v| v > 0)
        .unwrap_or(width);
    let rows = parms
        .and_then(|d| d.get(b"Rows").ok())
        .and_then(|o| o.as_i64().ok())
        .and_then(|v| u32::try_from(v).ok())
        .filter(|&v| v > 0)
        .unwrap_or(height);
    let black_is_1 = parms
        .and_then(|d| d.get(b"BlackIs1").ok())
        .and_then(|o| o.as_bool().ok())
        .unwrap_or(false);
    let invert = black_is_1 ^ pdf_decode_inverted(dict);

    decode_ccitt_to_gray(data, cols, rows, k, invert)
}

fn decode_ccitt_to_gray(
    data: &[u8],
    width: u32,
    height: u32,
    k: i64,
    invert: bool,
) -> Result<image::DynamicImage> {
    let w16 = u16::try_from(width).context("CCITT 扫描图宽度超出 65535")?;
    let h16 = u16::try_from(height).context("CCITT 扫描图高度超出 65535")?;
    let mut pixels = Vec::with_capacity((width as usize) * (height as usize));
    let mut push_line = |transitions: &[u16]| {
        if pixels.len() >= (width as usize) * (height as usize) {
            return;
        }
        for color in fax::decoder::pels(transitions, w16) {
            let is_white = matches!(color, fax::Color::White);
            let luma = if is_white ^ invert { 255_u8 } else { 0_u8 };
            pixels.push(luma);
        }
    };

    let ok = if k < 0 {
        fax::decoder::decode_g4(data.iter().copied(), w16, Some(h16), &mut push_line).is_some()
    } else {
        fax::decoder::decode_g3(data.iter().copied(), &mut push_line).is_some()
    };
    ensure!(ok || !pixels.is_empty(), "CCITT 扫描图像解码失败");
    let expected = (width as usize) * (height as usize);
    pixels.resize(expected, 255);
    let gray = image::GrayImage::from_raw(width, height, pixels).context("CCITT 灰度像素无效")?;
    Ok(image::DynamicImage::ImageLuma8(gray))
}

fn cmyk_to_rgb(c: u8, m: u8, y: u8, k: u8) -> [u8; 3] {
    let inv_k = 255 - u16::from(k);
    [
        (((255 - u16::from(c)) * inv_k) / 255) as u8,
        (((255 - u16::from(m)) * inv_k) / 255) as u8,
        (((255 - u16::from(y)) * inv_k) / 255) as u8,
    ]
}

/// 解包单通道（Gray 或 Indexed 索引）像素，支持 1 / 2 / 4 / 8 / 16 bpc。
fn unpack_single_channel_samples(
    bytes: &[u8],
    width: u32,
    height: u32,
    bits: usize,
) -> Result<Vec<u8>> {
    let w = width as usize;
    let h = height as usize;
    let pixels = w * h;
    match bits {
        1 | 2 | 4 => {
            let row_bytes = (w * bits).div_ceil(8);
            ensure!(
                bytes.len() >= row_bytes * h,
                "{bits}-bit 单通道 PDF 图像字节不足"
            );
            let mut out = vec![0_u8; pixels];
            for y in 0..h {
                let src = &bytes[y * row_bytes..(y + 1) * row_bytes];
                let dst = &mut out[y * w..(y + 1) * w];
                unpack_row_samples(src, bits, dst);
            }
            Ok(out)
        }
        8 => {
            ensure!(bytes.len() >= pixels, "8-bit 单通道 PDF 图像字节不足");
            Ok(bytes[..pixels].to_vec())
        }
        16 => {
            ensure!(bytes.len() >= pixels * 2, "16-bit 单通道 PDF 图像字节不足");
            Ok(bytes[..pixels * 2]
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| pair[0])
                .collect())
        }
        _ => bail!("不支持的 PDF 单通道位深：{bits}"),
    }
}

/// 将解压缩并反滤波后的 PDF 原始图像像素（Gray / RGB / CMYK / Indexed，1/2/4/8/16 bpc）转为 `DynamicImage`。
fn decode_raw_pdf_image(
    bytes: &[u8],
    width: u32,
    height: u32,
    bits_per_component: i64,
    color_space: &ResolvedColorSpace,
    invert_decode: bool,
) -> Result<image::DynamicImage> {
    let bits = usize::try_from(bits_per_component).context("PDF 图像位深无效")?;
    let pixels = (width as usize) * (height as usize);

    match color_space {
        ResolvedColorSpace::Base(BaseColorSpace::Gray) => {
            let mut raw = unpack_single_channel_samples(bytes, width, height, bits)?;
            let scale = match bits {
                1 => 255_u8,
                2 => 85_u8,
                4 => 17_u8,
                8 | 16 => 1_u8,
                _ => bail!("不支持的 PDF 灰度图像位深：{bits}"),
            };
            for v in &mut raw {
                let mut luma = v.saturating_mul(scale);
                if invert_decode {
                    luma = 255 - luma;
                }
                *v = luma;
            }
            let gray =
                image::GrayImage::from_raw(width, height, raw).context("扫描 PDF 灰度像素无效")?;
            Ok(image::DynamicImage::ImageLuma8(gray))
        }
        ResolvedColorSpace::Base(BaseColorSpace::Rgb) => match bits {
            8 => {
                let expected = pixels * 3;
                ensure!(bytes.len() >= expected, "8-bit RGB PDF 图像字节不足");
                let mut raw = bytes[..expected].to_vec();
                if invert_decode {
                    for b in &mut raw {
                        *b = 255 - *b;
                    }
                }
                let rgb = image::RgbImage::from_raw(width, height, raw)
                    .context("扫描 PDF RGB 像素无效")?;
                Ok(image::DynamicImage::ImageRgb8(rgb))
            }
            16 => {
                let expected = pixels * 6;
                ensure!(bytes.len() >= expected, "16-bit RGB PDF 图像字节不足");
                let mut raw = Vec::with_capacity(pixels * 3);
                for pair in bytes[..expected].as_chunks::<2>().0 {
                    let val = if invert_decode {
                        255 - pair[0]
                    } else {
                        pair[0]
                    };
                    raw.push(val);
                }
                let rgb = image::RgbImage::from_raw(width, height, raw)
                    .context("扫描 PDF 16-bit RGB 像素无效")?;
                Ok(image::DynamicImage::ImageRgb8(rgb))
            }
            _ => bail!("不支持的 PDF RGB 图像位深：{bits}"),
        },
        ResolvedColorSpace::Base(BaseColorSpace::Cmyk) => match bits {
            8 => {
                let expected = pixels * 4;
                ensure!(bytes.len() >= expected, "8-bit CMYK PDF 图像字节不足");
                let mut rgb = Vec::with_capacity(pixels * 3);
                for cmyk in bytes[..expected].as_chunks::<4>().0 {
                    let (c, m, y, k) = if invert_decode {
                        (255 - cmyk[0], 255 - cmyk[1], 255 - cmyk[2], 255 - cmyk[3])
                    } else {
                        (cmyk[0], cmyk[1], cmyk[2], cmyk[3])
                    };
                    rgb.extend_from_slice(&cmyk_to_rgb(c, m, y, k));
                }
                let img = image::RgbImage::from_raw(width, height, rgb)
                    .context("扫描 PDF CMYK 转换 RGB 无效")?;
                Ok(image::DynamicImage::ImageRgb8(img))
            }
            16 => {
                let expected = pixels * 8;
                ensure!(bytes.len() >= expected, "16-bit CMYK PDF 图像字节不足");
                let mut rgb = Vec::with_capacity(pixels * 3);
                for quad in bytes[..expected].as_chunks::<8>().0 {
                    let (c, m, y, k) = if invert_decode {
                        (255 - quad[0], 255 - quad[2], 255 - quad[4], 255 - quad[6])
                    } else {
                        (quad[0], quad[2], quad[4], quad[6])
                    };
                    rgb.extend_from_slice(&cmyk_to_rgb(c, m, y, k));
                }
                let img = image::RgbImage::from_raw(width, height, rgb)
                    .context("扫描 PDF 16-bit CMYK 转换 RGB 无效")?;
                Ok(image::DynamicImage::ImageRgb8(img))
            }
            _ => bail!("不支持的 PDF CMYK 图像位深：{bits}"),
        },
        ResolvedColorSpace::Indexed {
            base,
            hival,
            palette,
        } => {
            ensure!(
                matches!(bits, 1 | 2 | 4 | 8),
                "不支持的 PDF Indexed 图像位深：{bits}"
            );
            let indices = unpack_single_channel_samples(bytes, width, height, bits)?;
            let comp = base.components();
            ensure!(palette.len() >= comp, "PDF Indexed 调色板字节长度不足");
            let max_entry = (palette.len() / comp).saturating_sub(1).min(*hival);
            match base {
                BaseColorSpace::Gray => {
                    let mut out = Vec::with_capacity(pixels);
                    for idx in indices {
                        let entry = usize::from(idx).min(max_entry);
                        out.push(palette[entry]);
                    }
                    let gray = image::GrayImage::from_raw(width, height, out)
                        .context("扫描 PDF Indexed Gray 像素无效")?;
                    Ok(image::DynamicImage::ImageLuma8(gray))
                }
                BaseColorSpace::Rgb => {
                    let mut out = Vec::with_capacity(pixels * 3);
                    for idx in indices {
                        let entry = usize::from(idx).min(max_entry) * 3;
                        out.extend_from_slice(&palette[entry..entry + 3]);
                    }
                    let rgb = image::RgbImage::from_raw(width, height, out)
                        .context("扫描 PDF Indexed RGB 像素无效")?;
                    Ok(image::DynamicImage::ImageRgb8(rgb))
                }
                BaseColorSpace::Cmyk => {
                    let mut out = Vec::with_capacity(pixels * 3);
                    for idx in indices {
                        let entry = usize::from(idx).min(max_entry) * 4;
                        out.extend_from_slice(&cmyk_to_rgb(
                            palette[entry],
                            palette[entry + 1],
                            palette[entry + 2],
                            palette[entry + 3],
                        ));
                    }
                    let rgb = image::RgbImage::from_raw(width, height, out)
                        .context("扫描 PDF Indexed CMYK 像素无效")?;
                    Ok(image::DynamicImage::ImageRgb8(rgb))
                }
            }
        }
    }
}

fn check_archive(bytes: &[u8]) -> Result<ZipArchive<Cursor<&[u8]>>> {
    let mut archive = ZipArchive::new(Cursor::new(bytes))?;
    ensure!(
        archive.len() <= MAX_ARCHIVE_ENTRIES,
        "压缩文档文件数超出预算"
    );
    let mut expanded = 0_u64;
    for index in 0..archive.len() {
        let entry = archive.by_index_raw(index)?;
        expanded = expanded
            .checked_add(entry.size())
            .context("压缩文档展开大小溢出")?;
        ensure!(expanded <= MAX_EXPANDED, "压缩文档展开大小超出预算");
    }
    Ok(archive)
}

fn member(
    archive: &mut ZipArchive<Cursor<&[u8]>>,
    path: &str,
    budget: &mut u64,
) -> Result<Vec<u8>> {
    let entry = archive.by_name(path)?;
    let mut bytes = Vec::new();
    entry.take(*budget + 1).read_to_end(&mut bytes)?;
    *budget = budget
        .checked_sub(bytes.len() as u64)
        .context("压缩文档展开大小超出预算")?;
    Ok(bytes)
}

fn office(extension: &str, bytes: &[u8], result: &mut Segments) -> Result<()> {
    if matches!(extension, "docx" | "pptx") {
        reject_if_encrypted_ooxml(bytes, extension)?;
    }
    let mut archive = check_archive(bytes)?;
    let mut budget = MAX_EXPANDED;
    match extension {
        "docx" => {
            extract_docx_parts(&mut archive, &mut budget, result)?;
        }
        "pptx" => {
            let presentation =
                member_case_insensitive(&mut archive, "ppt/presentation.xml", &mut budget)?;
            let rels = member_case_insensitive(
                &mut archive,
                "ppt/_rels/presentation.xml.rels",
                &mut budget,
            )?;
            let slides = slide_targets(&presentation, &rels)?;
            let mut seen_notes: Vec<String> = Vec::new();
            let slide_count = slides.len();
            for (index, path) in slides.into_iter().enumerate() {
                let bytes = member_case_insensitive(&mut archive, &path, &mut budget)?;
                let mut lines: Vec<String> = xml_paragraphs(&bytes, false, false)?
                    .into_iter()
                    .map(|(_, text)| text)
                    .collect();
                // 同步抽取该页关联的演讲者备注（ppt/notesSlides/*.xml）
                let notes =
                    extract_pptx_slide_notes(&mut archive, &path, &mut budget, &mut seen_notes)?;
                lines.extend(notes);
                let text = lines.join("\n");
                result.add(
                    &text,
                    Location::Slide {
                        number: index as u32 + 1,
                    },
                )?;
            }
            // 兜底补采未在 slide*.xml.rels 中显式挂载的独立 ppt/notesSlides/*.xml 备注部件
            let mut orphan_notes = Vec::new();
            for i in 0..archive.len().min(MAX_ARCHIVE_ENTRIES) {
                if let Ok(raw) = archive.by_index_raw(i) {
                    if let Ok(name) = raw.name() {
                        let norm = name.replace('\\', "/");
                        let lower = norm.to_ascii_lowercase();
                        if lower.starts_with("ppt/notesslides/")
                            && lower.ends_with(".xml")
                            && !lower.contains("/_rels/")
                            && !seen_notes.iter().any(|s| s.eq_ignore_ascii_case(&norm))
                        {
                            orphan_notes.push(norm);
                        }
                    }
                }
            }
            orphan_notes.sort();
            for (idx, notes_path) in orphan_notes.into_iter().enumerate() {
                if let Ok(notes_bytes) =
                    member_case_insensitive(&mut archive, &notes_path, &mut budget)
                {
                    let lines: Vec<String> = xml_paragraphs(&notes_bytes, false, false)?
                        .into_iter()
                        .map(|(_, text)| text.trim().to_owned())
                        .filter(|t| !t.is_empty())
                        .collect();
                    if !lines.is_empty() {
                        let slide_no = (idx + 1).min(slide_count.max(1)) as u32;
                        result.add(&lines.join("\n"), Location::Slide { number: slide_no })?;
                    }
                }
            }
        }
        "odt" | "odp" => {
            let bytes = member(&mut archive, "content.xml", &mut budget)?;
            let slides = extension == "odp";
            for (number, text) in xml_paragraphs(&bytes, true, slides)? {
                let location = if slides {
                    Location::Slide { number }
                } else {
                    Location::Paragraph { number }
                };
                result.add(&text, location)?;
            }
        }
        _ => unreachable!(),
    }
    Ok(())
}

/// 抽取 DOCX 正文及全部辅助部件（页眉、页脚、脚注、尾注、批注），保持 XML 实体与预算防护。
fn extract_docx_parts(
    archive: &mut ZipArchive<Cursor<&[u8]>>,
    budget: &mut u64,
    result: &mut Segments,
) -> Result<()> {
    let doc_bytes = member(archive, "word/document.xml", budget)?;
    for (number, text) in xml_paragraphs(&doc_bytes, false, false)? {
        result.add(&text, Location::Paragraph { number })?;
    }

    let mut headers: Vec<(String, String)> = Vec::new();
    let mut footers: Vec<(String, String)> = Vec::new();
    let mut footnotes: Option<String> = None;
    let mut endnotes: Option<String> = None;
    let mut comments: Option<String> = None;

    for index in 0..archive.len() {
        let Ok(raw) = archive.by_index_raw(index) else {
            continue;
        };
        if raw.is_dir() {
            continue;
        }
        let Ok(raw_name) = raw.name() else {
            continue;
        };
        let zip_path = raw_name.into_owned();
        if zip_path.contains("..") || zip_path.starts_with('/') || zip_path.starts_with('\\') {
            continue;
        }
        let normalized = zip_path.replace('\\', "/");
        let Some((dir, file_name)) = normalized.split_once('/') else {
            continue;
        };
        if !dir.eq_ignore_ascii_case("word") || file_name.is_empty() || file_name.contains('/') {
            continue;
        }
        let lower = file_name.to_ascii_lowercase();
        if lower.starts_with("header") && lower.ends_with(".xml") {
            headers.push((file_name.to_owned(), zip_path));
        } else if lower.starts_with("footer") && lower.ends_with(".xml") {
            footers.push((file_name.to_owned(), zip_path));
        } else if lower == "footnotes.xml" && footnotes.is_none() {
            footnotes = Some(zip_path);
        } else if lower == "endnotes.xml" && endnotes.is_none() {
            endnotes = Some(zip_path);
        } else if lower == "comments.xml" && comments.is_none() {
            comments = Some(zip_path);
        }
    }

    headers.sort_by(|a, b| {
        a.0.to_ascii_lowercase()
            .cmp(&b.0.to_ascii_lowercase())
            .then_with(|| a.0.cmp(&b.0))
    });
    footers.sort_by(|a, b| {
        a.0.to_ascii_lowercase()
            .cmp(&b.0.to_ascii_lowercase())
            .then_with(|| a.0.cmp(&b.0))
    });

    let mut auxiliary_parts: Vec<(String, String)> =
        Vec::with_capacity(headers.len() + footers.len() + 3);
    for (name, zip_path) in headers {
        auxiliary_parts.push((format!("页眉({name})"), zip_path));
    }
    for (name, zip_path) in footers {
        auxiliary_parts.push((format!("页脚({name})"), zip_path));
    }
    if let Some(zip_path) = footnotes {
        auxiliary_parts.push(("脚注".to_owned(), zip_path));
    }
    if let Some(zip_path) = endnotes {
        auxiliary_parts.push(("尾注".to_owned(), zip_path));
    }
    if let Some(zip_path) = comments {
        auxiliary_parts.push(("批注".to_owned(), zip_path));
    }

    for (label, zip_path) in auxiliary_parts {
        let part_bytes = member(archive, &zip_path, budget)?;
        if part_bytes.is_empty() {
            continue;
        }
        for (number, text) in xml_paragraphs(&part_bytes, false, false)? {
            result.add(
                &text,
                Location::ArchiveEntry {
                    entry: label.clone(),
                    inner: Box::new(Location::Paragraph { number }),
                },
            )?;
        }
    }
    Ok(())
}

fn entity(reference: &quick_xml::events::BytesRef<'_>) -> Result<char> {
    if let Some(value) = reference.resolve_char_ref()? {
        return Ok(value);
    }
    let name: &[u8] = reference.as_ref();
    match name {
        b"amp" => Ok('&'),
        b"lt" => Ok('<'),
        b"gt" => Ok('>'),
        b"quot" => Ok('"'),
        b"apos" => Ok('\''),
        _ => bail!("文档使用了不支持的 XML 实体"),
    }
}

fn xml_paragraphs(bytes: &[u8], odf: bool, slides: bool) -> Result<Vec<(u32, String)>> {
    let mut reader = Reader::from_reader(bytes);
    let mut text = String::new();
    let mut parts = Vec::new();
    let mut paragraph = None;
    let mut text_run = None;
    let mut depth = 0;
    let mut total = 0;
    let mut paragraph_number = 0;
    let mut slide_number = 0;
    let mut slide = None;
    // 跳过 OOXML <mc:Fallback> 兼容回退子树，避免图形文本框被重复抽取两遍。
    let mut skip_fallback_depth: Option<usize> = None;
    loop {
        let capture =
            skip_fallback_depth.is_none() && paragraph.is_some() && (odf || text_run.is_some());
        match reader.read_event()? {
            Event::Start(tag) => {
                depth += 1;
                ensure!(depth <= 128, "文档 XML 嵌套过深");
                if skip_fallback_depth.is_some() {
                    continue;
                }
                if !odf && tag.local_name().as_ref() == b"Fallback" {
                    skip_fallback_depth = Some(depth);
                    continue;
                }
                let in_scope = !slides || slide.is_some();
                match tag.local_name().as_ref() {
                    b"page" if slides && slide.is_none() => {
                        slide_number += 1;
                        slide = Some(depth);
                    }
                    b"p" if in_scope && paragraph.is_none() => paragraph = Some(depth),
                    b"h" if in_scope && odf && paragraph.is_none() => paragraph = Some(depth),
                    b"t" if paragraph.is_some() && !odf => text_run = Some(depth),
                    _ => {}
                }
            }
            Event::Empty(_) if skip_fallback_depth.is_some() => {}
            Event::Empty(tag)
                if slides && slide.is_none() && tag.local_name().as_ref() == b"page" =>
            {
                slide_number += 1;
            }
            Event::Empty(tag)
                if (!slides || slide.is_some())
                    && paragraph.is_none()
                    && (tag.local_name().as_ref() == b"p"
                        || (odf && tag.local_name().as_ref() == b"h")) =>
            {
                paragraph_number += 1;
            }
            Event::Empty(tag) if paragraph.is_some() => match tag.local_name().as_ref() {
                b"tab" => text.push('\t'),
                b"br" | b"line-break" => text.push('\n'),
                b"s" if odf => {
                    let count = tag
                        .attributes()
                        .filter_map(std::result::Result::ok)
                        .find(|a| a.key.local_name().as_ref() == b"c")
                        .map(|a| {
                            a.decoded_and_normalized_value(
                                XmlVersion::Implicit1_0,
                                reader.decoder(),
                            )?
                            .parse::<usize>()
                            .context("非法 ODF 空格计数")
                        })
                        .transpose()?
                        .unwrap_or(1);
                    ensure!(
                        count <= MAX_TEXT.saturating_sub(total + text.len()),
                        "ODF 空格计数超出预算"
                    );
                    text.extend(std::iter::repeat_n(' ', count));
                }
                _ => {}
            },
            Event::End(_) => {
                if let Some(fallback_depth) = skip_fallback_depth {
                    if fallback_depth == depth {
                        skip_fallback_depth = None;
                    }
                    depth -= 1;
                    continue;
                }
                if paragraph == Some(depth) {
                    total += text.len();
                    paragraph_number += 1;
                    if !text.trim().is_empty() {
                        let number = if slides {
                            slide_number
                        } else {
                            paragraph_number
                        };
                        parts.push((number, std::mem::take(&mut text)));
                    } else {
                        text.clear();
                    }
                    paragraph = None;
                }
                if text_run == Some(depth) {
                    text_run = None;
                }
                if slide == Some(depth) {
                    slide = None;
                }
                depth -= 1;
            }
            Event::Text(value) if capture => text.push_str(&value.xml10_content()?),
            Event::CData(value) if capture => text.push_str(&value.decode()?),
            Event::GeneralRef(value) if capture => text.push(entity(&value)?),
            Event::DocType(_) => bail!("正文 XML 禁止文档类型和自定义实体"),
            Event::Eof => {
                ensure!(depth == 0, "正文 XML 未完整结束");
                break;
            }
            _ => {}
        }
        ensure!(
            total + text.len() <= MAX_TEXT && parts.len() <= MAX_SEGMENTS,
            "文档正文超出抽取预算"
        );
    }
    Ok(parts)
}

/// 安全解析 OOXML 关系目标路径（支持 `./`、`\`、合法 `..` 上溯，禁止越出归档根目录）。
fn resolve_ooxml_target(base_dir: &str, target: &str) -> Result<String> {
    let cleaned = target.trim().replace('\\', "/");
    ensure!(!cleaned.is_empty(), "OOXML 关系目标路径为空");
    let mut parts: Vec<&str> = Vec::new();
    let source = if let Some(abs) = cleaned.strip_prefix('/') {
        abs
    } else {
        if !base_dir.is_empty() {
            for seg in base_dir.split('/').filter(|s| !s.is_empty()) {
                parts.push(seg);
            }
        }
        cleaned.as_str()
    };
    for seg in source.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                ensure!(parts.pop().is_some(), "OOXML 关系目标路径非法越出根目录");
            }
            other => parts.push(other),
        }
    }
    ensure!(!parts.is_empty(), "OOXML 关系目标路径为空");
    Ok(parts.join("/"))
}

/// 校验规范化后的 OOXML 部件路径严格位于指定目录内，且文件名为安全 XML 名称（兼容 `-`/`.`/`_`）。
fn validate_ooxml_part_in_dir(resolved: &str, expected_dir: &str) -> Option<String> {
    let prefix = resolved.get(..expected_dir.len())?;
    let name = resolved.get(expected_dir.len()..)?;
    if !prefix.eq_ignore_ascii_case(expected_dir) || name.contains('/') {
        return None;
    }
    let stem_len = name.len().checked_sub(4)?;
    let ext = name.get(stem_len..)?;
    let stem = name.get(..stem_len)?;
    if !ext.eq_ignore_ascii_case(".xml")
        || stem.is_empty()
        || stem.starts_with('.')
        || !stem
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    {
        return None;
    }
    Some(resolved.to_owned())
}

/// 从幻灯片关系文件解析关联的 `ppt/notesSlides/*.xml` 演讲者备注。
fn extract_pptx_slide_notes(
    archive: &mut ZipArchive<Cursor<&[u8]>>,
    slide_path: &str,
    budget: &mut u64,
    seen_notes: &mut Vec<String>,
) -> Result<Vec<String>> {
    let Some((slide_dir, file_name)) = slide_path.rsplit_once('/') else {
        return Ok(Vec::new());
    };
    let rels_path = format!("{slide_dir}/_rels/{file_name}.rels");
    let Ok(rels_bytes) = member_case_insensitive(archive, &rels_path, budget) else {
        return Ok(Vec::new());
    };
    let mut notes_targets = Vec::new();
    let mut reader = Reader::from_reader(rels_bytes.as_slice());
    loop {
        match reader.read_event()? {
            Event::Start(tag) | Event::Empty(tag)
                if tag.local_name().as_ref() == b"Relationship" =>
            {
                let mut target = None;
                let mut is_notes = false;
                let mut external = false;
                for a in tag.attributes() {
                    let a = a?;
                    match a.key.as_ref() {
                        b"Target" => {
                            target = Some(
                                a.decoded_and_normalized_value(
                                    XmlVersion::Implicit1_0,
                                    reader.decoder(),
                                )?
                                .into_owned(),
                            );
                        }
                        b"Type" => is_notes = a.value.ends_with(b"/notesSlide"),
                        b"TargetMode" => external = !a.value.eq_ignore_ascii_case(b"Internal"),
                        _ => {}
                    }
                }
                if is_notes && !external {
                    if let Some(raw_target) = target {
                        if let Ok(resolved) = resolve_ooxml_target(slide_dir, &raw_target) {
                            if let Some(valid) =
                                validate_ooxml_part_in_dir(&resolved, "ppt/notesSlides/")
                            {
                                if !notes_targets
                                    .iter()
                                    .any(|existing: &String| existing.eq_ignore_ascii_case(&valid))
                                {
                                    notes_targets.push(valid);
                                }
                            }
                        }
                    }
                }
            }
            Event::DocType(_) => bail!("幻灯片关系 XML 禁止自定义实体"),
            Event::Eof => break,
            _ => {}
        }
    }
    let mut lines = Vec::new();
    for notes_path in notes_targets {
        if !seen_notes
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(&notes_path))
        {
            seen_notes.push(notes_path.clone());
        }
        let Ok(notes_bytes) = member_case_insensitive(archive, &notes_path, budget) else {
            continue;
        };
        for (_, para) in xml_paragraphs(&notes_bytes, false, false)? {
            let trimmed = para.trim();
            if !trimmed.is_empty() {
                lines.push(trimmed.to_owned());
            }
        }
    }
    Ok(lines)
}

fn slide_targets(presentation: &[u8], rels: &[u8]) -> Result<Vec<String>> {
    let mut relationships = BTreeMap::new();
    let mut reader = Reader::from_reader(rels);
    loop {
        match reader.read_event()? {
            Event::Start(tag) | Event::Empty(tag)
                if tag.local_name().as_ref() == b"Relationship" =>
            {
                let mut id = None;
                let mut target = None;
                let mut is_slide = false;
                let mut external = false;
                for a in tag.attributes() {
                    let a = a?;
                    match a.key.as_ref() {
                        b"Id" => {
                            id = Some(
                                a.decoded_and_normalized_value(
                                    XmlVersion::Implicit1_0,
                                    reader.decoder(),
                                )?
                                .into_owned(),
                            )
                        }
                        b"Target" => {
                            target = Some(
                                a.decoded_and_normalized_value(
                                    XmlVersion::Implicit1_0,
                                    reader.decoder(),
                                )?
                                .into_owned(),
                            )
                        }
                        b"Type" => is_slide = a.value.ends_with(b"/slide"),
                        b"TargetMode" => external = !a.value.eq_ignore_ascii_case(b"Internal"),
                        _ => {}
                    }
                }
                if is_slide && !external {
                    let id = id.context("演示文稿关系缺少 Id")?;
                    let target = target.context("演示文稿关系缺少 Target")?;
                    let resolved = resolve_ooxml_target("ppt", &target)
                        .context("幻灯片关系超出 PPTX 内部允许路径")?;
                    let slide_path = validate_ooxml_part_in_dir(&resolved, "ppt/slides/")
                        .context("幻灯片关系超出 PPTX 内部允许路径")?;
                    ensure!(
                        relationships.insert(id, slide_path).is_none(),
                        "重复的幻灯片关系"
                    );
                }
            }
            Event::DocType(_) => bail!("演示文稿 XML 禁止自定义实体"),
            Event::Eof => break,
            _ => {}
        }
        ensure!(relationships.len() <= MAX_SEGMENTS, "幻灯片数量超出预算");
    }
    let mut targets = Vec::new();
    let mut reader = Reader::from_reader(presentation);
    loop {
        match reader.read_event()? {
            Event::Start(tag) | Event::Empty(tag) if tag.local_name().as_ref() == b"sldId" => {
                let id = tag
                    .attributes()
                    .find_map(|attribute| match attribute {
                        Ok(a)
                            if a.key.prefix().is_some() && a.key.local_name().as_ref() == b"id" =>
                        {
                            Some(Ok(a))
                        }
                        Err(error) => Some(Err(error)),
                        _ => None,
                    })
                    .transpose()?
                    .context("演示文稿幻灯片缺少关系 ID")?
                    .decoded_and_normalized_value(XmlVersion::Implicit1_0, reader.decoder())?;
                let target = relationships
                    .get(id.as_ref())
                    .context("演示文稿引用了缺失或外部幻灯片")?;
                targets.push(target.clone());
            }
            Event::DocType(_) => bail!("演示文稿 XML 禁止自定义实体"),
            Event::Eof => break,
            _ => {}
        }
        ensure!(targets.len() <= MAX_SEGMENTS, "幻灯片数量超出预算");
    }
    Ok(targets)
}

fn cells<T: calamine::CellType>(range: &Range<T>) -> impl Iterator<Item = ((u32, u32), &T)> {
    let (row, col) = range.start().unwrap_or_default();
    range
        .used_cells()
        .map(move |(r, c, value)| ((row + r as u32, col + c as u32), value))
}

// 小表保留逐单元格定位，大表按行块收录，避免空格式或密集单元格过早用完片段数。
const SHEET_INDIVIDUAL_CELLS: usize = 32;
const SHEET_BLOCK_BYTES: usize = 2048;
const SHEET_BLOCK_ROWS: u32 = 16;

#[derive(Default)]
struct SheetBlock {
    text: String,
    bounds: Option<((u32, u32), (u32, u32))>,
}

impl SheetBlock {
    fn finish(&mut self, sheet: &str, result: &mut Segments) -> Result<()> {
        if let Some(((r1, c1), (r2, c2))) = self.bounds.take() {
            let start = a1(r1, c1);
            let address = if r1 == r2 && c1 == c2 {
                start
            } else {
                format!("{start}:{}", a1(r2, c2))
            };
            result.add(
                &self.text,
                Location::Cell {
                    sheet: sheet.to_owned(),
                    address,
                },
            )?;
            self.text.clear();
        }
        Ok(())
    }

    fn add(
        &mut self,
        (row, col): (u32, u32),
        text: &str,
        sheet: &str,
        result: &mut Segments,
    ) -> Result<()> {
        let address = a1(row, col);
        if self.bounds.is_some_and(|((first_row, _), _)| {
            row.saturating_sub(first_row) >= SHEET_BLOCK_ROWS
                || self.text.len() + address.len() + 2 + text.len() > SHEET_BLOCK_BYTES
        }) {
            self.finish(sheet, result)?;
        }
        if text.len() > SHEET_BLOCK_BYTES {
            // 长备注和公式仍由普通文本分窗处理，保留单元格地址。
            return result.add(
                text,
                Location::Cell {
                    sheet: sheet.to_owned(),
                    address,
                },
            );
        }
        self.text.push_str(&address);
        self.text.push('\t');
        self.text.push_str(text);
        self.text.push('\n');
        let ((r1, c1), (_, c2)) = self.bounds.unwrap_or(((row, col), (row, col)));
        self.bounds = Some(((r1, c1.min(col)), (row, c2.max(col))));
        Ok(())
    }
}

fn append_sheet(
    sheet: &str,
    values: &Range<Data>,
    formulas: Option<&Range<String>>,
    result: &mut Segments,
) -> Result<()> {
    let individual = result.parts.len().saturating_add(SHEET_INDIVIDUAL_CELLS) < MAX_SEGMENTS
        && cells(values).take(SHEET_INDIVIDUAL_CELLS + 1).count()
            + formulas.map_or(0, |f| cells(f).take(SHEET_INDIVIDUAL_CELLS + 1).count())
            <= SHEET_INDIVIDUAL_CELLS;
    let mut values = cells(values).peekable();
    let mut formulas = formulas.into_iter().flat_map(cells).peekable();
    let mut block = SheetBlock::default();
    // Calamine 按行、列迭代两种范围。顺序合并，避免为全工作表再分配一份哈希表和字符串。
    loop {
        let position = match (values.peek(), formulas.peek()) {
            (Some((v, _)), Some((f, _))) => *v.min(f),
            (Some((p, _)), None) | (None, Some((p, _))) => *p,
            (None, None) => break,
        };
        let mut text = String::new();
        if values.peek().is_some_and(|(p, _)| *p == position) {
            text = values.next().unwrap().1.to_string();
        }
        if formulas.peek().is_some_and(|(p, _)| *p == position) {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push('=');
            text.push_str(formulas.next().unwrap().1);
        }
        if text.trim().is_empty() {
            continue;
        }
        if individual {
            result.add(
                &text,
                Location::Cell {
                    sheet: sheet.to_owned(),
                    address: a1(position.0, position.1),
                },
            )?;
        } else {
            block.add(position, &text, sheet, result)?;
        }
    }
    block.finish(sheet, result)
}

fn workbook<R: Read + std::io::Seek>(
    mut book: impl WorkbookReader<R, Error: std::error::Error + Send + Sync + 'static>,
    result: &mut Segments,
) -> Result<()> {
    let mut first_error = None;
    for sheet in book.sheet_names() {
        if sheet.len() > 1024 {
            result.add_warning("工作表名称超出抽取预算");
            first_error.get_or_insert_with(|| anyhow::anyhow!("工作表名称超出抽取预算"));
            continue;
        }
        let values = match book.worksheet_range(&sheet) {
            Ok(values) => values,
            Err(error) => {
                result.add_warning(format!("工作表 {sheet} 读取失败"));
                first_error.get_or_insert_with(|| anyhow::Error::new(error));
                continue;
            }
        };
        let formulas = book.worksheet_formula(&sheet).ok();
        if append_sheet(&sheet, &values, formulas.as_ref(), result).is_err() {
            ensure!(!result.parts.is_empty(), "工作簿正文超出总抽取预算");
            result.add_warning(format!("工作表 {sheet} 及后续工作表只保留总预算内的正文"));
            break;
        }
    }
    if result.parts.is_empty() {
        if let Some(error) = first_error {
            return Err(error);
        }
    }
    Ok(())
}

fn a1(row: u32, col: u32) -> String {
    let mut column = u64::from(col) + 1;
    let mut letters = Vec::new();
    while column > 0 {
        column -= 1;
        letters.push(char::from(b'A' + (column % 26) as u8));
        column /= 26;
    }
    let label: String = letters.into_iter().rev().collect();
    format!("{label}{}", u64::from(row) + 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn make_zip(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut archive = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for (name, bytes) in files {
            archive
                .start_file(*name, zip::write::SimpleFileOptions::default())
                .unwrap();
            archive.write_all(bytes).unwrap();
        }
        archive.finish().unwrap().into_inner()
    }

    #[test]
    fn extracts_ofd_docinfo_and_text_layers() {
        let ofd_bytes = make_zip(&[
            (
                "OFD.xml",
                r#"<?xml version="1.0" encoding="UTF-8"?>
<ofd:OFD xmlns:ofd="http://www.ofdspec.org/2016">
  <ofd:DocBody>
    <ofd:DocInfo><ofd:Title>财政资金拨付通知</ofd:Title><ofd:Author>财政厅</ofd:Author></ofd:DocInfo>
    <ofd:DocRoot>Doc_0/Document.xml</ofd:DocRoot>
  </ofd:DocBody>
</ofd:OFD>"#.as_bytes(),
            ),
            (
                "Doc_0/Document.xml",
                r#"<?xml version="1.0" encoding="UTF-8"?>
<ofd:Document xmlns:ofd="http://www.ofdspec.org/2016">
  <ofd:Pages><ofd:Page ID="1" BaseLoc="Pages/Page_0/Content.xml"/></ofd:Pages>
</ofd:Document>"#.as_bytes(),
            ),
            (
                "Doc_0/Pages/Page_0/Content.xml",
                r#"<?xml version="1.0" encoding="UTF-8"?>
<ofd:Page xmlns:ofd="http://www.ofdspec.org/2016">
  <ofd:Content><ofd:Layer ID="1"><ofd:TextObject ID="2"><ofd:TextCode>浙财预〔2026〕8号</ofd:TextCode></ofd:TextObject></ofd:Layer></ofd:Content>
</ofd:Page>"#.as_bytes(),
            ),
        ]);

        let segs = extract("ofd", &ofd_bytes, false, &mut None).unwrap();
        assert!(segs.iter().any(|s| s.text.contains("财政资金拨付通知")));
        assert!(segs.iter().any(|s| {
            s.location == Location::Page { number: 1 } && s.text.contains("浙财预〔2026〕8号")
        }));
    }

    #[test]
    fn extracts_rtf_with_gb18030_hex_and_unicode_escapes() {
        // GB18030 "公文" = B9 AB CE C4; Unicode \u36890? = '通', \u30693? = '知'
        let src = br#"{\rtf1\ansi\ansicpg936{\fonttbl{\f0 SimSun;}}\uc1 \'b9\'ab\'ce\'c4\u36890?\u30693?\par 2026-05-08}"#;
        let segs = extract("rtf", src, false, &mut None).unwrap();
        assert_eq!(segs.len(), 2);
        assert_eq!(segs[0].text, "公文通知");
        assert_eq!(segs[1].text, "2026-05-08");
    }

    #[test]
    fn extracts_eml_with_rfc2047_multipart_and_attachment() {
        let subject_b64 = base64::encode("关于2026年预算审批".as_bytes());
        let body_b64 = base64::encode("正文：请按期报送预算表。".as_bytes());
        let attach_b64 = base64::encode("附件内容：财政明细。".as_bytes());
        let raw = format!(
            "Subject: =?UTF-8?B?{subject_b64}?=\r\nFrom: gov@example.cn\r\nContent-Type: multipart/mixed; boundary=\"B1\"\r\n\r\n--B1\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Transfer-Encoding: base64\r\n\r\n{body_b64}\r\n--B1\r\nContent-Type: text/plain; name=\"detail.txt\"\r\nContent-Disposition: attachment; filename=\"detail.txt\"\r\nContent-Transfer-Encoding: base64\r\n\r\n{attach_b64}\r\n--B1--\r\n"
        );
        let segs = extract("eml", raw.as_bytes(), false, &mut None).unwrap();
        assert!(segs.iter().any(|s| {
            s.location
                == Location::MailSection {
                    section: "header".into(),
                }
                && s.text.contains("关于2026年预算审批")
        }));
        assert!(segs.iter().any(|s| {
            s.location
                == Location::MailSection {
                    section: "body".into(),
                }
                && s.text.contains("请按期报送预算表")
        }));
        assert!(segs.iter().any(|s| {
            matches!(&s.location, Location::ArchiveEntry { entry, .. } if entry == "detail.txt")
                && s.text.contains("财政明细")
        }));
    }

    #[test]
    fn extracts_nested_zip_up_to_two_levels_and_skips_corrupt_entries() {
        let level2 = make_zip(&[("deep.txt", "二层压缩正文".as_bytes())]);
        let level3 = make_zip(&[("too_deep.txt", "三层不展开".as_bytes())]);
        let level2_with_3 = make_zip(&[("l3.zip", &level3), ("ok2.txt", "二层有效".as_bytes())]);
        let outer = make_zip(&[
            ("bad.docx", b"not a zip"),
            ("good.csv", "部门,预算\n财政局,\"1,200\"".as_bytes()),
            ("nested.zip", &level2),
            ("nested2.zip", &level2_with_3),
        ]);
        let segs = extract("zip", &outer, false, &mut None).unwrap();
        assert!(segs.iter().any(|s| s.text.contains("财政局\t1,200")));
        assert!(segs.iter().any(|s| s.text.contains("二层压缩正文")));
        assert!(segs.iter().any(|s| s.text.contains("二层有效")));
        assert!(!segs.iter().any(|s| s.text.contains("三层不展开")));
    }

    #[test]
    fn decodes_ccitt_g4_and_1bit_4bit_cmyk_pdf_images() {
        // 使用 fax 编码器构造 8x2 CCITT Group 4 黑白图像并往返解码
        let writer = fax::VecWriter::new();
        let mut enc = fax::encoder::Encoder::new(writer);
        let row0 = [
            fax::Color::White,
            fax::Color::Black,
            fax::Color::White,
            fax::Color::Black,
            fax::Color::White,
            fax::Color::White,
            fax::Color::Black,
            fax::Color::Black,
        ];
        let row1 = [
            fax::Color::Black,
            fax::Color::Black,
            fax::Color::White,
            fax::Color::White,
            fax::Color::Black,
            fax::Color::White,
            fax::Color::Black,
            fax::Color::White,
        ];
        enc.encode_line(row0.into_iter(), 8).unwrap();
        enc.encode_line(row1.into_iter(), 8).unwrap();
        let g4_bytes = enc.finish().unwrap().finish();

        let img = decode_ccitt_to_gray(&g4_bytes, 8, 2, -1, false).unwrap();
        let luma = img.to_luma8();
        assert_eq!(luma.get_pixel(0, 0)[0], 255);
        assert_eq!(luma.get_pixel(1, 0)[0], 0);
        assert_eq!(luma.get_pixel(0, 1)[0], 0);
        assert_eq!(luma.get_pixel(2, 1)[0], 255);

        // 1-bit gray
        let img1 = decode_raw_pdf_image(
            &[0b1010_0000],
            4,
            1,
            1,
            &ResolvedColorSpace::Base(BaseColorSpace::Gray),
            false,
        )
        .unwrap();
        assert_eq!(img1.to_luma8().get_pixel(0, 0)[0], 255);
        assert_eq!(img1.to_luma8().get_pixel(1, 0)[0], 0);

        // 4-bit gray
        let img4 = decode_raw_pdf_image(
            &[0xF0],
            2,
            1,
            4,
            &ResolvedColorSpace::Base(BaseColorSpace::Gray),
            false,
        )
        .unwrap();
        assert_eq!(img4.to_luma8().get_pixel(0, 0)[0], 255);
        assert_eq!(img4.to_luma8().get_pixel(1, 0)[0], 0);

        // 8-bit CMYK (0, 255, 255, 0) -> pure red (255, 0, 0)
        let img_cmyk = decode_raw_pdf_image(
            &[0, 255, 255, 0],
            1,
            1,
            8,
            &ResolvedColorSpace::Base(BaseColorSpace::Cmyk),
            false,
        )
        .unwrap();
        assert_eq!(img_cmyk.to_rgb8().get_pixel(0, 0).0, [255, 0, 0]);
    }

    #[test]
    fn extracts_epub_spine_and_fallback_chapters() {
        let epub_bytes = make_zip(&[
            (
                "META-INF/container.xml",
                br#"<?xml version="1.0"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles>
</container>"#,
            ),
            (
                "OEBPS/content.opf",
                r#"<?xml version="1.0" encoding="utf-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:title>电子政务实务指南</dc:title>
    <dc:creator>编写组</dc:creator>
  </metadata>
  <manifest>
    <item id="c2" href="text/ch2.xhtml" media-type="application/xhtml+xml"/>
    <item id="c1" href="text/ch1.xhtml" media-type="application/xhtml+xml"/>
  </manifest>
  <spine>
    <itemref idref="c1"/>
    <itemref idref="c2"/>
  </spine>
</package>"#.as_bytes(),
            ),
            (
                "OEBPS/text/ch1.xhtml",
                "<html><body><h1>第一章 总则</h1><p>政务数据共享应当遵循安全可控原则。</p></body></html>".as_bytes(),
            ),
            (
                "OEBPS/text/ch2.xhtml",
                "<html><body><h1>第二章 附则</h1><p>本指南自发布之日起施行。</p></body></html>".as_bytes(),
            ),
        ]);

        let segs = extract("epub", &epub_bytes, false, &mut None).unwrap();
        assert!(segs.iter().any(|s| s.text.contains("电子政务实务指南")));
        assert!(segs.iter().any(|s| {
            matches!(
                &s.location,
                Location::ArchiveEntry { entry, inner }
                    if entry == "OEBPS/text/ch1.xhtml" && **inner == Location::Page { number: 1 }
            ) && s.text.contains("安全可控原则")
        }));
        assert!(segs.iter().any(|s| {
            matches!(
                &s.location,
                Location::ArchiveEntry { entry, inner }
                    if entry == "OEBPS/text/ch2.xhtml" && **inner == Location::Page { number: 2 }
            ) && s.text.contains("自发布之日起施行")
        }));
    }

    #[test]
    fn extracts_mht_xml_svg_json_and_source_code() {
        // MHTML 网页归档（quoted-printable + HTML）
        let mht = concat!(
            "From: <Saved by Browser>\r\n",
            "Subject: =?UTF-8?B?572R6aG15b+r54Wn?=\r\n",
            "MIME-Version: 1.0\r\n",
            "Content-Type: multipart/related; boundary=\"----=_MHT_BOUNDARY\"\r\n\r\n",
            "------=_MHT_BOUNDARY\r\n",
            "Content-Type: text/html; charset=\"utf-8\"\r\n",
            "Content-Transfer-Encoding: quoted-printable\r\n\r\n",
            "<html><body><p>=E6=94=BF=E5=8A=A1=E5=85=AC=E5=91=8A=E6=AD=A3=E6=96=87</p></body></html>\r\n",
            "------=_MHT_BOUNDARY--\r\n"
        );
        let mht_segs = extract("mht", mht.as_bytes(), false, &mut None).unwrap();
        assert!(mht_segs.iter().any(|s| s.text.contains("网页快照")));
        assert!(mht_segs.iter().any(|s| s.text.contains("政务公告正文")));

        // XML 提取文本节点与畸形 XML 纯文本回退
        let xml = r#"<?xml version="1.0"?><doc><script>hidden</script><title>标准GB/T 9704</title><body>正文数据</body></doc>"#;
        let xml_segs = extract("xml", xml.as_bytes(), false, &mut None).unwrap();
        assert!(xml_segs
            .iter()
            .any(|s| s.text.contains("标准GB/T 9704") && !s.text.contains("hidden")));

        let broken_xml = b"<root><unclosed>broken xml fallback text";
        let broken_segs = extract("xml", broken_xml, false, &mut None).unwrap();
        assert!(broken_segs
            .iter()
            .any(|s| s.text.contains("broken xml fallback text")));

        // JSON / Rust 源码
        let json_segs = extract(
            "json",
            r#"{"service":"xs_content","version":"12580.5"}"#.as_bytes(),
            false,
            &mut None,
        )
        .unwrap();
        assert!(json_segs
            .iter()
            .any(|s| s.text.contains("xs_content") && s.text.contains("12580.5")));

        let rs_segs = extract(
            "rs",
            "/// 中文注释\npub fn xs_content_ready() -> bool { true }".as_bytes(),
            false,
            &mut None,
        )
        .unwrap();
        assert!(rs_segs
            .iter()
            .any(|s| s.text.contains("xs_content_ready") && s.text.contains("中文注释")));
    }

    #[test]
    fn extracts_docx_body_headers_footers_footnotes_endnotes_and_comments() {
        let docx_bytes = make_zip(&[
            (
                "word/document.xml",
                r#"<w:document xmlns:w="urn:word"><w:body><w:p><w:r><w:t>正文标记_BODY_01</w:t></w:r></w:p></w:body></w:document>"#.as_bytes(),
            ),
            (
                "word/header2.xml",
                r#"<w:hdr xmlns:w="urn:word"><w:p><w:r><w:t>第二页眉标记_HDR_02</w:t></w:r></w:p></w:hdr>"#.as_bytes(),
            ),
            (
                "word/header1.xml",
                r#"<w:hdr xmlns:w="urn:word"><w:p><w:r><w:t>页眉标记_HDR_01</w:t></w:r></w:p></w:hdr>"#.as_bytes(),
            ),
            (
                "word/footer1.xml",
                r#"<w:ftr xmlns:w="urn:word"><w:p><w:r><w:t>页脚标记_FTR_01</w:t></w:r></w:p></w:ftr>"#.as_bytes(),
            ),
            (
                "word/footnotes.xml",
                r#"<w:footnotes xmlns:w="urn:word"><w:footnote w:id="-1"><w:p/></w:footnote><w:footnote w:id="1"><w:p><w:r><w:t>脚注标记_FN_01</w:t></w:r></w:p></w:footnote></w:footnotes>"#.as_bytes(),
            ),
            (
                "word/endnotes.xml",
                r#"<w:endnotes xmlns:w="urn:word"><w:endnote w:id="1"><w:p><w:r><w:t>尾注标记_EN_01</w:t></w:r></w:p></w:endnote></w:endnotes>"#.as_bytes(),
            ),
            (
                "word/comments.xml",
                r#"<w:comments xmlns:w="urn:word"><w:comment w:id="0"><w:p><w:r><w:t>批注标记_CMT_01</w:t></w:r></w:p></w:comment></w:comments>"#.as_bytes(),
            ),
        ]);

        let segs = extract("docx", &docx_bytes, false, &mut None).unwrap();
        assert_eq!(segs.len(), 7, "{segs:?}");
        assert_eq!(segs[0].location, Location::Paragraph { number: 1 });
        assert_eq!(segs[0].text, "正文标记_BODY_01");

        // header1.xml 应按名称排序排在 header2.xml 之前
        assert_eq!(
            segs[1].location,
            Location::ArchiveEntry {
                entry: "页眉(header1.xml)".into(),
                inner: Box::new(Location::Paragraph { number: 1 }),
            }
        );
        assert_eq!(segs[1].text, "页眉标记_HDR_01");
        assert_eq!(
            segs[2].location,
            Location::ArchiveEntry {
                entry: "页眉(header2.xml)".into(),
                inner: Box::new(Location::Paragraph { number: 1 }),
            }
        );
        assert_eq!(segs[2].text, "第二页眉标记_HDR_02");

        assert_eq!(
            segs[3].location,
            Location::ArchiveEntry {
                entry: "页脚(footer1.xml)".into(),
                inner: Box::new(Location::Paragraph { number: 1 }),
            }
        );
        assert_eq!(segs[3].text, "页脚标记_FTR_01");

        assert_eq!(
            segs[4].location,
            Location::ArchiveEntry {
                entry: "脚注".into(),
                inner: Box::new(Location::Paragraph { number: 2 }),
            }
        );
        assert_eq!(segs[4].text, "脚注标记_FN_01");

        assert_eq!(
            segs[5].location,
            Location::ArchiveEntry {
                entry: "尾注".into(),
                inner: Box::new(Location::Paragraph { number: 1 }),
            }
        );
        assert_eq!(segs[5].text, "尾注标记_EN_01");

        assert_eq!(
            segs[6].location,
            Location::ArchiveEntry {
                entry: "批注".into(),
                inner: Box::new(Location::Paragraph { number: 1 }),
            }
        );
        assert_eq!(segs[6].text, "批注标记_CMT_01");

        // 辅助部件为空时不报错
        let empty_aux = make_zip(&[
            (
                "word/document.xml",
                r#"<w:document xmlns:w="urn:word"><w:body><w:p><w:r><w:t>仅正文</w:t></w:r></w:p></w:body></w:document>"#.as_bytes(),
            ),
            ("word/header1.xml", b""),
            ("word/comments.xml", br#"<w:comments xmlns:w="urn:word"/>"#),
        ]);
        let empty_segs = extract("docx", &empty_aux, false, &mut None).unwrap();
        assert_eq!(empty_segs.len(), 1);

        // 辅助部件含 DOCTYPE 实体注入时仍严格拦截
        let evil_aux = make_zip(&[
            (
                "word/document.xml",
                r#"<w:document xmlns:w="urn:word"><w:body><w:p><w:r><w:t>正文</w:t></w:r></w:p></w:body></w:document>"#.as_bytes(),
            ),
            (
                "word/header1.xml",
                br#"<!DOCTYPE foo [<!ENTITY xxe "boom">]><w:hdr xmlns:w="urn:word"><w:p><w:r><w:t>&xxe;</w:t></w:r></w:p></w:hdr>"#,
            ),
        ]);
        assert!(extract("docx", &evil_aux, false, &mut None).is_err());
    }

    fn deflate_zlib(raw: &[u8]) -> Vec<u8> {
        use flate2::{write::ZlibEncoder, Compression};
        use std::io::Write;
        let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
        enc.write_all(raw).unwrap();
        enc.finish().unwrap()
    }

    fn build_synthetic_pdf_with_icc_and_text(
        page_text: Option<&str>,
        include_second_bad_image: bool,
        rotation: Option<i64>,
    ) -> Vec<u8> {
        use lopdf::{Dictionary, Object, Stream};
        let mut doc = lopdf::Document::with_version("1.5");
        let pages_id = doc.new_object_id();

        // 6 0 obj: ICCBased stream with /N 3 /Alternate /DeviceRGB
        let mut icc_dict = Dictionary::new();
        icc_dict.set("N", Object::Integer(3));
        icc_dict.set("Alternate", Object::Name(b"DeviceRGB".to_vec()));
        let icc_stream_id = doc.add_object(Stream::new(icc_dict, vec![0_u8; 16]));

        // 7 0 obj: [/ICCBased 6 0 R]（复现混合页.pdf / 扫描件.pdf 的间接颜色空间结构）
        let cs_ref_id = doc.add_object(Object::Array(vec![
            Object::Name(b"ICCBased".to_vec()),
            Object::Reference(icc_stream_id),
        ]));

        // 图像 1：4×2 RGB8，FlateDecode，间接 ColorSpace 7 0 R
        let mut raw_rgb = Vec::new();
        for i in 0..8_u8 {
            raw_rgb.extend_from_slice(&[i * 20, 100, 200]);
        }
        let mut img_dict = Dictionary::new();
        img_dict.set("Type", Object::Name(b"XObject".to_vec()));
        img_dict.set("Subtype", Object::Name(b"Image".to_vec()));
        img_dict.set("Width", Object::Integer(4));
        img_dict.set("Height", Object::Integer(2));
        img_dict.set("BitsPerComponent", Object::Integer(8));
        img_dict.set("ColorSpace", Object::Reference(cs_ref_id));
        img_dict.set("Filter", Object::Name(b"FlateDecode".to_vec()));
        let img1_id = doc.add_object(Stream::new(img_dict, deflate_zlib(&raw_rgb)));

        let mut xobjects = Dictionary::new();
        xobjects.set("Im1", Object::Reference(img1_id));

        if include_second_bad_image {
            // 故意损坏图像：声称 100×100 RGB 但流为空，模拟单图解码失败
            let mut bad_dict = Dictionary::new();
            bad_dict.set("Type", Object::Name(b"XObject".to_vec()));
            bad_dict.set("Subtype", Object::Name(b"Image".to_vec()));
            bad_dict.set("Width", Object::Integer(100));
            bad_dict.set("Height", Object::Integer(100));
            bad_dict.set("BitsPerComponent", Object::Integer(8));
            bad_dict.set("ColorSpace", Object::Name(b"DeviceRGB".to_vec()));
            let bad_id = doc.add_object(Stream::new(bad_dict, vec![1, 2, 3]));
            xobjects.set("Im2", Object::Reference(bad_id));
        }

        let mut resources = Dictionary::new();
        resources.set("XObject", Object::Dictionary(xobjects));

        let mut page_dict = Dictionary::new();
        page_dict.set("Type", Object::Name(b"Page".to_vec()));
        page_dict.set("Parent", Object::Reference(pages_id));
        page_dict.set(
            "MediaBox",
            Object::Array(vec![
                Object::Integer(0),
                Object::Integer(0),
                Object::Integer(300),
                Object::Integer(200),
            ]),
        );
        if let Some(rot) = rotation {
            page_dict.set("Rotate", Object::Integer(rot));
        }
        if let Some(txt) = page_text {
            let mut font_dict = Dictionary::new();
            font_dict.set("Type", Object::Name(b"Font".to_vec()));
            font_dict.set("Subtype", Object::Name(b"Type1".to_vec()));
            font_dict.set("BaseFont", Object::Name(b"Helvetica".to_vec()));
            let font_id = doc.add_object(font_dict);
            let mut fonts = Dictionary::new();
            fonts.set("F1", Object::Reference(font_id));
            resources.set("Font", Object::Dictionary(fonts));

            let content = format!("BT /F1 12 Tf 20 150 Td ({txt}) Tj ET");
            let content_id = doc.add_object(Stream::new(Dictionary::new(), content.into_bytes()));
            page_dict.set("Contents", Object::Reference(content_id));
        }
        page_dict.set("Resources", Object::Dictionary(resources));
        let page_id = doc.add_object(page_dict);

        let mut pages = Dictionary::new();
        pages.set("Type", Object::Name(b"Pages".to_vec()));
        pages.set("Kids", Object::Array(vec![Object::Reference(page_id)]));
        pages.set("Count", Object::Integer(1));
        doc.objects.insert(pages_id, Object::Dictionary(pages));

        let mut catalog = Dictionary::new();
        catalog.set("Type", Object::Name(b"Catalog".to_vec()));
        catalog.set("Pages", Object::Reference(pages_id));
        let catalog_id = doc.add_object(catalog);
        doc.trailer.set("Root", Object::Reference(catalog_id));

        let mut buf = Vec::new();
        doc.save_to(&mut buf).unwrap();
        buf
    }

    #[test]
    fn mixed_pdf_page_with_long_text_and_large_image_needs_ocr() {
        let text = "这一页已经拥有长度明显超过十六个字的真实文字层，但仍有扫描内容";
        let bytes = build_synthetic_pdf_with_icc_and_text(Some(text), false, None);
        let mut document = load_lopdf_checked_encryption(&bytes).unwrap();
        let page = *document.get_pages().values().next().unwrap();
        assert!(!has_significant_page_image(&document, page));
        assert!(!page_requires_ocr(text, false));
        assert!(page_requires_ocr("第 1 页", false));
        // 只修改合成图像资源的尺寸，核对页面识别策略本身。检测不读取像素流。
        for object in document.objects.values_mut() {
            if let Ok(stream) = object.as_stream_mut() {
                if stream
                    .dict
                    .get(b"Subtype")
                    .and_then(lopdf::Object::as_name)
                    .ok()
                    == Some(b"Image")
                {
                    stream.dict.set("Width", 1400_i64);
                    stream.dict.set("Height", 1000_i64);
                }
            }
        }
        assert!(has_significant_page_image(&document, page));
        assert!(page_requires_ocr(text, true));
    }

    #[test]
    fn pdf_indirect_iccbased_indexed_predictor_rotation_and_isolation_work() {
        use lopdf::{Dictionary, Object, Stream};

        // 1. 间接 ColorSpace [/ICCBased 6 0 R] + /Rotate 90 解码验证
        let rotated_bytes = build_synthetic_pdf_with_icc_and_text(None, false, Some(90));
        let doc = load_lopdf_checked_encryption(&rotated_bytes).unwrap();
        let (&_, &page_id) = doc.get_pages().iter().next().unwrap();
        let (imgs, errs) = collect_page_images(&doc, page_id);
        assert!(errs.is_empty());
        assert_eq!(imgs.len(), 1);
        let decoded = decode_pdf_image_stream(&doc, imgs[0], page_rotation(&doc, page_id)).unwrap();
        // 原图 4×2，旋转 90 度后变为 2×4 RGB8
        assert_eq!(decoded.width(), 2);
        assert_eq!(decoded.height(), 4);
        let rgb = decoded.to_rgb8();
        assert_eq!(rgb.get_pixel(1, 0).0, [0, 100, 200]);

        // 2. Indexed 调色板 ColorSpace 展开验证（2×1，2 色 RGB 调色板）
        let mut idx_doc = lopdf::Document::with_version("1.5");
        let palette = vec![255_u8, 0, 0, 0, 255, 0]; // 0=红, 1=绿
        let cs_arr = Object::Array(vec![
            Object::Name(b"Indexed".to_vec()),
            Object::Name(b"DeviceRGB".to_vec()),
            Object::Integer(1),
            Object::String(palette, lopdf::StringFormat::Hexadecimal),
        ]);
        let mut idx_img_dict = Dictionary::new();
        idx_img_dict.set("Subtype", Object::Name(b"Image".to_vec()));
        idx_img_dict.set("Width", Object::Integer(2));
        idx_img_dict.set("Height", Object::Integer(1));
        idx_img_dict.set("BitsPerComponent", Object::Integer(8));
        idx_img_dict.set("ColorSpace", cs_arr);
        let idx_stream = Stream::new(idx_img_dict, vec![0_u8, 1_u8]);
        let idx_img = decode_pdf_image_stream(&idx_doc, &idx_stream, 0).unwrap();
        let idx_rgb = idx_img.to_rgb8();
        assert_eq!(idx_rgb.get_pixel(0, 0).0, [255, 0, 0]);
        assert_eq!(idx_rgb.get_pixel(1, 0).0, [0, 255, 0]);

        // 3. FlateDecode + TIFF Predictor 2（水平差分）与 PNG Predictor 12（Sub/Up）反滤波验证
        // TIFF Predictor 2: 2×1 RGB8 原像素 [10,20,30], [15,25,35] -> 差分 [10,20,30, 5,5,5]
        let mut tiff_parms = Dictionary::new();
        tiff_parms.set("Predictor", Object::Integer(2));
        tiff_parms.set("Columns", Object::Integer(2));
        tiff_parms.set("Colors", Object::Integer(3));
        tiff_parms.set("BitsPerComponent", Object::Integer(8));
        let mut tiff_dict = Dictionary::new();
        tiff_dict.set("Subtype", Object::Name(b"Image".to_vec()));
        tiff_dict.set("Width", Object::Integer(2));
        tiff_dict.set("Height", Object::Integer(1));
        tiff_dict.set("BitsPerComponent", Object::Integer(8));
        tiff_dict.set("ColorSpace", Object::Name(b"DeviceRGB".to_vec()));
        tiff_dict.set("Filter", Object::Name(b"FlateDecode".to_vec()));
        tiff_dict.set("DecodeParms", Object::Dictionary(tiff_parms));
        let tiff_stream = Stream::new(tiff_dict, deflate_zlib(&[10, 20, 30, 5, 5, 5]));
        let tiff_img = decode_pdf_image_stream(&idx_doc, &tiff_stream, 0).unwrap();
        assert_eq!(tiff_img.to_rgb8().get_pixel(1, 0).0, [15, 25, 35]);

        // PNG Predictor 12 (Up filter): 2×2 Gray8 原行 [10, 20] / [13, 25] -> filter=2 编码 [2,10,20, 2,3,5]
        let mut png_parms = Dictionary::new();
        png_parms.set("Predictor", Object::Integer(12));
        png_parms.set("Columns", Object::Integer(2));
        png_parms.set("Colors", Object::Integer(1));
        png_parms.set("BitsPerComponent", Object::Integer(8));
        let png_parms_id = idx_doc.add_object(Object::Dictionary(png_parms));
        let mut png_dict = Dictionary::new();
        png_dict.set("Subtype", Object::Name(b"Image".to_vec()));
        png_dict.set("Width", Object::Integer(2));
        png_dict.set("Height", Object::Integer(2));
        png_dict.set("BitsPerComponent", Object::Integer(8));
        png_dict.set("ColorSpace", Object::Name(b"DeviceGray".to_vec()));
        png_dict.set("Filter", Object::Name(b"FlateDecode".to_vec()));
        // 间接引用 DecodeParms 验证同样生效
        png_dict.set("DecodeParms", Object::Reference(png_parms_id));
        let png_stream = Stream::new(png_dict, deflate_zlib(&[2, 10, 20, 2, 3, 5]));
        let png_img = decode_pdf_image_stream(&idx_doc, &png_stream, 0).unwrap();
        assert_eq!(png_img.to_luma8().get_pixel(0, 1)[0], 13);
        assert_eq!(png_img.to_luma8().get_pixel(1, 1)[0], 25);

        // 4. 混合页单调不减 + 单图故障隔离 + 去重验证
        let mixed_bytes = build_synthetic_pdf_with_icc_and_text(Some("MIXEDTEXT7799"), true, None);
        let mixed_doc = load_lopdf_checked_encryption(&mixed_bytes).unwrap();
        let mut segs = Segments::default();
        let cancel = AtomicBool::new(false);
        extract_pdf_lopdf_with_ocr(&mixed_doc, true, &mut segs, &cancel, |_| {
            Ok(vec![
                TextLine {
                    text: "MIXEDTEXT7799".to_owned(),
                    x: 1,
                    y: 2,
                    width: 10,
                    height: 10,
                    confidence: 0.99,
                },
                TextLine {
                    text: "北辰档案2026".to_owned(),
                    x: 1,
                    y: 20,
                    width: 10,
                    height: 10,
                    confidence: 0.99,
                },
            ])
        })
        .unwrap();
        // 保留文字层 MIXEDTEXT7799（且不重复插入）、补充 OCR 新行 北辰档案2026、记录第 2 张损坏图告警
        let mixed_hits = segs
            .parts
            .iter()
            .filter(|s| s.text.contains("MIXEDTEXT7799"))
            .count();
        assert_eq!(
            mixed_hits, 1,
            "混合页重复行应去重且文字层必保留: {:?}",
            segs.parts
        );
        assert!(
            segs.parts.iter().any(|s| s.text.contains("北辰档案2026")),
            "OCR 补充行应保留: {:?}",
            segs.parts
        );
        assert!(
            segs.warnings
                .iter()
                .any(|w| w.contains("部分页面/图像 OCR 未完成(1 处)")),
            "单图损坏应写入部分完成告警: {:?}",
            segs.warnings
        );

        // 5. 纯扫描 PDF 关闭 OCR 标记 needs_ocr=true；开启 OCR 且全部失败返回 Err
        let scan_only_bytes = build_synthetic_pdf_with_icc_and_text(None, false, None);
        let outcome_off = extract_outcome("pdf", &scan_only_bytes, false, &mut None).unwrap();
        assert!(outcome_off.segments.is_empty());
        assert!(outcome_off.needs_ocr);

        let scan_doc = load_lopdf_checked_encryption(&scan_only_bytes).unwrap();
        let mut failed_segs = Segments::default();
        let err = extract_pdf_lopdf_with_ocr(&scan_doc, true, &mut failed_segs, &cancel, |_| {
            bail!("模拟 OCR 引擎超时")
        })
        .unwrap_err();
        assert!(err.to_string().contains("扫描 PDF OCR 识别失败"), "{err}");

        // 6. 加密 PDF 显式识别与归因（绝不绕过密码）
        let mut enc_doc = lopdf::Document::load_mem(&scan_only_bytes).unwrap();
        let mut enc_dict = Dictionary::new();
        enc_dict.set("Filter", Object::Name(b"Standard".to_vec()));
        enc_dict.set("V", Object::Integer(2));
        enc_dict.set("R", Object::Integer(3));
        let enc_id = enc_doc.add_object(enc_dict);
        enc_doc.trailer.set("Encrypt", Object::Reference(enc_id));
        let mut enc_bytes = Vec::new();
        enc_doc.save_to(&mut enc_bytes).unwrap();
        let enc_err = extract_outcome("pdf", &enc_bytes, false, &mut None).unwrap_err();
        assert!(
            enc_err
                .to_string()
                .contains("加密 PDF 需要密码，正文未收录"),
            "{enc_err}"
        );
    }

    #[test]
    fn eml_rfc2231_rfc5987_continuations_and_fault_isolation() {
        // 1. 复现 B.eml：filename*=utf-8''%E8%AF%B4%E6%98%8E.txt（说明.txt）
        let eml_b = concat!(
            "Subject: test\r\n",
            "MIME-Version: 1.0\r\n",
            "Content-Type: multipart/mixed; boundary=\"B1\"\r\n",
            "\r\n",
            "--B1\r\n",
            "Content-Type: text/plain; charset=\"utf-8\"\r\n",
            "Content-Transfer-Encoding: 7bit\r\n",
            "\r\n",
            "BodySameToken\r\n",
            "--B1\r\n",
            "Content-Type: application/octet-stream\r\n",
            "Content-Transfer-Encoding: base64\r\n",
            "Content-Disposition: attachment; filename*=utf-8''%E8%AF%B4%E6%98%8E.txt\r\n",
            "\r\n",
            "6I6y5rmW57uT566X5piO57uG\r\n",
            "--B1--\r\n",
        );
        let outcome_b = extract_outcome("eml", eml_b.as_bytes(), false, &mut None).unwrap();
        assert!(outcome_b.warnings.is_empty(), "{:?}", outcome_b.warnings);
        assert!(outcome_b
            .segments
            .iter()
            .any(|s| s.text.contains("BodySameToken")));
        assert!(
            outcome_b.segments.iter().any(|s| {
                matches!(
                    &s.location,
                    Location::ArchiveEntry { entry, inner }
                        if entry == "说明.txt" && **inner == Location::Text { line: 1 }
                ) && s.text.contains("莲湖结算明细")
            }),
            "B.eml 附件 说明.txt 应精准抽取: {:?}",
            outcome_b.segments
        );

        // 2. 分段参数 filename*0*= / filename*1*= + 折行 + 单附件损坏隔离
        let eml_multi = concat!(
            "Subject: 分段与隔离测试\r\n",
            "Content-Type: multipart/mixed; boundary=\"M2\"\r\n",
            "\r\n",
            "--M2\r\n",
            "Content-Type: text/plain; charset=utf-8\r\n",
            "\r\n",
            "邮件正常正文内容\r\n",
            "--M2\r\n",
            "Content-Type: application/vnd.openxmlformats-officedocument.wordprocessingml.document\r\n",
            "Content-Disposition: attachment;\r\n",
            "\tfilename=\"broken.docx\"\r\n",
            "Content-Transfer-Encoding: base64\r\n",
            "\r\n",
            "bm90IGEgemlw\r\n",
            "--M2\r\n",
            "Content-Type: application/octet-stream\r\n",
            "Content-Disposition: attachment;\r\n",
            " filename*0*=utf-8''%E8%AF%B4%E6%98%8E;\r\n",
            " filename*1*=%E6%96%87%E4%BB%B6.txt\r\n",
            "Content-Transfer-Encoding: base64\r\n",
            "\r\n",
            "6I6y5rmW57uT566X5piO57uG\r\n",
            "--M2--\r\n",
        );
        let outcome_multi = extract_outcome("eml", eml_multi.as_bytes(), false, &mut None).unwrap();
        assert!(outcome_multi
            .segments
            .iter()
            .any(|s| s.text.contains("邮件正常正文内容")));
        assert!(
            outcome_multi.segments.iter().any(|s| {
                matches!(&s.location, Location::ArchiveEntry { entry, .. } if entry == "说明文件.txt")
                    && s.text.contains("莲湖结算明细")
            }),
            "分段 filename*0*/1* 应精准抽取: {:?}",
            outcome_multi.segments
        );
        assert!(
            outcome_multi
                .warnings
                .iter()
                .any(|w| w.contains("broken.docx")),
            "损坏附件应被隔离并记录 warning: {:?}",
            outcome_multi.warnings
        );
    }

    #[test]
    fn optional_real_repro_pdf_image_decode_when_env_set() {
        let Ok(repro_root) = std::env::var("XS_VERIFY_REPRO_DIR") else {
            return;
        };
        let root = std::path::PathBuf::from(repro_root);
        for rel in [r"格式对照\混合页.pdf", r"首次向导\扫描件.pdf"] {
            let bytes = std::fs::read(root.join(rel)).unwrap();
            let doc = load_lopdf_checked_encryption(&bytes).unwrap();
            let (&_, &page_id) = doc.get_pages().iter().next().unwrap();
            let (imgs, errs) = collect_page_images(&doc, page_id);
            assert!(errs.is_empty(), "{rel}: {errs:?}");
            assert_eq!(imgs.len(), 1, "{rel}");
            let img = decode_pdf_image_stream(&doc, imgs[0], page_rotation(&doc, page_id)).unwrap();
            assert_eq!(img.width(), 1250, "{rel}");
            assert_eq!(img.height(), 330, "{rel}");
            assert!(matches!(img, image::DynamicImage::ImageRgb8(_)), "{rel}");
        }
        // 加密.pdf 显式报错且不绕过密码
        let enc_bytes = std::fs::read(root.join(r"格式对照\加密.pdf")).unwrap();
        let enc_err = extract_outcome("pdf", &enc_bytes, false, &mut None).unwrap_err();
        assert!(
            enc_err
                .to_string()
                .contains("加密 PDF 需要密码，正文未收录"),
            "{enc_err}"
        );
    }

    fn make_png(width: u32, height: u32) -> Vec<u8> {
        let img = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            width,
            height,
            image::Rgb([240, 240, 240]),
        ));
        let mut buf = Cursor::new(Vec::new());
        img.write_to(&mut buf, image::ImageFormat::Png).unwrap();
        buf.into_inner()
    }

    fn make_encrypted_ooxml_cfb() -> Vec<u8> {
        cfb_office::build_minimal_cfb(&[
            ("EncryptionInfo", b"\x04\x00\x04\x00"),
            ("EncryptedPackage", b"pkg"),
        ])
    }

    #[test]
    fn ocr_dedup_keeps_short_names_and_clauses_while_deduping_long_lines() {
        let page_lines = compact_page_lines(
            "关于任命陆微同志为财务科副科长的通知\n第三条 预算执行应当严格审批流程\n2026年财政拨款明细表",
        );
        // 短姓名（2-5字）、条款编号、年份数字不得因无边界子串命中而被误删
        assert!(!ocr_line_duplicates_page_text("陆微", &page_lines));
        assert!(!ocr_line_duplicates_page_text("第三条", &page_lines));
        assert!(!ocr_line_duplicates_page_text("2026年", &page_lines));
        assert!(!ocr_line_duplicates_page_text("副科长", &page_lines));
        // 与原生单行完全一致或 >=90% 重合的长行应去重
        assert!(ocr_line_duplicates_page_text(
            "关于任命陆微同志为财务科副科长的通知",
            &page_lines
        ));
        assert!(ocr_line_duplicates_page_text(
            "第三条 预算执行应当严格审批流程",
            &page_lines
        ));
        // 与原文不同但部分重叠的长句保留
        assert!(!ocr_line_duplicates_page_text(
            "关于任命张明同志为审计科副科长的补充说明",
            &page_lines
        ));
    }

    #[test]
    fn ofd_pure_scan_with_docinfo_marks_needs_ocr_and_filters_small_icon() {
        let small_icon = make_png(32, 32);
        let large_scan = make_png(400, 400);

        // 1. 有 DocInfo 元数据 + 仅含小图标的空正文 OFD 不应误报 needs_ocr
        let small_only_ofd = make_zip(&[
            (
                "OFD.xml",
                r#"<?xml version="1.0" encoding="UTF-8"?>
<ofd:OFD xmlns:ofd="http://www.ofdspec.org/2016">
  <ofd:DocBody>
    <ofd:DocInfo><ofd:Title>空白表单</ofd:Title></ofd:DocInfo>
    <ofd:DocRoot>Doc_0/Document.xml</ofd:DocRoot>
  </ofd:DocBody>
</ofd:OFD>"#
                    .as_bytes(),
            ),
            (
                "Doc_0/Document.xml",
                r#"<?xml version="1.0" encoding="UTF-8"?>
<ofd:Document xmlns:ofd="http://www.ofdspec.org/2016">
  <ofd:CommonData><ofd:PublicRes>PublicRes.xml</ofd:PublicRes></ofd:CommonData>
  <ofd:Pages><ofd:Page ID="1" BaseLoc="Pages/Page_0/Content.xml"/></ofd:Pages>
</ofd:Document>"#
                    .as_bytes(),
            ),
            (
                "Doc_0/PublicRes.xml",
                r#"<?xml version="1.0" encoding="UTF-8"?>
<ofd:Res xmlns:ofd="http://www.ofdspec.org/2016" BaseLoc="Res">
  <ofd:MultiMedias><ofd:MultiMedia ID="10" Type="Image"><ofd:MediaFile>icon.png</ofd:MediaFile></ofd:MultiMedia></ofd:MultiMedias>
</ofd:Res>"#
                    .as_bytes(),
            ),
            ("Doc_0/Res/icon.png", &small_icon),
            (
                "Doc_0/Pages/Page_0/Content.xml",
                r#"<?xml version="1.0" encoding="UTF-8"?>
<ofd:Page xmlns:ofd="http://www.ofdspec.org/2016">
  <ofd:Content><ofd:Layer ID="1"><ofd:ImageObject ID="2" ResourceID="10"/></ofd:Layer></ofd:Content>
</ofd:Page>"#
                    .as_bytes(),
            ),
        ]);
        let small_out = extract_outcome("ofd", &small_only_ofd, false, &mut None).unwrap();
        assert!(!small_out.needs_ocr, "小图标不应触发 needs_ocr");

        // 2. 有 DocInfo 标题但正文页无文字层、含显著扫描大图的 OFD 必须标记 needs_ocr=true
        let scan_ofd = make_zip(&[
            (
                "OFD.xml",
                r#"<?xml version="1.0" encoding="UTF-8"?>
<ofd:OFD xmlns:ofd="http://www.ofdspec.org/2016">
  <ofd:DocBody>
    <ofd:DocInfo><ofd:Title>扫描公文元数据标题</ofd:Title></ofd:DocInfo>
    <ofd:DocRoot>Doc_0/Document.xml</ofd:DocRoot>
  </ofd:DocBody>
</ofd:OFD>"#
                    .as_bytes(),
            ),
            (
                "Doc_0/Document.xml",
                r#"<?xml version="1.0" encoding="UTF-8"?>
<ofd:Document xmlns:ofd="http://www.ofdspec.org/2016">
  <ofd:CommonData><ofd:PublicRes>PublicRes.xml</ofd:PublicRes></ofd:CommonData>
  <ofd:Pages><ofd:Page ID="1" BaseLoc="Pages/Page_0/Content.xml"/></ofd:Pages>
</ofd:Document>"#
                    .as_bytes(),
            ),
            (
                "Doc_0/PublicRes.xml",
                r#"<?xml version="1.0" encoding="UTF-8"?>
<ofd:Res xmlns:ofd="http://www.ofdspec.org/2016" BaseLoc="Res">
  <ofd:MultiMedias><ofd:MultiMedia ID="11" Type="Image"><ofd:MediaFile>scan.png</ofd:MediaFile></ofd:MultiMedia></ofd:MultiMedias>
</ofd:Res>"#
                    .as_bytes(),
            ),
            ("Doc_0/Res/scan.png", &large_scan),
            (
                "Doc_0/Pages/Page_0/Content.xml",
                r#"<?xml version="1.0" encoding="UTF-8"?>
<ofd:Page xmlns:ofd="http://www.ofdspec.org/2016">
  <ofd:Content><ofd:Layer ID="1"><ofd:ImageObject ID="2" ResourceID="11"/></ofd:Layer></ofd:Content>
</ofd:Page>"#
                    .as_bytes(),
            ),
        ]);
        let scan_out = extract_outcome("ofd", &scan_ofd, false, &mut None).unwrap();
        assert!(
            scan_out.needs_ocr,
            "有 DocInfo 的纯扫描 OFD 必须标记 needs_ocr=true"
        );
    }

    #[test]
    fn xlsm_and_encrypted_ooxml_detection_work() {
        assert!(supports("xlsm", false));
        // 加密的 docx / xlsx / xlsm / pptx（OLE2 含 EncryptedPackage）应准确报加密错误
        let encrypted = make_encrypted_ooxml_cfb();
        for ext in ["docx", "xlsx", "xlsm", "pptx"] {
            let err = extract_outcome(ext, &encrypted, false, &mut None).unwrap_err();
            assert!(
                err.to_string().contains("加密") && err.to_string().contains("密码"),
                "{ext}: {err}"
            );
        }

        // 合法最小 .xlsm 工作簿可正常抽取
        let xlsm = make_zip(&[
            (
                "[Content_Types].xml",
                br#"<?xml version="1.0" encoding="UTF-8"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Override PartName="/xl/workbook.xml" ContentType="application/vnd.ms-excel.sheet.macroEnabled.main+xml"/>
  <Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>
</Types>"#,
            ),
            (
                "_rels/.rels",
                br#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/>
</Relationships>"#,
            ),
            (
                "xl/workbook.xml",
                r#"<?xml version="1.0" encoding="UTF-8"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <sheets><sheet name="预算台账" sheetId="1" r:id="rId1"/></sheets>
</workbook>"#
                    .as_bytes(),
            ),
            (
                "xl/_rels/workbook.xml.rels",
                br#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
</Relationships>"#,
            ),
            (
                "xl/worksheets/sheet1.xml",
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>
<worksheet xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\">
  <sheetData><row r=\"1\"><c r=\"A1\" t=\"inlineStr\"><is><t>宏工作簿预算项2026</t></is></c></row></sheetData>
</worksheet>"
                    .as_bytes(),
            ),
        ]);
        let segs = extract("xlsm", &xlsm, false, &mut None).unwrap();
        assert!(segs.iter().any(|s| s.text.contains("宏工作簿预算项2026")));
    }

    #[test]
    fn docx_skips_mc_fallback_and_pptx_extracts_relaxed_slides_and_notes() {
        // DOCX 跳过 <mc:Fallback> 子树，避免文本框正文被重复抽取两遍
        let docx = make_zip(&[(
            "word/document.xml",
            r#"<w:document xmlns:w="urn:word" xmlns:mc="http://schemas.openxmlformats.org/markup-compatibility/2006">
  <w:body>
    <w:p>
      <mc:AlternateContent>
        <mc:Choice Requires="wps"><w:r><w:t>文本框唯一正文</w:t></w:r></mc:Choice>
        <mc:Fallback><w:r><w:t>文本框唯一正文</w:t></w:r><w:r><w:t>回退重复噪声</w:t></w:r></mc:Fallback>
      </mc:AlternateContent>
    </w:p>
  </w:body>
</w:document>"#
                .as_bytes(),
        )]);
        let docx_segs = extract("docx", &docx, false, &mut None).unwrap();
        assert_eq!(docx_segs.len(), 1);
        assert_eq!(docx_segs[0].text, "文本框唯一正文");

        // PPTX 支持 ./slides/、连字符文件名、反斜杠及演讲者备注 notesSlides
        let pptx = make_zip(&[
            (
                "ppt/presentation.xml",
                br#"<p:presentation xmlns:p="urn:p" xmlns:r="urn:r"><p:sldIdLst><p:sldId id="256" r:id="rId1"/></p:sldIdLst></p:presentation>"#,
            ),
            (
                "ppt/_rels/presentation.xml.rels",
                br#"<Relationships xmlns="urn:rel"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide" Target="./slides\slide-01.xml"/></Relationships>"#,
            ),
            (
                "ppt/slides/slide-01.xml",
                r#"<p:sld xmlns:p="urn:p" xmlns:a="urn:a"><p:cSld><p:spTree><p:sp><p:txBody><a:p><a:r><a:t>第一页汇报标题</a:t></a:r></a:p></p:txBody></p:sp></p:spTree></p:cSld></p:sld>"#
                    .as_bytes(),
            ),
            (
                "ppt/slides/_rels/slide-01.xml.rels",
                br#"<Relationships xmlns="urn:rel"><Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/notesSlide" Target="../notesSlides/notesSlide-01.xml"/></Relationships>"#,
            ),
            (
                "ppt/notesSlides/notesSlide-01.xml",
                r#"<p:notes xmlns:p="urn:p" xmlns:a="urn:a"><p:cSld><p:spTree><p:sp><p:txBody><a:p><a:r><a:t>演讲者补充备注关键词</a:t></a:r></a:p></p:txBody></p:sp></p:spTree></p:cSld></p:notes>"#
                    .as_bytes(),
            ),
        ]);
        let pptx_segs = extract("pptx", &pptx, false, &mut None).unwrap();
        assert_eq!(pptx_segs.len(), 1);
        assert!(pptx_segs[0].text.contains("第一页汇报标题"));
        assert!(pptx_segs[0].text.contains("演讲者补充备注关键词"));
    }

    #[test]
    fn bounded_worker_input_preserves_plain_text_and_truncation_warning() {
        let size = LOCAL_TEXT_INPUT + 4096;
        assert_eq!(worker_input_size("pdf", size as u64), size as u64);
        assert_eq!(worker_input_size("jsonl", 42), 42);
        let cancel = AtomicBool::new(false);
        for prefix in [
            &[][..],
            &[0xff, 0xfe][..],
            &[0xfe, 0xff][..],
            &[0xef, 0xbb, 0xbf][..],
        ] {
            let mut bytes = vec![b'A'; size];
            bytes[..prefix.len()].copy_from_slice(prefix);
            let cap = worker_input_size("jsonl", size as u64) as usize;
            assert_eq!(cap, LOCAL_TEXT_INPUT + 1);
            let full = local_plain_text(&bytes, &cancel).unwrap();
            let bounded = local_plain_text(&bytes[..cap], &cancel).unwrap();
            assert_eq!(full.warnings, bounded.warnings);
            assert_eq!(bounded.warnings, [LOCAL_TEXT_WARNING]);
            assert_eq!(full.segments.len(), bounded.segments.len());
            for (a, b) in full.segments.iter().zip(&bounded.segments) {
                assert_eq!(a.location, b.location);
                assert_eq!(a.text, b.text);
            }
        }
    }

    #[test]
    fn local_long_text_keeps_head_middle_and_tail_with_actual_line_numbers() {
        let filler = "常规系统运行日志明细记录条目 ABCDEF0123456789\n".repeat(60_800);
        let terms = [
            "首行重要标号_HEAD_2026",
            "正文中段独有标号_MIDDLE_2026",
            "正文末段独有标号_TAIL_2026",
        ];
        let text = format!(
            "{}\n{filler}\n{}\n{filler}\n{}\n",
            terms[0], terms[1], terms[2]
        );
        let out = extract_outcome("log", text.as_bytes(), false, &mut None).unwrap();
        assert!(text.len() > 7_000_000);
        assert!(out.warnings.is_empty());
        for (term, expected_line) in terms.into_iter().zip([1, 60_803, 121_605]) {
            assert!(
                out.segments.iter().any(|seg| {
                    let Location::Text { line } = seg.location else {
                        return false;
                    };
                    seg.text.find(term).is_some_and(|start| {
                        line + seg.text[..start].bytes().filter(|b| *b == b'\n').count() as u32
                            == expected_line
                    })
                }),
                "{term} 定位失败"
            );
        }
        let member = extract_archive_member_outcome(
            "log",
            text.as_bytes(),
            false,
            &mut None,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(
            member.warnings,
            ["纯文本超过 4 MiB 抽取上限，已保留前 4 MiB 正文"]
        );
        assert!(!member
            .segments
            .iter()
            .any(|seg| seg.text.contains(terms[2])));
    }

    #[test]
    fn local_text_with_heavy_json_escaping_stays_within_worker_frame() {
        let mut bytes = "首行\n".as_bytes().to_vec();
        bytes.resize(5 * 1024 * 1024, 0);
        bytes.extend_from_slice(b"\nTAIL");
        let out = extract_outcome("log", &bytes, false, &mut None).unwrap();
        assert_eq!(out.warnings, [LOCAL_TEXT_WARNING]);
        assert!(out.segments[0].text.starts_with("首行"));
        assert!(!out.segments.iter().any(|seg| seg.text.contains("TAIL")));
        assert!(serde_json::to_vec(&out).unwrap().len() <= MAX_WORKER_OUTPUT - 4096);
    }

    #[test]
    fn plain_text_lossy_recovers_bad_byte() {
        // UTF-8 文本夹杂个别非法字节时有损恢复并保留其余中文与告警。
        let mut corrupt_utf8 = "财政预算正文前段_".as_bytes().to_vec();
        corrupt_utf8.extend_from_slice(&[0xFF, 0xFE]);
        corrupt_utf8.extend_from_slice("_财政预算正文后段".as_bytes());
        let bad_out = extract_outcome("txt", &corrupt_utf8, false, &mut None).unwrap();
        assert!(bad_out
            .segments
            .iter()
            .any(|s| s.text.contains("财政预算正文前段") && s.text.contains("财政预算正文后段")));
        assert!(
            bad_out.warnings.iter().any(|w| w.contains("非法字节")),
            "{:?}",
            bad_out.warnings
        );
    }

    #[test]
    fn eml_decodes_raw_gb18030_header_and_marks_empty_body_scan_needs_ocr() {
        // 1. 未经 RFC2047 编码的原始 GB18030 邮件头解码
        let (gb_subject, _, _) = encoding_rs::GB18030.encode("关于财政专项检查的通知");
        let mut raw_eml = Vec::new();
        raw_eml.extend_from_slice(b"Subject: ");
        raw_eml.extend_from_slice(&gb_subject);
        raw_eml.extend_from_slice(b"\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n");
        raw_eml.extend_from_slice("正文段落内容".as_bytes());
        let out = extract_outcome("eml", &raw_eml, false, &mut None).unwrap();
        assert!(
            out.segments
                .iter()
                .any(|s| s.text.contains("关于财政专项检查的通知")),
            "{:?}",
            out.segments
        );

        // 2. 空正文 + 扫描图片附件在关闭 OCR 时正确置 needs_ocr = true
        let png_b64 = base64::encode(make_png(200, 200));
        let scan_eml = format!(
            "Subject: 扫描件转发\r\nContent-Type: multipart/mixed; boundary=\"S1\"\r\n\r\n--S1\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n   \r\n--S1\r\nContent-Type: image/png\r\nContent-Disposition: attachment; filename=\"scan.png\"\r\nContent-Transfer-Encoding: base64\r\n\r\n{png_b64}\r\n--S1--\r\n"
        );
        let scan_out = extract_outcome("eml", scan_eml.as_bytes(), false, &mut None).unwrap();
        assert!(scan_out.needs_ocr, "空正文+扫描附件应标记 needs_ocr=true");
    }

    #[test]
    fn pdf_decompressors_enforce_max_expanded_and_decode_valid_lzw_ascii85_rl() {
        // 1. FlateDecode 炸弹超限拦截
        let bomb_raw = vec![b'A'; 4096];
        let bomb_z = deflate_zlib(&bomb_raw);
        assert!(decompress_flate_raw_bounded(&bomb_z, 512).is_err());
        assert_eq!(
            decompress_flate_raw_bounded(&bomb_z, 8192).unwrap(),
            bomb_raw
        );

        // 2. ASCII85 正常解码与超限拦截 ("Man " -> "9jqo^")
        assert_eq!(decode_ascii85_bounded(b"9jqo^~>", 64).unwrap(), b"Man ");
        assert!(decode_ascii85_bounded(b"zzzz~>", 8).is_err());

        // 3. RunLengthDecode 正常解码与超限拦截
        // [254, b'X'] => 重复 (257-254)=3 次 'X', [1, b'A', b'B'] => 字面 2 字节 "AB", [128] => EOD
        assert_eq!(
            decode_run_length_bounded(&[254, b'X', 1, b'A', b'B', 128], 16).unwrap(),
            b"XXXAB"
        );
        assert!(decode_run_length_bounded(&[129, b'Z', 128], 64).is_err());

        // 4. LZWDecode MSB-first 正常解码与超限拦截
        // 9-bit 码流: CLEAR(256)=0x100, 'A'(65)=0x041, 'B'(66)=0x042, EOD(257)=0x101
        let codes: [u16; 4] = [256, 65, 66, 257];
        let mut lzw_bytes = Vec::new();
        let mut acc: u32 = 0;
        let mut bits: u32 = 0;
        for code in codes {
            acc = (acc << 9) | u32::from(code);
            bits += 9;
            while bits >= 8 {
                bits -= 8;
                lzw_bytes.push(((acc >> bits) & 0xFF) as u8);
            }
        }
        if bits > 0 {
            lzw_bytes.push(((acc << (8 - bits)) & 0xFF) as u8);
        }
        assert_eq!(decode_lzw_bounded(&lzw_bytes, true, 16).unwrap(), b"AB");
        assert!(decode_lzw_bounded(&lzw_bytes, true, 1).is_err());
    }

    #[test]
    fn pdf_ocr_enforces_page_budget_and_cancel() {
        use lopdf::{Dictionary, Object, Stream};
        let mut doc = lopdf::Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        let mut kids = Vec::new();
        // 构造 66 页扫描 PDF（每页 1 张 4×2 图像），验证 MAX_OCR_PAGES=64 预算生效
        let raw_rgb = vec![120_u8; 4 * 2 * 3];
        let compressed = deflate_zlib(&raw_rgb);
        for _ in 0..(MAX_OCR_PAGES + 2) {
            let mut img_dict = Dictionary::new();
            img_dict.set("Type", Object::Name(b"XObject".to_vec()));
            img_dict.set("Subtype", Object::Name(b"Image".to_vec()));
            img_dict.set("Width", Object::Integer(4));
            img_dict.set("Height", Object::Integer(2));
            img_dict.set("BitsPerComponent", Object::Integer(8));
            img_dict.set("ColorSpace", Object::Name(b"DeviceRGB".to_vec()));
            img_dict.set("Filter", Object::Name(b"FlateDecode".to_vec()));
            let img_id = doc.add_object(Stream::new(img_dict, compressed.clone()));
            let mut xobjects = Dictionary::new();
            xobjects.set("Im1", Object::Reference(img_id));
            let mut resources = Dictionary::new();
            resources.set("XObject", Object::Dictionary(xobjects));
            let mut page_dict = Dictionary::new();
            page_dict.set("Type", Object::Name(b"Page".to_vec()));
            page_dict.set("Parent", Object::Reference(pages_id));
            page_dict.set("Resources", Object::Dictionary(resources));
            let page_id = doc.add_object(page_dict);
            kids.push(Object::Reference(page_id));
        }
        let mut pages = Dictionary::new();
        pages.set("Type", Object::Name(b"Pages".to_vec()));
        pages.set("Kids", Object::Array(kids));
        pages.set("Count", Object::Integer((MAX_OCR_PAGES + 2) as i64));
        doc.objects.insert(pages_id, Object::Dictionary(pages));
        let mut catalog = Dictionary::new();
        catalog.set("Type", Object::Name(b"Catalog".to_vec()));
        catalog.set("Pages", Object::Reference(pages_id));
        let catalog_id = doc.add_object(catalog);
        doc.trailer.set("Root", Object::Reference(catalog_id));

        // 1. 正常执行在达到 MAX_OCR_PAGES 后停止并写入 partial warning
        let cancel = AtomicBool::new(false);
        let mut segs = Segments::default();
        let mut calls = 0_usize;
        extract_pdf_lopdf_with_ocr(&doc, true, &mut segs, &cancel, |_| {
            calls += 1;
            Ok(vec![TextLine {
                text: format!("第{calls}页扫描正文"),
                x: 1,
                y: 1,
                width: 10,
                height: 10,
                confidence: 0.99,
            }])
        })
        .unwrap();
        assert_eq!(calls, MAX_OCR_PAGES);
        assert!(
            segs.warnings
                .iter()
                .any(|w| w.contains("OCR 页数超过单文档上限")),
            "{:?}",
            segs.warnings
        );

        // 2. 取消标志置位后立即中断
        let canceled = AtomicBool::new(true);
        let mut canceled_segs = Segments::default();
        let err = extract_pdf_lopdf_with_ocr(&doc, true, &mut canceled_segs, &canceled, |_| {
            Ok(Vec::new())
        })
        .unwrap_err();
        assert!(err.to_string().contains("已取消"), "{err}");
    }

    #[test]
    fn zip_propagates_needs_ocr_and_preview_supports_nested_and_rejects_duplicates() {
        // 1. 含纯扫描图片的 ZIP 在关闭 OCR 时向上透传 needs_ocr=true
        let scan_zip = make_zip(&[("scans/page1.png", &make_png(200, 200))]);
        let scan_out = extract_outcome("zip", &scan_zip, false, &mut None).unwrap();
        assert!(scan_out.needs_ocr);

        // 2. preview_zip_member 支持嵌套路径 inner.zip!/doc.txt
        let inner = make_zip(&[("doc.txt", "嵌套压缩包内目标正文".as_bytes())]);
        let outer = make_zip(&[("inner.zip", &inner), ("other.txt", b"noise")]);
        let cancel = AtomicBool::new(false);
        let segs = preview_zip_member(&outer, "inner.zip!/doc.txt", &cancel).unwrap();
        assert!(segs.iter().any(|s| s.text.contains("嵌套压缩包内目标正文")));
        assert!(!segs.iter().any(|s| s.text.contains("noise")));

        // 3. 重名条目拒绝误预览：先写出两个等长不同名条目，再就地改写第二条目的 LFH/CDH 名称制造真实重名 ZIP
        let mut dup_zip = make_zip(&[("dup_a.txt", b"first"), ("dup_b.txt", b"second")]);
        let needle = b"dup_b.txt";
        let replacement = b"dup_a.txt";
        let mut patched = 0_usize;
        let mut pos = 0_usize;
        while pos + needle.len() <= dup_zip.len() {
            if &dup_zip[pos..pos + needle.len()] == needle {
                dup_zip[pos..pos + needle.len()].copy_from_slice(replacement);
                patched += 1;
                pos += needle.len();
            } else {
                pos += 1;
            }
        }
        assert_eq!(patched, 2, "应在本地头与中央目录头各替换一次条目名");
        let err = preview_zip_member(&dup_zip, "dup_a.txt", &cancel).unwrap_err();
        assert!(err.to_string().contains("重名成员"), "{err}");
    }
}
