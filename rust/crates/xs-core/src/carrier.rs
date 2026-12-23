//! 政务离线物理载体库（EFU 2.0）：U盘、移动硬盘、光盘与归档介质的离线快照管理。
//!
//! 物理载体登记时仅对目标目录执行只读元信息扫描，生成独立的 `.xsi` 载体快照与
//! 原子持久化的 JSON 清单（`data_dir/carriers/carriers.json`），并同步合并进主索引
//! `Store`（`data_dir/index/`），来源统一标记为 `carrier:<carrier_id>:<label>`。
//! 拔出 U 盘或移除载体后，主索引仍可毫秒级检索到其全部文件并明确展示物理载体编号。

use crate::index::split_path;
use crate::persistence::{atomic_write, Store};
use crate::{FileRecord, Index, IndexBuilder};
use anyhow::{bail, ensure, Context, Result};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::Read,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

const CARRIER_MANIFEST_VERSION: u32 = 1;
const MAX_CARRIER_REGISTRY_BYTES: u64 = 16 * 1024 * 1024;
const MAX_DOC_SUMMARIES_PER_CARRIER: usize = 500;
const CARRIER_SOURCE_PREFIX: &str = "carrier:";

static CARRIER_NONCE: AtomicU64 = AtomicU64::new(0);

/// 离线物理载体类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CarrierKind {
    /// U 盘 / 移动闪存盘。
    UsbDrive,
    /// 移动硬盘。
    ExternalHdd,
    /// 只读/刻录光盘。
    OpticalDisc,
    /// 其他政务离线归档介质。
    ArchiveMedia,
}

impl CarrierKind {
    /// 返回用于界面展示的中文载体类型名称。
    pub fn display_name(self) -> &'static str {
        match self {
            Self::UsbDrive => "U盘",
            Self::ExternalHdd => "移动硬盘",
            Self::OpticalDisc => "光盘",
            Self::ArchiveMedia => "归档介质",
        }
    }
}

/// 载体内提取的轻量公文摘要记录。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CarrierDocSummary {
    /// 载体中的文件路径。
    pub path: String,
    /// 从文件名中提取的发文字号（如 `国办发〔2026〕12号`），若无则为 `None`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doc_no: Option<String>,
    /// 去除扩展名后的公文标题。
    pub title: String,
}

/// 单个离线物理载体的登记清单。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CarrierManifest {
    /// 载体唯一标识符（仅含 ASCII 字母、数字与连字符）。
    pub id: String,
    /// 人工可读的编号标签（如 `3号政务U盘`）。
    pub label: String,
    /// 物理载体类型。
    pub kind: CarrierKind,
    /// 卷标或卷序列号（若可获取）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume_serial: Option<String>,
    /// 登记时间（Unix UTC 秒）。
    pub registered_at: i64,
    /// 载体内登记的非目录文件总数。
    pub file_count: u64,
    /// 载体内文件总字节数。
    pub total_bytes: u64,
    /// 管理员备注。
    #[serde(default)]
    pub notes: String,
    /// 写入主索引的离线来源字段（格式：`carrier:<carrier_id>:<label>`）。
    pub source: String,
    /// 存储在 `data_dir/carriers/` 下的独立载体 `.xsi` 快照文件名。
    pub snapshot_file: String,
    /// 可选轻量公文摘要列表（按载体容量有界截断）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub doc_summaries: Vec<CarrierDocSummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CarrierRegistryFile {
    version: u32,
    carriers: Vec<CarrierManifest>,
}

impl Default for CarrierRegistryFile {
    fn default() -> Self {
        Self {
            version: CARRIER_MANIFEST_VERSION,
            carriers: Vec::new(),
        }
    }
}

/// 离线物理载体仓库，管理 `data_dir/carriers/` 下的清单与独立快照，并与主 `Store` 同步。
pub struct CarrierStore {
    data_dir: PathBuf,
    carriers_dir: PathBuf,
}

impl CarrierStore {
    /// 打开或初始化位于 `data_dir/carriers/` 的载体仓库。
    pub fn open(data_dir: impl AsRef<Path>) -> Result<Self> {
        let data_dir = data_dir.as_ref().to_path_buf();
        let carriers_dir = data_dir.join("carriers");
        xs_platform::create_local_dir_all(&carriers_dir)?;
        Ok(Self {
            data_dir,
            carriers_dir,
        })
    }

    /// 载体仓库目录路径（`data_dir/carriers/`）。
    pub fn directory(&self) -> &Path {
        &self.carriers_dir
    }

