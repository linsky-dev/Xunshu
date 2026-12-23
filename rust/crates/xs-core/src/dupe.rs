//! Everything 1.5 级 `dupe:` 极速查重引擎。
//!
//! 支持按文件名（`Name`）、按字节大小（`Size`）以及三阶段惰性内容查重（`SizeAndSha256`）：
//! 1. **阶段 1（内存元信息初筛）**：按 `size` 分桶，立即剔除所有唯一尺寸，零磁盘 I/O；
//! 2. **阶段 2（4 KiB 头部哈希）**：仅对同尺寸本地真实文件读取前 4 KiB 计算头哈希，剔除头部不同的文件；
//! 3. **阶段 3（全量流式 SHA-256）**：仅对头哈希碰撞文件执行 64 KiB 分块流式 `sha2::Sha256` 校验，
//!    全程遵循本地路径安全边界，不跟随符号链接/重解析点，也不触发 OneDrive 等云盘占位符按需召回。

use crate::index::split_path;
use crate::{FileRecord, Index};
use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs::File,
    io::Read,
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};
use xs_query::{DupeMode, Query};

const HEAD_HASH_BYTES: usize = 4096;
const STREAM_CHUNK_BYTES: usize = 64 * 1024;

#[cfg(windows)]
const WIN_ATTR_DIRECTORY: u32 = 0x0000_0010;
#[cfg(windows)]
const WIN_ATTR_REPARSE_POINT: u32 = 0x0000_0400;
#[cfg(windows)]
const WIN_ATTR_OFFLINE: u32 = 0x0000_1000;
#[cfg(windows)]
const WIN_ATTR_RECALL_ON_OPEN: u32 = 0x0004_0000;
#[cfg(windows)]
const WIN_ATTR_RECALL_ON_DATA_ACCESS: u32 = 0x0040_0000;
#[cfg(windows)]
const WIN_ATTR_SKIP_MASK: u32 = WIN_ATTR_DIRECTORY
    | WIN_ATTR_REPARSE_POINT
    | WIN_ATTR_OFFLINE
    | WIN_ATTR_RECALL_ON_OPEN
    | WIN_ATTR_RECALL_ON_DATA_ACCESS;

/// 查重策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DupeStrategy {
    /// 按折叠后的文件名查重（不区分大小写/NFKC 归一化）。
    Name,
    /// 按文件字节大小查重。
    Size,
    /// 按文件大小加三阶段惰性 SHA-256 内容哈希查重。
    SizeAndSha256,
}

impl From<DupeMode> for DupeStrategy {
    fn from(mode: DupeMode) -> Self {
        match mode {
            DupeMode::Name => Self::Name,
            DupeMode::Size => Self::Size,
            DupeMode::SizeAndSha256 => Self::SizeAndSha256,
        }
    }
}

/// 单个重复文件分组。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DupeGroup {
    /// 分组键（折叠文件名、字节大小字符串或 64 位小写十六进制 SHA-256）。
    pub key: String,
    /// 该组单文件大小（`Name` 模式下为组内最大文件尺寸）。
    pub size: u64,
    /// 命中该重复分组的全部文件记录（按路径与来源稳定排序）。
    pub files: Vec<FileRecord>,
    /// 保留 1 份后可回收的冗余字节数。
    pub reclaimable_bytes: u64,
}

/// 查重分析报告。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DupeReport {
    /// 本次查重采用的策略。
    pub strategy: DupeStrategy,
    /// 全部重复分组（按可回收字节数降序、文件数降序、键升序排列）。
    pub groups: Vec<DupeGroup>,
    /// 所有重复分组包含的文件总数量。
    pub total_duplicate_files: usize,
    /// 全部重复分组累计可回收的冗余字节数。
    pub total_reclaimable_bytes: u64,
    /// 因非本地离线源、无权限、符号链接、云盘占位符或文件变化而跳过读取的文件数。
    pub skipped_unreadable: usize,
}

