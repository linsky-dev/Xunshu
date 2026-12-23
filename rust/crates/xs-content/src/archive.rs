//! 归档与压缩包流式解析模块。
//!
//! 分为两层安全边界：
//! 1. **纯 Rust 内存流式解析（供隔离工作进程 `xs-content-worker` 内部直接调用）**：
//!    - `.tar`：支持 USTAR / PAX（`x` / `g` 扩展头 `path` / `size`）/ GNU LongName（`L`），
//!      兼容 UTF-8 与 GB18030 文件名；
//!    - `.gz` / `.tgz`：基于 `flate2::read::MultiGzDecoder` 带上限流式解压，自动识别内部 TAR 归档
//!      （覆盖 `.tar.gz` / `.tgz`）或单文件压缩文本（覆盖 `.log.gz` / `.txt.gz` / `.sql.gz` / `.json.gz`）；
//!    - 支持 ZIP / TAR / GZ / TGZ 任意混合嵌套，严格受 `MAX_ARCHIVE_ENTRIES`、`MAX_EXPANDED`、
//!      `MAX_TEXT`、`MAX_SEGMENTS` 与 `MAX_ZIP_NESTING` 防炸弹预算约束。
//! 2. **宿主侧受限只读 `bsdtar` (`libarchive`) 桥接（仅在父协调层调用，绝不弱化 worker 隔离）**：
//!    - 覆盖 `.7z` / `.rar` / `.xz` / `.bz2` / `.zst` / `.cab` / `.iso`；
//!    - 使用只读列表、单成员输出或将归档转换成有界的 TAR 标准输出，不向磁盘释放成员；
//!    - 抽取出的字节交回隔离 `xs-content-worker` 完成正文解析并包装为 `Location::ArchiveEntry`。

use crate::{
    extract::{
        self, Location, Segment, Segments, MAX_ARCHIVE_ENTRIES, MAX_EXPANDED, MAX_INPUT,
        MAX_SEGMENTS, MAX_TEXT, MAX_ZIP_NESTING,
    },
    worker::{ExtractClient, WorkerFault},
};
use anyhow::{bail, ensure, Context, Result};
use flate2::read::MultiGzDecoder;
use std::{
    collections::HashMap,
    io::{Cursor, Read},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};
use xs_inference::Ocr;

const TAR_BLOCK_SIZE: usize = 512;
const MAX_TAR_META_BYTES: u64 = 64 * 1024;
const MAX_EXTERNAL_LIST_BYTES: usize = 16 * 1024 * 1024;
const MAX_EXTERNAL_STDERR_BYTES: usize = 8 * 1024;
/// Windows 外部 `bsdtar` 进程的 JobObject 内存上限（384 MiB）。
#[cfg(windows)]
const BSDTAR_MEMORY_LIMIT_BYTES: u64 = 384 * 1024 * 1024;
/// 单份外部归档（list + 全部成员或重打包）的总超时硬上限（60 秒）。
const EXTERNAL_ARCHIVE_TOTAL_TIMEOUT_CAP: Duration = Duration::from_secs(60);
const PREVIEW_ARCHIVE_MAX_ENTRY_BYTES: usize = 16 * 1024 * 1024;
const PREVIEW_ARCHIVE_MAX_TOTAL_BYTES: u64 = 32 * 1024 * 1024;
const PREVIEW_ARCHIVE_MAX_FILES: usize = 32;
const PREVIEW_ARCHIVE_TIMEOUT: Duration = Duration::from_secs(5);

/// 判断小写扩展名是否为需经宿主侧受限 `bsdtar` (`libarchive`) 解析的外部归档格式。
pub(crate) fn is_external_archive(extension: &str) -> bool {
    matches!(
        extension,
        "7z" | "rar" | "xz" | "bz2" | "zst" | "cab" | "iso"
    )
}

/// 判断小写扩展名是否为工作进程内可递归展开的嵌套归档容器。
pub(crate) fn is_nested_archive(extension: &str) -> bool {
    matches!(extension, "zip" | "tar" | "gz" | "tgz")
}

/// 校验归档内部路径安全性：禁止空路径、绝对路径、上级穿越与盘符前缀。
pub(crate) fn is_safe_archive_path(path: &str) -> bool {
    if path.is_empty() || path.contains('\0') || path.starts_with('/') || path.starts_with('\\') {
        return false;
    }
    let mut segments = path.split(['/', '\\']);
    if let Some(first) = segments.next() {
        if first == ".." || first.contains(':') {
            return false;
        }
    }
    !segments.any(|seg| seg == "..")
}

/// 规范化归档内部条目名：剥离前导 `./` 并拦截目录及非法路径。
pub(crate) fn sanitize_archive_entry_name(raw: &str) -> Option<String> {
    let trimmed = raw.trim_matches(['\r', '\n']);
    let mut normalized = trimmed.replace('\\', "/");
    while let Some(rest) = normalized.strip_prefix("./") {
        normalized = rest.to_owned();
    }
    if normalized.is_empty() || normalized.ends_with('/') {
        return None;
    }
    if !is_safe_archive_path(&normalized) {
        return None;
    }
    Some(normalized)
}

/// 从归档条目路径中提取文件末端小写扩展名（忽略目录名中的点号）。
pub(crate) fn entry_extension(entry_name: &str) -> String {
    let file_name = entry_name.rsplit(['/', '\\']).next().unwrap_or(entry_name);
    let Some((_, ext)) = file_name.rsplit_once('.') else {
        return String::new();
    };
    ext.to_ascii_lowercase()
}

/// 将归档条目字节解码为文件名：优先 UTF-8，回退 GB18030 兼容中文旧压缩包。
fn decode_archive_name(raw: &[u8]) -> String {
    let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
    let slice = &raw[..end];
    if let Ok(s) = std::str::from_utf8(slice) {
        s.to_owned()
    } else {
        encoding_rs::GB18030.decode(slice).0.into_owned()
    }
}

/// 检查 512 字节块是否全零（TAR 归档结束标志）。
fn is_zero_block(block: &[u8]) -> bool {
    block.iter().all(|&b| b == 0)
}