    fn registry_path(&self) -> PathBuf {
        self.carriers_dir.join("carriers.json")
    }

    fn lock(&self) -> Result<File> {
        let file =
            xs_platform::open_or_create_local_lock(&self.carriers_dir.join("carriers.lock"))?;
        file.try_lock_exclusive()
            .context("另一进程正在修改离线物理载体库，请稍后重试")?;
        Ok(file)
    }

    fn read_registry(&self) -> Result<CarrierRegistryFile> {
        read_registry_file(&self.registry_path())
    }

    fn write_registry(&self, registry: &CarrierRegistryFile) -> Result<()> {
        let bytes = serde_json::to_vec_pretty(registry)?;
        ensure!(
            bytes.len() as u64 <= MAX_CARRIER_REGISTRY_BYTES,
            "载体清单文件超过大小预算"
        );
        atomic_write(&self.registry_path(), &bytes)?;
        Ok(())
    }

    /// 列出已登记的全部物理载体清单（按登记时间降序排列）。
    pub fn list_carriers(&self) -> Result<Vec<CarrierManifest>> {
        let mut carriers = self.read_registry()?.carriers;
        carriers.sort_by(|a, b| {
            b.registered_at
                .cmp(&a.registered_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        Ok(carriers)
    }

    /// 按载体 ID 查询单条载体清单。
    pub fn get_carrier(&self, carrier_id: &str) -> Result<Option<CarrierManifest>> {
        Ok(self
            .read_registry()?
            .carriers
            .into_iter()
            .find(|c| c.id == carrier_id))
    }

    /// 只读扫描 `root_dir`，生成离线载体快照并同步注册到主索引 `Store`。
    pub fn register_from_dir(
        &self,
        label: &str,
        kind: CarrierKind,
        root_dir: &Path,
        notes: &str,
        cancel: Option<&AtomicBool>,
    ) -> Result<CarrierManifest> {
        let label = label.trim();
        ensure!(
            !label.is_empty()
                && label.len() <= 256
                && !label.contains('\0')
                && !label.chars().any(char::is_control),
            "载体编号标签不能为空，且不得包含控制字符或超过 256 字节"
        );
        ensure!(
            notes.len() <= 4096 && !notes.contains('\0'),
            "载体备注不能包含 NUL 或超过 4096 字节"
        );
        if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            bail!("物理载体登记已取消");
        }

        xs_platform::validate_local_path(root_dir, false)?;
        let root_meta = std::fs::symlink_metadata(root_dir)
            .with_context(|| format!("无法读取载体目录元信息：{}", root_dir.display()))?;
        ensure!(
            !root_meta.file_type().is_symlink() && root_meta.is_dir(),
            "载体登记路径必须是真实本地目录，不能为符号链接或文件"
        );
        let root_str = root_dir.to_str().context("载体目录路径必须为合法 UTF-8")?;

        let mut scope = xs_platform::Scope::new(root_str);
        scope.smart_excludes = false;
        let scan_settings = xs_platform::Settings {
            roots: vec![scope],
            ..Default::default()
        };

        let fallback_cancel = AtomicBool::new(false);
        let cancel_ref = cancel.unwrap_or(&fallback_cancel);
        let report = xs_platform::scan_with_exclusions(
            &scan_settings,
            cancel_ref,
            |_| {},
            std::slice::from_ref(&self.data_dir),
        )?;
        if report.cancelled || cancel_ref.load(Ordering::Relaxed) {
            bail!("物理载体扫描已取消，未写入离线快照");
        }
        if !report.complete {
            let reason = report
                .errors
                .first()
                .map(|e| e.to_string())
                .unwrap_or_else(|| "扫描未完整完成".to_owned());
            bail!("物理载体只读扫描存在错误，已中止登记：{reason}");
        }

        let registered_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs().min(i64::MAX as u64) as i64)
            .unwrap_or(0);
        let carrier_id = generate_carrier_id(label, root_str);
        let source = format!("{CARRIER_SOURCE_PREFIX}{carrier_id}:{label}");
        ensure!(source.len() <= 4096, "载体来源标识长度超出预算");

        let mut detected_volume_serial: Option<u64> = None;
        let mut file_count = 0u64;
        let mut total_bytes = 0u64;
        let mut doc_summaries = Vec::new();
        let mut records = Vec::with_capacity(report.entries.len());

        for entry in report.entries {
            if detected_volume_serial.is_none() {
                detected_volume_serial = entry.revision.map(|r| r.identity.volume);
            }
            if !entry.is_dir {
                file_count += 1;
                total_bytes = total_bytes.saturating_add(entry.size);
                if doc_summaries.len() < MAX_DOC_SUMMARIES_PER_CARRIER {
                    if let Ok((_, name)) = split_path(&entry.path) {
                        if let Some(summary) = extract_doc_summary(&entry.path, name) {
                            doc_summaries.push(summary);
                        }
                    }
                }
            }
            records.push(FileRecord {
                path: entry.path,
                size: entry.size,
                modified: entry.modified,
                is_dir: entry.is_dir,
                source: source.clone(),
            });
        }

        let volume_serial = detect_volume_badge(root_dir, detected_volume_serial);

        // 1) 生成载体独立不可变 .xsi 快照
        let mut carrier_builder = IndexBuilder::new(String::new());
        for record in &records {
            carrier_builder.add(record.clone())?;
        }
        let carrier_index = carrier_builder.finish(1)?;
        let snapshot_file = format!("{carrier_id}.xsi");
        let snapshot_path = self.carriers_dir.join(&snapshot_file);

        // 加锁后原子落地载体快照、主索引合并发布与清单 JSON
        let _lock = self.lock()?;
        carrier_index.write_snapshot(&snapshot_path)?;

        let main_store = Store::open(self.data_dir.join("index"))?;
        if let Err(err) = publish_carrier_into_main_store(&main_store, &records) {
            let _ = xs_platform::remove_local_file(&snapshot_path);
            return Err(err);
        }

        let manifest = CarrierManifest {
            id: carrier_id,
            label: label.to_owned(),
            kind,
            volume_serial,
            registered_at,
            file_count,
            total_bytes,
            notes: notes.to_owned(),
            source,
            snapshot_file,
            doc_summaries,
        };

        let mut registry = self.read_registry()?;
        registry.carriers.push(manifest.clone());
        self.write_registry(&registry)?;

        Ok(manifest)
    }

    /// 删除指定离线物理载体：同时从主索引、清单 JSON 与独立 `.xsi` 快照中干净移除。
    /// 若载体不存在返回 `Ok(false)`。
    pub fn remove_carrier(&self, carrier_id: &str) -> Result<bool> {
        ensure!(
            !carrier_id.is_empty() && is_safe_carrier_id(carrier_id),
            "无效的载体 ID：{carrier_id}"
        );
        let _lock = self.lock()?;
        let mut registry = self.read_registry()?;
        let Some(pos) = registry.carriers.iter().position(|c| c.id == carrier_id) else {
            return Ok(false);
        };
        let removed = registry.carriers.remove(pos);

        // 先从主索引中剔除该载体记录，再原子更新清单与清理独立快照
        let main_store = Store::open(self.data_dir.join("index"))?;
        remove_carrier_from_main_store(&main_store, &removed.id, &removed.source)?;

        self.write_registry(&registry)?;

        let snapshot_path = self.carriers_dir.join(&removed.snapshot_file);
        match xs_platform::remove_local_file(&snapshot_path) {
            Ok(()) => {}
            Err(xs_platform::PlatformError::Io { source, .. })
                if source.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
        Ok(true)
    }
}

/// 快捷入口：只读扫描指定载体目录，生成离线快照并注册到主 `Store`。
pub fn register_carrier_from_dir(
    data_dir: &Path,
    label: &str,
    kind: CarrierKind,
    root_dir: &Path,
    notes: &str,
    cancel: Option<&AtomicBool>,
) -> Result<CarrierManifest> {
    let store = CarrierStore::open(data_dir)?;
    store.register_from_dir(label, kind, root_dir, notes, cancel)
}

/// 快捷入口：列出 `data_dir` 中已登记的全部离线物理载体。
pub fn list_carriers(data_dir: &Path) -> Result<Vec<CarrierManifest>> {
    let registry_path = data_dir.join("carriers").join("carriers.json");
    let mut carriers = read_registry_file(&registry_path)?.carriers;
    carriers.sort_by(|a, b| {
        b.registered_at
            .cmp(&a.registered_at)
            .then_with(|| a.id.cmp(&b.id))
    });
    Ok(carriers)
}

/// 快捷入口：移除指定 ID 的离线物理载体及其在主索引中的全部记录。
pub fn remove_carrier(data_dir: &Path, carrier_id: &str) -> Result<bool> {
    let store = CarrierStore::open(data_dir)?;
    store.remove_carrier(carrier_id)
}

/// 解析索引记录的 `source` 字段，若属于物理载体（`carrier:<carrier_id>:<label>`），
/// 返回清晰标识物理载体编号的展示徽章（如 `[离线载体] 3号政务U盘`）；否则返回 `None`。
pub fn format_carrier_badge(source: &str) -> Option<String> {
    let rest = source.strip_prefix(CARRIER_SOURCE_PREFIX)?;
    let (carrier_id, label) = rest.split_once(':')?;
    if carrier_id.is_empty() || label.is_empty() {
        return None;
    }
    Some(format!("[离线载体] {label}"))
}

fn read_registry_file(path: &Path) -> Result<CarrierRegistryFile> {
    let file = match xs_platform::open_local_read(path) {
        Ok(file) => file,
        Err(xs_platform::PlatformError::Io { source, .. })
            if source.kind() == std::io::ErrorKind::NotFound =>
        {
            return Ok(CarrierRegistryFile::default());
        }
        Err(err) => return Err(err.into()),
    };
    ensure!(
        file.metadata()?.len() <= MAX_CARRIER_REGISTRY_BYTES,
        "载体清单文件超过大小预算"
    );
    let mut bytes = Vec::new();
    file.take(MAX_CARRIER_REGISTRY_BYTES + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= MAX_CARRIER_REGISTRY_BYTES,
        "载体清单文件超过大小预算"
    );
    let registry: CarrierRegistryFile = serde_json::from_slice(&bytes)?;
    ensure!(
        registry.version == CARRIER_MANIFEST_VERSION,
        "不支持的离线载体清单版本：{}",
        registry.version
    );
    Ok(registry)
}

fn publish_carrier_into_main_store(store: &Store, records: &[FileRecord]) -> Result<()> {
    if store.has_snapshot()? {
        let existing = store.load()?;
        let next_gen = existing
            .generation()
            .checked_add(1)
            .context("generation exhausted")?;
        let mut builder = IndexBuilder::new(existing.scope_token().to_owned());
        builder.set_coverage_complete(existing.coverage_complete());
        builder.set_journal_checkpoint(existing.journal_checkpoint().cloned());
        for id in 0..existing.len() as u32 {
            builder.add_from_index(&existing, id)?;
        }
        for record in records {
            builder.add(record.clone())?;
        }
        let merged = builder.finish(next_gen)?;
        store.publish(&merged)?;
    } else {
        let mut builder = IndexBuilder::new(String::new());
        for record in records {
            builder.add(record.clone())?;
        }
        let index: Index = builder.finish(1)?;
        store.publish(&index)?;
    }
    Ok(())
}

fn remove_carrier_from_main_store(
    store: &Store,
    carrier_id: &str,
    exact_source: &str,
) -> Result<()> {
    if !store.has_snapshot()? {
        return Ok(());
    }
    let existing = store.load()?;
    let prefix = format!("{CARRIER_SOURCE_PREFIX}{carrier_id}:");
    let mut builder = IndexBuilder::new(existing.scope_token().to_owned());
    builder.set_coverage_complete(existing.coverage_complete());
    builder.set_journal_checkpoint(existing.journal_checkpoint().cloned());
    let mut removed_any = false;
    for id in 0..existing.len() as u32 {
        let record = existing.record(id)?;
        if record.source == exact_source || record.source.starts_with(&prefix) {
            removed_any = true;
        } else {
            builder.add_from_index(&existing, id)?;
        }
    }
    if !removed_any {
        return Ok(());
    }
    let next_gen = existing
        .generation()
        .checked_add(1)
        .context("generation exhausted")?;
    let rebuilt = builder.finish(next_gen)?;
    store.publish(&rebuilt)?;
    Ok(())
}

fn generate_carrier_id(label: &str, root: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = CARRIER_NONCE.fetch_add(1, Ordering::Relaxed);
    let mut hasher = Sha256::new();
    hasher.update(label.as_bytes());
    hasher.update([0]);
    hasher.update(root.as_bytes());
    hasher.update(nanos.to_le_bytes());
    hasher.update(seq.to_le_bytes());
    hasher.update(std::process::id().to_le_bytes());
    let digest = hasher.finalize();
    let mut id = String::with_capacity(14);
    id.push_str("c-");
    for byte in &digest[..6] {
        id.push_str(&format!("{byte:02x}"));
    }
    id
}

fn is_safe_carrier_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn detect_volume_badge(root_dir: &Path, volume_id: Option<u64>) -> Option<String> {
    let root_text = root_dir.to_string_lossy();
    let volume_label = xs_platform::volumes()
        .ok()
        .and_then(|vols| {
            vols.into_iter()
                .filter(|v| {
                    if cfg!(windows) {
                        root_text
                            .to_ascii_lowercase()
                            .starts_with(&v.root.to_ascii_lowercase())
                    } else {
                        root_text.starts_with(&v.root)
                    }
                })
                .max_by_key(|v| v.root.len())
        })
        .and_then(|v| {
            let trimmed = v.label.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        });

    match (volume_label, volume_id) {
        (Some(lbl), Some(serial)) => Some(format!("{lbl} ({serial:08X})")),
        (Some(lbl), None) => Some(lbl),
        (None, Some(serial)) => Some(format!("{serial:08X}")),
        (None, None) => None,
    }
}

/// 从常见公文文档文件名中轻量提取公文字号与标题（零文件内容读取）。
fn extract_doc_summary(path: &str, name: &str) -> Option<CarrierDocSummary> {
    let (stem, ext) = name.rsplit_once('.')?;
    if stem.is_empty() {
        return None;
    }
    let ext_lower = ext.to_ascii_lowercase();
    let is_doc = matches!(
        ext_lower.as_str(),
        "pdf" | "ofd" | "doc" | "docx" | "wps" | "rtf" | "txt" | "xls" | "xlsx" | "ppt" | "pptx"
    );
    if !is_doc {
        return None;
    }
    let doc_no = extract_official_doc_no(stem);
    Some(CarrierDocSummary {
        path: path.to_owned(),
        doc_no,
        title: stem.trim().to_owned(),
    })
}

/// 识别常见中文政务发文字号（如 `国办发〔2026〕12号`、`粤府办[2025]8号`）。
fn extract_official_doc_no(stem: &str) -> Option<String> {
    let brackets: &[(char, char)] = &[
        ('〔', '〕'),
        ('【', '】'),
        ('[', ']'),
        ('（', '）'),
        ('(', ')'),
    ];
    let chars: Vec<(usize, char)> = stem.char_indices().collect();
    for (idx, &(_, ch)) in chars.iter().enumerate() {
        let Some(&(_, close)) = brackets.iter().find(|&&(open, _)| open == ch) else {
            continue;
        };
        // 括号内须为 4 位年份
        if idx + 5 >= chars.len() {
            continue;
        }
        let year_ok = (1..=4).all(|k| chars[idx + k].1.is_ascii_digit());
        if !year_ok || chars[idx + 5].1 != close {
            continue;
        }
        // 闭合括号后紧跟数字 + "号"
        let mut num_end = idx + 6;
        while num_end < chars.len() && chars[num_end].1.is_ascii_digit() {
            num_end += 1;
        }
        if num_end == idx + 6 || num_end >= chars.len() || chars[num_end].1 != '号' {
            continue;
        }
        // 向前追溯发文字号机关前缀（连续汉字或字母，最多 12 个字符）
        let mut prefix_start = idx;
        while prefix_start > 0 && idx - prefix_start < 12 {
            let prev = chars[prefix_start - 1].1;
            if is_doc_prefix_char(prev) {
                prefix_start -= 1;
            } else {
                break;
            }
        }
        if prefix_start == idx {
            continue;
        }
        let start_byte = chars[prefix_start].0;
        let end_byte = chars[num_end].0 + '号'.len_utf8();
        return Some(stem[start_byte..end_byte].to_owned());
    }
    None
}

#[inline]
fn is_doc_prefix_char(c: char) -> bool {
    matches!(c as u32, 0x3400..=0x9FFF | 0x20000..=0x3134F | 0xF900..=0xFAFF)
        || c.is_ascii_alphabetic()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{operations, SearchOptions};

    #[test]
    fn register_unplug_search_and_remove_carrier_lifecycle() {
        let temp = tempfile::tempdir().unwrap();
        let data_dir = temp.path().join("xunshu_data");
        let usb_dir = temp.path().join("mock_usb_drive");
        let sub_dir = usb_dir.join("2026年发文");
        std::fs::create_dir_all(&sub_dir).unwrap();

        let doc_a = sub_dir.join("国办发〔2026〕12号-数字政务建设指导意见.ofd");
        let doc_b = usb_dir.join("年度预算汇总表.xlsx");
        std::fs::write(&doc_a, b"official-ofd-content-payload").unwrap();
        std::fs::write(&doc_b, b"budget-sheet-bytes").unwrap();

        // 1) 登记离线物理载体
        let manifest = register_carrier_from_dir(
            &data_dir,
            "3号政务U盘",
            CarrierKind::UsbDrive,
            &usb_dir,
            "机要室归档介质",
            None,
        )
        .unwrap();
        assert_eq!(manifest.label, "3号政务U盘");
        assert_eq!(manifest.kind, CarrierKind::UsbDrive);
        assert_eq!(manifest.file_count, 2);
        assert_eq!(
            manifest.total_bytes,
            (b"official-ofd-content-payload".len() + b"budget-sheet-bytes".len()) as u64
        );
        assert!(manifest.source.starts_with("carrier:"));
        assert!(manifest.source.ends_with(":3号政务U盘"));
        assert_eq!(manifest.doc_summaries.len(), 2);
        assert!(manifest
            .doc_summaries
            .iter()
            .any(|s| s.doc_no.as_deref() == Some("国办发〔2026〕12号")));

        // 载体清单可正确读取
        let listed = list_carriers(&data_dir).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, manifest.id);

        // 2) 移除原目录模拟拔出 U 盘
        std::fs::remove_dir_all(&usb_dir).unwrap();
        assert!(!usb_dir.exists());

        // 3) 拔盘后主索引依然秒搜命中并明确标识所属物理载体编号
        let index = operations::load_index(&data_dir).unwrap();
        let resp = index
            .search("数字政务", &SearchOptions::default(), None)
            .unwrap();
        assert_eq!(resp.total, 1);
        let hit = &resp.results[0];
        assert_eq!(hit.source, manifest.source);
        assert_eq!(
            format_carrier_badge(&hit.source).as_deref(),
            Some("[离线载体] 3号政务U盘")
        );
        assert_eq!(format_carrier_badge("local"), None);
        assert_eq!(format_carrier_badge("offline:efu"), None);
        assert_eq!(format_carrier_badge("carrier:onlyid"), None);

        // 4) 删除载体后，主索引、清单与独立快照均干净移除
        let removed = remove_carrier(&data_dir, &manifest.id).unwrap();
        assert!(removed);
        assert!(!remove_carrier(&data_dir, &manifest.id).unwrap());
        assert!(list_carriers(&data_dir).unwrap().is_empty());
        assert!(!data_dir
            .join("carriers")
            .join(&manifest.snapshot_file)
            .exists());

        let after = operations::load_index(&data_dir).unwrap();
        let resp_after = after
            .search("数字政务", &SearchOptions::default(), None)
            .unwrap();
        assert_eq!(resp_after.total, 0);
        assert_eq!(after.len(), 0);
    }

    #[test]
    fn carrier_coexists_with_local_records_and_survives_other_carrier_removal() {
        let temp = tempfile::tempdir().unwrap();
        let data_dir = temp.path().join("data");
        let local_root = temp.path().join("local_docs");
        let disc_dir = temp.path().join("disc_a");
        std::fs::create_dir_all(&local_root).unwrap();
        std::fs::create_dir_all(&disc_dir).unwrap();

        std::fs::write(local_root.join("本地机要报告.pdf"), b"local-pdf").unwrap();
        std::fs::write(disc_dir.join("历史归档光盘资料.pdf"), b"disc-pdf").unwrap();

        // 先建立本地索引
        let settings = xs_platform::Settings {
            roots: vec![xs_platform::Scope::new(local_root.to_str().unwrap())],
            ..Default::default()
        };
        operations::save_settings(&data_dir, &settings).unwrap();
        let rebuild = operations::rebuild(&data_dir, &AtomicBool::new(false), |_| {}).unwrap();
        assert!(rebuild.published);

        // 再登记离线光盘载体
        let disc = register_carrier_from_dir(
            &data_dir,
            "2025年归档光盘A",
            CarrierKind::OpticalDisc,
            &disc_dir,
            "双备份档案室",
            None,
        )
        .unwrap();

        // 本地 + 离线载体可同时检索
        let index = operations::load_index(&data_dir).unwrap();
        assert_eq!(
            index
                .search("ext:pdf", &SearchOptions::default(), None)
                .unwrap()
                .total,
            2
        );

        // 删除光盘载体后，本地记录完好保留
        assert!(remove_carrier(&data_dir, &disc.id).unwrap());
        let after = operations::load_index(&data_dir).unwrap();
        let local_only = after
            .search("ext:pdf", &SearchOptions::default(), None)
            .unwrap();
        assert_eq!(local_only.total, 1);
        assert_eq!(local_only.results[0].source, "local");
    }
}