#[inline]
fn is_cancelled(cancel: Option<&AtomicBool>) -> bool {
    cancel.is_some_and(|flag| flag.load(Ordering::Relaxed))
}

#[inline]
fn check_cancel(cancel: Option<&AtomicBool>) -> Result<()> {
    if is_cancelled(cancel) {
        bail!("查重已取消");
    }
    Ok(())
}

/// 在索引上执行查重。
///
/// `query_filter` 支持任意 `xs-query` 过滤语法（如 `"ext:pdf"` 或 `"ext:pdf dupe:size;sha256"`），
/// 空字符串表示对索引内所有非目录文件执行查重。
pub fn find_duplicates(
    index: &Index,
    query_filter: &str,
    strategy: DupeStrategy,
    cancel: Option<&AtomicBool>,
) -> Result<DupeReport> {
    check_cancel(cancel)?;
    let query = Query::parse(query_filter).map_err(|e| anyhow::anyhow!(e.to_string()))?;

    let mut matched_files: Vec<FileRecord> = Vec::new();
    index.for_each_matching_record(&query, cancel, |record| {
        if !record.is_dir {
            matched_files.push(record);
        }
        Ok(())
    })?;
    check_cancel(cancel)?;

    let mut skipped_unreadable = 0usize;
    let mut groups = match strategy {
        DupeStrategy::Name => group_by_name(matched_files, cancel)?,
        DupeStrategy::Size => group_by_size(matched_files, cancel)?,
        DupeStrategy::SizeAndSha256 => {
            group_by_size_and_sha256(matched_files, cancel, &mut skipped_unreadable)?
        }
    };

    for group in &mut groups {
        group
            .files
            .sort_by(|a, b| a.path.cmp(&b.path).then_with(|| a.source.cmp(&b.source)));
    }
    groups.sort_by(|a, b| {
        b.reclaimable_bytes
            .cmp(&a.reclaimable_bytes)
            .then_with(|| b.files.len().cmp(&a.files.len()))
            .then_with(|| a.key.cmp(&b.key))
    });

    let total_duplicate_files = groups.iter().map(|g| g.files.len()).sum();
    let total_reclaimable_bytes = groups
        .iter()
        .map(|g| g.reclaimable_bytes)
        .fold(0u64, u64::saturating_add);

    Ok(DupeReport {
        strategy,
        groups,
        total_duplicate_files,
        total_reclaimable_bytes,
        skipped_unreadable,
    })
}

fn group_by_name(records: Vec<FileRecord>, cancel: Option<&AtomicBool>) -> Result<Vec<DupeGroup>> {
    let mut buckets: HashMap<String, Vec<FileRecord>> = HashMap::new();
    for (idx, record) in records.into_iter().enumerate() {
        if idx.is_multiple_of(1024) {
            check_cancel(cancel)?;
        }
        let name = split_path(&record.path)?.1;
        if name.is_empty() {
            continue;
        }
        let folded = xs_query::fold(name);
        buckets.entry(folded).or_default().push(record);
    }
    let mut groups = Vec::new();
    for (key, files) in buckets {
        if files.len() < 2 {
            continue;
        }
        let total = files.iter().map(|f| f.size).fold(0u64, u64::saturating_add);
        let max_size = files.iter().map(|f| f.size).max().unwrap_or(0);
        let reclaimable_bytes = total.saturating_sub(max_size);
        groups.push(DupeGroup {
            key,
            size: max_size,
            files,
            reclaimable_bytes,
        });
    }
    Ok(groups)
}