/// 验证 512 字节 TAR 头部校验和（兼容标准无符号与历史有符号实现）。
fn verify_tar_checksum(header: &[u8]) -> bool {
    if header.len() < TAR_BLOCK_SIZE || is_zero_block(header) {
        return false;
    }
    let Some(expected) = parse_tar_octal(&header[148..156]) else {
        return false;
    };
    let mut unsigned_sum: u64 = 0;
    let mut signed_sum: i64 = 0;
    for (idx, &b) in header[..TAR_BLOCK_SIZE].iter().enumerate() {
        let val = if (148..156).contains(&idx) { b' ' } else { b };
        unsigned_sum += u64::from(val);
        signed_sum += i64::from(val as i8);
    }
    expected == unsigned_sum || (signed_sum >= 0 && expected == signed_sum as u64)
}

/// 判断字节流前部是否具备有效 TAR 归档头部特征（USTAR 魔数或合法校验和）。
pub(crate) fn is_tar_header(bytes: &[u8]) -> bool {
    if bytes.len() < TAR_BLOCK_SIZE {
        return false;
    }
    let header = &bytes[..TAR_BLOCK_SIZE];
    if header[0] == 0 || is_zero_block(header) {
        return false;
    }
    let magic = &header[257..263];
    if magic == b"ustar\0" || magic == b"ustar " {
        return verify_tar_checksum(header);
    }
    verify_tar_checksum(header)
}

fn parse_tar_octal(field: &[u8]) -> Option<u64> {
    let mut started = false;
    let mut value: u64 = 0;
    for &b in field {
        if b == 0 || b == b' ' {
            if started {
                break;
            }
            continue;
        }
        if !(b'0'..=b'7').contains(&b) {
            return None;
        }
        started = true;
        value = value.checked_mul(8)?.checked_add(u64::from(b - b'0'))?;
    }
    started.then_some(value)
}

/// 解析 TAR 尺寸字段（兼容标准八进制及 GNU/PAX base-256 大尺寸编码）。
fn parse_tar_size(field: &[u8]) -> Option<u64> {
    if field.is_empty() {
        return None;
    }
    if field[0] & 0x80 != 0 {
        let mut value = u64::from(field[0] & 0x7F);
        for &b in &field[1..] {
            value = value.checked_shl(8)?.checked_add(u64::from(b))?;
        }
        return Some(value);
    }
    // 全零或全空格字段代表 0 字节
    if field.iter().all(|&b| b == 0 || b == b' ') {
        return Some(0);
    }
    parse_tar_octal(field)
}

/// 解析 POSIX PAX 扩展头（格式：`<len> <key>=<value>\n`）。
fn parse_pax_records(data: &[u8]) -> HashMap<String, Vec<u8>> {
    let mut map = HashMap::new();
    let mut pos = 0_usize;
    while pos < data.len() {
        let Some(space_rel) = data[pos..].iter().position(|&b| b == b' ') else {
            break;
        };
        let Ok(len_str) = std::str::from_utf8(&data[pos..pos + space_rel]) else {
            break;
        };
        let Ok(rec_len) = len_str.parse::<usize>() else {
            break;
        };
        if rec_len < space_rel + 2 || pos + rec_len > data.len() {
            break;
        }
        let body = &data[pos + space_rel + 1..pos + rec_len];
        let body = body.strip_suffix(b"\n").unwrap_or(body);
        if let Some(eq) = body.iter().position(|&b| b == b'=') {
            if let Ok(key) = std::str::from_utf8(&body[..eq]) {
                map.insert(key.to_owned(), body[eq + 1..].to_vec());
            }
        }
        pos += rec_len;
    }
    map
}

/// 纯 Rust 流式解析 `.tar` 归档（USTAR / PAX `x`/`g` / GNU LongName `L`）。
pub(crate) fn extract_tar_archive(
    bytes: &[u8],
    ocr: bool,
    recognizer: &mut Option<Ocr>,
    depth: u8,
    budget: &mut u64,
    result: &mut Segments,
    cancel: &AtomicBool,
) -> Result<()> {
    ensure!(bytes.len() >= TAR_BLOCK_SIZE, "无效的 TAR 归档（长度不足）");

    let mut pos = 0_usize;
    let mut entries_seen = 0_usize;
    let mut saw_any_header = false;
    let mut global_pax_path: Option<String> = None;
    let mut next_pax_path: Option<String> = None;
    let mut next_pax_size: Option<u64> = None;
    let mut next_gnu_long_name: Option<String> = None;

    while pos + TAR_BLOCK_SIZE <= bytes.len() {
        ensure!(!cancel.load(Ordering::Acquire), "归档抽取任务已取消");
        let header = &bytes[pos..pos + TAR_BLOCK_SIZE];
        if is_zero_block(header) {
            break;
        }
        if !verify_tar_checksum(header) {
            if !saw_any_header {
                bail!("无效的 TAR 归档头部校验和");
            }
            result.add_warning("归档后续头部校验失败，仅收录有效部分");
            break;
        }
        saw_any_header = true;
        pos += TAR_BLOCK_SIZE;

        let raw_size = parse_tar_size(&header[124..136]).context("TAR 条目大小字段无效")?;
        let typeflag = header[156];
        let effective_size = if matches!(typeflag, b'x' | b'g' | b'L' | b'K') {
            raw_size
        } else {
            next_pax_size.take().unwrap_or(raw_size)
        };

        let padded_u64 = effective_size
            .div_ceil(TAR_BLOCK_SIZE as u64)
            .checked_mul(TAR_BLOCK_SIZE as u64)
            .context("TAR 条目块对齐溢出")?;
        let Ok(data_len) = usize::try_from(effective_size) else {
            break;
        };
        let Ok(padded_len) = usize::try_from(padded_u64) else {
            break;
        };
        if pos
            .checked_add(data_len)
            .is_none_or(|end| end > bytes.len())
        {
            // 归档尾部被截断时安全终止，保留已抽取的正文
            result.add_warning("归档尾部不完整，仅收录有效部分");
            break;
        }
        let payload = &bytes[pos..pos + data_len];
        pos = pos.saturating_add(padded_len);

        match typeflag {
            b'x' => {
                if effective_size <= MAX_TAR_META_BYTES {
                    let records = parse_pax_records(payload);
                    if let Some(p) = records.get("path") {
                        next_pax_path = Some(decode_archive_name(p));
                    }
                    if let Some(s) = records.get("size") {
                        if let Some(sz) = std::str::from_utf8(s)
                            .ok()
                            .and_then(|v| v.trim().parse::<u64>().ok())
                        {
                            next_pax_size = Some(sz);
                        }
                    }
                }
                continue;
            }
            b'g' => {
                if effective_size <= MAX_TAR_META_BYTES {
                    let records = parse_pax_records(payload);
                    if let Some(p) = records.get("path") {
                        global_pax_path = Some(decode_archive_name(p));
                    }
                }
                continue;
            }
            b'L' => {
                if effective_size <= MAX_TAR_META_BYTES {
                    next_gnu_long_name = Some(decode_archive_name(payload));
                }
                continue;
            }
            b'K' => {
                // GNU LongLink 仅用于符号链接目标，跳过即可
                continue;
            }
            b'0' | 0 => {
                entries_seen += 1;
                if entries_seen > MAX_ARCHIVE_ENTRIES {
                    result.add_warning("归档成员数量超过上限，仅收录部分成员");
                    break;
                }

                let pax_name = next_pax_path.take();
                let gnu_name = next_gnu_long_name.take();
                let raw_name = if let Some(name) = pax_name {
                    name
                } else if let Some(name) = gnu_name {
                    name
                } else {
                    let name = decode_archive_name(&header[0..100]);
                    let prefix = decode_archive_name(&header[345..500]);
                    if !prefix.is_empty() {
                        format!("{prefix}/{name}")
                    } else if !name.is_empty() {
                        name
                    } else {
                        global_pax_path.clone().unwrap_or_default()
                    }
                };

                let Some(clean_name) = sanitize_archive_entry_name(&raw_name) else {
                    continue;
                };
                let ext = entry_extension(&clean_name);
                if ext.is_empty() {
                    continue;
                }
                if !ocr && extract::is_image(&ext) {
                    result.mark_needs_ocr();
                    result
                        .add_warning(format!("归档成员「{clean_name}」为图片，需要开启 OCR 识别"));
                    continue;
                }
                if !extract::supports(&ext, ocr) {
                    continue;
                }
                if is_nested_archive(&ext) && depth + 1 >= MAX_ZIP_NESTING {
                    continue;
                }
                if effective_size > *budget || effective_size > MAX_INPUT as u64 {
                    result.add_warning("归档成员超出展开预算，已跳过");
                    continue;
                }
                *budget = budget.saturating_sub(effective_size);

                match extract::extract_outcome_inner_with_cancel(
                    &ext,
                    payload,
                    ocr,
                    recognizer,
                    depth + 1,
                    budget,
                    cancel,
                ) {
                    Ok(outcome) => {
                        if outcome.needs_ocr {
                            result.mark_needs_ocr();
                        }
                        for warn in outcome.warnings {
                            result.add_warning(format!("归档成员「{clean_name}」：{warn}"));
                        }
                        if result.push_wrapped(&clean_name, outcome.segments).is_err() {
                            result.add_warning("归档正文超过上限，仅收录部分正文");
                            break;
                        }
                    }
                    Err(err) if cancel.load(Ordering::Acquire) => return Err(err),
                    Err(err) => {
                        result.add_warning(format!("归档成员「{clean_name}」未收录：{err}"));
                    }
                }
            }
            _ => {
                // 跳过目录（'5'）、链接（'1'/'2'）等非普通文件条目，并清除挂起的单条目扩展名
                next_pax_path = None;
                next_gnu_long_name = None;
            }
        }
    }
    Ok(())
}

/// 纯 Rust 流式解析 `.gz` / `.tgz`：
/// - 受 `MAX_EXPANDED` 与 `MAX_INPUT` 严格限制，防止 GZIP 解压炸弹；
/// - 若解压后满足 TAR 头部特征，自动转交 `extract_tar_archive`（完整支持 `.tar.gz` / `.tgz`）；
/// - 否则按纯文本（UTF-8 / UTF-16 BOM / GB18030）抽取正文（覆盖 `.log.gz` / `.txt.gz` / `.sql.gz` 等）。
pub(crate) fn extract_gz_archive(
    bytes: &[u8],
    ocr: bool,
    recognizer: &mut Option<Ocr>,
    depth: u8,
    budget: &mut u64,
    result: &mut Segments,
    cancel: &AtomicBool,
) -> Result<()> {
    ensure!(!cancel.load(Ordering::Acquire), "归档抽取任务已取消");
    let max_read = (*budget).min(MAX_INPUT as u64);
    let mut decoder = MultiGzDecoder::new(Cursor::new(bytes));
    let mut decompressed = Vec::new();
    decoder
        .by_ref()
        .take(max_read.saturating_add(1))
        .read_to_end(&mut decompressed)
        .context("GZIP 压缩流解码失败或文件已损坏")?;
    ensure!(
        (decompressed.len() as u64) <= max_read,
        "GZIP 压缩流展开大小超出预算"
    );
    *budget = budget.saturating_sub(decompressed.len() as u64);
    if decompressed.is_empty() {
        return Ok(());
    }
    if is_tar_header(&decompressed) {
        return extract_tar_archive(
            &decompressed,
            ocr,
            recognizer,
            depth,
            budget,
            result,
            cancel,
        );
    }
    // 无成员类型的压缩流可能是代码或日志，不能猜测为 TXT。仅解析有明确条目名称的 TAR。
    Ok(())
}

// ---------------------------------------------------------------------------
// 宿主侧受限只读 `bsdtar` (`libarchive`) 桥接（仅在父协调层调用）
// ---------------------------------------------------------------------------