fn group_by_size(records: Vec<FileRecord>, cancel: Option<&AtomicBool>) -> Result<Vec<DupeGroup>> {
    let mut buckets: HashMap<u64, Vec<FileRecord>> = HashMap::new();
    for (idx, record) in records.into_iter().enumerate() {
        if idx.is_multiple_of(1024) {
            check_cancel(cancel)?;
        }
        buckets.entry(record.size).or_default().push(record);
    }
    let mut groups = Vec::new();
    for (size, files) in buckets {
        if files.len() < 2 {
            continue;
        }
        let reclaimable_bytes = size.saturating_mul((files.len() - 1) as u64);
        groups.push(DupeGroup {
            key: size.to_string(),
            size,
            files,
            reclaimable_bytes,
        });
    }
    Ok(groups)
}

fn group_by_size_and_sha256(
    records: Vec<FileRecord>,
    cancel: Option<&AtomicBool>,
    skipped_unreadable: &mut usize,
) -> Result<Vec<DupeGroup>> {
    // 阶段 1：按 size 分桶，剔除所有唯一尺寸（零磁盘 I/O）
    let mut by_size: HashMap<u64, Vec<FileRecord>> = HashMap::new();
    for (idx, record) in records.into_iter().enumerate() {
        if idx.is_multiple_of(1024) {
            check_cancel(cancel)?;
        }
        by_size.entry(record.size).or_default().push(record);
    }

    let mut groups = Vec::new();
    for (size, candidates) in by_size {
        if candidates.len() < 2 {
            continue;
        }
        check_cancel(cancel)?;

        // 阶段 2：仅对同尺寸本地真实文件读取前 4 KiB 计算头哈希
        let mut by_head: HashMap<[u8; 32], Vec<(FileRecord, bool)>> = HashMap::new();
        for record in candidates {
            check_cancel(cancel)?;
            if record.source != "local" {
                *skipped_unreadable += 1;
                continue;
            }
            match hash_file_head(Path::new(&record.path), size) {
                Some((head_digest, covers_full_file)) => {
                    by_head
                        .entry(head_digest)
                        .or_default()
                        .push((record, covers_full_file));
                }
                None => {
                    *skipped_unreadable += 1;
                }
            }
        }

        // 阶段 3：仅对头哈希碰撞的候选文件执行全量流式 SHA-256
        for (head_digest, head_group) in by_head {
            if head_group.len() < 2 {
                continue;
            }
            check_cancel(cancel)?;

            let mut by_full: HashMap<[u8; 32], Vec<FileRecord>> = HashMap::new();
            for (record, covers_full_file) in head_group {
                check_cancel(cancel)?;
                if covers_full_file {
                    by_full.entry(head_digest).or_default().push(record);
                } else {
                    match hash_file_full(Path::new(&record.path), size, cancel)? {
                        Some(full_digest) => {
                            by_full.entry(full_digest).or_default().push(record);
                        }
                        None => {
                            *skipped_unreadable += 1;
                        }
                    }
                }
            }

            for (digest, files) in by_full {
                if files.len() < 2 {
                    continue;
                }
                let reclaimable_bytes = size.saturating_mul((files.len() - 1) as u64);
                groups.push(DupeGroup {
                    key: encode_hex_lower(&digest),
                    size,
                    files,
                    reclaimable_bytes,
                });
            }
        }
    }
    Ok(groups)
}

/// 安全打开本地普通文件：拒绝符号链接、重解析点、远程驱动器与云盘占位符，并核对文件长度。
fn open_safe_local_regular_file(path: &Path, expected_size: u64) -> Option<File> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() != expected_size {
        return None;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if (meta.file_attributes() & WIN_ATTR_SKIP_MASK) != 0 {
            return None;
        }
    }
    let file = xs_platform::open_local_read(path).ok()?;
    let opened_meta = file.metadata().ok()?;
    if !opened_meta.is_file() || opened_meta.len() != expected_size {
        return None;
    }
    Some(file)
}

/// 阶段 2：仅读取前 4 KiB 计算 SHA-256 头哈希，返回 `(digest, covers_full_file)`。
fn hash_file_head(path: &Path, expected_size: u64) -> Option<([u8; 32], bool)> {
    let mut file = open_safe_local_regular_file(path, expected_size)?;
    let target = (expected_size as usize).min(HEAD_HASH_BYTES);
    let mut buf = [0u8; HEAD_HASH_BYTES];
    let mut filled = 0usize;
    while filled < target {
        match file.read(&mut buf[filled..target]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    }
    if filled != target {
        return None;
    }
    let digest: [u8; 32] = Sha256::digest(&buf[..filled]).into();
    let covers_full_file = expected_size <= HEAD_HASH_BYTES as u64;
    Some((digest, covers_full_file))
}

/// 阶段 3：流式 64 KiB 分块计算全量 SHA-256；支持中途取消。
fn hash_file_full(
    path: &Path,
    expected_size: u64,
    cancel: Option<&AtomicBool>,
) -> Result<Option<[u8; 32]>> {
    let Some(mut file) = open_safe_local_regular_file(path, expected_size) else {
        return Ok(None);
    };
    let mut hasher = Sha256::new();
    let mut buf = [0u8; STREAM_CHUNK_BYTES];
    let mut total_read = 0u64;
    let mut chunks = 0usize;
    loop {
        if chunks.is_multiple_of(16) {
            check_cancel(cancel)?;
        }
        chunks += 1;
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                total_read = total_read.saturating_add(n as u64);
                if total_read > expected_size {
                    return Ok(None);
                }
                hasher.update(&buf[..n]);
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return Ok(None),
        }
    }
    if total_read != expected_size {
        return Ok(None);
    }
    Ok(Some(hasher.finalize().into()))
}