/// 定位系统内置只读归档工具（Windows 优先 `System32\tar.exe`，Linux/macOS 优先 `bsdtar`/`tar`）。
pub(crate) fn find_bsdtar() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        let system_tar = PathBuf::from(r"C:\Windows\System32\tar.exe");
        if system_tar.is_file() {
            return Some(system_tar);
        }
        if let Some(path_var) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&path_var) {
                for name in ["bsdtar.exe", "tar.exe"] {
                    let cand = dir.join(name);
                    if cand.is_file() {
                        return Some(cand);
                    }
                }
            }
        }
        None
    }
    #[cfg(not(windows))]
    {
        for cand in [
            "/usr/bin/bsdtar",
            "/usr/local/bin/bsdtar",
            "/usr/bin/tar",
            "/bin/tar",
        ] {
            let p = PathBuf::from(cand);
            if p.is_file() {
                return Some(p);
            }
        }
        None
    }
}

/// 为 `bsdtar` 参数转义 fnmatch 通配符（如政务文件名常见的 `[2026]`、`*`、`?`），避免误匹配。
fn escape_bsdtar_pattern(entry: &str) -> String {
    let mut out = String::with_capacity(entry.len() + 8);
    for ch in entry.chars() {
        if matches!(ch, '\\' | '*' | '?' | '[' | ']') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// 以受限环境、隐藏窗口、严格字节上限与超时策略执行只读 `bsdtar` 命令并捕获标准输出。
fn run_bsdtar_capture(
    tool: &Path,
    args: &[&std::ffi::OsStr],
    max_stdout: usize,
    timeout: Duration,
    cancel: &AtomicBool,
) -> Result<Vec<u8>> {
    capture_archive_output(tool, args, max_stdout, timeout, cancel, false)
}

fn capture_archive_output(
    tool: &Path,
    args: &[&std::ffi::OsStr],
    max_stdout: usize,
    timeout: Duration,
    cancel: &AtomicBool,
    allow_prefix: bool,
) -> Result<Vec<u8>> {
    ensure!(!cancel.load(Ordering::Acquire), "归档抽取任务已取消");

    let mut cmd = Command::new(tool);
    cmd.args(args)
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    #[cfg(windows)]
    let (mut child, containment) =
        crate::worker::platform::spawn(cmd, BSDTAR_MEMORY_LIMIT_BYTES)
            .with_context(|| format!("无法在受限作业对象中启动只读归档工具 {}", tool.display()))?;
    #[cfg(not(windows))]
    let mut child = cmd
        .spawn()
        .with_context(|| format!("无法启动只读归档工具 {}", tool.display()))?;

    let stdout_pipe = child.stdout.take().context("无法获取归档工具标准输出")?;
    let stderr_pipe = child.stderr.take().context("无法获取归档工具错误输出")?;

    let stdout_task = thread::spawn(move || -> std::io::Result<Vec<u8>> {
        let mut buf = Vec::new();
        stdout_pipe
            .take((max_stdout as u64).saturating_add(1))
            .read_to_end(&mut buf)?;
        Ok(buf)
    });
    let stderr_task = thread::spawn(move || -> Vec<u8> {
        let mut buf = Vec::new();
        let _ = stderr_pipe
            .take(MAX_EXTERNAL_STDERR_BYTES as u64)
            .read_to_end(&mut buf);
        buf
    });

    let start = Instant::now();
    let status = loop {
        if cancel.load(Ordering::Acquire) {
            #[cfg(windows)]
            containment.kill_all();
            let _ = child.kill();
            let _ = child.wait();
            let _ = stdout_task.join();
            let _ = stderr_task.join();
            bail!("归档抽取任务已取消");
        }
        if start.elapsed() >= timeout {
            #[cfg(windows)]
            containment.kill_all();
            let _ = child.kill();
            let _ = child.wait();
            let _ = stdout_task.join();
            let _ = stderr_task.join();
            bail!("外部归档解析超时（超过 {} 毫秒）", timeout.as_millis());
        }
        if let Some(status) = child.try_wait()? {
            break status;
        }
        thread::sleep(Duration::from_millis(2));
    };

    let stdout = stdout_task
        .join()
        .map_err(|_| anyhow::anyhow!("归档标准输出读取线程异常"))??;
    let stderr = stderr_task.join().unwrap_or_default();

    // 达到限制后读取端关闭管道，工具可能报告写入失败。仅整包转换允许取有界前缀，
    // 调用方必须验证 TAR 并明确标记部分收录。单成员和目录列表仍拒绝截断。
    if allow_prefix && stdout.len() > max_stdout {
        return Ok(stdout);
    }
    if !status.success() {
        let err_text = decode_archive_name(&stderr);
        let lower = err_text.to_ascii_lowercase();
        if lower.contains("passphrase") || lower.contains("password") || lower.contains("encrypted")
        {
            bail!("外部归档已加密，不支持密码压缩包正文抽取");
        }
        if lower.contains("unrecognized archive")
            || lower.contains("damaged")
            || lower.contains("corrupt")
            || lower.contains("truncated")
            || lower.contains("error opening archive")
            || lower.contains("failed to open")
        {
            bail!("外部归档文件已损坏或格式不受支持");
        }
        let detail: String = err_text.trim().chars().take(160).collect();
        if detail.is_empty() {
            bail!("外部归档解析失败（退出码 {:?}）", status.code());
        }
        bail!("外部归档解析失败：{detail}");
    }

    ensure!(stdout.len() <= max_stdout, "外部归档条目展开大小超出预算");
    Ok(stdout)
}

/// 列出外部归档中的所有条目原始名称（纯内存 `-tf`，不落盘）。
fn list_external_entries(
    tool: &Path,
    archive_path: &Path,
    timeout: Duration,
    cancel: &AtomicBool,
) -> Result<Vec<String>> {
    let args = [std::ffi::OsStr::new("-tf"), archive_path.as_os_str()];
    let raw = run_bsdtar_capture(tool, &args, MAX_EXTERNAL_LIST_BYTES, timeout, cancel)?;
    let mut entries = Vec::new();
    for line in raw.split(|&b| b == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.is_empty() {
            continue;
        }
        entries.push(decode_archive_name(line));
        if entries.len() >= MAX_ARCHIVE_ENTRIES {
            break;
        }
    }
    Ok(entries)
}

/// 流式提取外部归档单个条目字节到内存（`-xOf <archive> -- <pattern>`，绝不落盘）。
fn extract_external_entry_bytes(
    tool: &Path,
    archive_path: &Path,
    raw_entry: &str,
    max_bytes: usize,
    timeout: Duration,
    cancel: &AtomicBool,
) -> Result<Vec<u8>> {
    let escaped = escape_bsdtar_pattern(raw_entry);
    let args = [
        std::ffi::OsStr::new("-xOf"),
        archive_path.as_os_str(),
        std::ffi::OsStr::new("--"),
        std::ffi::OsStr::new(&escaped),
    ];
    match run_bsdtar_capture(tool, &args, max_bytes, timeout, cancel) {
        Ok(bytes) => Ok(bytes),
        Err(first_err) if escaped != raw_entry => {
            // 兼容部分未将 fnmatch 应用于字面反斜杠的 tar 实现
            let fallback_args = [
                std::ffi::OsStr::new("-xOf"),
                archive_path.as_os_str(),
                std::ffi::OsStr::new("--"),
                std::ffi::OsStr::new(raw_entry),
            ];
            run_bsdtar_capture(tool, &fallback_args, max_bytes, timeout, cancel)
                .map_err(|_| first_err)
        }
        Err(err) => Err(err),
    }
}

// Windows 系统 bsdtar 只从 @ 后指定的归档读取，输出到管道。避免为每个成员
// 启一个进程、从头解压同一个压缩流。输入始终是已校验的本地绝对路径。
#[cfg(windows)]
fn repack_for_worker(
    tool: &Path,
    path: &Path,
    timeout: Duration,
    cancel: &AtomicBool,
) -> Result<Vec<u8>> {
    use std::ffi::{OsStr, OsString};
    ensure!(path.is_absolute(), "归档路径必须为绝对路径");
    let mut input = OsString::from("@");
    input.push(path);
    let args = [
        OsStr::new("-cf"),
        OsStr::new("-"),
        OsStr::new("--format"),
        OsStr::new("pax"),
        input.as_os_str(),
    ];
    // 最后一字节用作截断标志，输出总量始终不超过工作进程输入上限。
    let bytes = capture_archive_output(tool, &args, MAX_INPUT - 1, timeout, cancel, true)?;
    ensure!(is_tar_header(&bytes), "归档转换未返回有效的 TAR 数据");
    Ok(bytes)
}

/// 在父协调层通过受限只读 `bsdtar` 流式提取外部归档条目，并送入隔离 `xs-content-worker` 完成正文解析。
pub(crate) fn extract_external_archive_via_worker(
    archive_path: &Path,
    extractor: &mut ExtractClient,
    ocr_enabled: bool,
    timeout: Duration,
    cancel: &AtomicBool,
) -> Result<extract::ExtractionOutcome> {
    let tool = find_bsdtar()
        .context("系统缺少只读归档工具（bsdtar/tar），无法解析 7z/rar/xz/bz2/zst/cab/iso 压缩包")?;
    let started = Instant::now();
    let total_budget = timeout.min(EXTERNAL_ARCHIVE_TOTAL_TIMEOUT_CAP);
    let deadline = started + total_budget;
    let remaining_time = || deadline.checked_duration_since(Instant::now());

    let list_timeout = remaining_time().context("外部归档解析超出总时限")?;
    let entries = list_external_entries(&tool, archive_path, list_timeout, cancel)?;
    #[cfg(windows)]
    if entries.len() > 8 {
        let repack_timeout = remaining_time().context("外部归档转换超出总时限")?;
        let bytes = repack_for_worker(&tool, archive_path, repack_timeout, cancel)?;
        let limited = bytes.len() == MAX_INPUT;
        let mut outcome = extractor.extract_outcome("tar", bytes, ocr_enabled, cancel)?;
        if limited {
            outcome
                .warnings
                .push("归档转换已达展开上限，仅收录前段完整成员".to_owned());
        }
        return Ok(outcome);
    }

    let mut remaining_budget = MAX_EXPANDED;
    let mut total_text_bytes = 0_usize;
    let mut segments = Vec::new();
    let mut warnings = Vec::new();
    let mut needs_ocr = false;
    let mut incomplete = false;
    let mut push_warning = |msg: String| {
        if warnings.len() < 32 && !warnings.iter().any(|w| w == &msg) {
            warnings.push(msg.chars().take(256).collect());
        }
    };

    for raw_entry in entries {
        ensure!(!cancel.load(Ordering::Acquire), "正文任务已取消");
        let Some(entry_timeout) = remaining_time() else {
            incomplete = true;
            push_warning("外部归档解析触及总超时上限，仅收录已提取成员".into());
            break;
        };
        let Some(clean_name) = sanitize_archive_entry_name(&raw_entry) else {
            continue;
        };
        let ext = entry_extension(&clean_name);
        if ext.is_empty() {
            continue;
        }
        if !ocr_enabled && extract::is_image(&ext) {
            needs_ocr = true;
            push_warning(format!("归档成员「{clean_name}」为图片，需要开启 OCR 识别"));
            continue;
        }
        if !extract::supports(&ext, ocr_enabled) {
            continue;
        }
        let max_entry = remaining_budget.min(MAX_INPUT as u64) as usize;
        if max_entry == 0 {
            incomplete = true;
            break;
        }

        let entry_bytes = match extract_external_entry_bytes(
            &tool,
            archive_path,
            &raw_entry,
            max_entry,
            entry_timeout,
            cancel,
        ) {
            Ok(b) => b,
            Err(_) if cancel.load(Ordering::Acquire) => bail!("正文任务已取消"),
            // 单条目提取失败（如个别加密/损坏/超限条目）跳过继续其余条目并记录告警
            Err(err) => {
                incomplete = true;
                push_warning(format!("归档成员「{clean_name}」读取失败：{err}"));
                continue;
            }
        };
        remaining_budget = remaining_budget.saturating_sub(entry_bytes.len() as u64);

        // 与顶层 ocr_sensitive_extension 保持一致，覆盖 mht/mhtml/eml/pdf/ofd/嵌套归档及图片
        let entry_ocr = ocr_enabled && crate::ocr_sensitive_extension(&ext);
        let inner_outcome =
            match extractor.extract_archive_member(&ext, entry_bytes, entry_ocr, cancel) {
                Ok(outcome) => outcome,
                Err(err) if err.is::<WorkerFault>() => return Err(err),
                Err(_) if cancel.load(Ordering::Acquire) => bail!("正文任务已取消"),
                // 单条目正文解析失败隔离并保留成员级告警，不静默丢弃 OCR/格式错误
                Err(err) => {
                    incomplete = true;
                    push_warning(format!("归档成员「{clean_name}」未收录：{err}"));
                    continue;
                }
            };

        needs_ocr |= inner_outcome.needs_ocr;
        for warn in inner_outcome.warnings {
            push_warning(format!("归档成员「{clean_name}」：{warn}"));
        }

        let mut budget_hit = false;
        for part in inner_outcome.segments {
            if part.text.trim().is_empty() {
                continue;
            }
            if total_text_bytes + part.text.len() > MAX_TEXT || segments.len() >= MAX_SEGMENTS {
                budget_hit = true;
                break;
            }
            total_text_bytes += part.text.len();
            segments.push(Segment {
                location: Location::ArchiveEntry {
                    entry: clean_name.clone(),
                    inner: Box::new(part.location),
                },
                text: part.text,
            });
        }
        if budget_hit {
            incomplete = true;
            break;
        }
    }

    if incomplete && warnings.is_empty() {
        warnings.push("归档部分成员读取失败或超过时间、大小限制".into());
    }
    Ok(extract::ExtractionOutcome {
        segments,
        warnings,
        needs_ocr,
    })
}

/// 面向界面实时预览的外部归档快速只读分段抽取（纯内存，受条目数、体积、超时与取消信号保护）。
pub(crate) fn preview_external_archive_segments(
    archive_path: &Path,
    max_chars: usize,
    focus_terms: &[String],
    focus_location: Option<&Location>,
    cancel: &AtomicBool,
) -> Result<Vec<(Location, String)>> {
    ensure!(!cancel.load(Ordering::Acquire), "预览已取消");
    if max_chars == 0 {
        return Ok(Vec::new());
    }
    let tool = find_bsdtar().context("系统缺少只读归档工具（bsdtar/tar），无法预览该外部压缩包")?;
    let started = Instant::now();
    let deadline = started + PREVIEW_ARCHIVE_TIMEOUT;
    let remaining_time = || deadline.checked_duration_since(Instant::now());

    let mut entries = list_external_entries(&tool, archive_path, PREVIEW_ARCHIVE_TIMEOUT, cancel)
        .map_err(|err| {
        if cancel.load(Ordering::Acquire) {
            anyhow::anyhow!("预览已取消")
        } else {
            err
        }
    })?;

    // 若指定了归档内聚焦成员，仅定位并解压该目标成员，提取后立即停止，不再解压其余无关条目。
    let focus_entry = match focus_location {
        Some(Location::ArchiveEntry { entry, inner }) => Some((entry.as_str(), inner.as_ref())),
        _ => None,
    };
    if let Some((target, _)) = focus_entry {
        if let Some(pos) = entries
            .iter()
            .position(|raw| sanitize_archive_entry_name(raw).as_deref() == Some(target))
        {
            let item = entries.swap_remove(pos);
            entries.clear();
            entries.push(item);
        } else {
            return Ok(Vec::new());
        }
    }

    let has_focus = focus_location.is_some() || focus_terms.iter().any(|t| !t.trim().is_empty());
    let mut remaining_bytes = PREVIEW_ARCHIVE_MAX_TOTAL_BYTES;
    let mut collected_chars = 0_usize;
    let mut scanned = 0_usize;
    let mut out = Vec::new();

    for raw_entry in entries {
        ensure!(!cancel.load(Ordering::Acquire), "预览已取消");
        if scanned >= PREVIEW_ARCHIVE_MAX_FILES || remaining_bytes == 0 {
            break;
        }
        let Some(entry_timeout) = remaining_time() else {
            break;
        };
        if !has_focus && collected_chars > max_chars {
            break;
        }
        let Some(clean_name) = sanitize_archive_entry_name(&raw_entry) else {
            continue;
        };
        let ext = entry_extension(&clean_name);
        if ext.is_empty() || !extract::supports(&ext, false) {
            continue;
        }
        scanned += 1;

        let max_entry = remaining_bytes.min(PREVIEW_ARCHIVE_MAX_ENTRY_BYTES as u64) as usize;
        let entry_bytes = match extract_external_entry_bytes(
            &tool,
            archive_path,
            &raw_entry,
            max_entry,
            entry_timeout,
            cancel,
        ) {
            Ok(bytes) => bytes,
            Err(_) if cancel.load(Ordering::Acquire) => bail!("预览已取消"),
            Err(_) => {
                if focus_entry.is_some() {
                    break;
                }
                continue;
            }
        };
        remaining_bytes = remaining_bytes.saturating_sub(entry_bytes.len() as u64);

        let inner_parts = match (ext.as_str(), focus_entry) {
            ("zip", Some((_, inner_loc @ Location::ArchiveEntry { .. }))) => {
                if let Some((chain, _)) = crate::archive_member_key("zip", inner_loc) {
                    let nested_target = chain.join("!/");
                    match extract::preview_zip_member(&entry_bytes, &nested_target, cancel) {
                        Ok(parts) => parts,
                        Err(_) if cancel.load(Ordering::Acquire) => bail!("预览已取消"),
                        Err(_) => break,
                    }
                } else {
                    match extract::extract_with_cancel(&ext, &entry_bytes, false, &mut None, cancel)
                    {
                        Ok(parts) => parts,
                        Err(_) if cancel.load(Ordering::Acquire) => bail!("预览已取消"),
                        Err(_) => break,
                    }
                }
            }
            _ => match extract::extract_with_cancel(&ext, &entry_bytes, false, &mut None, cancel) {
                Ok(parts) => parts,
                Err(_) if cancel.load(Ordering::Acquire) => bail!("预览已取消"),
                Err(_) => {
                    if focus_entry.is_some() {
                        break;
                    }
                    continue;
                }
            },
        };
        for part in inner_parts {
            ensure!(!cancel.load(Ordering::Acquire), "预览已取消");
            let trimmed = part.text.trim();
            if trimmed.is_empty() {
                continue;
            }
            collected_chars = collected_chars.saturating_add(trimmed.chars().count());
            out.push((
                Location::ArchiveEntry {
                    entry: clean_name.clone(),
                    inner: Box::new(part.location),
                },
                trimmed.to_owned(),
            ));
            if !has_focus && collected_chars > max_chars {
                break;
            }
        }
        // 已提取聚焦成员后立即提前返回，不再继续解压归档内其余无关成员。
        if focus_entry.is_some() {
            break;
        }
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{write::GzEncoder, Compression};
    use std::io::Write;

    /// 构造标准 USTAR / PAX / GNU LongName TAR 字节流供单元测试使用。
    fn write_tar_header(out: &mut Vec<u8>, name: &[u8], size: u64, typeflag: u8, prefix: &[u8]) {
        let mut hdr = [0_u8; TAR_BLOCK_SIZE];
        let n_len = name.len().min(100);
        hdr[..n_len].copy_from_slice(&name[..n_len]);
        hdr[100..108].copy_from_slice(b"0000644\0");
        hdr[108..116].copy_from_slice(b"0000000\0");
        hdr[116..124].copy_from_slice(b"0000000\0");
        let size_oct = format!("{size:011o}\0");
        hdr[124..136].copy_from_slice(size_oct.as_bytes());
        hdr[136..148].copy_from_slice(b"00000000000\0");
        hdr[148..156].fill(b' ');
        hdr[156] = typeflag;
        hdr[257..263].copy_from_slice(b"ustar\0");
        hdr[263..265].copy_from_slice(b"00");
        let p_len = prefix.len().min(155);
        hdr[345..345 + p_len].copy_from_slice(&prefix[..p_len]);
        let sum: u64 = hdr.iter().map(|&b| u64::from(b)).sum();
        let sum_oct = format!("{sum:06o}\0 ");
        hdr[148..156].copy_from_slice(sum_oct.as_bytes());
        out.extend_from_slice(&hdr);
    }

    fn write_tar_payload(out: &mut Vec<u8>, data: &[u8]) {
        out.extend_from_slice(data);
        let rem = data.len() % TAR_BLOCK_SIZE;
        if rem != 0 {
            out.extend(std::iter::repeat_n(0_u8, TAR_BLOCK_SIZE - rem));
        }
    }

    fn make_pax_record(key: &str, value: &str) -> Vec<u8> {
        let body = format!(" {key}={value}\n");
        let mut len = body.len() + 1;
        loop {
            let candidate = format!("{len}{body}");
            if candidate.len() == len {
                return candidate.into_bytes();
            }
            len = candidate.len();
        }
    }

    #[test]
    fn parses_ustar_pax_gnu_longname_and_gb18030_tar_entries() {
        let mut tar = Vec::new();

        // 1. PAX 扩展长路径（含中文）
        let pax_path = format!("政务归档/{}/细则通知.txt", "深层目录".repeat(12));
        let pax_data = make_pax_record("path", &pax_path);
        write_tar_header(&mut tar, b"PaxHeader", pax_data.len() as u64, b'x', b"");
        write_tar_payload(&mut tar, &pax_data);
        let content1 = "PAX长路径中文公文正文内容".as_bytes();
        write_tar_header(&mut tar, b"short.txt", content1.len() as u64, b'0', b"");
        write_tar_payload(&mut tar, content1);

        // 2. GNU LongName（含中文与 ./ 前缀）
        let mut gnu_path = format!("./附件/{}/方案.txt", "年度规划".repeat(12)).into_bytes();
        gnu_path.push(0);
        write_tar_header(&mut tar, b"././@LongLink", gnu_path.len() as u64, b'L', b"");
        write_tar_payload(&mut tar, &gnu_path);
        let content2 = "GNU长文件名Markdown内容".as_bytes();
        write_tar_header(&mut tar, b"trunc.txt", content2.len() as u64, b'0', b"");
        write_tar_payload(&mut tar, content2);

        // 3. GB18030 文件名（模拟老式 Windows tar 归档）
        let (gb_name, _, _) = encoding_rs::GB18030.encode("预算表.csv");
        let content3 = "项目,金额\n专项补贴,5000".as_bytes();
        write_tar_header(&mut tar, &gb_name, content3.len() as u64, b'0', b"");
        write_tar_payload(&mut tar, content3);

        // 4. 恶意路径穿越条目应被拦截跳过
        let evil = b"should be skipped";
        write_tar_header(&mut tar, b"../evil.txt", evil.len() as u64, b'0', b"");
        write_tar_payload(&mut tar, evil);

        // 结束零块
        tar.extend(std::iter::repeat_n(0_u8, TAR_BLOCK_SIZE * 2));

        assert!(is_tar_header(&tar));
        let segs = extract::extract("tar", &tar, false, &mut None).unwrap();
        assert!(segs.iter().any(|s| {
            matches!(&s.location, Location::ArchiveEntry { entry, .. } if entry == &pax_path)
                && s.text.contains("PAX长路径中文公文正文内容")
        }));
        assert!(segs.iter().any(|s| {
            matches!(&s.location, Location::ArchiveEntry { entry, .. } if entry.starts_with("附件/") && entry.ends_with("/方案.txt"))
                && s.text.contains("GNU长文件名Markdown内容")
        }));
        assert!(segs.iter().any(|s| {
            matches!(&s.location, Location::ArchiveEntry { entry, .. } if entry == "预算表.csv")
                && s.text.contains("专项补贴\t5000")
        }));
        assert!(!segs.iter().any(|s| s.text.contains("should be skipped")));
    }

    #[test]
    fn parses_tgz_and_plain_gz_text_and_nested_zip_tar_mix() {
        // 1. 构造内部 ZIP
        let mut inner_zip_cur = Cursor::new(Vec::new());
        {
            let mut zw = zip::ZipWriter::new(&mut inner_zip_cur);
            zw.start_file("内层/汇报.txt", zip::write::SimpleFileOptions::default())
                .unwrap();
            zw.write_all("TGZ内嵌套ZIP正文".as_bytes()).unwrap();
            zw.finish().unwrap();
        }
        let inner_zip = inner_zip_cur.into_inner();

        // 2. 打包为 TAR 再 GZIP（模拟 .tar.gz / .tgz）
        let mut tar = Vec::new();
        let direct = "顶层TAR正文".as_bytes();
        write_tar_header(&mut tar, b"top.txt", direct.len() as u64, b'0', b"");
        write_tar_payload(&mut tar, direct);
        write_tar_header(&mut tar, b"bundle.zip", inner_zip.len() as u64, b'0', b"");
        write_tar_payload(&mut tar, &inner_zip);
        tar.extend(std::iter::repeat_n(0_u8, TAR_BLOCK_SIZE * 2));

        let mut tgz_enc = GzEncoder::new(Vec::new(), Compression::default());
        tgz_enc.write_all(&tar).unwrap();
        let tgz_bytes = tgz_enc.finish().unwrap();

        let segs_gz = extract::extract("gz", &tgz_bytes, false, &mut None).unwrap();
        assert!(segs_gz.iter().any(|s| s.text.contains("顶层TAR正文")));
        assert!(segs_gz.iter().any(|s| s.text.contains("TGZ内嵌套ZIP正文")));

        let segs_tgz = extract::extract("tgz", &tgz_bytes, false, &mut None).unwrap();
        assert!(segs_tgz.iter().any(|s| s.text.contains("TGZ内嵌套ZIP正文")));

        // 3. 纯文本日志 .log.gz（非 TAR）
        let mut log_enc = GzEncoder::new(Vec::new(), Compression::default());
        log_enc
            .write_all("2026-06-01 INFO 审批流完成耗时 12ms".as_bytes())
            .unwrap();
        let log_gz = log_enc.finish().unwrap();
        let segs_log = extract::extract("gz", &log_gz, false, &mut None).unwrap();
        assert!(segs_log.is_empty());
    }

    #[test]
    #[cfg(windows)]
    fn repack_stream_keeps_member_names_and_never_extracts_to_disk() {
        let fixture = tempfile::tempdir().unwrap();
        let path = fixture.path().join("整包.tar");
        let mut bytes = Vec::new();
        for n in 0..16 {
            let name = format!("group/member-{n}.txt");
            let content = format!("归档逐条核对{n}");
            write_tar_header(&mut bytes, name.as_bytes(), content.len() as u64, b'0', b"");
            write_tar_payload(&mut bytes, content.as_bytes());
        }
        bytes.extend([0; 1024]);
        std::fs::write(&path, bytes).unwrap();
        let tar = repack_for_worker(
            &find_bsdtar().unwrap(),
            &path,
            Duration::from_secs(5),
            &AtomicBool::new(false),
        )
        .unwrap();
        let result = extract::extract_outcome("tar", &tar, false, &mut None).unwrap();
        assert_eq!(result.segments.len(), 16);
        assert!(
            matches!(&result.segments[15].location, Location::ArchiveEntry {entry,..} if entry=="group/member-15.txt")
        );
        assert!(result.segments[15].text.contains("归档逐条核对15"));
        assert_eq!(std::fs::read_dir(fixture.path()).unwrap().count(), 1);
    }

    #[test]
    fn escapes_bsdtar_glob_metacharacters() {
        assert_eq!(
            escape_bsdtar_pattern("附件/细则[2026]*?.docx"),
            r"附件/细则\[2026\]\*\?.docx"
        );
    }

    #[test]
    fn tar_propagates_needs_ocr_from_image_member_when_ocr_disabled() {
        let mut tar = Vec::new();
        let fake_png = b"\x89PNG\r\n\x1a\nfakepng";
        write_tar_header(
            &mut tar,
            b"scan/page1.png",
            fake_png.len() as u64,
            b'0',
            b"",
        );
        write_tar_payload(&mut tar, fake_png);
        tar.extend(std::iter::repeat_n(0_u8, TAR_BLOCK_SIZE * 2));

        let outcome = extract::extract_outcome("tar", &tar, false, &mut None).unwrap();
        assert!(
            outcome.needs_ocr,
            "关闭 OCR 时含图片成员的 TAR 必须向上透传 needs_ocr"
        );
        assert!(
            outcome
                .warnings
                .iter()
                .any(|w| w.contains("scan/page1.png")),
            "应保留成员级 OCR 告警：{:?}",
            outcome.warnings
        );
    }

    #[test]
    #[cfg(windows)]
    fn preview_external_archive_focuses_single_member_and_stops_early() {
        let fixture = tempfile::tempdir().unwrap();
        let path = fixture.path().join("multi.tar");
        let mut bytes = Vec::new();
        for n in 0..20 {
            let name = format!("docs/item-{n:02}.txt");
            let content = format!("第{n}号文件独有内容");
            write_tar_header(&mut bytes, name.as_bytes(), content.len() as u64, b'0', b"");
            write_tar_payload(&mut bytes, content.as_bytes());
        }
        bytes.extend([0; 1024]);
        std::fs::write(&path, bytes).unwrap();

        let focus = Location::ArchiveEntry {
            entry: "docs/item-17.txt".to_owned(),
            inner: Box::new(Location::Text { line: 1 }),
        };
        let segs = preview_external_archive_segments(
            &path,
            4000,
            &[],
            Some(&focus),
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(
            segs.len(),
            1,
            "聚焦单成员预览应仅提取目标成员并提前停止：{segs:?}"
        );
        assert!(segs[0].1.contains("第17号文件独有内容"));
    }
}