fn encode_hex_lower(bytes: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::IndexBuilder;

    fn add_local_file(builder: &mut IndexBuilder, path: &Path, content: &[u8]) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, content).unwrap();
        builder
            .add(FileRecord {
                path: path.to_str().unwrap().to_owned(),
                size: content.len() as u64,
                modified: 1_700_000_000,
                is_dir: false,
                source: "local".into(),
            })
            .unwrap();
    }

    #[test]
    fn dupe_by_name_and_size_group_accurately() {
        let mut builder = IndexBuilder::new("scope-dupe".into());
        for (path, size, is_dir) in [
            ("/a/Report.pdf", 1000, false),
            ("/b/report.pdf", 2000, false),
            ("/c/other.pdf", 1000, false),
            ("/d/unique.txt", 3000, false),
            ("/dir/report.pdf", 0, true),
        ] {
            builder
                .add(FileRecord {
                    path: path.into(),
                    size,
                    modified: 100,
                    is_dir,
                    source: "offline:test".into(),
                })
                .unwrap();
        }
        let index = builder.finish(1).unwrap();

        let by_name = find_duplicates(&index, "", DupeStrategy::Name, None).unwrap();
        assert_eq!(by_name.groups.len(), 1);
        assert_eq!(by_name.groups[0].key, "report.pdf");
        assert_eq!(by_name.groups[0].files.len(), 2);
        assert_eq!(by_name.groups[0].reclaimable_bytes, 1000);
        assert_eq!(by_name.total_duplicate_files, 2);

        let by_size =
            find_duplicates(&index, "ext:pdf dupe:size", DupeStrategy::Size, None).unwrap();
        assert_eq!(by_size.groups.len(), 1);
        assert_eq!(by_size.groups[0].size, 1000);
        assert_eq!(by_size.groups[0].files.len(), 2);
        assert_eq!(by_size.groups[0].reclaimable_bytes, 1000);
        assert_eq!(by_size.total_reclaimable_bytes, 1000);
    }

    #[test]
    fn dupe_size_and_sha256_three_stage_distinguishes_head_and_tail_differences() {
        let dir = tempfile::tempdir().unwrap();
        let mut builder = IndexBuilder::new("scope-sha".into());

        // 1) 真实重复的大文件（> 4 KiB，共 3 份，内容完全一致）
        let mut payload_a = vec![b'A'; 12_000];
        payload_a[8192] = b'Z';
        let a1 = dir.path().join("copy1.pdf");
        let a2 = dir.path().join("sub").join("copy2.pdf");
        let a3 = dir.path().join("copy3.pdf");
        add_local_file(&mut builder, &a1, &payload_a);
        add_local_file(&mut builder, &a2, &payload_a);
        add_local_file(&mut builder, &a3, &payload_a);

        // 2) 同尺寸、前 4 KiB 完全相同但尾部 1 字节不同的文件（须在阶段 3 准确剔除，不误报）
        let mut payload_same_head_diff_tail = payload_a.clone();
        payload_same_head_diff_tail[11_999] = b'X';
        let same_head = dir.path().join("same_head_diff_tail.pdf");
        add_local_file(&mut builder, &same_head, &payload_same_head_diff_tail);

        // 3) 同尺寸但前 4 KiB 不同的文件（须在阶段 2 剔除，不误报）
        let mut payload_diff_head = payload_a.clone();
        payload_diff_head[0] = b'B';
        let diff_head = dir.path().join("diff_head.pdf");
        add_local_file(&mut builder, &diff_head, &payload_diff_head);

        // 4) 小于 4 KiB 的真实重复文件（2 份），以及同尺寸不同扩展名（会被 ext:pdf 过滤掉）
        let small_bytes = b"small-gov-notice-2026";
        add_local_file(&mut builder, &dir.path().join("s1.pdf"), small_bytes);
        add_local_file(&mut builder, &dir.path().join("s2.pdf"), small_bytes);
        add_local_file(&mut builder, &dir.path().join("s3.txt"), small_bytes);

        // 5) 离线载体同尺寸记录（无法本地读取，应计入 skipped_unreadable 而不报错）
        builder
            .add(FileRecord {
                path: "/offline/ghost.pdf".into(),
                size: payload_a.len() as u64,
                modified: 1_700_000_000,
                is_dir: false,
                source: "carrier:c1:1号盘".into(),
            })
            .unwrap();

        let index = builder.finish(1).unwrap();

        let report = find_duplicates(
            &index,
            "ext:pdf dupe:size;sha256",
            DupeStrategy::SizeAndSha256,
            None,
        )
        .unwrap();

        assert_eq!(report.strategy, DupeStrategy::SizeAndSha256);
        assert_eq!(report.skipped_unreadable, 1);
        assert_eq!(report.groups.len(), 2);

        // 第 1 组按可回收字节数降序排在最前：12000 * (3 - 1) = 24000
        let big_group = &report.groups[0];
        assert_eq!(big_group.size, 12_000);
        assert_eq!(big_group.files.len(), 3);
        assert_eq!(big_group.reclaimable_bytes, 24_000);
        assert_eq!(big_group.key.len(), 64);

        // 第 2 组：21 * (2 - 1) = 21（s3.txt 已被 ext:pdf 过滤）
        let small_group = &report.groups[1];
        assert_eq!(small_group.size, small_bytes.len() as u64);
        assert_eq!(small_group.files.len(), 2);
        assert_eq!(small_group.reclaimable_bytes, small_bytes.len() as u64);

        assert_eq!(report.total_duplicate_files, 5);
        assert_eq!(
            report.total_reclaimable_bytes,
            24_000 + small_bytes.len() as u64
        );
    }

    #[test]
    fn dupe_cancellation_returns_error_promptly() {
        let mut builder = IndexBuilder::new("scope-cancel".into());
        builder
            .add(FileRecord {
                path: "/a.pdf".into(),
                size: 10,
                modified: 1,
                is_dir: false,
                source: "offline:test".into(),
            })
            .unwrap();
        let index = builder.finish(1).unwrap();
        let cancel = AtomicBool::new(true);
        assert!(find_duplicates(&index, "", DupeStrategy::Size, Some(&cancel)).is_err());
    }
}
