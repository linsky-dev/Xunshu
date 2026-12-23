//! 独立的正文收录与查询引擎（磁盘 WAL SQLite + 政务公文抽取 + 量化向量检索）。
//!
//! 内容范围、文件对象版本和原子代次元数据（`content.meta.json`）是发布与展示的共同约束。

mod archive;
mod archive_members;
mod cfb_office;
pub mod connectors;
mod extract;
pub mod gov;
mod ingest;
mod ipc;
mod member_export;
mod search;
mod semantic;
mod stale_hints;
mod transport;
mod worker;

pub use archive_members::{
    archive_member_metadata_needs_backfill, backfill_archive_member_metadata,
    backfill_archive_member_metadata_step,
};
pub use extract::Location;
pub use gov::{DiffOp, GovMeta, SensitivityLevel};
pub use ipc::serve;
pub use member_export::{can_export_archive_office_member, export_archive_office_member};
pub use search::{
    path_matches_any_prefix, ContainerScope, ContentHit, ContentReader, Highlight, MatchScope,
    SearchMode, SearchOptions, SearchResponse,
};
pub use semantic::{quantize_binary, quantize_int8};
pub use stale_hints::take_content_stale_hints;
pub use worker::{extract_worker, extract_worker_serve, extract_worker_with_ocr, WorkerOptions};

use anyhow::{anyhow, bail, ensure, Context, Result};
use fs2::FileExt;
use rusqlite::{params, Connection, ErrorCode, OpenFlags, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc, LazyLock, Mutex,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use xs_platform::{FileRevision, PlatformError, Settings, SpeedMode};

const SCHEMA_VERSION: u32 = 2;
/// 正文抽取器逻辑版本：升级抽取能力或修复解析缺陷时递增，自动使历史缓存失效并重新抽取。
pub const EXTRACTOR_VERSION: u32 = 4;
/// 元数据通知文件（`content.meta.json`）待补发错误标记，供 Watch/上层识别并触发独立恢复流程。
pub const META_PUBLISH_PENDING_MARKER: &str = "META_PUBLISH_PENDING";
const MAX_REPORTED_FAILURES: usize = 100;
const QUICK_CHECK_MAX_BYTES: u64 = 64 * 1024 * 1024;
const PREVIEW_MAX_BYTES: usize = 32 * 1024 * 1024;
const PARALLEL_EXTRACT_THRESHOLD: usize = 6;
pub(crate) const CONTENT_DB_V2: &str = "content_v2.db";
pub(crate) const CONTENT_META: &str = "content.meta.json";
const LEGACY_CONTENT_IDX: &str = "content.idx";
const CONTENT_LOCK: &str = "content.lock";

/// 索引构建选项：控制子进程预算、容错模式与电池低功耗退让。
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct BuildOptions {
    pub worker: WorkerOptions,
    /// `true` 时任意单文件失败即回滚整次发布；`false` 时隔离坏文件写入 `dead_letters` 并发布其余正常文档。
    pub strict_fail_fast: bool,
    /// 为 `true` 且系统使用电池供电时，在文档间轻微让出 CPU 以降低功耗与风扇噪声。
    pub respect_battery: bool,
}

impl Default for BuildOptions {
    fn default() -> Self {
        Self {
            worker: WorkerOptions::default(),
            strict_fail_fast: true,
            respect_battery: false,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct BuildFailure {
    pub path: String,
    pub error: String,
}

#[derive(Debug, Default, Serialize)]
pub struct BuildReport {
    pub published: bool,
    pub generation: Option<u64>,
    pub durable: bool,
    pub durability_warning: Option<String>,
    pub complete: bool,
    pub cancelled: bool,
    /// 本次扫描枚举到的已授权物理文件总数。
    #[serde(default)]
    pub enumerated_files: usize,
    pub documents: usize,
    pub segments: usize,
    pub semantic_vectors: usize,
    pub reused_documents: usize,
    pub reused_segments: usize,
    pub reused_vectors: usize,
    pub unsupported: usize,
    pub failed: usize,
    pub failures: Vec<BuildFailure>,
    /// 全量失败记录 `(path, error)`，不受 `MAX_REPORTED_FAILURES` 展示上限截断，供 Watch 全量入队重试。
    #[serde(skip)]
    pub all_failed_paths: Vec<(String, String)>,
}

impl BuildReport {
    fn failure(&mut self, path: String, error: String) {
        self.failed += 1;
        self.all_failed_paths.push((path.clone(), error.clone()));
        if self.failures.len() < MAX_REPORTED_FAILURES {
            self.failures.push(BuildFailure { path, error });
        }
    }
}

/// 容错索引期间隔离记录的坏文件/加密文件/超限文件死信条目。
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct DeadLetter {
    pub path: String,
    pub reason_code: String,
    pub error: String,
    pub failed_at: u64,
}

/// 政务维度分面计数项。
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct FacetCount {
    pub value: String,
    pub count: usize,
}

/// 政务公文多维统计分面（发文机关、年度、密级、紧急程度）。
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct GovFacets {
    pub total_documents: usize,
    pub issuers: Vec<FacetCount>,
    pub years: Vec<FacetCount>,
    pub sensitivities: Vec<FacetCount>,
    pub urgencies: Vec<FacetCount>,
}

/// 涉密红线自查清单记录。
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SensitiveRecord {
    pub path: String,
    /// 涉密归档成员的位置，普通文件此项为空。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<Location>,
    pub title: Option<String>,
    pub doc_no: Option<String>,
    pub issuer: Option<String>,
    pub doc_date: Option<String>,
    pub sensitivity: SensitivityLevel,
    pub evidence: Option<String>,
}

/// SimHash 公文版本家族相似文档条目。
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SimilarVersion {
    pub path: String,
    /// 相似归档成员的位置，普通文件此项为空。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<Location>,
    pub distance: u32,
    pub title: Option<String>,
    pub doc_no: Option<String>,
    pub doc_date: Option<String>,
}

/// 正文索引与异常归因结构化状态汇总，供界面与 CLI 展示可读收录状态。
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct ContentStatusSummary {
    pub generation: u64,
    pub updated_at: u64,
    pub scope_token: String,
    pub ocr_enabled: bool,
    pub extractor_version: u32,
    /// 外侧通知文件 `content.meta.json` 是否滞后于权威 SQLite 元数据待补发。
    #[serde(default)]
    pub meta_publish_pending: bool,
    pub documents: usize,
    pub partial_documents: usize,
    pub dead_letters_total: usize,
    pub encrypted_count: usize,
    pub needs_ocr_count: usize,
    pub corrupt_count: usize,
    pub unsupported_count: usize,
    /// 暂不支持正文提取的普通文件计数（与 `unsupported_count` 精确同步）。
    #[serde(default)]
    pub unsupported_files: usize,
    pub locked_count: usize,
    pub other_failed_count: usize,
    #[serde(default)]
    pub empty_text_count: usize,
    #[serde(default)]
    pub model_health: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_degraded_reason: Option<String>,
}

/// 原子持久化在 `content.meta.json` 中的快照元数据。
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct ContentMeta {
    pub(crate) version: u32,
    pub(crate) generation: u64,
    pub(crate) scope_token: String,
    pub(crate) model: Option<String>,
    pub(crate) db_file: String,
    pub(crate) updated_at: u64,
    #[serde(default)]
    pub(crate) ocr_enabled: bool,
    #[serde(default)]
    pub(crate) extractor_version: u32,
}

struct Policy {
    settings: Settings,
    revision: FileRevision,
    token: String,
}

impl Policy {
    fn load(dir: &Path) -> Result<Self> {
        let path = dir.join("settings.json");
        let revision = FileRevision::at_path(&path)?;
        let settings = Settings::load(&path)?;
        ensure!(settings.content_enabled, "正文检索尚未启用");
        ensure!(
            revision == FileRevision::at_path(&path)?,
            "正文授权设置正在更改，请重试"
        );
        let token = format!(
            "{:x}",
            Sha256::digest(settings.content_scope_token()?.as_bytes())
        );
        Ok(Self {
            settings,
            revision,
            token,
        })
    }

    fn verify(&self, dir: &Path) -> Result<()> {
        ensure!(
            self.revision == FileRevision::at_path(&dir.join("settings.json"))?,
            "正文授权设置已更改，请重试"
        );
        Ok(())
    }

    fn allows(&self, dir: &Path, path: &Path) -> Result<bool> {
        Ok(!xs_platform::local_path_within(path, dir)?
            && self.settings.allows_content(path, false)?)
    }

    /// 仅从关闭 OCR 切换为开启时，原有文字索引仍有效。其他范围或模型变更必须
    /// 按既有授权校准流程处理。关闭 OCR 保持原先的完整重建行为。
    fn enables_ocr_from(&self, previous: &StoredMetadata) -> bool {
        self.enables_ocr_from_scope(&previous.scope, previous.ocr_enabled)
    }

    fn enables_ocr_from_scope(&self, previous_scope: &str, previous_ocr: bool) -> bool {
        if previous_ocr || !self.settings.ocr_enabled {
            return false;
        }
        let mut old_policy = self.settings.clone();
        old_policy.ocr_enabled = false;
        old_policy
            .content_scope_token()
            .is_ok_and(|token| format!("{:x}", Sha256::digest(token.as_bytes())) == previous_scope)
    }

    fn accepts_read_snapshot(&self, snapshot: &StoredMetadata) -> bool {
        (self.token == snapshot.scope && self.settings.ocr_enabled == snapshot.ocr_enabled)
            || self.enables_ocr_from(snapshot)
    }

    /// 核验已登记 `root_identities` 的指定收录根卷身份是否仍一致，拦截同盘符换挂新介质。
    pub(crate) fn verify_root_identity(&self, root: &Path) -> Result<()> {
        let Some(expected) = self.settings.root_identity(root) else {
            return Ok(());
        };
        let observed = FileRevision::at_path(root)
            .with_context(|| format!("收录目录不可访问：{}", root.display()))?
            .identity;
        ensure!(
            observed == expected,
            "收录目录卷身份已变更（可能已更换介质），已拒绝处理：{}",
            root.display()
        );
        Ok(())
    }

    /// 按最深匹配授权正文根核验目标路径所在卷的 `root_identities` 基线。
    pub(crate) fn verify_root_identity_for_path(&self, path: &Path) -> Result<()> {
        if self.settings.root_identities.is_empty() {
            return Ok(());
        }
        let Some(root) = self
            .settings
            .content_roots
            .iter()
            .map(|scope| Path::new(&scope.path))
            .filter(|root| xs_platform::local_path_within(path, root).unwrap_or(false))
            .max_by_key(|root| root.components().count())
        else {
            return Ok(());
        };
        self.verify_root_identity(root)
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
struct SchemaCacheEntry {
    identity: xs_platform::FileIdentity,
    schema_version: i64,
}

/// 进程内缓存已完成最新 schema 迁移的数据库身份与 `PRAGMA schema_version`，
/// 避免每批打开数据库都重复执行多次 `PRAGMA table_info` 与幂等 DDL。
static SCHEMA_READY_CACHE: LazyLock<Mutex<HashMap<PathBuf, SchemaCacheEntry>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn db_cache_key(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn is_schema_cached(db_path: &Path, db: &Connection) -> bool {
    let Ok(identity) = FileRevision::at_path(db_path).map(|rev| rev.identity) else {
        return false;
    };
    let Ok(schema_version) = db.query_row("PRAGMA schema_version", [], |r| r.get::<_, i64>(0))
    else {
        return false;
    };
    if schema_version <= 0 {
        return false;
    }
    let key = db_cache_key(db_path);
    SCHEMA_READY_CACHE.lock().ok().is_some_and(|guard| {
        guard.get(&key)
            == Some(&SchemaCacheEntry {
                identity,
                schema_version,
            })
    })
}

fn mark_schema_cached(db_path: &Path, db: &Connection) {
    let Ok(identity) = FileRevision::at_path(db_path).map(|rev| rev.identity) else {
        return;
    };
    let Ok(schema_version) = db.query_row("PRAGMA schema_version", [], |r| r.get::<_, i64>(0))
    else {
        return;
    };
    if schema_version <= 0 {
        return;
    }
    let key = db_cache_key(db_path);
    if let Ok(mut guard) = SCHEMA_READY_CACHE.lock() {
        guard.insert(
            key,
            SchemaCacheEntry {
                identity,
                schema_version,
            },
        );
    }
}

fn invalidate_schema_cache(db_path: &Path) {
    let key = db_cache_key(db_path);
    if let Ok(mut guard) = SCHEMA_READY_CACHE.lock() {
        guard.remove(&key);
        guard.remove(db_path);
    }
}

#[derive(Clone)]
struct ModelHealthCacheEntry {
    checked_at: Instant,
    manifest_rev: Option<FileRevision>,
    health: String,
    reason: Option<String>,
}

type ModelHealthCacheMap = HashMap<(PathBuf, bool, bool), ModelHealthCacheEntry>;

static MODEL_HEALTH_CACHE: LazyLock<Mutex<ModelHealthCacheMap>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

const MODEL_HEALTH_FAILURE_TTL: Duration = Duration::from_secs(5);

/// 按需探测内置 OCR 与语义推理模型健康状态（纯文本模式零开销零哈希、绝不因缺模型失败）。
pub fn probe_model_health(ocr_enabled: bool, semantic_enabled: bool) -> (String, Option<String>) {
    if !ocr_enabled && !semantic_enabled {
        return ("ok".to_owned(), None);
    }
    let Some(resources_dir) = xs_runtime::application_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("resources")))
    else {
        return (
            "unavailable".to_owned(),
            Some("无法定位内置模型目录，请修复安装".to_owned()),
        );
    };
    probe_model_health_in(&resources_dir, ocr_enabled, semantic_enabled)
}

fn probe_model_health_in(
    resources_dir: &Path,
    ocr_enabled: bool,
    semantic_enabled: bool,
) -> (String, Option<String>) {
    if !ocr_enabled && !semantic_enabled {
        return ("ok".to_owned(), None);
    }
    let cache_key = (db_cache_key(resources_dir), ocr_enabled, semantic_enabled);
    let manifest_rev = FileRevision::at_path(&resources_dir.join("inference.json")).ok();
    if let Ok(guard) = MODEL_HEALTH_CACHE.lock() {
        if let Some(entry) = guard.get(&cache_key) {
            let failure_fresh =
                entry.health != "ok" && entry.checked_at.elapsed() < MODEL_HEALTH_FAILURE_TTL;
            if entry.manifest_rev == manifest_rev && failure_fresh {
                return (entry.health.clone(), entry.reason.clone());
            }
        }
    }

    let ocr_res = ocr_enabled.then(|| xs_inference::Assets::verify_ocr(resources_dir));
    let sem_res = semantic_enabled.then(|| xs_inference::Assets::verify_semantic(resources_dir));

    let mut ok_count = 0_usize;
    let mut failures: Vec<String> = Vec::new();
    if let Some(res) = ocr_res {
        match res {
            Ok(_) => ok_count += 1,
            Err(err) => failures.push(format!("OCR 模型不可用：{err}")),
        }
    }
    if let Some(res) = sem_res {
        match res {
            Ok(_) => ok_count += 1,
            Err(err) => failures.push(format!("语义模型不可用：{err}")),
        }
    }

    let (health, reason) = if failures.is_empty() {
        ("ok".to_owned(), None)
    } else {
        let status = if ok_count > 0 {
            "degraded"
        } else {
            "unavailable"
        };
        let joined: String = failures.join("；").chars().take(256).collect();
        (status.to_owned(), Some(joined))
    };

    if let Ok(mut guard) = MODEL_HEALTH_CACHE.lock() {
        guard.insert(
            cache_key,
            ModelHealthCacheEntry {
                checked_at: Instant::now(),
                manifest_rev,
                health: health.clone(),
                reason: reason.clone(),
            },
        );
    }
    (health, reason)
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// 政务办公正文范围，大小写不敏感，允许前导点号。文件名检索不受此限制。
pub fn supports_extension(ext: &str, ocr: bool) -> bool {
    let clean = ext.trim().trim_start_matches('.').to_ascii_lowercase();
    if clean.is_empty() {
        return false;
    }
    extract::supports(&clean, ocr) || archive::is_external_archive(&clean)
}

/// 面向界面实时预览的分段摘录结果（含围绕命中定位、前省略段数与截断提示）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PreviewExcerpt {
    pub segments: Vec<(Location, String)>,
    pub truncated: bool,
    pub skipped_before: usize,
    pub total_segments: usize,
}

/// 面向界面实时预览的快速只读正文摘录（不依赖正文索引库，受体积与字数上限保护）。
/// 支持全部 60+ 种本地格式（含 OFD/DOCX/XLSX/PDF/ZIP/TAR/GZ/7Z/EPUB/MHT/RTF/EML/代码）。
pub fn preview_file_text(path: &Path, max_chars: usize) -> Result<Vec<(Location, String)>> {
    let cancel = AtomicBool::new(false);
    Ok(preview_file_around(path, max_chars, &[], None, &cancel)?.segments)
}

/// 围绕指定命中位置或关键词抽取预览窗口，支持通过 `cancel` 快速中止过时预览任务。
pub fn preview_file_around(
    path: &Path,
    max_chars: usize,
    focus_terms: &[String],
    focus_location: Option<&Location>,
    cancel: &AtomicBool,
) -> Result<PreviewExcerpt> {
    ensure!(!cancel.load(Ordering::Acquire), "预览已取消");
    if max_chars == 0 {
        return Ok(PreviewExcerpt::default());
    }
    let extension = path
        .extension()
        .and_then(std::ffi::OsStr::to_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    ensure!(
        supports_extension(&extension, false),
        "暂不支持该文件格式的快速正文预览"
    );

    ensure!(!cancel.load(Ordering::Acquire), "预览已取消");
    let file = xs_platform::open_local_document(path)?;
    let revision = FileRevision::from_file(&file)?;
    ensure!(
        !is_cloud_placeholder(&file),
        "跳过未下载的云盘占位符文件，避免触发自动下载"
    );
    let meta = file.metadata()?;
    ensure!(meta.is_file(), "目标路径不是普通文件");
    ensure!(
        meta.len() <= PREVIEW_MAX_BYTES as u64,
        "文件体积超出 32 MiB 快速预览上限"
    );

    let raw_segments: Vec<(Location, String)> = if archive::is_external_archive(&extension) {
        drop(file);
        archive::preview_external_archive_segments(
            path,
            max_chars,
            focus_terms,
            focus_location,
            cancel,
        )?
    } else {
        let mut bytes = Vec::with_capacity(meta.len() as usize);
        let mut reader = (&file).take(PREVIEW_MAX_BYTES as u64 + 1);
        let mut buffer = [0_u8; 64 * 1024];
        loop {
            ensure!(!cancel.load(Ordering::Acquire), "预览已取消");
            let count = reader.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            bytes.extend_from_slice(&buffer[..count]);
        }
        ensure!(
            bytes.len() <= PREVIEW_MAX_BYTES,
            "文件体积超出 32 MiB 快速预览上限"
        );
        ensure!(!cancel.load(Ordering::Acquire), "预览已取消");

        ensure!(
            bytes.len() as u64 == revision.size && FileRevision::from_file(&file)? == revision,
            "读取预览期间文件已替换或更改"
        );
        drop(file);
        let extracted = match (extension.as_str(), focus_location) {
            ("zip", Some(Location::ArchiveEntry { entry, .. })) => {
                extract::preview_zip_member(&bytes, entry, cancel)?
            }
            _ => extract::extract(&extension, &bytes, false, &mut None)?,
        };
        ensure!(!cancel.load(Ordering::Acquire), "预览已取消");
        extracted
            .into_iter()
            .filter_map(|seg| {
                let trimmed = seg.text.trim();
                (!trimmed.is_empty()).then(|| (seg.location, trimmed.to_owned()))
            })
            .collect()
    };

    ensure!(
        FileRevision::at_path(path)? == revision,
        "生成预览期间文件已替换或更改"
    );
    // 聚焦包内文件时不把相邻公文当成它的上下文；仅名称命中也不能展示其他文件。
    let mut raw_segments = raw_segments;
    if let Some(key) = focus_location.and_then(|loc| archive_member_key(&extension, loc)) {
        raw_segments.retain(|(loc, _)| archive_member_key(&extension, loc).as_ref() == Some(&key));
    }
    build_preview_excerpt(raw_segments, max_chars, focus_terms, focus_location, cancel)
}

/// 在全部分段中围绕命中位置或关键词裁剪预览窗口，保证长文档后段命中可见并准确标记省略与截断状态。
fn build_preview_excerpt(
    non_empty: Vec<(Location, String)>,
    max_chars: usize,
    focus_terms: &[String],
    focus_location: Option<&Location>,
    cancel: &AtomicBool,
) -> Result<PreviewExcerpt> {
    ensure!(!cancel.load(Ordering::Acquire), "预览已取消");
    let total_segments = non_empty.len();
    if total_segments == 0 || max_chars == 0 {
        return Ok(PreviewExcerpt {
            segments: Vec::new(),
            truncated: false,
            skipped_before: 0,
            total_segments,
        });
    }

    let lower_terms: Vec<String> = focus_terms
        .iter()
        .map(|term| term.trim().to_lowercase())
        .filter(|term| !term.is_empty())
        .collect();

    // 优先匹配精确定位，其次匹配首个包含任一聚焦关键词（大小写不敏感）的段
    let mut found_hit_idx =
        focus_location.and_then(|target| non_empty.iter().position(|(loc, _)| loc == target));
    if found_hit_idx.is_none() && !lower_terms.is_empty() {
        for (idx, (_, text)) in non_empty.iter().enumerate() {
            ensure!(!cancel.load(Ordering::Acquire), "预览已取消");
            if find_first_focus_char_range(text, &lower_terms).is_some() {
                found_hit_idx = Some(idx);
                break;
            }
        }
    }

    let Some(hit_idx) = found_hit_idx else {
        // 无聚焦目标：从文档开头顺序收集直至字符预算耗尽
        let mut remaining = max_chars;
        let mut segments = Vec::new();
        let mut truncated = false;
        for (idx, (loc, text)) in non_empty.into_iter().enumerate() {
            ensure!(!cancel.load(Ordering::Acquire), "预览已取消");
            if remaining == 0 {
                if idx < total_segments {
                    truncated = true;
                }
                break;
            }
            let char_len = text.chars().count();
            if char_len <= remaining {
                remaining -= char_len;
                segments.push((loc, text));
            } else {
                let taken: String = text.chars().take(remaining).collect();
                remaining = 0;
                truncated = true;
                segments.push((loc, taken));
            }
        }
        return Ok(PreviewExcerpt {
            segments,
            truncated,
            skipped_before: 0,
            total_segments,
        });
    };

    let hit_chars = non_empty[hit_idx].1.chars().count();
    // 命中段本身超出 max_chars 时，以命中词为中心前后裁剪，确保命中上下文可见
    if hit_chars > max_chars {
        let (loc, text) = &non_empty[hit_idx];
        let cropped = crop_around_focus(text, max_chars, &lower_terms);
        return Ok(PreviewExcerpt {
            segments: vec![(loc.clone(), cropped)],
            truncated: true,
            skipped_before: hit_idx,
            total_segments,
        });
    }

    let mut start_idx = hit_idx.saturating_sub(1);
    let mut remaining = max_chars;
    let mut segments = Vec::new();
    let mut truncated = start_idx > 0;

    // 若保留前 1 段上文会挤占命中段导致命中词被截断，则仅保留前 1 段尾部上下文（或直接从命中段起步）
    let collect_from = if start_idx < hit_idx {
        let prev_chars = non_empty[start_idx].1.chars().count();
        if prev_chars + hit_chars > max_chars {
            let prev_budget = max_chars.saturating_sub(hit_chars).min(max_chars / 3);
            if prev_budget == 0 {
                start_idx = hit_idx;
                truncated = start_idx > 0;
                hit_idx
            } else {
                let (prev_loc, prev_text) = &non_empty[start_idx];
                let prev_tail = take_tail_chars(prev_text, prev_budget);
                remaining = remaining.saturating_sub(prev_tail.chars().count());
                segments.push((prev_loc.clone(), prev_tail));
                truncated = true;
                hit_idx
            }
        } else {
            start_idx
        }
    } else {
        start_idx
    };

    for (idx, (loc, text)) in non_empty.iter().enumerate().skip(collect_from) {
        ensure!(!cancel.load(Ordering::Acquire), "预览已取消");
        if remaining == 0 {
            if idx < total_segments {
                truncated = true;
            }
            break;
        }
        let char_len = text.chars().count();
        if char_len <= remaining {
            remaining -= char_len;
            segments.push((loc.clone(), text.clone()));
        } else {
            let taken: String = text.chars().take(remaining).collect();
            remaining = 0;
            truncated = true;
            segments.push((loc.clone(), taken));
        }
    }

    Ok(PreviewExcerpt {
        segments,
        truncated,
        skipped_before: start_idx,
        total_segments,
    })
}

fn find_first_focus_char_range(text: &str, lower_terms: &[String]) -> Option<(usize, usize)> {
    if lower_terms.is_empty() {
        return None;
    }
    let mut lower = String::with_capacity(text.len());
    let mut byte_to_char: Vec<usize> = Vec::with_capacity(text.len() + 1);
    let mut total_chars = 0_usize;
    for (char_idx, ch) in text.chars().enumerate() {
        total_chars = char_idx + 1;
        for lc in ch.to_lowercase() {
            let mut buf = [0_u8; 4];
            let encoded = lc.encode_utf8(&mut buf);
            for _ in encoded.bytes() {
                byte_to_char.push(char_idx);
            }
            lower.push(lc);
        }
    }
    byte_to_char.push(total_chars);

    let mut best: Option<(usize, usize)> = None;
    for term in lower_terms {
        if let Some(byte_pos) = lower.find(term.as_str()) {
            let start_char = byte_to_char[byte_pos];
            let end_byte = (byte_pos + term.len()).min(lower.len());
            let end_char = byte_to_char
                .get(end_byte)
                .copied()
                .unwrap_or(total_chars)
                .max(start_char + 1);
            if best.is_none_or(|(b_start, _)| start_char < b_start) {
                best = Some((start_char, end_char));
            }
        }
    }
    best
}

fn crop_around_focus(text: &str, max_chars: usize, lower_terms: &[String]) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max_chars {
        return text.to_owned();
    }
    let (win_start, win_end) =
        if let Some((m_start, m_end)) = find_first_focus_char_range(text, lower_terms) {
            let match_len = m_end.saturating_sub(m_start);
            if match_len >= max_chars {
                (m_start, (m_start + max_chars).min(chars.len()))
            } else {
                let context = max_chars - match_len;
                let before = context / 3;
                let mut start = m_start.saturating_sub(before);
                let mut end = start + max_chars;
                if end > chars.len() {
                    end = chars.len();
                    start = end.saturating_sub(max_chars);
                }
                (start, end)
            }
        } else {
            (0, max_chars)
        };
    chars[win_start..win_end].iter().collect()
}

fn take_tail_chars(text: &str, max_chars: usize) -> String {
    let total = text.chars().count();
    if total <= max_chars {
        return text.to_owned();
    }
    text.chars().skip(total - max_chars).collect()
}

/// 使用相邻的受信任抽取程序重建独立正文库（严格模式：任意已支持文件失败不发布覆盖）。
pub fn rebuild(dir: &Path, executable: &Path, cancel: &AtomicBool) -> Result<BuildReport> {
    rebuild_with_options(dir, executable, &BuildOptions::default(), cancel)
}

/// 指定子进程预算重建独立正文库（严格模式，保持历史 API 完全兼容）。
pub fn rebuild_with_worker_options(
    dir: &Path,
    executable: &Path,
    options: &WorkerOptions,
    cancel: &AtomicBool,
) -> Result<BuildReport> {
    let build = BuildOptions {
        worker: options.clone(),
        strict_fail_fast: true,
        respect_battery: false,
    };
    rebuild_with_options(dir, executable, &build, cancel)
}

/// 单文件隔离容错重建：损坏/加密/超限文件记入 `dead_letters` 并继续发布其余全部正常文档。
pub fn rebuild_resilient(
    dir: &Path,
    executable: &Path,
    options: &BuildOptions,
    cancel: &AtomicBool,
) -> Result<BuildReport> {
    let mut resilient = options.clone();
    resilient.strict_fail_fast = false;
    rebuild_with_options(dir, executable, &resilient, cancel)
}

/// 离线根容错增量重建：仅扫描并更新 `online_roots`，绝不删除属于 `offline_roots`
/// （且仍在当前授权 `content_roots` 内）的已索引文档与死信记录；主动撤销的根仍会被清理。
pub fn rebuild_resilient_for_online_roots(
    dir: &Path,
    executable: &Path,
    options: &BuildOptions,
    online_roots: &[PathBuf],
    offline_roots: &[PathBuf],
    cancel: &AtomicBool,
) -> Result<BuildReport> {
    let mut resilient = options.clone();
    resilient.strict_fail_fast = false;
    rebuild_core(
        dir,
        executable,
        &resilient,
        Some((online_roots, offline_roots)),
        cancel,
    )
}

/// 按给定 `BuildOptions` 执行全量或增量复用重建（基于本地磁盘 WAL SQLite `content_v2.db`）。
pub fn rebuild_with_options(
    dir: &Path,
    executable: &Path,
    options: &BuildOptions,
    cancel: &AtomicBool,
) -> Result<BuildReport> {
    rebuild_core(dir, executable, options, None, cancel)
}

fn format_partial_warning(warnings: &[String]) -> Option<String> {
    if warnings.is_empty() {
        return None;
    }
    let joined = warnings.join("；");
    let trimmed = joined.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.chars().take(512).collect())
    }
}

fn paths_to_strings(paths: &[PathBuf]) -> Vec<String> {
    paths
        .iter()
        .filter_map(|p| p.to_str().map(str::to_owned))
        .filter(|s| !s.trim().is_empty())
        .collect()
}

fn rebuild_core(
    dir: &Path,
    executable: &Path,
    options: &BuildOptions,
    root_partition: Option<(&[PathBuf], &[PathBuf])>,
    cancel: &AtomicBool,
) -> Result<BuildReport> {
    if !options.strict_fail_fast {
        return ingest::rebuild_progressively(dir, executable, options, root_partition, cancel);
    }
    let policy = Policy::load(dir)?;
    options.worker.validate()?;
    validate_worker_executable(executable, &policy.settings)?;

    let lock = xs_platform::open_or_create_local_lock(&dir.join(CONTENT_LOCK))?;
    FileExt::try_lock_exclusive(&lock).context("另一个正文重建任务正在运行")?;

    let mut report = BuildReport::default();

    let scan_roots = policy.settings.content_roots.clone();
    let scan_entries = if scan_roots.is_empty() {
        Vec::new()
    } else {
        let scan_settings = Settings {
            roots: scan_roots,
            mode: SpeedMode::Standard,
            ..Settings::default()
        };
        let scan =
            xs_platform::scan_with_exclusions(&scan_settings, cancel, |_| {}, &[dir.into()])?;
        if !scan.complete {
            report.cancelled = scan.cancelled;
            for failure in scan.errors {
                report.failure(failure.path, failure.message);
            }
            return Ok(report);
        }
        scan.entries
    };

    let mut model = if policy.settings.semantic_enabled {
        Some(semantic::ModelClient::start(
            &semantic::adjacent_to(executable),
            &options.worker,
            cancel,
        )?)
    } else {
        None
    };
    let model_fp = model.as_ref().map(|m| m.fingerprint().to_owned());

    let db_path = dir.join(CONTENT_DB_V2);
    let mut db = open_or_recover_wal_db(&db_path)?;
    let generation = next_generation(dir, &db)?;

    // 判断现有磁盘 WAL 库是否可原位增量复用：
    // OCR 从关闭到开启时保留可信文字，其余抽取策略变更沿用完整重建。
    let stored_meta = existing_metadata(&db).ok().flatten();
    let can_reuse = stored_meta.as_ref().is_some_and(|meta| {
        meta.model == model_fp
            && meta.extractor_version == EXTRACTOR_VERSION
            && ((meta.ocr_enabled == policy.settings.ocr_enabled && meta.scope == policy.token)
                || policy.enables_ocr_from(meta))
    });

    let tx = db.transaction()?;
    if !can_reuse {
        clear_all_tables(&tx)?;
    }

    struct PendingDoc {
        path_str: String,
        path: PathBuf,
        extension: String,
    }

    let mut seen_paths: HashSet<String> = HashSet::new();
    let mut seen_dead_letters: HashSet<String> = HashSet::new();
    let mut pending: Vec<PendingDoc> = Vec::new();
    let on_battery = options.respect_battery && is_on_battery();

    // 阶段 1：筛选受支持格式并尽量原位复用未修改文档（零子进程开销）；
    // 所有已授权范围内的物理文件全部计入 `enumerated_files` 并完整核账。
    for entry in scan_entries.into_iter().filter(|entry| !entry.is_dir) {
        if cancel.load(Ordering::Acquire) {
            report.cancelled = true;
            return Ok(report);
        }

        let path = PathBuf::from(&entry.path);
        if !policy.allows(dir, &path)? {
            continue;
        }
        let extension = path
            .extension()
            .and_then(std::ffi::OsStr::to_str)
            .unwrap_or_default()
            .to_ascii_lowercase();
        // 代码、日志、配置及其他非办公文件只进名称库，不制造海量不支持记录。
        if !supports_extension(&extension, true) {
            continue;
        }
        report.enumerated_files += 1;
        if !supports_extension(&extension, policy.settings.ocr_enabled) {
            report.unsupported += 1;
            delete_document_by_path(&tx, &entry.path)?;
            // 关闭 OCR 遇到图片记为 needs_ocr，其余暂不支持格式记为 unsupported，确保物理文件零失踪完整核账
            if !policy.settings.ocr_enabled && extract::is_image(&extension) {
                record_dead_letter_with_code(
                    &tx,
                    &entry.path,
                    "needs_ocr",
                    "图片文件需要开启 OCR 识别，正文未收录",
                )?;
            } else {
                record_dead_letter_with_code(
                    &tx,
                    &entry.path,
                    "unsupported",
                    "格式暂不支持正文提取，仅保留文件名检索",
                )?;
            }
            seen_dead_letters.insert(entry.path);
            continue;
        }
        policy.verify(dir)?;

        if can_reuse {
            if let Ok(current) = FileRevision::at_path(&path) {
                if let Some((seg_count, vec_count)) = check_reusable_document(
                    &tx,
                    &entry.path,
                    &current,
                    policy.settings.ocr_enabled,
                )? {
                    ensure!(
                        FileRevision::at_path(&path)? == current,
                        "复用正文索引期间文件已变更，请重试"
                    );
                    tx.execute("DELETE FROM dead_letters WHERE path = ?1", [&entry.path])?;
                    seen_paths.insert(entry.path);
                    report.documents += 1;
                    report.segments += seg_count;
                    report.semantic_vectors += vec_count;
                    report.reused_documents += 1;
                    report.reused_segments += seg_count;
                    report.reused_vectors += vec_count;
                    continue;
                }
            }
        }

        pending.push(PendingDoc {
            path_str: entry.path,
            path,
            extension,
        });
    }

    // 阶段 2：对未复用文档执行隔离正文抽取（达阈值且非电池/非语义串行瓶颈时启用多进程并行池）
    let use_parallel = pending.len() >= PARALLEL_EXTRACT_THRESHOLD
        && !on_battery
        && !policy.settings.semantic_enabled;

    if use_parallel {
        enum ExtractedItem {
            Ready {
                path_str: String,
                extension: String,
                revision: FileRevision,
                outcome: extract::ExtractionOutcome,
            },
            Failed {
                path_str: String,
                error: String,
            },
            Cancelled,
            Fatal(anyhow::Error),
        }

        // 开启 OCR 时收敛为单抽取子进程，避免多个 ONNX 推理实例同时驻留导致峰值私有提交突破 900 MiB 与 CPU 抖动。
        let workers = if policy.settings.ocr_enabled {
            1
        } else {
            std::thread::available_parallelism()
                .map_or(2, std::num::NonZeroUsize::get)
                .clamp(1, 4)
                .min(pending.len())
        };
        let cursor = AtomicUsize::new(0);
        let stop_workers = AtomicBool::new(false);
        let (tx_out, rx_out) = mpsc::sync_channel::<ExtractedItem>(workers * 2);

        let parallel_res: Result<bool> = std::thread::scope(|scope| {
            for idx in 0..workers {
                let sender = tx_out.clone();
                let cursor_ref = &cursor;
                let stop_ref = &stop_workers;
                let pending_ref = &pending;
                let policy_ref = &policy;
                let worker_opts = &options.worker;
                let strict_fail_fast = options.strict_fail_fast;
                std::thread::Builder::new()
                    .name(format!("xs-extract-pool-{idx}"))
                    .spawn_scoped(scope, move || {
                        let mut client = match worker::ExtractClient::start(
                            executable,
                            worker_opts,
                            policy_ref.settings.ocr_enabled,
                            cancel,
                        ) {
                            Ok(c) => c,
                            Err(_) if cancel.load(Ordering::Acquire) => {
                                let _ = sender.send(ExtractedItem::Cancelled);
                                return;
                            }
                            Err(err) => {
                                let _ = sender.send(ExtractedItem::Fatal(err));
                                return;
                            }
                        };

                        loop {
                            if stop_ref.load(Ordering::Acquire) || cancel.load(Ordering::Acquire) {
                                break;
                            }
                            let next = cursor_ref.fetch_add(1, Ordering::Relaxed);
                            let Some(doc) = pending_ref.get(next) else {
                                break;
                            };

                            let extracted = extract_authorized(
                                policy_ref,
                                dir,
                                &doc.path,
                                &mut client,
                                &doc.extension,
                                worker_opts.timeout_ms,
                                cancel,
                            );
                            match extracted {
                                Ok((revision, outcome)) => {
                                    if sender
                                        .send(ExtractedItem::Ready {
                                            path_str: doc.path_str.clone(),
                                            extension: doc.extension.clone(),
                                            revision,
                                            outcome,
                                        })
                                        .is_err()
                                    {
                                        break;
                                    }
                                }
                                Err(_) if cancel.load(Ordering::Acquire) => {
                                    let _ = sender.send(ExtractedItem::Cancelled);
                                    break;
                                }
                                Err(error) if error.is::<worker::WorkerFault>() => {
                                    let err_msg = error.to_string();
                                    let _ = sender.send(ExtractedItem::Failed {
                                        path_str: doc.path_str.clone(),
                                        error: err_msg,
                                    });
                                    if strict_fail_fast {
                                        stop_ref.store(true, Ordering::Release);
                                        break;
                                    }
                                    match worker::ExtractClient::start(
                                        executable,
                                        worker_opts,
                                        policy_ref.settings.ocr_enabled,
                                        cancel,
                                    ) {
                                        Ok(restarted) => client = restarted,
                                        Err(_) if cancel.load(Ordering::Acquire) => {
                                            let _ = sender.send(ExtractedItem::Cancelled);
                                            break;
                                        }
                                        Err(restart_err) => {
                                            let _ = sender.send(ExtractedItem::Fatal(restart_err));
                                            break;
                                        }
                                    }
                                }
                                Err(error) => {
                                    let err_msg = error.to_string();
                                    let _ = sender.send(ExtractedItem::Failed {
                                        path_str: doc.path_str.clone(),
                                        error: err_msg,
                                    });
                                    if strict_fail_fast {
                                        stop_ref.store(true, Ordering::Release);
                                        break;
                                    }
                                }
                            }
                        }
                    })?;
            }
            drop(tx_out);

            for item in rx_out.iter() {
                if cancel.load(Ordering::Acquire) {
                    stop_workers.store(true, Ordering::Release);
                    drop(rx_out);
                    report.cancelled = true;
                    return Ok(true);
                }
                match item {
                    ExtractedItem::Ready {
                        path_str,
                        extension,
                        revision,
                        outcome,
                    } => {
                        if FileRevision::at_path(Path::new(&path_str)).ok() != Some(revision) {
                            let err_msg = "正文提交前文件已更改或无法读取，请重试";
                            report.failure(path_str.clone(), err_msg.to_owned());
                            if options.strict_fail_fast {
                                stop_workers.store(true, Ordering::Release);
                                drop(rx_out);
                                return Ok(true);
                            }
                            record_dead_letter_with_revision(
                                &tx,
                                &path_str,
                                "locked",
                                err_msg,
                                Some(&revision),
                                0,
                            )?;
                            seen_dead_letters.insert(path_str);
                            continue;
                        }
                        delete_document_by_path(&tx, &path_str)?;
                        if outcome.segments.is_empty() {
                            if outcome.needs_ocr {
                                record_dead_letter_with_revision(
                                    &tx,
                                    &path_str,
                                    "needs_ocr",
                                    "扫描文档无文字层，需要开启 OCR 识别",
                                    Some(&revision),
                                    0,
                                )?;
                            } else {
                                record_dead_letter_with_revision(
                                    &tx,
                                    &path_str,
                                    "empty_text",
                                    "未取得可检索正文，文件可能为空或仅包含非文字内容",
                                    Some(&revision),
                                    0,
                                )?;
                            }
                            seen_dead_letters.insert(path_str);
                            continue;
                        }
                        delete_dead_letter_by_path(&tx, &path_str)?;
                        let partial_warning = format_partial_warning(&outcome.warnings);
                        let content_crc = compute_content_crc(Path::new(&path_str), revision.size);
                        let (seg_count, vec_count) = match insert_indexed_document(
                            &tx,
                            &policy,
                            dir,
                            &path_str,
                            &extension,
                            &revision,
                            content_crc,
                            outcome.segments,
                            partial_warning.as_deref(),
                            None,
                            None,
                            cancel,
                        ) {
                            Ok(counts) => counts,
                            Err(_) if cancel.load(Ordering::Acquire) => {
                                stop_workers.store(true, Ordering::Release);
                                drop(rx_out);
                                report.cancelled = true;
                                return Ok(true);
                            }
                            Err(error) => {
                                stop_workers.store(true, Ordering::Release);
                                drop(rx_out);
                                return Err(error);
                            }
                        };
                        seen_paths.insert(path_str);
                        report.documents += 1;
                        report.segments += seg_count;
                        report.semantic_vectors += vec_count;
                    }
                    ExtractedItem::Failed { path_str, error } => {
                        report.failure(path_str.clone(), error.clone());
                        if options.strict_fail_fast {
                            stop_workers.store(true, Ordering::Release);
                            drop(rx_out);
                            return Ok(true);
                        }
                        record_dead_letter(&tx, &path_str, &error)?;
                        seen_dead_letters.insert(path_str.clone());
                        delete_document_by_path(&tx, &path_str)?;
                    }
                    ExtractedItem::Cancelled => {
                        stop_workers.store(true, Ordering::Release);
                        drop(rx_out);
                        report.cancelled = true;
                        return Ok(true);
                    }
                    ExtractedItem::Fatal(err) => {
                        stop_workers.store(true, Ordering::Release);
                        drop(rx_out);
                        return Err(err);
                    }
                }
            }
            Ok(false)
        });
        if parallel_res? {
            return Ok(report);
        }
    } else if !pending.is_empty() {
        let mut extractor = worker::ExtractClient::start(
            executable,
            &options.worker,
            policy.settings.ocr_enabled,
            cancel,
        )?;

        for doc in pending {
            if cancel.load(Ordering::Acquire) {
                report.cancelled = true;
                return Ok(report);
            }
            if on_battery {
                std::thread::sleep(Duration::from_millis(8));
            }
            policy.verify(dir)?;

            let document = extract_authorized(
                &policy,
                dir,
                &doc.path,
                &mut extractor,
                &doc.extension,
                options.worker.timeout_ms,
                cancel,
            );
            let (revision, outcome) = match document {
                Ok(document) => document,
                Err(_) if cancel.load(Ordering::Acquire) => {
                    report.cancelled = true;
                    return Ok(report);
                }
                Err(error) if error.is::<worker::WorkerFault>() => {
                    let err_msg = error.to_string();
                    report.failure(doc.path_str.clone(), err_msg.clone());
                    if options.strict_fail_fast {
                        return Ok(report);
                    }
                    // 容错模式：记录死信并尝试重启工作进程继续处理剩余文档
                    record_dead_letter(&tx, &doc.path_str, &err_msg)?;
                    seen_dead_letters.insert(doc.path_str.clone());
                    delete_document_by_path(&tx, &doc.path_str)?;
                    extractor = worker::ExtractClient::start(
                        executable,
                        &options.worker,
                        policy.settings.ocr_enabled,
                        cancel,
                    )?;
                    continue;
                }
                Err(error) => {
                    let err_msg = error.to_string();
                    report.failure(doc.path_str.clone(), err_msg.clone());
                    if !options.strict_fail_fast {
                        record_dead_letter(&tx, &doc.path_str, &err_msg)?;
                        seen_dead_letters.insert(doc.path_str.clone());
                        delete_document_by_path(&tx, &doc.path_str)?;
                    }
                    continue;
                }
            };

            delete_document_by_path(&tx, &doc.path_str)?;
            if outcome.segments.is_empty() {
                if outcome.needs_ocr {
                    record_dead_letter_with_revision(
                        &tx,
                        &doc.path_str,
                        "needs_ocr",
                        "扫描文档无文字层，需要开启 OCR 识别",
                        Some(&revision),
                        0,
                    )?;
                } else {
                    record_dead_letter_with_revision(
                        &tx,
                        &doc.path_str,
                        "empty_text",
                        "未取得可检索正文，文件可能为空或仅包含非文字内容",
                        Some(&revision),
                        0,
                    )?;
                }
                seen_dead_letters.insert(doc.path_str);
                continue;
            }
            delete_dead_letter_by_path(&tx, &doc.path_str)?;

            let partial_warning = format_partial_warning(&outcome.warnings);
            let content_crc = compute_content_crc(&doc.path, revision.size);
            let (seg_count, vec_count) = match insert_indexed_document(
                &tx,
                &policy,
                dir,
                &doc.path_str,
                &doc.extension,
                &revision,
                content_crc,
                outcome.segments,
                partial_warning.as_deref(),
                None,
                model.as_mut(),
                cancel,
            ) {
                Ok(counts) => counts,
                Err(_) if cancel.load(Ordering::Acquire) => {
                    report.cancelled = true;
                    return Ok(report);
                }
                Err(error) => return Err(error),
            };
            seen_paths.insert(doc.path_str);
            report.documents += 1;
            report.segments += seg_count;
            report.semantic_vectors += vec_count;
        }
    }

    // 严格模式下，任何已支持文件的抽取失败均回滚事务，不发布覆盖旧库。
    if options.strict_fail_fast && report.failed != 0 {
        report.complete = false;
        return Ok(report);
    }

    // 严格模式确认全范围枚举完成后，清理旧文档与过期死信。
    if can_reuse {
        let stale_paths: Vec<String> = {
            let mut stmt = tx.prepare("SELECT path FROM documents")?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            rows.filter_map(std::result::Result::ok)
                .filter(|p| !seen_paths.contains(p))
                .collect()
        };
        for stale in stale_paths {
            delete_document_by_path(&tx, &stale)?;
        }

        let stale_dead: Vec<String> = {
            let mut stmt = tx.prepare("SELECT path FROM dead_letters")?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            rows.filter_map(std::result::Result::ok)
                .filter(|p| !seen_dead_letters.contains(p))
                .collect()
        };
        for dead_path in stale_dead {
            tx.execute("DELETE FROM dead_letters WHERE path = ?1", [&dead_path])?;
        }
    }

    let updated_at = unix_now();
    write_metadata_row(
        &tx,
        &policy.token,
        generation,
        model_fp.as_deref(),
        policy.settings.ocr_enabled,
        EXTRACTOR_VERSION,
        updated_at,
    )?;

    if cancel.load(Ordering::Acquire) {
        report.cancelled = true;
        return Ok(report);
    }
    policy.verify(dir)?;
    tx.commit()?;

    // 尽量做一次非阻塞被动 WAL checkpoint，控制 WAL 文件体积
    let _ = db.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");

    let meta = ContentMeta {
        version: SCHEMA_VERSION,
        generation,
        scope_token: policy.token.clone(),
        model: model_fp,
        db_file: CONTENT_DB_V2.to_owned(),
        updated_at,
        ocr_enabled: policy.settings.ocr_enabled,
        extractor_version: EXTRACTOR_VERSION,
    };
    let outcome = match publish_meta_and_verify(dir, &policy, &meta, cancel) {
        Err(_) if cancel.load(Ordering::Acquire) => {
            report.cancelled = true;
            return Ok(report);
        }
        other => other?,
    };

    report.published = true;
    report.generation = Some(generation);
    report.durable = outcome.is_durable();
    report.durability_warning = outcome.warning().map(str::to_owned);
    report.complete = report.failed == 0;
    Ok(report)
}

pub use ingest::{
    content_db_identity, prune_missing_content, prune_missing_content_step, remove_missing_files,
    retain_unaccounted_hints, upsert_files, upsert_files_durable, DurableIngest,
};

/// 单文件增量写入/更新（支持文件监听实时驱动，单文件隔离容错写入 `dead_letters`）。
pub fn upsert_file(
    dir: &Path,
    executable: &Path,
    file_path: &Path,
    options: &BuildOptions,
    cancel: &AtomicBool,
) -> Result<BuildReport> {
    let policy = Policy::load(dir)?;
    options.worker.validate()?;
    validate_worker_executable(executable, &policy.settings)?;
    ensure!(policy.allows(dir, file_path)?, "文件不在正文授权范围");

    let lock = xs_platform::open_or_create_local_lock(&dir.join(CONTENT_LOCK))?;
    FileExt::try_lock_exclusive(&lock).context("另一个正文索引写入任务正在运行")?;

    let mut report = BuildReport {
        enumerated_files: 1,
        ..BuildReport::default()
    };
    let path_str = file_path
        .to_str()
        .context("文件路径包含无效 UTF-8 字符")?
        .to_owned();
    let extension = file_path
        .extension()
        .and_then(std::ffi::OsStr::to_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    let is_supported = supports_extension(&extension, policy.settings.ocr_enabled);
    let is_unocr_image = !policy.settings.ocr_enabled && extract::is_image(&extension);
    if !is_supported && !is_unocr_image {
        report.unsupported = 1;
        report.complete = true;
        return Ok(report);
    }

    let mut model = if is_supported && policy.settings.semantic_enabled {
        Some(semantic::ModelClient::start(
            &semantic::adjacent_to(executable),
            &options.worker,
            cancel,
        )?)
    } else {
        None
    };
    let model_fp = model.as_ref().map(|m| m.fingerprint().to_owned());

    let db_path = dir.join(CONTENT_DB_V2);
    // 单件与批量增量写入复用同一检查路径，避免每次编辑都扫描整个正文库。
    // 全量重建和明确损坏信号仍走完整检查。
    let mut db = ingest::open_incremental_writer(&db_path)?;
    let existing_meta = existing_metadata(&db)?;
    if let Some(ref meta) = existing_meta {
        let model_matches = if is_supported {
            meta.model == model_fp
        } else {
            // 未支持格式无需启动语义进程，仅校验语义开关是否仍与库一致
            policy.settings.semantic_enabled == meta.model.is_some()
        };
        ensure!(
            model_matches
                && policy.accepts_read_snapshot(meta)
                && meta.extractor_version == EXTRACTOR_VERSION,
            "正文范围、OCR 策略、抽取器版本或语义模型已更改，请先执行完整重建"
        );
    }

    if !is_supported {
        let generation = next_generation(dir, &db)?;
        let updated_at = unix_now();
        let preserved_model = existing_meta.as_ref().and_then(|m| m.model.clone());
        let tx = db.transaction()?;
        delete_document_by_path(&tx, &path_str)?;
        if is_unocr_image {
            record_dead_letter_with_code(
                &tx,
                &path_str,
                "needs_ocr",
                "图片文件需要开启 OCR 识别，正文未收录",
            )?;
        } else {
            record_dead_letter_with_code(
                &tx,
                &path_str,
                "unsupported",
                "格式暂不支持正文提取，仅保留文件名检索",
            )?;
        }
        write_metadata_row(
            &tx,
            &policy.token,
            generation,
            preserved_model.as_deref(),
            policy.settings.ocr_enabled,
            EXTRACTOR_VERSION,
            updated_at,
        )?;
        policy.verify(dir)?;
        tx.commit()?;
        let _ = db.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
        let meta = ContentMeta {
            version: SCHEMA_VERSION,
            generation,
            scope_token: policy.token.clone(),
            model: preserved_model,
            db_file: CONTENT_DB_V2.to_owned(),
            updated_at,
            ocr_enabled: policy.settings.ocr_enabled,
            extractor_version: EXTRACTOR_VERSION,
        };
        let outcome = publish_meta_and_verify(dir, &policy, &meta, cancel)?;
        report.unsupported = 1;
        report.published = true;
        report.generation = Some(generation);
        report.durable = outcome.is_durable();
        report.durability_warning = outcome.warning().map(str::to_owned);
        report.complete = true;
        return Ok(report);
    }

    let current_rev = FileRevision::at_path(file_path)?;
    if let Some((seg_count, vec_count)) =
        check_reusable_document(&db, &path_str, &current_rev, policy.settings.ocr_enabled)?
    {
        // 即使单文件版本未变可复用，仍须确认外侧 content.meta.json 已与权威 DB 元数据同步；
        // 若上次提交后写 meta 失败，必须在此补发并真实核验可读，禁止静默返回 Ok 掩盖发布缺口。
        if let Some(ref db_meta) = existing_meta {
            if !meta_matches_db(dir, db_meta) {
                let meta = content_meta_from_stored(db_meta);
                let outcome = publish_meta_and_verify(dir, &policy, &meta, cancel)?;
                report.published = true;
                report.generation = Some(db_meta.generation);
                report.durable = outcome.is_durable();
                report.durability_warning = outcome.warning().map(str::to_owned);
            } else {
                report.generation = Some(db_meta.generation);
            }
        }
        report.documents = 1;
        report.segments = seg_count;
        report.semantic_vectors = vec_count;
        report.reused_documents = 1;
        report.reused_segments = seg_count;
        report.reused_vectors = vec_count;
        report.complete = true;
        return Ok(report);
    }

    let mut extractor = worker::ExtractClient::start(
        executable,
        &options.worker,
        policy.settings.ocr_enabled,
        cancel,
    )?;
    let generation = next_generation(dir, &db)?;
    let extracted = extract_authorized(
        &policy,
        dir,
        file_path,
        &mut extractor,
        &extension,
        options.worker.timeout_ms,
        cancel,
    );

    // 先在 SQLite 写事务之外完成语义向量预计算，避免持写事务等待 ONNX 推理。
    let precomputed_vecs = match (&extracted, model.as_mut()) {
        (Ok((_, outcome)), Some(model_client)) if !outcome.segments.is_empty() => Some(
            precompute_document_vectors(&policy, dir, &outcome.segments, model_client, cancel)?,
        ),
        _ => None,
    };

    let tx = db.transaction()?;
    match extracted {
        Ok((revision, outcome)) => {
            if FileRevision::at_path(file_path).ok() != Some(revision) {
                let err_msg = "正文提交前文件已更改或无法读取，请重试";
                report.failure(path_str.clone(), err_msg.to_owned());
                record_dead_letter_with_revision(
                    &tx,
                    &path_str,
                    "locked",
                    err_msg,
                    Some(&revision),
                    0,
                )?;
            } else {
                delete_document_by_path(&tx, &path_str)?;
                if outcome.segments.is_empty() {
                    if outcome.needs_ocr {
                        record_dead_letter_with_revision(
                            &tx,
                            &path_str,
                            "needs_ocr",
                            "扫描文档无文字层，需要开启 OCR 识别",
                            Some(&revision),
                            0,
                        )?;
                    } else {
                        record_dead_letter_with_revision(
                            &tx,
                            &path_str,
                            "empty_text",
                            "未取得可检索正文，文件可能为空或仅包含非文字内容",
                            Some(&revision),
                            0,
                        )?;
                    }
                } else {
                    delete_dead_letter_by_path(&tx, &path_str)?;
                    let partial_warning = format_partial_warning(&outcome.warnings);
                    let content_crc = compute_content_crc(file_path, revision.size);
                    let (seg_count, vec_count) = insert_indexed_document(
                        &tx,
                        &policy,
                        dir,
                        &path_str,
                        &extension,
                        &revision,
                        content_crc,
                        outcome.segments,
                        partial_warning.as_deref(),
                        precomputed_vecs.as_deref(),
                        None,
                        cancel,
                    )?;
                    report.documents = 1;
                    report.segments = seg_count;
                    report.semantic_vectors = vec_count;
                }
            }
        }
        Err(_) if cancel.load(Ordering::Acquire) => {
            report.cancelled = true;
            return Ok(report);
        }
        Err(error) => {
            let err_msg = error.to_string();
            let reason_code = classify_failure_reason(&err_msg);
            report.failure(path_str.clone(), err_msg.clone());
            record_dead_letter_with_revision(
                &tx,
                &path_str,
                reason_code,
                &err_msg,
                FileRevision::at_path(file_path).ok().as_ref(),
                0,
            )?;
            // 瞬态占用/权限临时不可读或模型不可用时保留旧有效正文文档，避免丢失已有检索结果。
            if !matches!(reason_code, "locked" | "timeout" | "ocr_model_unavailable") {
                delete_document_by_path(&tx, &path_str)?;
            }
        }
    }

    let updated_at = unix_now();
    write_metadata_row(
        &tx,
        &policy.token,
        generation,
        model_fp.as_deref(),
        policy.settings.ocr_enabled,
        EXTRACTOR_VERSION,
        updated_at,
    )?;
    policy.verify(dir)?;
    tx.commit()?;
    let _ = db.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");

    let meta = ContentMeta {
        version: SCHEMA_VERSION,
        generation,
        scope_token: policy.token.clone(),
        model: model_fp,
        db_file: CONTENT_DB_V2.to_owned(),
        updated_at,
        ocr_enabled: policy.settings.ocr_enabled,
        extractor_version: EXTRACTOR_VERSION,
    };
    let outcome = publish_meta_and_verify(dir, &policy, &meta, cancel)?;
    report.published = true;
    report.generation = Some(generation);
    report.durable = outcome.is_durable();
    report.durability_warning = outcome.warning().map(str::to_owned);
    report.complete = report.failed == 0;
    Ok(report)
}

/// 从正文索引中增量移除单个文档并递交代次（文件被删除或移出范围时调用）。
pub fn remove_file(dir: &Path, file_path: &Path) -> Result<bool> {
    let policy = Policy::load(dir)?;
    let lock = xs_platform::open_or_create_local_lock(&dir.join(CONTENT_LOCK))?;
    FileExt::try_lock_exclusive(&lock).context("另一个正文索引写入任务正在运行")?;

    let db_path = dir.join(CONTENT_DB_V2);
    if !db_path.exists() {
        return Ok(false);
    }
    let path_str = file_path.to_str().context("文件路径包含无效 UTF-8 字符")?;

    let mut db = open_wal_rw(&db_path)?;
    let existing = existing_metadata(&db)?;
    let tx = db.transaction()?;
    let removed = delete_document_by_path(&tx, path_str)?;
    let dead_removed = delete_dead_letter_by_path(&tx, path_str)?;

    if !removed && !dead_removed {
        drop(tx);
        if let Some(ref db_meta) = existing {
            if policy.accepts_read_snapshot(db_meta)
                && db_meta.extractor_version == EXTRACTOR_VERSION
                && !meta_matches_db(dir, db_meta)
            {
                let cancel = AtomicBool::new(false);
                let meta = content_meta_from_stored(db_meta);
                publish_meta_and_verify(dir, &policy, &meta, &cancel)?;
            }
        }
        return Ok(false);
    }

    let generation = next_generation(dir, &tx)?;
    let model_fp = existing.as_ref().and_then(|m| m.model.clone());
    let ocr_enabled = existing
        .as_ref()
        .map_or(policy.settings.ocr_enabled, |m| m.ocr_enabled);
    let extractor_version = existing
        .as_ref()
        .map_or(EXTRACTOR_VERSION, |m| m.extractor_version);
    let updated_at = unix_now();
    write_metadata_row(
        &tx,
        &policy.token,
        generation,
        model_fp.as_deref(),
        ocr_enabled,
        extractor_version,
        updated_at,
    )?;
    policy.verify(dir)?;
    tx.commit()?;
    let _ = db.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");

    let meta = ContentMeta {
        version: SCHEMA_VERSION,
        generation,
        scope_token: policy.token.clone(),
        model: model_fp,
        db_file: CONTENT_DB_V2.to_owned(),
        updated_at,
        ocr_enabled,
        extractor_version,
    };
    let cancel = AtomicBool::new(false);
    publish_meta_and_verify(dir, &policy, &meta, &cancel)?;
    Ok(removed || dead_removed)
}

/// 判定错误信息是否属于 `content.meta.json` 发布待补发错误。
pub fn is_meta_publish_error(err: &str) -> bool {
    err.contains(META_PUBLISH_PENDING_MARKER)
}

/// 只读比对 `content_v2.db` 权威 `metadata` 表与 `content.meta.json` 是否需要补发同步。
///
/// 当 `content_v2.db` 存在且含元数据行，但 `content.meta.json` 缺失、不可读、损坏或
/// `generation`/`scope_token`/`model`/`ocr_enabled`/`extractor_version` 任一不一致时返回 `Ok(true)`。
pub fn content_meta_needs_sync(dir: &Path) -> Result<bool> {
    let db_path = dir.join(CONTENT_DB_V2);
    if !db_path.exists() {
        return Ok(false);
    }
    xs_platform::validate_local_path(&db_path, false)?;
    let db = open_wal_ro(&db_path)?;
    let Some(db_meta) = existing_metadata(&db)? else {
        return Ok(false);
    };
    Ok(!meta_matches_db(dir, &db_meta))
}

/// 持有 `content.lock` 将 `content_v2.db` 已提交的权威代次补发至 `content.meta.json` 并通过真实只读连接核验。
///
/// - 若数据库不存在或为空，返回 `Ok(None)`；
/// - 若补发或核验成功，返回 `Ok(Some(generation))`；
/// - 若 `content.meta.json` 仍被占用无法替换，返回携带 `META_PUBLISH_PENDING` 标记的错误。
pub fn ensure_meta_published(dir: &Path, cancel: &AtomicBool) -> Result<Option<u64>> {
    ensure!(!cancel.load(Ordering::Acquire), "正文元数据补发已取消");
    let policy = Policy::load(dir)?;
    let lock = xs_platform::open_or_create_local_lock(&dir.join(CONTENT_LOCK))?;
    FileExt::try_lock_exclusive(&lock).context("另一个正文索引写入任务正在运行")?;

    let db_path = dir.join(CONTENT_DB_V2);
    if !db_path.exists() {
        return Ok(None);
    }
    xs_platform::validate_local_path(&db_path, false)?;
    let db = open_wal_ro(&db_path)?;
    let Some(db_meta) = existing_metadata(&db)? else {
        return Ok(None);
    };
    ensure!(
        policy.accepts_read_snapshot(&db_meta) && db_meta.extractor_version == EXTRACTOR_VERSION,
        "正文范围、OCR 策略或抽取器版本已更改，请先执行完整重建"
    );

    if !meta_matches_db(dir, &db_meta) {
        let meta = content_meta_from_stored(&db_meta);
        publish_meta_and_verify(dir, &policy, &meta, cancel)?;
    } else {
        verify_reader_readable(dir, db_meta.generation)?;
    }
    Ok(Some(db_meta.generation))
}

/// 仅供名称任务补查短会话中已写入正文、尚未发布名称的文档。调用方必须重新核对范围和文件身份。
pub fn recent_name_hints(dir: &Path) -> Result<Vec<PathBuf>> {
    let Some(db) = open_query_conn_if_exists(dir)? else {
        return Ok(Vec::new());
    };
    // 分别从修改时间索引和行号尾部取样，历史批量导入不能挤掉用户刚保存的文件。
    let mut stmt = db.prepare(
        "SELECT path FROM (SELECT path FROM documents ORDER BY modified_secs DESC, id DESC LIMIT 256)
         UNION ALL SELECT path FROM (SELECT path FROM documents ORDER BY id DESC LIMIT 256)"
    )?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(0).map(PathBuf::from))?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// 从 `content_v2.db` 的已索引文档路径提取全深度去重父目录列表（无深度与数量截断上限）。
pub fn list_indexed_directories(dir: &Path) -> Result<Vec<String>> {
    let Some(db) = open_query_conn_if_exists(dir)? else {
        return Ok(Vec::new());
    };
    let mut stmt = db.prepare("SELECT path FROM documents")?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
    let mut unique: BTreeMap<String, String> = BTreeMap::new();
    for row in rows {
        let doc_path = row?;
        let mut cursor = Path::new(&doc_path).parent();
        while let Some(parent) = cursor {
            let Some(parent_str) = parent.to_str() else {
                break;
            };
            let trimmed = parent_str.trim();
            if trimmed.is_empty() {
                break;
            }
            let key = directory_dedup_key(trimmed);
            // 首次遇见时已登记全部祖先，同一目录里的其余文件无需逐层重复分配字符串。
            if let std::collections::btree_map::Entry::Vacant(entry) = unique.entry(key) {
                entry.insert(trimmed.to_owned());
            } else {
                break;
            }
            let next = parent.parent();
            if next == Some(parent) {
                break;
            }
            cursor = next;
        }
    }
    Ok(unique.into_values().collect())
}

fn directory_dedup_key(raw: &str) -> String {
    let mut s = raw.replace('\\', "/");
    while s.len() > 1 && s.ends_with('/') {
        let b = s.as_bytes();
        let is_drive_root =
            b.len() == 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'/';
        if is_drive_root || s == "//" {
            break;
        }
        s.pop();
    }
    #[cfg(windows)]
    {
        s.to_lowercase()
    }
    #[cfg(not(windows))]
    {
        s
    }
}

/// 汇总当前正文索引快照的代次、已收录/部分收录文档数以及按原因分类的死信计数（单 SQLite WAL 快照一致读取）。
pub fn content_status_summary(dir: &Path) -> Result<Option<ContentStatusSummary>> {
    let db_path = dir.join(CONTENT_DB_V2);
    if !db_path.exists() {
        return Ok(None);
    }
    let policy = Policy::load(dir)?;
    let loaded = open_reader_db(dir, &AtomicBool::new(false))?;
    let db = &loaded.connection;

    // 在单一只读事务中读取同一 SQLite WAL MVCC 快照，避免并发写入造成跨表计数撕裂
    db.execute_batch("BEGIN DEFERRED;")?;
    let snapshot_result = (|| -> Result<ContentStatusSummary> {
        let db_meta = existing_metadata(db)?.context("正文库缺少元数据记录，请重建")?;
        ensure!(
            policy.accepts_read_snapshot(&db_meta)
                && db_meta.extractor_version == EXTRACTOR_VERSION,
            "正文授权或抽取策略已更改，请重新读取状态"
        );
        // 旧版库可能有大量源码。利用已有扩展名索引按当前办公范围统计，避免夸大覆盖量。
        let mut types = extract::OFFICE.to_vec();
        types.extend_from_slice(extract::CONTAINERS);
        if policy.settings.ocr_enabled {
            types.extend_from_slice(extract::SCANS);
        }
        let ext_sql = types.join("','");
        let documents: i64 = db.query_row(
            &format!("SELECT COUNT(*) FROM documents WHERE ext IN ('{ext_sql}')"),
            [],
            |r| r.get(0),
        )?;
        let partial_documents: i64 = if table_has_column(db, "documents", "partial_warning")? {
            db.query_row(
                &format!("SELECT COUNT(*) FROM documents WHERE partial_warning IS NOT NULL AND partial_warning != '' AND ext IN ('{ext_sql}')"),
                [],
                |r| r.get(0),
            )?
        } else {
            0
        };

        let updated_at = if db_meta.updated_at > 0 {
            db_meta.updated_at
        } else {
            loaded.updated_at
        };
        let meta_publish_pending = !meta_matches_db(dir, &db_meta);

        let (model_health, model_degraded_reason) = probe_model_health(
            policy.settings.ocr_enabled,
            policy.settings.semantic_enabled,
        );
        let mut summary = ContentStatusSummary {
            generation: db_meta.generation,
            updated_at,
            scope_token: db_meta.scope,
            ocr_enabled: db_meta.ocr_enabled,
            extractor_version: db_meta.extractor_version,
            meta_publish_pending,
            documents: documents.max(0) as usize,
            partial_documents: partial_documents.max(0) as usize,
            model_health,
            model_degraded_reason,
            ..ContentStatusSummary::default()
        };

        let mut stmt = db.prepare(
            "SELECT reason_code,path FROM dead_letters WHERE reason_code != 'unsupported'",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        for row in rows {
            let (code, path) = row?;
            if !supports_extension(
                Path::new(&path)
                    .extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or_default(),
                policy.settings.ocr_enabled,
            ) {
                continue;
            }
            let count = 1;
            summary.dead_letters_total += count;
            match code.as_str() {
                "encrypted" => summary.encrypted_count += count,
                "needs_ocr" => summary.needs_ocr_count += count,
                "corrupted" => summary.corrupt_count += count,
                "unsupported" => {
                    summary.unsupported_count += count;
                    summary.unsupported_files += count;
                }
                "locked" => summary.locked_count += count,
                "empty_text" => summary.empty_text_count += count,
                _ => summary.other_failed_count += count,
            }
        }
        Ok(summary)
    })();
    let _ = db.execute_batch("COMMIT;");
    policy.verify(dir)?;
    Ok(Some(snapshot_result?))
}

/// 列出索引死信表中的损坏/加密/超限隔离文件。
pub fn list_dead_letters(dir: &Path) -> Result<Vec<DeadLetter>> {
    let Some(db) = open_query_conn_if_exists(dir)? else {
        return Ok(Vec::new());
    };
    let mut stmt = db.prepare(
        "SELECT path, reason_code, error, failed_at
         FROM dead_letters
         ORDER BY failed_at DESC, path ASC",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok(DeadLetter {
            path: row.get(0)?,
            reason_code: row.get(1)?,
            error: row.get(2)?,
            failed_at: row.get::<_, i64>(3)?.max(0) as u64,
        })
    })?;
    let mut result = Vec::new();
    let ocr = Policy::load(dir)?.settings.ocr_enabled;
    for item in rows {
        let item = item?;
        if supports_extension(
            Path::new(&item.path)
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or_default(),
            ocr,
        ) {
            result.push(item);
        }
    }
    Ok(result)
}

/// 选择旧版工作簿抽取上限留下的失败路径，供后台分批重试。
/// 不重置正文代次或扫描其他格式。使用轻量只读维护连接，避免周期触发 `PRAGMA quick_check(1)`。
pub fn workbook_upgrade_paths(dir: &Path, limit: usize) -> Result<Vec<PathBuf>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let policy = Policy::load(dir)?;
    let Some(db) = open_maintenance_db(dir, &policy)? else {
        return Ok(Vec::new());
    };
    let has_retry_after = table_has_column(&db, "dead_letters", "retry_after")?;
    let retry_filter = if has_retry_after {
        "AND COALESCE(retry_after, 0) <= unixepoch()"
    } else {
        ""
    };
    let sql = format!(
        "SELECT path FROM dead_letters
         WHERE reason_code = 'oversized'
           AND (error LIKE '%工作表单元格数超出抽取预算%'
                OR error LIKE '%文档正文超出抽取预算%')
           AND (lower(substr(path, -5)) IN ('.xlsx', '.xlsb', '.xlsm')
                OR lower(substr(path, -4)) IN ('.xls', '.ods')
                OR lower(substr(path, -3)) = '.et')
           {retry_filter}
         ORDER BY failed_at, path LIMIT ?1"
    );
    let mut stmt = db.prepare(&sql)?;
    let paths = stmt.query_map([limit.min(256) as i64], |row| {
        row.get::<_, String>(0).map(PathBuf::from)
    })?;
    Ok(paths.collect::<rusqlite::Result<_>>()?)
}

/// 只读正文库，挑出从未处理过的办公路径。筛选阶段不触碰原件，真正入库仍由监听器重新验证范围和卷身份。
pub fn retain_missing_office_paths(dir: &Path, paths: &mut Vec<PathBuf>) -> Result<()> {
    if paths.is_empty() {
        return Ok(());
    }
    let policy = Policy::load(dir)?;
    let Some(db) = open_maintenance_db(dir, &policy)? else {
        paths.clear();
        return Ok(());
    };
    let mut stmt = db.prepare(
        "SELECT NOT EXISTS(SELECT 1 FROM documents WHERE path=?1 COLLATE NOCASE)
            AND NOT EXISTS(SELECT 1 FROM dead_letters WHERE path=?1 COLLATE NOCASE)",
    )?;
    paths.retain(|p| {
        p.to_str().is_some_and(|path| {
            stmt.query_row([path], |r| r.get::<_, bool>(0))
                .unwrap_or(false)
        })
    });
    Ok(())
}

/// 仅重试旧版本在格式分派前拒绝的文件。真正的损坏、加密、解析错误不在此处反复入队。
pub fn newly_supported_office_paths(dir: &Path, limit: usize) -> Result<Vec<PathBuf>> {
    newly_supported_office_paths_after(dir, limit, None)
}

/// 按路径键逐页读取旧拒绝记录。即使前一页包含离线或者暂时进不去的文件，
/// 后面的模板也能获得一次重试机会，且无需重复装载全部历史死信。
pub fn newly_supported_office_paths_after(
    dir: &Path,
    limit: usize,
    after: Option<&Path>,
) -> Result<Vec<PathBuf>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let policy = Policy::load(dir)?;
    let Some(db) = open_maintenance_db(dir, &policy)? else {
        return Ok(Vec::new());
    };
    let formats = extract::OFFICE.join("','");
    let mut stmt = db.prepare(&format!(
        "SELECT path FROM dead_letters WHERE reason_code='unsupported'
         AND path > ?1
         AND error='格式暂不支持正文提取，仅保留文件名检索'
         AND COALESCE(retry_after,0)<=unixepoch()
         AND (lower(substr(path,-4,1))='.' AND lower(substr(path,-3)) IN ('{formats}')
           OR substr(path,-5,1)='.' AND lower(substr(path,-4)) IN ('{formats}')
           OR substr(path,-3,1)='.' AND lower(substr(path,-2)) IN ('{formats}'))
         ORDER BY path LIMIT ?2"
    ))?;
    let rows = stmt.query_map(
        params![
            after.and_then(Path::to_str).unwrap_or_default(),
            limit.min(512) as i64
        ],
        |r| r.get::<_, String>(0).map(PathBuf::from),
    )?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// 旧库中已收录的幻灯片可能缺少备注，按扩展名索引小批升级，不重建全库。
pub fn presentation_upgrade_paths(dir: &Path, limit: usize) -> Result<Vec<PathBuf>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let policy = Policy::load(dir)?;
    let Some(db) = open_maintenance_db(dir, &policy)? else {
        return Ok(Vec::new());
    };
    let mut stmt = db.prepare(
        "SELECT d.path FROM documents d LEFT JOIN dead_letters f ON f.path=d.path
         WHERE d.ext IN ('pptx','pptm','ppsx','ppsm','potx','potm','dps','dpt')
         AND d.text_revision < 4 AND COALESCE(f.retry_after,0) <= unixepoch()
         ORDER BY d.modified_secs DESC,d.id LIMIT ?1",
    )?;
    let rows = stmt.query_map([limit.min(64) as i64], |r| {
        r.get::<_, String>(0).map(PathBuf::from)
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn presentation_notes(ext: &str) -> bool {
    matches!(
        ext,
        "pptx" | "pptm" | "ppsx" | "ppsm" | "potx" | "potm" | "dps" | "dpt"
    )
}

/// 从部分收录索引中挑选旧版截断的独立文本，不把归档内部告警当作外层文件升级。
pub fn long_text_upgrade_paths(dir: &Path, limit: usize) -> Result<Vec<PathBuf>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let policy = Policy::load(dir)?;
    let Some(db) = open_maintenance_db(dir, &policy)? else {
        return Ok(Vec::new());
    };
    let mut stmt = db.prepare(
        "SELECT d.path, d.ext FROM documents d LEFT JOIN dead_letters f ON f.path=d.path
         WHERE d.partial_warning IS NOT NULL AND d.partial_warning != ''
           AND d.ext='txt' AND instr(d.partial_warning,'纯文本超过 4 MiB')>0
           AND COALESCE(f.retry_after,0) <= unixepoch()
         ORDER BY d.id",
    )?;
    let mut rows = stmt.query([])?;
    let mut paths = Vec::new();
    while let Some(row) = rows.next()? {
        if extract::is_plain_text_or_code(&row.get::<_, String>(1)?) {
            paths.push(PathBuf::from(row.get::<_, String>(0)?));
            if paths.len() >= limit.min(16) {
                break;
            }
        }
    }
    Ok(paths)
}

/// 已启用 OCR 的旧文档与待识别记录自动回填。
/// 严格按业务优先级排序：扫描 PDF/OFD (0) > 混合 PDF/OFD (1) > 用户常规图片 (2) > 归档/邮件 (3) > 缓存/网页小资源 (4)，
/// 并跳过仍处于指数退避期（`retry_after > unixepoch()`）的失败项，避免队头死循环。
pub fn ocr_upgrade_paths(dir: &Path, limit: usize) -> Result<Vec<PathBuf>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let policy = Policy::load(dir)?;
    if !policy.settings.ocr_enabled {
        return Ok(Vec::new());
    }
    let Some(db) = open_maintenance_db(dir, &policy)? else {
        return Ok(Vec::new());
    };
    let has_retry_after = table_has_column(&db, "dead_letters", "retry_after")?;
    let dl_retry_cond = if has_retry_after {
        "AND COALESCE(retry_after, 0) <= unixepoch()"
    } else {
        ""
    };
    let join_retry_cond = if has_retry_after {
        "AND (f.retry_after IS NULL OR f.retry_after <= unixepoch())"
    } else {
        ""
    };
    let cache_pred_dl = "(lower(path) LIKE '%\\cache\\%' OR lower(path) LIKE '%/cache/%'
        OR lower(path) LIKE '%\\thumbnails\\%' OR lower(path) LIKE '%/thumbnails/%'
        OR lower(path) LIKE '%\\icons\\%' OR lower(path) LIKE '%/icons/%'
        OR lower(path) LIKE '%\\node_modules\\%' OR lower(path) LIKE '%/node_modules/%'
        OR lower(path) LIKE '%\\appdata\\%' OR lower(path) LIKE '%\\temp\\%' OR lower(path) LIKE '%\\tmp\\%')";
    let cache_pred_doc = "(lower(d.path) LIKE '%\\cache\\%' OR lower(d.path) LIKE '%/cache/%'
        OR lower(d.path) LIKE '%\\thumbnails\\%' OR lower(d.path) LIKE '%/thumbnails/%'
        OR lower(d.path) LIKE '%\\icons\\%' OR lower(d.path) LIKE '%/icons/%'
        OR lower(d.path) LIKE '%\\node_modules\\%' OR lower(d.path) LIKE '%/node_modules/%'
        OR lower(d.path) LIKE '%\\appdata\\%' OR lower(d.path) LIKE '%\\temp\\%' OR lower(d.path) LIKE '%\\tmp\\%')";
    let sql = format!(
        "WITH candidates AS (
             SELECT path,
                 CASE
                     WHEN {cache_pred_dl} THEN 4
                     WHEN lower(substr(path, -4)) IN ('.pdf', '.ofd') THEN 0
                     WHEN lower(substr(path, -4)) IN ('.zip', '.tar', '.tgz', '.bz2', '.rar', '.zst', '.cab', '.iso', '.eml', '.mht')
                          OR lower(substr(path, -3)) IN ('.7z', '.gz', '.xz')
                          OR lower(substr(path, -6)) = '.mhtml' THEN 3
                     ELSE 1
                 END AS priority,
                 failed_at AS age
             FROM dead_letters
             WHERE (reason_code IN ('needs_ocr', 'ocr_model_unavailable')
                 OR (reason_code='empty_text' AND error NOT LIKE '%四向识别%'
                    AND (lower(substr(path,-4)) IN ('.pdf','.ofd','.png','.jpg','.tif')
                      OR lower(substr(path,-5)) IN ('.jpeg','.tiff','.webp'))))
               {dl_retry_cond}
             UNION ALL
             SELECT d.path,
                 CASE
                     WHEN f.path IS NOT NULL THEN 6
                     WHEN {cache_pred_doc} THEN 5
                     WHEN d.ext IN ('pdf', 'ofd') THEN 2
                     ELSE 3
                 END AS priority,
                 COALESCE(f.failed_at, d.updated_at) AS age
             FROM documents d LEFT JOIN dead_letters f ON f.path = d.path
             WHERE (d.text_revision < 2 OR (d.text_revision=2 AND d.ext IN
                 ('pdf','ofd','png','jpg','jpeg','tif','tiff','webp'))) AND d.ext IN
               ('pdf','ofd','png','jpg','jpeg','tif','tiff','bmp','webp',
                'zip','tar','gz','tgz','bz2','xz','7z','rar','zst','cab','iso','eml','mht','mhtml')
               AND (f.reason_code IS NULL OR f.reason_code NOT IN ('needs_ocr', 'ocr_model_unavailable'))
               {join_retry_cond}
         ) SELECT path FROM candidates ORDER BY priority ASC, age ASC, path ASC LIMIT ?1"
    );
    let mut stmt = db.prepare(&sql)?;
    let paths = stmt.query_map([limit.min(256) as i64], |r| {
        r.get::<_, String>(0).map(PathBuf::from)
    })?;
    Ok(paths.collect::<rusqlite::Result<_>>()?)
}

/// 批量读取多条缺失路径下已登记的正文及失败子项（单次策略加载 + 单次只读连接），
/// 彻底消除监听批次中对每条缺失临时文件重复开库的风暴。
pub fn indexed_content_children_batch(
    dir: &Path,
    paths: &[PathBuf],
    per_path_limit: usize,
    total_limit: usize,
) -> Result<Vec<(PathBuf, Vec<PathBuf>, bool)>> {
    if paths.is_empty() || per_path_limit == 0 || total_limit == 0 {
        return Ok(Vec::new());
    }
    let policy = Policy::load(dir)?;
    let Some(db) = open_maintenance_db(dir, &policy)? else {
        return Ok(paths
            .iter()
            .cloned()
            .map(|p| (p, Vec::new(), false))
            .collect());
    };
    let mut results = Vec::with_capacity(paths.len());
    let mut remaining_total = total_limit;
    for raw in paths {
        if remaining_total == 0 {
            results.push((raw.clone(), Vec::new(), true));
            continue;
        }
        if xs_platform::local_path_within(raw, raw).is_err() {
            results.push((raw.clone(), Vec::new(), false));
            continue;
        }
        let folder: PathBuf = raw.components().collect();
        let ask = per_path_limit.min(remaining_total).saturating_add(1);
        let mut children = content_children_from_db(&db, &folder, ask)?;
        let cap = per_path_limit.min(remaining_total);
        let truncated = children.len() > cap;
        if truncated {
            children.truncate(cap);
        }
        remaining_total = remaining_total.saturating_sub(children.len());
        results.push((raw.clone(), children, truncated));
    }
    Ok(results)
}

/// 读取旧目录名称下已登记的正文及失败子项。目录可以已被移动或删除。
/// 找到路径后由监听器复核卷标识与文件是否确实消失。
pub fn indexed_content_children(dir: &Path, folder: &Path, limit: usize) -> Result<Vec<PathBuf>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let policy = Policy::load(dir)?;
    let Some(db) = open_maintenance_db(dir, &policy)? else {
        return Ok(Vec::new());
    };
    xs_platform::local_path_within(folder, folder)?;
    let folder: PathBuf = folder.components().collect();
    content_children_from_db(&db, &folder, limit)
}

fn content_children_from_db(db: &Connection, folder: &Path, limit: usize) -> Result<Vec<PathBuf>> {
    let separator = std::path::MAIN_SEPARATOR;
    let folder_str = folder.to_str().context("目录路径编码无效")?;
    let trimmed = folder_str.trim_end_matches(separator);
    let cap = limit.min(4096);
    if cfg!(windows) {
        // SQLite 的 COLLATE NOCASE 覆盖全部 ASCII 大小写、中文、% / _ / ! / . 等常规路径。
        // 仅当目录含非 ASCII 大小写变体字母（如西里尔/带重音拉丁）时回退前缀 + 原生路径核对。
        let cased_non_ascii = trimmed.char_indices().find_map(|(offset, c)| {
            (!c.is_ascii() && c.to_lowercase().ne(c.to_uppercase())).then_some(offset)
        });
        if cased_non_ascii.is_none() {
            // ASCII 中 '\' (0x5C) 的紧邻后继字符是 ']' (0x5D)，且两者不受 COLLATE NOCASE 影响；
            // 使用左右分支各自 LIMIT 再 UNION，走 idx_*_path_nocase 覆盖索引范围扫描且避免全表物化排序。
            let lower = format!("{trimmed}\\");
            let upper = format!("{trimmed}]");
            let mut stmt = db.prepare_cached(
                "SELECT path FROM (
                     SELECT path FROM documents
                     WHERE path COLLATE NOCASE >= ?1 AND path COLLATE NOCASE < ?2
                     ORDER BY path COLLATE NOCASE LIMIT ?3
                 )
                 UNION
                 SELECT path FROM (
                     SELECT path FROM dead_letters
                     WHERE path COLLATE NOCASE >= ?1 AND path COLLATE NOCASE < ?2
                     ORDER BY path COLLATE NOCASE LIMIT ?3
                 )
                 ORDER BY path LIMIT ?3",
            )?;
            let rows = stmt.query_map(params![lower, upper, cap as i64], |row| {
                row.get::<_, String>(0).map(PathBuf::from)
            })?;
            return Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?);
        }
        let base = &trimmed[..cased_non_ascii.unwrap()];
        let mut pattern = String::with_capacity(base.len() + 2);
        for c in base.chars() {
            if matches!(c, '%' | '_' | '!') {
                pattern.push('!');
            }
            pattern.push(c);
        }
        pattern.push('%');
        let mut stmt = db.prepare_cached(
            "SELECT path FROM documents WHERE path LIKE ?1 ESCAPE '!'
             UNION SELECT path FROM dead_letters WHERE path LIKE ?1 ESCAPE '!'
             ORDER BY path",
        )?;
        let mut rows = stmt.query([pattern])?;
        let mut paths = Vec::new();
        while let Some(row) = rows.next()? {
            let path = PathBuf::from(row.get::<_, String>(0)?);
            if path.components().count() > folder.components().count()
                && xs_platform::local_path_within(&path, folder).unwrap_or(false)
            {
                paths.push(path);
                if paths.len() == cap {
                    break;
                }
            }
        }
        Ok(paths)
    } else {
        // Unix 的斜杠（0x2f）与其后继字符给出路径唯一键的前缀区间。
        let lower = format!("{trimmed}/");
        let upper = format!("{trimmed}0");
        let mut stmt = db.prepare_cached(
            "SELECT path FROM (
                 SELECT path FROM documents WHERE path >= ?1 AND path < ?2 ORDER BY path LIMIT ?3
             )
             UNION
             SELECT path FROM (
                 SELECT path FROM dead_letters WHERE path >= ?1 AND path < ?2 ORDER BY path LIMIT ?3
             )
             ORDER BY path LIMIT ?3",
        )?;
        let rows = stmt.query_map(params![lower, upper, cap as i64], |row| {
            row.get::<_, String>(0).map(PathBuf::from)
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }
}

/// 维护任务只取路径线索。现有授权未变且仅开启 OCR 时，允许读取待升级的旧快照。
fn open_maintenance_db(dir: &Path, policy: &Policy) -> Result<Option<Connection>> {
    let db_path = dir.join(CONTENT_DB_V2);
    if !db_path.exists() || !policy.settings.content_enabled {
        return Ok(None);
    }
    xs_platform::validate_local_path(&db_path, false)?;
    let db = open_wal_ro(&db_path)?;
    db.busy_timeout(Duration::from_millis(150))?;
    let Some(snapshot) = existing_metadata(&db)? else {
        return Ok(None);
    };
    if snapshot.extractor_version != EXTRACTOR_VERSION || !policy.accepts_read_snapshot(&snapshot) {
        return Ok(None);
    }
    Ok(Some(db))
}

/// 统计已索引政务公文的多维分面计数（发文机关、年度、密级、紧急程度）。
pub fn list_gov_facets(dir: &Path) -> Result<GovFacets> {
    let Some(db) = open_query_conn_if_exists(dir)? else {
        return Ok(GovFacets::default());
    };
    let logical = archive_members::logical_documents(&db)?;
    // 分面和计数共用同一只读快照。避免回填批次之间呈现互相矛盾的数字。
    db.execute_batch("BEGIN DEFERRED")?;
    let total_documents: i64 =
        db.query_row(&format!("SELECT COUNT(*) FROM ({logical})"), [], |r| {
            r.get(0)
        })?;
    let issuers = query_facet(
        &db,
        &format!(
            "SELECT issuer, COUNT(*) FROM ({logical}) WHERE issuer IS NOT NULL AND issuer != ''
             GROUP BY issuer ORDER BY COUNT(*) DESC, issuer ASC LIMIT 100",
        ),
    )?;
    let years = query_facet(
        &db,
        &format!(
            "SELECT substr(doc_date, 1, 4) AS yr, COUNT(*) FROM ({logical})
             WHERE doc_date IS NOT NULL AND length(doc_date) >= 4
             GROUP BY yr ORDER BY yr DESC",
        ),
    )?;
    let sensitivities = query_facet(
        &db,
        &format!(
            "SELECT sensitivity, COUNT(*) FROM ({logical}) WHERE sensitivity IS NOT NULL
             GROUP BY sensitivity ORDER BY COUNT(*) DESC, sensitivity ASC",
        ),
    )?;
    let urgencies = query_facet(
        &db,
        &format!(
            "SELECT urgency, COUNT(*) FROM ({logical}) WHERE urgency IS NOT NULL AND urgency != ''
             GROUP BY urgency ORDER BY COUNT(*) DESC, urgency ASC",
        ),
    )?;
    db.execute_batch("ROLLBACK")?;

    Ok(GovFacets {
        total_documents: total_documents.max(0) as usize,
        issuers,
        years,
        sensitivities,
        urgencies,
    })
}

fn query_facet(db: &Connection, sql: &str) -> Result<Vec<FacetCount>> {
    let mut stmt = db.prepare(sql)?;
    let rows = stmt.query_map([], |row| {
        Ok(FacetCount {
            value: row.get(0)?,
            count: row.get::<_, i64>(1)?.max(0) as usize,
        })
    })?;
    let mut out = Vec::new();
    for item in rows {
        out.push(item?);
    }
    Ok(out)
}

/// 导出涉密红线自查清单（按密级从高到低排序：`top_secret > confidential > secret > internal`）。
pub fn list_sensitive_documents(dir: &Path) -> Result<Vec<SensitiveRecord>> {
    let Some(db) = open_query_conn_if_exists(dir)? else {
        return Ok(Vec::new());
    };
    let policy = Policy::load(dir)?;
    let logical = archive_members::logical_documents(&db)?;
    let mut stmt = db.prepare(&format!(
        "SELECT path, revision, location, title, doc_no, issuer, doc_date, sensitivity, sensitivity_evidence
         FROM ({logical}) WHERE sensitivity != 'none' ORDER BY path ASC"
    ))?;
    let mut records = Vec::new();
    let mut validated = BTreeMap::new();
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let path: String = row.get(0)?;
        let stored: String = row.get(1)?;
        if !validate_logical_source(dir, &policy, &mut validated, &path, &stored)? {
            continue;
        }
        let sens_str: String = row.get(7)?;
        records.push(SensitiveRecord {
            path,
            location: archive_members::optional_location(row.get(2)?)?,
            title: row.get(3)?,
            doc_no: row.get(4)?,
            issuer: row.get(5)?,
            doc_date: row.get(6)?,
            sensitivity: SensitivityLevel::from_db(&sens_str),
            evidence: row.get(8)?,
        });
    }
    policy.verify(dir)?;
    records.sort_by(|a, b| {
        b.sensitivity
            .severity()
            .cmp(&a.sensitivity.severity())
            .then_with(|| a.path.cmp(&b.path))
    });
    Ok(records)
}

/// 基于 64 位 SimHash 汉明距离聚合与 `path` 高度相似的“公文版本家族”。
pub fn find_similar_versions(
    dir: &Path,
    path: &str,
    max_distance: u32,
) -> Result<Vec<SimilarVersion>> {
    find_similar_versions_at(dir, path, None, max_distance)
}

/// 以普通文档或具体归档成员为基准进行版本比较。
pub fn find_similar_versions_at(
    dir: &Path,
    path: &str,
    location: Option<&Location>,
    max_distance: u32,
) -> Result<Vec<SimilarVersion>> {
    let db = open_query_conn_if_exists(dir)?.context("正文索引尚未建立")?;
    let policy = Policy::load(dir)?;
    db.execute_batch("BEGIN DEFERRED")?;
    let source = archive_members::logical_id(&db, path, location)?;
    let logical = archive_members::logical_documents(&db)?;
    let (target_hash, revision): (i64, String) = db
        .query_row(
            &format!("SELECT simhash, revision FROM ({logical}) WHERE logical_id = ?1"),
            [source],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?
        .context("文档元数据尚未收录或正在自动回填")?;
    let mut validated = BTreeMap::new();
    ensure!(
        validate_logical_source(dir, &policy, &mut validated, path, &revision)?,
        "基准文件已更新、不可访问或失去授权"
    );
    if target_hash == 0 {
        return Ok(Vec::new());
    }

    let mut stmt = db.prepare(&format!(
        "SELECT path, revision, location, simhash, title, doc_no, doc_date
         FROM ({logical}) WHERE logical_id != ?1 AND simhash != 0"
    ))?;
    let mut rows = stmt.query([source])?;
    let mut matches = Vec::new();
    while let Some(row) = rows.next()? {
        let hash: i64 = row.get(3)?;
        let distance = gov::hamming_distance(target_hash as u64, hash as u64);
        if distance > max_distance {
            continue;
        }
        let path: String = row.get(0)?;
        let stored: String = row.get(1)?;
        if !validate_logical_source(dir, &policy, &mut validated, &path, &stored)? {
            continue;
        }
        matches.push(SimilarVersion {
            path,
            location: archive_members::optional_location(row.get(2)?)?,
            distance,
            title: row.get(4)?,
            doc_no: row.get(5)?,
            doc_date: row.get(6)?,
        });
    }
    policy.verify(dir)?;
    matches.sort_by(|a, b| {
        a.distance
            .cmp(&b.distance)
            .then_with(|| a.path.cmp(&b.path))
    });
    Ok(matches)
}

/// 读取两份已索引文档的全部段落并执行本地红绿 Diff。
pub fn diff_indexed_documents(dir: &Path, path_a: &str, path_b: &str) -> Result<Vec<DiffOp>> {
    diff_indexed_documents_at(dir, path_a, None, path_b, None)
}

/// 读取同一归档或不同来源内的指定文档，并按正文段落计算差异。
pub fn diff_indexed_documents_at(
    dir: &Path,
    path_a: &str,
    location_a: Option<&Location>,
    path_b: &str,
    location_b: Option<&Location>,
) -> Result<Vec<DiffOp>> {
    let db = open_query_conn_if_exists(dir)?.context("正文索引尚未建立")?;
    let policy = Policy::load(dir)?;
    db.execute_batch("BEGIN DEFERRED")?;
    let mut validated = BTreeMap::new();
    for path in [path_a, path_b] {
        let stored: String = db.query_row(
            "SELECT revision FROM documents WHERE path = ?1",
            [path],
            |r| r.get(0),
        )?;
        ensure!(
            validate_logical_source(dir, &policy, &mut validated, path, &stored)?,
            "对比文件已更新、不可访问或失去授权"
        );
    }
    let source_a = archive_members::logical_id(&db, path_a, location_a)?;
    let source_b = archive_members::logical_id(&db, path_b, location_b)?;
    let text_a = load_document_full_text(&db, source_a)
        .with_context(|| format!("读取基准文档失败：{path_a}"))?;
    let text_b = load_document_full_text(&db, source_b)
        .with_context(|| format!("读取对比文档失败：{path_b}"))?;
    policy.verify(dir)?;
    Ok(gov::diff_paragraphs(&text_a, &text_b))
}

fn validate_logical_source(
    dir: &Path,
    policy: &Policy,
    cache: &mut BTreeMap<String, bool>,
    path: &str,
    stored_revision: &str,
) -> Result<bool> {
    if let Some(valid) = cache.get(path) {
        return Ok(*valid);
    }
    let revision: FileRevision = serde_json::from_str(stored_revision)?;
    let source = Path::new(path);
    let valid = policy.allows(dir, source)? && FileRevision::at_path(source).ok() == Some(revision);
    cache.insert(path.to_owned(), valid);
    Ok(valid)
}

fn load_document_full_text(db: &Connection, logical_id: i64) -> Result<String> {
    let sql = if logical_id < 0 {
        "SELECT body FROM segments WHERE member_id = ?1 ORDER BY id ASC"
    } else {
        "SELECT body FROM segments WHERE doc = ?1 AND member_id IS NULL ORDER BY id ASC"
    };
    let mut stmt = db.prepare(sql)?;
    let rows = stmt.query_map([logical_id], |r| r.get::<_, String>(0))?;
    let mut parts = Vec::new();
    for row in rows {
        parts.push(row?);
    }
    Ok(parts.join("\n"))
}

/// 离职/换机安全擦除正文库文件：逐块覆写零字节并落盘后再物理删除，严格传播任何失败项。
pub fn shred_index(dir: &Path) -> Result<()> {
    let lock = xs_platform::open_or_create_local_lock(&dir.join(CONTENT_LOCK))?;
    FileExt::try_lock_exclusive(&lock).context("正文库正在使用中，无法安全擦除")?;
    let hints_lock = xs_platform::open_or_create_local_lock(&dir.join(stale_hints::HINTS_LOCK))?;
    FileExt::try_lock_exclusive(&hints_lock).context("正文校准线索正在使用中，请重试擦除")?;

    let targets = [
        dir.join(CONTENT_META),
        dir.join(CONTENT_DB_V2),
        dir.join(format!("{CONTENT_DB_V2}-wal")),
        dir.join(format!("{CONTENT_DB_V2}-shm")),
        dir.join(LEGACY_CONTENT_IDX),
        dir.join(stale_hints::HINTS_FILE),
    ];

    let zeros = [0_u8; 64 * 1024];
    let mut failures: Vec<String> = Vec::new();

    for path in targets {
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => {
                failures.push(format!("{}：读取元数据失败（{err}）", path.display()));
                continue;
            }
        };
        if meta.file_type().is_symlink() {
            failures.push(format!(
                "{}：拒绝擦除符号链接，防止越权修改目标文件",
                path.display()
            ));
            continue;
        }
        if !meta.file_type().is_file() {
            failures.push(format!(
                "{}：目标不是普通文件（可能已被替换为目录或特殊文件）",
                path.display()
            ));
            continue;
        }
        if let Err(reason) = shred_single_file(&path, &zeros) {
            failures.push(format!("{}：{reason}", path.display()));
        }
    }

    if !failures.is_empty() {
        bail!(
            "安全擦除正文库存在 {} 项失败：\n{}",
            failures.len(),
            failures.join("\n")
        );
    }
    Ok(())
}

fn shred_single_file(path: &Path, zeros: &[u8]) -> std::result::Result<(), String> {
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .map_err(|err| format!("打开失败（{err}）"))?;
    let meta = file
        .metadata()
        .map_err(|err| format!("读取文件元数据失败（{err}）"))?;
    if !meta.is_file() {
        return Err("打开的目标不是普通文件".to_owned());
    }
    let mut remaining = meta.len();
    file.seek(SeekFrom::Start(0))
        .map_err(|err| format!("定位文件起点失败（{err}）"))?;
    while remaining > 0 {
        let chunk = (remaining as usize).min(zeros.len());
        file.write_all(&zeros[..chunk])
            .map_err(|err| format!("覆写失败（{err}）"))?;
        remaining -= chunk as u64;
    }
    file.sync_all()
        .map_err(|err| format!("落盘失败（{err}）"))?;
    drop(file);
    fs::remove_file(path).map_err(|err| format!("删除失败（{err}）"))?;
    match fs::symlink_metadata(path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Ok(_) => return Err("删除后仍残留".to_owned()),
        Err(err) => return Err(format!("删除后仍残留或状态异常（{err}）")),
    }
    if path.exists() {
        return Err("删除后仍残留".to_owned());
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 内部数据库、元数据与校验辅助函数
// ---------------------------------------------------------------------------

fn validate_worker_binary(executable: &Path) -> Result<()> {
    xs_platform::validate_local_path(executable, false)?;
    ensure!(
        xs_platform::open_local_read(executable)?
            .metadata()?
            .is_file(),
        "正文抽取程序不是普通文件"
    );
    Ok(())
}

fn validate_worker_executable(executable: &Path, _settings: &Settings) -> Result<()> {
    // 仅校验抽取工作进程本身，不在入口强制全量 SHA-256 校验所有模型；
    // 纯文本批次绝不因缺少 OCR/语义模型而被阻断，真正需要推理时由对应 worker 按需缓存校验。
    validate_worker_binary(executable)
}

fn apply_wal_rw_pragmas(db: &Connection) -> Result<()> {
    // 仅空库选用较大页，减少多 KB 的正文段频繁跨页。已有库不在启动时执行 VACUUM。
    if db.query_row("PRAGMA page_count", [], |row| row.get::<_, i64>(0))? == 0 {
        db.execute_batch("PRAGMA page_size=16384;")?;
    }
    db.execute_batch(
        "PRAGMA trusted_schema=OFF;
         PRAGMA journal_mode=WAL;
         PRAGMA synchronous=NORMAL;
         PRAGMA foreign_keys=ON;
         PRAGMA busy_timeout=5000;",
    )?;
    // 控制 WAL 文件增长上限（64 MiB）并调优内存映射与页面缓存（静默忽略平台不支持项）
    let _ = db.execute_batch(
        "PRAGMA journal_size_limit=67108864;
         PRAGMA cache_size=-16384;
         PRAGMA temp_store=MEMORY;
         PRAGMA mmap_size=134217728;",
    );
    Ok(())
}

pub(crate) struct StoredMetadata {
    pub(crate) scope: String,
    pub(crate) generation: u64,
    pub(crate) model: Option<String>,
    pub(crate) ocr_enabled: bool,
    pub(crate) extractor_version: u32,
    pub(crate) updated_at: u64,
}

#[derive(Debug)]
struct ConfirmedDbCorruption(String);

impl std::fmt::Display for ConfirmedDbCorruption {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ConfirmedDbCorruption {}

pub(crate) fn table_has_column(db: &Connection, table: &str, column: &str) -> Result<bool> {
    let sql = format!("PRAGMA table_info({table})");
    let mut stmt = db.prepare(&sql)?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(1))?;
    for row in rows {
        if row? == column {
            return Ok(true);
        }
    }
    Ok(false)
}

fn file_created_unix_secs(path: &Path) -> Option<i64> {
    let created = fs::metadata(path).ok()?.created().ok()?;
    match created.duration_since(UNIX_EPOCH) {
        Ok(dur) => Some(dur.as_secs().min(i64::MAX as u64) as i64),
        Err(err) => {
            let before = err.duration().as_secs().min(i64::MAX as u64) as i64;
            Some(-before)
        }
    }
}

fn backfill_document_file_metadata(db: &Connection) -> Result<()> {
    let pending: Vec<(i64, String, String)> = {
        let mut stmt = db.prepare(
            "SELECT id, path, revision FROM documents
             WHERE file_size = 0 AND modified_secs = 0 AND revision != ''",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        let mut items = Vec::new();
        for row in rows {
            items.push(row?);
        }
        items
    };
    if pending.is_empty() {
        return Ok(());
    }
    let mut update = db.prepare(
        "UPDATE documents SET file_size = ?1, modified_secs = ?2, created_secs = COALESCE(created_secs, ?3)
         WHERE id = ?4",
    )?;
    for (id, path, rev_json) in pending {
        if let Ok(rev) = serde_json::from_str::<FileRevision>(&rev_json) {
            let size = rev.size.min(i64::MAX as u64) as i64;
            let modified = rev.modified.seconds;
            let created = file_created_unix_secs(Path::new(&path));
            update.execute(params![size, modified, created, id])?;
        }
    }
    Ok(())
}

fn ensure_schema(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS metadata (
             scope TEXT NOT NULL,
             generation INTEGER NOT NULL,
             model TEXT,
             ocr_enabled INTEGER NOT NULL DEFAULT 0,
             extractor_version INTEGER NOT NULL DEFAULT 0,
             updated_at INTEGER NOT NULL DEFAULT 0
         );
         CREATE TABLE IF NOT EXISTS documents (
             id INTEGER PRIMARY KEY,
             path TEXT NOT NULL UNIQUE,
             revision TEXT NOT NULL,
             ext TEXT NOT NULL DEFAULT '',
             simhash INTEGER NOT NULL DEFAULT 0,
             doc_no TEXT,
             issuer TEXT,
             recipients TEXT,
             doc_date TEXT,
             urgency TEXT,
             title TEXT,
             sensitivity TEXT NOT NULL DEFAULT 'none',
             sensitivity_evidence TEXT,
             partial_warning TEXT,
             updated_at INTEGER NOT NULL DEFAULT 0,
             file_size INTEGER NOT NULL DEFAULT 0,
             modified_secs INTEGER NOT NULL DEFAULT 0,
             created_secs INTEGER
         );
         CREATE INDEX IF NOT EXISTS idx_documents_ext ON documents(ext);
         CREATE INDEX IF NOT EXISTS idx_documents_sensitivity ON documents(sensitivity);
         CREATE INDEX IF NOT EXISTS idx_documents_issuer ON documents(issuer);
         CREATE INDEX IF NOT EXISTS idx_documents_doc_date ON documents(doc_date);
         CREATE INDEX IF NOT EXISTS idx_documents_simhash ON documents(simhash);
         CREATE TABLE IF NOT EXISTS segments (
             id INTEGER PRIMARY KEY,
             doc INTEGER NOT NULL REFERENCES documents(id) ON DELETE CASCADE,
             location TEXT NOT NULL,
             body TEXT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS idx_segments_doc ON segments(doc);
         CREATE VIRTUAL TABLE IF NOT EXISTS terms USING fts5(
             tokens,
             content='', contentless_delete=1,
             tokenize='unicode61 remove_diacritics 0'
         );
         CREATE TABLE IF NOT EXISTS vectors (
             doc INTEGER NOT NULL REFERENCES documents(id) ON DELETE CASCADE,
             segment INTEGER NOT NULL REFERENCES segments(id) ON DELETE CASCADE,
             start INTEGER NOT NULL,
             end INTEGER NOT NULL,
             binary_q BLOB NOT NULL,
             int8_q BLOB NOT NULL,
             scale REAL NOT NULL,
             offset REAL NOT NULL,
             PRIMARY KEY(doc, segment, start)
         ) WITHOUT ROWID;
         CREATE TABLE IF NOT EXISTS dead_letters (
             path TEXT PRIMARY KEY,
             reason_code TEXT NOT NULL,
             error TEXT NOT NULL,
             failed_at INTEGER NOT NULL
         );",
    )?;

    // 兼容历史 content_v2.db：幂等补齐新增列，零报错零数据损失
    if !table_has_column(db, "documents", "text_revision")? {
        db.execute(
            "ALTER TABLE documents ADD COLUMN text_revision INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
    }
    if !table_has_column(db, "documents", "partial_warning")? {
        db.execute("ALTER TABLE documents ADD COLUMN partial_warning TEXT", [])?;
    }
    // 物理路径及修订仍属于压缩包。成员级编号独立用于全文命中、排除及分页。
    if !table_has_column(db, "segments", "member_id")? {
        db.execute("ALTER TABLE segments ADD COLUMN member_id INTEGER", [])?;
    }
    if !table_has_column(db, "segments", "member_ext")? {
        db.execute("ALTER TABLE segments ADD COLUMN member_ext TEXT", [])?;
    }
    db.execute("CREATE INDEX IF NOT EXISTS idx_segments_member ON segments(member_id) WHERE member_id IS NOT NULL", [])?;
    archive_members::ensure_table(db)?;
    let mut added_file_meta = false;
    if !table_has_column(db, "documents", "file_size")? {
        db.execute(
            "ALTER TABLE documents ADD COLUMN file_size INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
        added_file_meta = true;
    }
    if !table_has_column(db, "documents", "modified_secs")? {
        db.execute(
            "ALTER TABLE documents ADD COLUMN modified_secs INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
        added_file_meta = true;
    }
    if !table_has_column(db, "documents", "created_secs")? {
        db.execute("ALTER TABLE documents ADD COLUMN created_secs INTEGER", [])?;
    }
    if !table_has_column(db, "metadata", "ocr_enabled")? {
        db.execute(
            "ALTER TABLE metadata ADD COLUMN ocr_enabled INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
    }
    if !table_has_column(db, "metadata", "extractor_version")? {
        db.execute(
            "ALTER TABLE metadata ADD COLUMN extractor_version INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
    }
    if !table_has_column(db, "metadata", "updated_at")? {
        db.execute(
            "ALTER TABLE metadata ADD COLUMN updated_at INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
    }
    if !table_has_column(db, "documents", "content_crc")? {
        db.execute("ALTER TABLE documents ADD COLUMN content_crc INTEGER", [])?;
    }
    if !table_has_column(db, "dead_letters", "revision")? {
        db.execute("ALTER TABLE dead_letters ADD COLUMN revision TEXT", [])?;
    }
    if !table_has_column(db, "dead_letters", "attempts")? {
        db.execute(
            "ALTER TABLE dead_letters ADD COLUMN attempts INTEGER NOT NULL DEFAULT 1",
            [],
        )?;
    }
    if !table_has_column(db, "dead_letters", "retry_after")? {
        db.execute(
            "ALTER TABLE dead_letters ADD COLUMN retry_after INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
    }
    // 历史旧库升级时从 revision JSON 自动回填 file_size 与 modified_secs，升级即生效无需强制重建
    if added_file_meta {
        backfill_document_file_metadata(db)?;
    }
    // 状态栏只计有异常的文档，避免每次刷新都遍历整张 documents 表。
    db.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_documents_recent ON documents(modified_secs DESC, id DESC);
        CREATE INDEX IF NOT EXISTS idx_documents_partial ON documents(id)
        WHERE partial_warning IS NOT NULL AND partial_warning != '';",
    )?;
    // Windows 目录删除与大小写不敏感单文件清理依赖 COLLATE NOCASE 覆盖索引。
    #[cfg(windows)]
    db.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_documents_path_nocase ON documents(path COLLATE NOCASE);
         CREATE INDEX IF NOT EXISTS idx_dead_letters_path_nocase ON dead_letters(path COLLATE NOCASE);"
    )?;
    Ok(())
}

fn open_wal_ro(db_path: &Path) -> Result<Connection> {
    let db = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    db.execute_batch(
        "PRAGMA trusted_schema=OFF;
         PRAGMA query_only=ON;
         PRAGMA busy_timeout=5000;",
    )?;
    let _ = db.execute_batch(
        "PRAGMA cache_size=-16384;
         PRAGMA temp_store=MEMORY;
         PRAGMA mmap_size=134217728;",
    );
    Ok(db)
}

fn open_wal_rw(db_path: &Path) -> Result<Connection> {
    let db = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    apply_wal_rw_pragmas(&db)?;
    if !is_schema_cached(db_path, &db) {
        ensure_schema(&db)?;
        mark_schema_cached(db_path, &db);
    }
    Ok(db)
}

/// 仅当错误链明确指向 SQLite 物理损坏、非数据库文件、完整性自检失败或必需表结构缺失时返回 `true`。
/// 瞬态占用（`SQLITE_BUSY`/`SQLITE_LOCKED`）、权限拒绝、磁盘已满与通用 IO 故障一律返回 `false`，严禁删库。
fn is_confirmed_db_corruption(err: &anyhow::Error) -> bool {
    for cause in err.chain() {
        if cause.is::<ConfirmedDbCorruption>() {
            return true;
        }
        if let Some(rusqlite::Error::SqliteFailure(ffi_err, _)) =
            cause.downcast_ref::<rusqlite::Error>()
        {
            match ffi_err.code {
                ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase => return true,
                ErrorCode::DatabaseBusy
                | ErrorCode::DatabaseLocked
                | ErrorCode::DiskFull
                | ErrorCode::CannotOpen
                | ErrorCode::SystemIoFailure
                | ErrorCode::PermissionDenied
                | ErrorCode::ReadOnly => return false,
                _ => {}
            }
        }
    }
    false
}

/// 将确证损坏的数据库及 WAL/SHM 旁路文件重命名隔离备份为 `*.corrupt.<unix>`，保留取证证据。
fn quarantine_corrupt_db(db_path: &Path) -> Result<()> {
    let stamp = unix_now();
    let wal_path = db_path.with_file_name(format!("{CONTENT_DB_V2}-wal"));
    let shm_path = db_path.with_file_name(format!("{CONTENT_DB_V2}-shm"));
    for (src, base_name) in [
        (db_path, CONTENT_DB_V2.to_owned()),
        (&wal_path, format!("{CONTENT_DB_V2}-wal")),
        (&shm_path, format!("{CONTENT_DB_V2}-shm")),
    ] {
        if !src.exists() {
            continue;
        }
        let mut target = db_path.with_file_name(format!("{base_name}.corrupt.{stamp}"));
        let mut suffix = 1_u32;
        while target.exists() {
            target = db_path.with_file_name(format!("{base_name}.corrupt.{stamp}.{suffix}"));
            suffix = suffix.saturating_add(1);
        }
        if let Err(err) = fs::rename(src, &target) {
            if src == db_path {
                return Err(err).with_context(|| {
                    format!(
                        "隔离损坏正文库 {} 到 {} 失败",
                        src.display(),
                        target.display()
                    )
                });
            }
            let _ = fs::remove_file(src);
        }
    }
    Ok(())
}

fn verify_wal_db_integrity(conn: &Connection) -> Result<()> {
    let check: String = conn.query_row("PRAGMA quick_check(1)", [], |r| r.get(0))?;
    if check != "ok" {
        return Err(anyhow!(ConfirmedDbCorruption(format!(
            "SQLite 完整性自检失败: {check}"
        ))));
    }
    for (table, cols) in [
        (
            "documents",
            &[
                "ext",
                "simhash",
                "sensitivity",
                "file_size",
                "modified_secs",
                "created_secs",
            ][..],
        ),
        ("vectors", &["binary_q", "int8_q", "scale", "offset"][..]),
        ("dead_letters", &["path", "reason_code"][..]),
        ("metadata", &["scope", "generation", "updated_at"][..]),
    ] {
        for col in cols {
            if !table_has_column(conn, table, col)? {
                return Err(anyhow!(ConfirmedDbCorruption(format!(
                    "正文库表 {table} 缺少必需列 {col}"
                ))));
            }
        }
    }
    Ok(())
}

fn open_or_recover_wal_db(db_path: &Path) -> Result<Connection> {
    if db_path.exists() {
        let healthy = open_wal_rw(db_path).and_then(|conn| {
            verify_wal_db_integrity(&conn)?;
            Ok(conn)
        });
        match healthy {
            Ok(conn) => return Ok(conn),
            Err(err) if is_confirmed_db_corruption(&err) => {
                invalidate_schema_cache(db_path);
                quarantine_corrupt_db(db_path)?;
            }
            Err(err) => {
                // 瞬态占用/锁定/权限/磁盘满等临时错误：严禁删除或破坏现有数据库，原样上报
                return Err(err).context("打开正文数据库遇到临时错误，已保留原数据库文件");
            }
        }
    }
    open_wal_rw(db_path)
}

fn clear_all_tables(tx: &rusqlite::Transaction<'_>) -> Result<()> {
    tx.execute_batch(
        "DELETE FROM terms;
         DELETE FROM vectors;
         DELETE FROM segments;
         DELETE FROM documents;
         DELETE FROM dead_letters;
         DELETE FROM metadata;",
    )?;
    Ok(())
}

pub(crate) fn existing_metadata(db: &Connection) -> Result<Option<StoredMetadata>> {
    let has_ocr = table_has_column(db, "metadata", "ocr_enabled")?;
    let has_ext = table_has_column(db, "metadata", "extractor_version")?;
    let has_updated = table_has_column(db, "metadata", "updated_at")?;
    let ocr_col = if has_ocr { "ocr_enabled" } else { "0" };
    let ext_col = if has_ext { "extractor_version" } else { "0" };
    let upd_col = if has_updated { "updated_at" } else { "0" };
    let sql = format!(
        "SELECT scope, generation, model, {ocr_col}, {ext_col}, {upd_col} FROM metadata LIMIT 1"
    );
    db.query_row(&sql, [], |r| {
        Ok(StoredMetadata {
            scope: r.get::<_, String>(0)?,
            generation: r.get::<_, i64>(1)?.max(0) as u64,
            model: r.get::<_, Option<String>>(2)?,
            ocr_enabled: r.get::<_, i64>(3)? != 0,
            extractor_version: r.get::<_, i64>(4)?.max(0) as u32,
            updated_at: r.get::<_, i64>(5)?.max(0) as u64,
        })
    })
    .optional()
    .map_err(Into::into)
}

fn write_metadata_row(
    tx: &rusqlite::Transaction<'_>,
    scope: &str,
    generation: u64,
    model: Option<&str>,
    ocr_enabled: bool,
    extractor_version: u32,
    updated_at: u64,
) -> Result<()> {
    tx.execute("DELETE FROM metadata", [])?;
    tx.execute(
        "INSERT INTO metadata(scope, generation, model, ocr_enabled, extractor_version, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            scope,
            generation as i64,
            model,
            i64::from(ocr_enabled),
            i64::from(extractor_version),
            updated_at as i64,
        ],
    )?;
    Ok(())
}

fn directional_ocr(extension: &str) -> bool {
    matches!(extension, "pdf" | "ofd") || extract::is_image(extension)
}

fn ocr_sensitive_extension(extension: &str) -> bool {
    matches!(extension, "pdf" | "ofd" | "eml" | "mht" | "mhtml")
        || archive::is_nested_archive(extension)
        || extract::is_image(extension)
        || archive::is_external_archive(extension)
}

/// 计算文件内容轻量指纹，用于检测同字节长度且时间戳未变化的快速原地覆写。
/// 小于等于 256 KiB 的文件做全量 SHA-256 截断 64 位指纹；大文件对大小 + 头/中/尾各 64 KiB 采样哈希。
pub(crate) fn compute_content_crc(path: &Path, size: u64) -> Option<i64> {
    let mut file = xs_platform::open_local_document(path).ok()?;
    let mut hasher = Sha256::new();
    hasher.update(size.to_le_bytes());
    const SMALL_LIMIT: u64 = 256 * 1024;
    const SAMPLE: usize = 64 * 1024;
    let mut buf = vec![0_u8; SAMPLE];
    if size <= SMALL_LIMIT {
        loop {
            let n = file.read(&mut buf).ok()?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
    } else {
        for offset in [0_u64, size / 2, size.saturating_sub(SAMPLE as u64)] {
            file.seek(SeekFrom::Start(offset)).ok()?;
            let mut rem = SAMPLE;
            while rem > 0 {
                let n = file.read(&mut buf[..rem]).ok()?;
                if n == 0 {
                    break;
                }
                hasher.update(&buf[..n]);
                rem -= n;
            }
        }
    }
    let digest = hasher.finalize();
    let mut head = [0_u8; 8];
    head.copy_from_slice(&digest[..8]);
    Some(i64::from_le_bytes(head))
}

pub(crate) struct PrecomputedVector {
    pub(crate) start: usize,
    pub(crate) end: usize,
    pub(crate) binary_q: Vec<u8>,
    pub(crate) int8_q: Vec<u8>,
    pub(crate) scale: f64,
    pub(crate) offset: f64,
}

/// 在 SQLite 写事务与全局写锁之外预计算文档语义向量，彻底避免持锁等待 ONNX 推理。
pub(crate) fn precompute_document_vectors(
    policy: &Policy,
    dir: &Path,
    segments: &[extract::Segment],
    model_client: &mut semantic::ModelClient,
    cancel: &AtomicBool,
) -> Result<Vec<Vec<PrecomputedVector>>> {
    let mut all = Vec::with_capacity(segments.len());
    for segment in segments {
        if cancel.load(Ordering::Acquire) {
            bail!("正文重建已取消");
        }
        let mut seg_vecs = Vec::new();
        for (offset, passage) in semantic::passages(&segment.text) {
            policy.verify(dir)?;
            let windows = model_client
                .embed(passage, cancel)
                .context("正文向量构建失败")?;
            for window in windows {
                let (binary_q, int8_q, scale, offset_q) = window.quantize();
                seg_vecs.push(PrecomputedVector {
                    start: offset + window.start,
                    end: offset + window.end,
                    binary_q: binary_q.to_vec(),
                    int8_q: int8_q.to_vec(),
                    scale: f64::from(scale),
                    offset: f64::from(offset_q),
                });
            }
        }
        all.push(seg_vecs);
    }
    Ok(all)
}

fn has_ocr_failure_warning(partial_warning: Option<&str>) -> bool {
    let Some(w) = partial_warning else {
        return false;
    };
    let lower = w.to_ascii_lowercase();
    w.contains("OCR")
        || lower.contains("ocr")
        || w.contains("模型不可用")
        || w.contains("识别失败")
        || w.contains("识别超时")
        || w.contains("页数上限")
}

fn check_reusable_document(
    db: &Connection,
    path: &str,
    revision: &FileRevision,
    ocr_enabled: bool,
) -> Result<Option<(usize, usize)>> {
    check_reusable_document_with_crc(db, path, revision, ocr_enabled, false)
}

pub(crate) fn check_reusable_document_with_crc(
    db: &Connection,
    path: &str,
    revision: &FileRevision,
    ocr_enabled: bool,
    force_verify_content: bool,
) -> Result<Option<(usize, usize)>> {
    #[cfg(windows)]
    let sql = "SELECT id, revision, text_revision, content_crc FROM documents WHERE path COLLATE NOCASE = ?1 LIMIT 1";
    #[cfg(not(windows))]
    let sql =
        "SELECT id, revision, text_revision, content_crc FROM documents WHERE path = ?1 LIMIT 1";
    let row: Option<(i64, String, i64, Option<i64>)> = db
        .query_row(sql, [path], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })
        .optional()?;
    let Some((doc_id, stored_rev, text_revision, stored_crc)) = row else {
        return Ok(None);
    };
    if serde_json::from_str::<FileRevision>(&stored_rev)? != *revision {
        return Ok(None);
    }
    // 实时监听通知命中同 (size, mtime) 时，核对内容指纹以捕获同字节长度快速原地覆写。
    if force_verify_content {
        let Some(expected_crc) = stored_crc else {
            return Ok(None);
        };
        let actual_crc = compute_content_crc(Path::new(path), revision.size);
        if actual_crc != Some(expected_crc) {
            return Ok(None);
        }
    }
    // 按文档升级解析结果，避免每次启动重读所有 PDF 段落。旧文件成功重提后才会获得新版标记。
    if text_revision < 1
        && Path::new(path)
            .extension()
            .is_some_and(|e| ["pdf", "txt"].iter().any(|ext| e.eq_ignore_ascii_case(ext)))
    {
        return Ok(None);
    }
    let ext = Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default();
    if text_revision < 4 && presentation_notes(&ext.to_ascii_lowercase()) {
        return Ok(None);
    }
    // 旧版依据已解码文本及重叠分段截断，源文件即使不足 4 MiB 也可能受影响。
    if revision.size >= 1024 * 1024 && extract::is_plain_text_or_code(&ext.to_ascii_lowercase())
        && db.query_row("SELECT instr(COALESCE(partial_warning,''),'纯文本超过 4 MiB')>0 FROM documents WHERE id=?1",
            [doc_id], |r| r.get::<_,bool>(0))? {
        return Ok(None);
    }
    if text_revision < 3
        && ocr_enabled
        && (if text_revision < 2 {
            ocr_sensitive_extension(&ext.to_ascii_lowercase())
        } else {
            directional_ocr(&ext.to_ascii_lowercase())
        })
    {
        return Ok(None);
    }
    let segs: i64 = db.query_row(
        "SELECT COUNT(*) FROM segments WHERE doc = ?1",
        [doc_id],
        |r| r.get(0),
    )?;
    if segs == 0 {
        return Ok(None);
    }
    let vecs: i64 = db.query_row(
        "SELECT COUNT(*) FROM vectors WHERE doc = ?1",
        [doc_id],
        |r| r.get(0),
    )?;
    Ok(Some((segs.max(0) as usize, vecs.max(0) as usize)))
}

fn delete_document_by_path(tx: &rusqlite::Transaction<'_>, path: &str) -> Result<bool> {
    #[cfg(windows)]
    let doc_ids: Vec<i64> = {
        let mut stmt =
            tx.prepare_cached("SELECT id FROM documents WHERE path COLLATE NOCASE = ?1")?;
        let rows = stmt.query_map([path], |r| r.get::<_, i64>(0))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    #[cfg(not(windows))]
    let doc_ids: Vec<i64> = {
        let mut stmt = tx.prepare_cached("SELECT id FROM documents WHERE path = ?1")?;
        let rows = stmt.query_map([path], |r| r.get::<_, i64>(0))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    if doc_ids.is_empty() {
        return Ok(false);
    }
    for doc_id in doc_ids {
        // FTS5 虚表不支持外键级联，必须先显式删除对应倒排记录
        tx.prepare_cached(
            "DELETE FROM terms WHERE rowid IN (SELECT id FROM segments WHERE doc = ?1)",
        )?
        .execute([doc_id])?;
        tx.prepare_cached("DELETE FROM documents WHERE id = ?1")?
            .execute([doc_id])?;
    }
    Ok(true)
}

pub(crate) fn delete_dead_letter_by_path(
    tx: &rusqlite::Transaction<'_>,
    path: &str,
) -> Result<bool> {
    #[cfg(windows)]
    let sql = "DELETE FROM dead_letters WHERE path COLLATE NOCASE = ?1";
    #[cfg(not(windows))]
    let sql = "DELETE FROM dead_letters WHERE path = ?1";
    Ok(tx.prepare_cached(sql)?.execute([path])? != 0)
}

#[allow(clippy::too_many_arguments)]
fn insert_indexed_document(
    tx: &rusqlite::Transaction<'_>,
    policy: &Policy,
    dir: &Path,
    path: &str,
    extension: &str,
    revision: &FileRevision,
    content_crc: Option<i64>,
    segments: Vec<extract::Segment>,
    partial_warning: Option<&str>,
    precomputed_vectors: Option<&[Vec<PrecomputedVector>]>,
    mut model: Option<&mut semantic::ModelClient>,
    cancel: &AtomicBool,
) -> Result<(usize, usize)> {
    // 聚合全文用于政务公文元数据抽取与 64 位 SimHash 版本指纹计算（前 256 KiB）
    let mut full_text = String::new();
    let mut consumed_segments = 0_usize;
    for seg in &segments {
        if !full_text.is_empty() {
            full_text.push('\n');
        }
        full_text.push_str(&seg.text);
        consumed_segments += 1;
        if full_text.len() >= 256 * 1024 {
            break;
        }
    }
    let is_member_archive = segments
        .iter()
        .any(|segment| archive_member_key(extension, &segment.location).is_some());
    let mut gov_meta = if is_member_archive {
        GovMeta::default()
    } else {
        gov::extract_gov_meta(&full_text)
    };
    // 超长文档（超过 256 KiB）额外补扫后段尾部 32 KiB，确保末段出现的涉密/内部资料标记不被截断漏检
    if !is_member_archive && consumed_segments < segments.len() {
        let mut tail_parts: Vec<&str> = Vec::new();
        let mut tail_bytes = 0_usize;
        for seg in segments[consumed_segments..].iter().rev() {
            tail_bytes = tail_bytes.saturating_add(seg.text.len() + 1);
            tail_parts.push(&seg.text);
            if tail_bytes >= 32 * 1024 {
                break;
            }
        }
        tail_parts.reverse();
        let tail_text = tail_parts.join("\n");
        let (tail_sens, tail_evidence) = gov::detect_sensitivity_in_text(&tail_text);
        if tail_sens.severity() > gov_meta.sensitivity.severity() {
            gov_meta.sensitivity = tail_sens;
            gov_meta.sensitivity_evidence = tail_evidence;
        }
    }
    let simhash = if is_member_archive {
        0
    } else {
        gov::simhash64(&full_text) as i64
    };
    let now = unix_now() as i64;
    let file_size = revision.size.min(i64::MAX as u64) as i64;
    let modified_secs = revision.modified.seconds;
    let created_secs = file_created_unix_secs(Path::new(path));
    // 版本 3 表示已启用四向识别。归档和邮件继续沿用原有升级条件。
    // 确保混合 PDF/OFD 仅抽到原生文字而大图 OCR 失败时仍留在待补录队列中。
    let text_revision = if presentation_notes(extension) {
        4_i64
    } else if policy.settings.ocr_enabled && !has_ocr_failure_warning(partial_warning) {
        3_i64
    } else {
        1_i64
    };

    tx.execute(
        "INSERT INTO documents(
            path, revision, ext, simhash,
            doc_no, issuer, recipients, doc_date, urgency, title,
            sensitivity, sensitivity_evidence, partial_warning, updated_at,
            file_size, modified_secs, created_secs, text_revision, content_crc
         ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19)",
        params![
            path,
            serde_json::to_string(revision)?,
            extension,
            simhash,
            gov_meta.doc_no,
            gov_meta.issuer,
            gov_meta.recipients,
            gov_meta.doc_date,
            gov_meta.urgency,
            gov_meta.title,
            gov_meta.sensitivity.as_str(),
            gov_meta.sensitivity_evidence,
            partial_warning,
            now,
            file_size,
            modified_secs,
            created_secs,
            text_revision,
            content_crc,
        ],
    )?;
    let doc_id = tx.last_insert_rowid();

    let mut insert_segment =
        tx.prepare_cached("INSERT INTO segments(doc, location, body) VALUES (?1, ?2, ?3)")?;
    let mut insert_terms = tx.prepare_cached("INSERT INTO terms(rowid, tokens) VALUES (?1, ?2)")?;
    let mut insert_vector = tx.prepare_cached(
        "INSERT INTO vectors(doc, segment, start, end, binary_q, int8_q, scale, offset)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
    )?;

    // 预计算外层归档包名倒排词项，使按“外层包名 + 正文关键词”可直接召回对应包内成员。
    let outer_archive_tokens = if is_member_archive {
        Path::new(path)
            .file_stem()
            .and_then(|s| s.to_str())
            .map(search::index_text)
            .filter(|t| !t.is_empty())
    } else {
        None
    };

    let mut members: BTreeMap<Vec<String>, (i64, String, archive_members::MemberText)> =
        BTreeMap::new();
    let mut mark_member =
        tx.prepare_cached("UPDATE segments SET member_id=?1, member_ext=?2 WHERE id=?3")?;
    let mut seg_count = 0_usize;
    let mut vec_count = 0_usize;

    for (seg_idx, segment) in segments.into_iter().enumerate() {
        if cancel.load(Ordering::Acquire) {
            bail!("正文重建已取消");
        }
        let mut tokens = search::index_text(&segment.text);
        // 压缩包内部条目名（含嵌套路径）同步写入 FTS5 倒排词项，搜内部文件名或正文均可命中
        let mut entry_names = Vec::new();
        collect_archive_entry_names(&segment.location, &mut entry_names);
        for entry_name in entry_names {
            let entry_tokens = search::index_text(entry_name);
            if !entry_tokens.is_empty() {
                if !tokens.is_empty() {
                    tokens.push(' ');
                }
                tokens.push_str(&entry_tokens);
            }
        }
        if let Some(ref outer_tokens) = outer_archive_tokens {
            if !tokens.is_empty() {
                tokens.push(' ');
            }
            tokens.push_str(outer_tokens);
        }
        if tokens.is_empty() {
            continue;
        }
        let location = serde_json::to_string(&segment.location)?;
        let seg_id = insert_segment.insert(params![doc_id, location, segment.text])?;
        // 以成员首段 ID 的负值作为逻辑文档号，与物理文件正 ID 互斥。
        // 同一 DOCX 内的页眉、脚注仍属于该 DOCX，不拆成多个文件。
        if let Some((key, ext)) = archive_member_key(extension, &segment.location) {
            let (member_id, _, text) = members
                .entry(key)
                .or_insert_with(|| (-seg_id, location, archive_members::MemberText::default()));
            text.push(&segment.text);
            mark_member.execute(params![*member_id, ext, seg_id])?;
        }
        insert_terms.execute(params![seg_id, tokens])?;

        if let Some(vecs_by_seg) = precomputed_vectors {
            if let Some(seg_vecs) = vecs_by_seg.get(seg_idx) {
                for vec in seg_vecs {
                    insert_vector.execute(params![
                        doc_id,
                        seg_id,
                        vec.start,
                        vec.end,
                        &vec.binary_q[..],
                        &vec.int8_q[..],
                        vec.scale,
                        vec.offset,
                    ])?;
                    vec_count += 1;
                }
            }
        } else if let Some(model_client) = model.as_deref_mut() {
            for (offset, passage) in semantic::passages(&segment.text) {
                policy.verify(dir)?;
                let windows = model_client
                    .embed(passage, cancel)
                    .context("正文向量构建失败")?;
                for window in windows {
                    let (binary_q, int8_q, scale, offset_q) = window.quantize();
                    insert_vector.execute(params![
                        doc_id,
                        seg_id,
                        offset + window.start,
                        offset + window.end,
                        &binary_q[..],
                        &int8_q[..],
                        f64::from(scale),
                        f64::from(offset_q),
                    ])?;
                    vec_count += 1;
                }
            }
        }
        seg_count += 1;
    }

    for (member, location, text) in members.into_values() {
        ensure!(!cancel.load(Ordering::Acquire), "正文重建已取消");
        archive_members::save(tx, doc_id, member, &location, &text)?;
    }
    Ok((seg_count, vec_count))
}

fn classify_failure_reason(error: &str) -> &'static str {
    let lower = error.to_ascii_lowercase();
    if error.contains("内置模型")
        || error.contains("缺少内置资源")
        || error.contains("OCR 模型不可用")
        || lower.contains("ppocr")
        || lower.contains("onnxruntime")
    {
        "ocr_model_unavailable"
    } else if error.contains("加密") || lower.contains("encrypted") {
        "encrypted"
    } else if error.contains("需要开启 OCR") {
        "needs_ocr"
    } else if error.contains("占用")
        || error.contains("锁定")
        || error.contains("拒绝访问")
        || error.contains("提交前文件已更改")
        || lower.contains("sharing violation")
        || lower.contains("being used by another process")
        || lower.contains("access is denied")
        || lower.contains("permission denied")
        || lower.contains("os error 5")
        || lower.contains("os error 13")
        || lower.contains("os error 32")
        || lower.contains("os error 33")
    {
        "locked"
    } else if error.contains("超出") || error.contains("过大") || error.contains("上限") {
        "oversized"
    } else if error.contains("超时") || error.contains("时限") {
        "timeout"
    } else if error.contains("不支持") {
        "unsupported"
    } else if error.contains("占位符") {
        "cloud_placeholder"
    } else if error.contains("授权") {
        "unauthorized"
    } else if error.contains("损坏")
        || error.contains("无效")
        || error.contains("循环")
        || lower.contains("invalid")
        || lower.contains("corrupt")
        || lower.contains("malformed")
        || lower.contains("unexpected eof")
        || lower.contains("not a valid")
    {
        "corrupted"
    } else {
        "extract_failed"
    }
}

fn record_dead_letter(tx: &rusqlite::Transaction<'_>, path: &str, error: &str) -> Result<()> {
    let code = classify_failure_reason(error);
    record_dead_letter_with_revision(tx, path, code, error, None, 0)
}

fn record_dead_letter_with_code(
    tx: &rusqlite::Transaction<'_>,
    path: &str,
    code: &str,
    error: &str,
) -> Result<()> {
    record_dead_letter_with_revision(tx, path, code, error, None, 0)
}

pub(crate) fn record_dead_letter_with_revision(
    tx: &rusqlite::Transaction<'_>,
    path: &str,
    code: &str,
    error: &str,
    revision: Option<&FileRevision>,
    retry_after: i64,
) -> Result<()> {
    let truncated: String = error.chars().take(512).collect();
    let rev_json = revision.map(serde_json::to_string).transpose()?;
    tx.execute(
        "INSERT INTO dead_letters(path, reason_code, error, failed_at, revision, attempts, retry_after)
         VALUES (?1, ?2, ?3, ?4, ?5, 1, ?6)
         ON CONFLICT(path) DO UPDATE SET
            reason_code = excluded.reason_code,
            error = excluded.error,
            failed_at = excluded.failed_at,
            revision = COALESCE(excluded.revision, dead_letters.revision),
            attempts = CASE
                WHEN dead_letters.revision IS NOT NULL AND excluded.revision IS NOT NULL
                     AND dead_letters.revision <> excluded.revision
                THEN 1
                ELSE dead_letters.attempts + 1
            END,
            retry_after = excluded.retry_after",
        params![path, code, truncated, unix_now() as i64, rev_json, retry_after],
    )?;
    Ok(())
}

/// 毫秒级零 DB 开销读取 `content.meta.json`，供内部核对与快速状态查询使用。
pub(crate) fn read_meta_lightweight(dir: &Path) -> Option<ContentMeta> {
    let mut file = xs_platform::open_local_read(&dir.join(CONTENT_META)).ok()?;
    read_meta_file(&mut file).ok()
}

/// 轻量读取当前正文库权威状态（优先读取 SQLite WAL `metadata` 表并与 `content.meta.json` 比对）。
pub(crate) fn read_status_lightweight(dir: &Path) -> (u64, u64, bool) {
    let meta = read_meta_lightweight(dir);
    let db_path = dir.join(CONTENT_DB_V2);
    if db_path.exists() && xs_platform::validate_local_path(&db_path, false).is_ok() {
        if let Ok(db) = open_wal_ro(&db_path) {
            if let Ok(Some(db_meta)) = existing_metadata(&db) {
                let updated_at = if db_meta.updated_at > 0 {
                    db_meta.updated_at
                } else {
                    meta.as_ref().map_or(0, |m| m.updated_at)
                };
                let pending = !meta_matches_db_opt(meta.as_ref(), &db_meta);
                return (db_meta.generation, updated_at, pending);
            }
        }
    }
    meta.as_ref().map_or((0_u64, 0_u64, false), |m| {
        (m.generation, m.updated_at, false)
    })
}

fn read_meta_file(file: &mut File) -> Result<ContentMeta> {
    let mut raw = Vec::new();
    file.take(64 * 1024).read_to_end(&mut raw)?;
    let meta: ContentMeta = serde_json::from_slice(&raw).context("正文库元数据已损坏，请重建")?;
    ensure!(
        meta.version == SCHEMA_VERSION
            && (1..=i64::MAX as u64).contains(&meta.generation)
            && meta.db_file == CONTENT_DB_V2,
        "正文库元数据版本或代次无效，请重建"
    );
    Ok(meta)
}

fn meta_matches_db_opt(meta: Option<&ContentMeta>, db_meta: &StoredMetadata) -> bool {
    meta.is_some_and(|m| {
        m.generation == db_meta.generation
            && m.scope_token == db_meta.scope
            && m.model == db_meta.model
            && m.ocr_enabled == db_meta.ocr_enabled
            && m.extractor_version == db_meta.extractor_version
    })
}

fn meta_matches_db(dir: &Path, db_meta: &StoredMetadata) -> bool {
    let meta = read_meta_lightweight(dir);
    meta_matches_db_opt(meta.as_ref(), db_meta)
}

fn content_meta_from_stored(db_meta: &StoredMetadata) -> ContentMeta {
    ContentMeta {
        version: SCHEMA_VERSION,
        generation: db_meta.generation,
        scope_token: db_meta.scope.clone(),
        model: db_meta.model.clone(),
        db_file: CONTENT_DB_V2.to_owned(),
        updated_at: if db_meta.updated_at > 0 {
            db_meta.updated_at
        } else {
            unix_now()
        },
        ocr_enabled: db_meta.ocr_enabled,
        extractor_version: db_meta.extractor_version,
    }
}

fn write_meta_atomic(
    dir: &Path,
    policy: &Policy,
    meta: &ContentMeta,
    cancel: &AtomicBool,
) -> Result<xs_platform::LocalWriteOutcome> {
    let payload = serde_json::to_vec_pretty(meta)?;
    let target = dir.join(CONTENT_META);
    xs_platform::write_local_replace(&target, |file| {
        if cancel.load(Ordering::Acquire) {
            return Err(io::Error::other("正文重建已取消"));
        }
        file.write_all(&payload)?;
        policy.verify(dir).map_err(io::Error::other)?;
        if cancel.load(Ordering::Acquire) {
            return Err(io::Error::other("正文重建已取消"));
        }
        Ok(())
    })
    .map_err(Into::into)
}

/// 原子发布 `content.meta.json` 并立即通过真实只读连接核验读者可读；
/// 若写入通知文件失败且非取消所致，返回携带 `META_PUBLISH_PENDING` 标记的错误交由上层恢复。
fn publish_meta_and_verify(
    dir: &Path,
    policy: &Policy,
    meta: &ContentMeta,
    cancel: &AtomicBool,
) -> Result<xs_platform::LocalWriteOutcome> {
    let outcome = match write_meta_atomic(dir, policy, meta, cancel) {
        Ok(outcome) => outcome,
        Err(err) if cancel.load(Ordering::Acquire) => return Err(err),
        Err(err) => {
            return Err(anyhow!(
                "{META_PUBLISH_PENDING_MARKER}: 正文数据库代次 {} 已原子提交，但更新 {} 失败，待自动补发（{err:#}）",
                meta.generation,
                CONTENT_META
            ));
        }
    };
    verify_reader_readable(dir, meta.generation)?;
    Ok(outcome)
}

fn verify_reader_readable(dir: &Path, expected_generation: u64) -> Result<()> {
    let cancel = AtomicBool::new(false);
    let loaded = open_reader_db(dir, &cancel).context("发布后读者可读性核验失败")?;
    ensure!(
        loaded.generation == expected_generation,
        "发布后读者核验代次不匹配（期望 {expected_generation}，实际 {}）",
        loaded.generation
    );
    ensure!(
        !loaded.meta_publish_pending,
        "{META_PUBLISH_PENDING_MARKER}: 发布后核验发现 {} 尚未与数据库代次 {expected_generation} 对齐",
        CONTENT_META
    );
    let _: i64 = loaded
        .connection
        .query_row("SELECT COUNT(*) FROM documents", [], |r| r.get(0))
        .context("发布后读者验证文档表可读性失败")?;
    Ok(())
}

/// 计算下一个严格单调递增的发布代次：`max(db_meta.generation, meta_file.generation) + 1`。
fn next_generation(dir: &Path, db: &Connection) -> Result<u64> {
    let db_gen = existing_metadata(db)
        .ok()
        .flatten()
        .map_or(0, |meta| meta.generation);
    let meta_gen = read_meta_lightweight(dir).map_or(0, |meta| meta.generation);
    db_gen
        .max(meta_gen)
        .checked_add(1)
        .context("正文索引代次耗尽")
}

pub(crate) struct LoadedDb {
    pub(crate) generation: u64,
    pub(crate) updated_at: u64,
    pub(crate) model: Option<String>,
    pub(crate) extractor_version: u32,
    pub(crate) meta_publish_pending: bool,
    pub(crate) catalog_revision: FileRevision,
    pub(crate) meta_revision: Option<FileRevision>,
    pub(crate) connection: Connection,
}

pub(crate) enum MetaFileCheck {
    Synced {
        revision: Option<FileRevision>,
        updated_at: u64,
    },
    PendingSync {
        revision: Option<FileRevision>,
    },
}

fn is_transient_meta_open_error(err: &io::Error) -> bool {
    if matches!(
        err.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied | io::ErrorKind::WouldBlock
    ) {
        return true;
    }
    #[cfg(windows)]
    {
        // ERROR_ACCESS_DENIED (5), ERROR_SHARING_VIOLATION (32), ERROR_LOCK_VIOLATION (33)
        if matches!(err.raw_os_error(), Some(5 | 32 | 33)) {
            return true;
        }
    }
    false
}

/// 核对 `content.meta.json` 与 SQLite WAL 权威 `db_meta` 的一致性：
/// - 缺失或暂时占用无法打开：返回 `PendingSync`，由权威 SQLite 快照零砖化服务；
/// - 存在且可打开但 JSON 损坏：严格报错 fail-closed；
/// - `meta.generation > db_meta.generation` 或同代/滞后但 `scope_token`/`model` 不一致：严格拒绝；
/// - `meta.generation < db_meta.generation` 且 `scope_token`/`model` 一致：外侧通知滞后，返回 `PendingSync` 安全服务权威代次；
/// - 完全一致：返回 `Synced`。
pub(crate) fn inspect_meta_file_against_db(
    dir: &Path,
    db_meta: &StoredMetadata,
    policy: &Policy,
) -> Result<MetaFileCheck> {
    let meta_path = dir.join(CONTENT_META);
    let mut meta_file = match xs_platform::open_local_read(&meta_path) {
        Ok(file) => file,
        Err(PlatformError::Io { source, .. }) if is_transient_meta_open_error(&source) => {
            return Ok(MetaFileCheck::PendingSync { revision: None });
        }
        Err(error) => return Err(error.into()),
    };
    let meta_revision = FileRevision::from_file(&meta_file).ok();
    let meta = read_meta_file(&mut meta_file)?;
    // 查询先取得 WAL 快照，再打开通知文件。两次读取之间可能发生新提交。
    // 只有同范围、同策略且新连接确实观察到该代次时才承认并发推进。
    if meta.generation > db_meta.generation {
        let fresh = open_wal_ro(&dir.join(CONTENT_DB_V2))?;
        let now = existing_metadata(&fresh)?.context("正文库缺少代次记录")?;
        let same_policy = now.scope == db_meta.scope && now.ocr_enabled == db_meta.ocr_enabled;
        let ocr_advances =
            policy.enables_ocr_from(db_meta) && now.scope == policy.token && now.ocr_enabled;
        ensure!(
            now.generation >= meta.generation
                && (same_policy || ocr_advances)
                && meta.scope_token == now.scope
                && meta.ocr_enabled == now.ocr_enabled
                && now.model == db_meta.model
                && meta.model == now.model
                && now.extractor_version == db_meta.extractor_version,
            "正文库代次异常（数据库代次 {} 落后于元数据代次 {}），请重建",
            db_meta.generation,
            meta.generation
        );
        // 当前连接取得的是有效旧快照，通知文件的修订不能用作该快照的缓存身份。
        return Ok(MetaFileCheck::PendingSync { revision: None });
    }
    let prior_ocr_policy = meta.generation < db_meta.generation
        && db_meta.scope == policy.token
        && db_meta.ocr_enabled
        && policy.enables_ocr_from_scope(&meta.scope_token, meta.ocr_enabled);
    ensure!(
        (meta.scope_token == db_meta.scope || prior_ocr_policy) && meta.model == db_meta.model,
        "正文库代次或元数据不一致，请重建"
    );
    if meta.generation < db_meta.generation {
        return Ok(MetaFileCheck::PendingSync {
            revision: meta_revision,
        });
    }
    if meta.ocr_enabled != db_meta.ocr_enabled
        || (meta.extractor_version != 0 && meta.extractor_version != db_meta.extractor_version)
    {
        return Ok(MetaFileCheck::PendingSync {
            revision: meta_revision,
        });
    }
    Ok(MetaFileCheck::Synced {
        revision: meta_revision,
        updated_at: meta.updated_at,
    })
}

/// 以 SQLite WAL `metadata` 为单一权威提交源打开只读正文库，严格校验授权策略并实现零砖化一致读取。
pub(crate) fn open_reader_db(dir: &Path, cancel: &AtomicBool) -> Result<LoadedDb> {
    ensure!(!cancel.load(Ordering::Acquire), "正文库读取已取消");
    let policy = Policy::load(dir)?;
    let db_path = dir.join(CONTENT_DB_V2);
    xs_platform::validate_local_path(&db_path, false)?;
    let db_len = fs::metadata(&db_path)
        .context("正文数据库文件缺失，请重建")?
        .len();
    let db = open_wal_ro(&db_path)?;
    if db_len <= QUICK_CHECK_MAX_BYTES {
        let check: String = db
            .query_row("PRAGMA quick_check(1)", [], |r| r.get(0))
            .context("正文数据库完整性校验失败，请重建")?;
        ensure!(check == "ok", "正文数据库已损坏，请重建");
    }

    let db_meta = existing_metadata(&db)?.context("正文库缺少元数据记录，请重建")?;
    ensure!(
        (1..=i64::MAX as u64).contains(&db_meta.generation),
        "正文库代次无效，请重建"
    );
    // 严格核验授权范围与策略一致性，绝不向读者泄露已撤销范围或过期策略数据
    ensure!(
        policy.accepts_read_snapshot(&db_meta),
        "正文范围或检索功能开关已更改，请重建正文索引"
    );
    ensure!(
        db_meta.extractor_version == EXTRACTOR_VERSION,
        "正文抽取器版本已升级，请重建正文索引"
    );
    let (meta_publish_pending, meta_revision, meta_updated_at) =
        match inspect_meta_file_against_db(dir, &db_meta, &policy)? {
            MetaFileCheck::Synced {
                revision,
                updated_at,
            } => (false, revision, updated_at),
            MetaFileCheck::PendingSync { revision } => (true, revision, 0),
        };
    let catalog_revision = match meta_revision {
        Some(rev) => rev,
        None => FileRevision::at_path(&db_path)?,
    };
    let updated_at = if db_meta.updated_at > 0 {
        db_meta.updated_at
    } else {
        meta_updated_at
    };

    Ok(LoadedDb {
        generation: db_meta.generation,
        updated_at,
        model: db_meta.model,
        extractor_version: db_meta.extractor_version,
        meta_publish_pending,
        catalog_revision,
        meta_revision,
        connection: db,
    })
}

fn open_query_conn_if_exists(dir: &Path) -> Result<Option<Connection>> {
    let db_path = dir.join(CONTENT_DB_V2);
    if !db_path.exists() {
        return Ok(None);
    }
    let loaded = open_reader_db(dir, &AtomicBool::new(false))?;
    Ok(Some(loaded.connection))
}

fn archive_member_key(extension: &str, location: &Location) -> Option<(Vec<String>, String)> {
    let mut ext = extension.to_owned();
    let mut loc = location;
    let mut key = Vec::new();
    while archive::is_nested_archive(&ext) || archive::is_external_archive(&ext) {
        let Location::ArchiveEntry { entry, inner } = loc else {
            break;
        };
        key.push(entry.clone());
        ext = archive::entry_extension(entry);
        loc = inner;
    }
    (!key.is_empty()).then_some((key, ext))
}

/// 递归收集 `Location::ArchiveEntry` 中的各级内部条目路径供 FTS5 索引。
fn collect_archive_entry_names<'a>(location: &'a Location, out: &mut Vec<&'a str>) {
    if let Location::ArchiveEntry { entry, inner } = location {
        if !entry.trim().is_empty() {
            out.push(entry.as_str());
        }
        collect_archive_entry_names(inner, out);
    }
}

fn extract_authorized(
    policy: &Policy,
    dir: &Path,
    path: &Path,
    extractor: &mut worker::ExtractClient,
    extension: &str,
    timeout_ms: u64,
    cancel: &AtomicBool,
) -> Result<(FileRevision, extract::ExtractionOutcome)> {
    ensure!(policy.allows(dir, path)?, "文件不在正文授权范围");
    policy.verify_root_identity_for_path(path)?;
    let file = xs_platform::open_local_document(path)?;
    ensure!(
        !is_cloud_placeholder(&file),
        "跳过未下载的云盘占位符文件，避免触发自动下载"
    );
    let revision = FileRevision::from_file(&file)?;
    ensure!(
        revision.size <= extract::MAX_INPUT as u64,
        "文件超出正文抽取大小上限"
    );

    if archive::is_external_archive(extension) {
        ensure!(
            FileRevision::at_path(path)? == revision,
            "读取正文期间文件已替换或更改"
        );
        policy.verify(dir)?;
        drop(file);
        let outcome = archive::extract_external_archive_via_worker(
            path,
            extractor,
            policy.settings.ocr_enabled,
            Duration::from_millis(timeout_ms),
            cancel,
        )?;
        policy.verify(dir)?;
        ensure!(
            FileRevision::at_path(path)? == revision,
            "抽取正文期间文件已替换或更改"
        );
        return Ok((revision, outcome));
    }

    // 纯文本解析器只使用有界前缀。仍以完整文件的身份、大小和时间校验读前读后一致性。
    let expected = extract::worker_input_size(extension, revision.size);
    let mut bytes = Vec::with_capacity(expected as usize);
    let mut input = (&file).take(expected);
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        ensure!(!cancel.load(Ordering::Acquire), "正文任务已取消");
        let count = input.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        bytes.extend_from_slice(&buffer[..count]);
    }
    ensure!(
        bytes.len() as u64 == expected
            && FileRevision::from_file(&file)? == revision
            && FileRevision::at_path(path)? == revision,
        "读取正文期间文件已替换或更改"
    );
    drop(file);
    policy.verify(dir)?;
    let ocr = policy.settings.ocr_enabled && ocr_sensitive_extension(extension);
    let outcome = extractor.extract_outcome(extension, bytes, ocr, cancel)?;
    policy.verify(dir)?;
    ensure!(
        FileRevision::at_path(path)? == revision,
        "抽取正文期间文件已替换或更改"
    );
    Ok((revision, outcome))
}

/// 校验查询响应对应的授权策略、快照代次与全部命中文件版本是否仍有效。
pub fn validate_response(dir: &Path, response: &SearchResponse) -> Result<()> {
    let policy = Policy::load(dir)?;
    ensure!(
        response.scope_token == policy.token && response.settings_revision == policy.revision,
        "正文授权已更改"
    );
    let loaded = open_reader_db(dir, &AtomicBool::new(false))?;
    // 未命中的其他文件也会推进全库代次。保留响应真实快照号，用同一只读
    // 事务逐项复核成员所属物理文档；拒绝代次倒退、撤权、移除及修订变化。
    loaded.connection.execute_batch("BEGIN DEFERRED")?;
    let current = existing_metadata(&loaded.connection)?.context("正文库缺少代次记录")?;
    ensure!(
        current.generation >= response.generation
            && policy.accepts_read_snapshot(&current)
            && current.model == loaded.model
            && current.extractor_version == EXTRACTOR_VERSION,
        "正文授权、抽取策略或快照已失效，请重新搜索"
    );
    let mut check = loaded
        .connection
        .prepare_cached("SELECT revision FROM documents WHERE path=?1")?;
    for hit in &response.hits {
        if current.generation != response.generation {
            let stored: Option<String> =
                check.query_row([&hit.path], |row| row.get(0)).optional()?;
            ensure!(
                stored
                    .as_deref()
                    .map(serde_json::from_str::<FileRevision>)
                    .transpose()?
                    == Some(hit.revision),
                "正文结果中的文件已移除或更新，请重新搜索"
            );
        }
        let path = Path::new(&hit.path);
        if !policy.allows(dir, path)? || FileRevision::at_path(path).ok() != Some(hit.revision) {
            bail!("正文结果中的文件已移动、更改或撤权，请重新搜索");
        }
    }
    policy.verify(dir)?;
    loaded.connection.execute_batch("ROLLBACK")?;
    Ok(())
}

#[cfg(windows)]
fn is_cloud_placeholder(file: &File) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_OFFLINE: u32 = 0x0000_1000;
    const FILE_ATTRIBUTE_RECALL_ON_OPEN: u32 = 0x0004_0000;
    const FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS: u32 = 0x0040_0000;
    const CLOUD_MASK: u32 = FILE_ATTRIBUTE_OFFLINE
        | FILE_ATTRIBUTE_RECALL_ON_OPEN
        | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS;
    file.metadata()
        .map(|meta| meta.file_attributes() & CLOUD_MASK != 0)
        .unwrap_or(false)
}

#[cfg(not(windows))]
fn is_cloud_placeholder(_file: &File) -> bool {
    false
}

/// 检测设备是否正处于电池供电状态（Windows 动态调用 `kernel32!GetSystemPowerStatus`）。
#[cfg(windows)]
fn is_on_battery() -> bool {
    #[repr(C)]
    struct SystemPowerStatus {
        ac_line_status: u8,
        battery_flag: u8,
        battery_life_percent: u8,
        system_status_flag: u8,
        battery_life_time: u32,
        battery_full_life_time: u32,
    }
    unsafe {
        let Ok(lib) = libloading::Library::new("kernel32.dll") else {
            return false;
        };
        let Ok(func): Result<
            libloading::Symbol<'_, unsafe extern "system" fn(*mut SystemPowerStatus) -> i32>,
            _,
        > = lib.get(b"GetSystemPowerStatus\0") else {
            return false;
        };
        let mut status = SystemPowerStatus {
            ac_line_status: 255,
            battery_flag: 0,
            battery_life_percent: 255,
            system_status_flag: 0,
            battery_life_time: u32::MAX,
            battery_full_life_time: u32::MAX,
        };
        func(&mut status) != 0 && status.ac_line_status == 0
    }
}

#[cfg(not(windows))]
fn is_on_battery() -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn make_docx_paragraphs(paragraphs: &[String]) -> Vec<u8> {
        let mut xml = String::from(r#"<w:document xmlns:w="urn:word"><w:body>"#);
        for p in paragraphs {
            xml.push_str("<w:p><w:r><w:t>");
            xml.push_str(p);
            xml.push_str("</w:t></w:r></w:p>");
        }
        xml.push_str("</w:body></w:document>");

        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        writer
            .start_file(
                "word/document.xml",
                zip::write::SimpleFileOptions::default(),
            )
            .unwrap();
        writer.write_all(xml.as_bytes()).unwrap();
        writer.finish().unwrap().into_inner()
    }

    #[test]
    fn preview_file_around_focuses_late_paragraph_and_honors_cancel() {
        let tmp = tempfile::tempdir().unwrap();

        // 1. 构造 40 段长文（每段约 300 字），唯一关键词放在第 30 段（DOCX 按段切分）
        let mut paras = Vec::with_capacity(40);
        for i in 1..=40 {
            let mut body = format!("第{i:02}段正文：");
            if i == 30 {
                body.push_str("此处包含唯一尾段词与上下文验证内容。");
            }
            while body.chars().count() < 300 {
                body.push_str("寻枢本地全文检索测试填充文本内容。");
            }
            let exact_300: String = body.chars().take(300).collect();
            paras.push(exact_300);
        }

        let docx_path = tmp.path().join("long_doc.docx");
        fs::write(&docx_path, make_docx_paragraphs(&paras)).unwrap();

        let cancel = AtomicBool::new(false);
        let excerpt =
            preview_file_around(&docx_path, 1200, &["唯一尾段词".to_owned()], None, &cancel)
                .unwrap();
        assert!(excerpt.skipped_before > 0, "{excerpt:?}");
        assert!(excerpt.truncated, "{excerpt:?}");
        assert_eq!(excerpt.total_segments, 40);
        assert!(
            excerpt
                .segments
                .iter()
                .any(|(loc, text)| *loc == Location::Paragraph { number: 30 }
                    && text.contains("唯一尾段词")),
            "返回片段应包含第 30 段及关键词: {excerpt:?}"
        );
        // 验证同时保留了第 29 段上文
        assert_eq!(excerpt.segments[0].0, Location::Paragraph { number: 29 });

        // 2. 同样构造 40 段长 TXT（会被按 2048 字符分块，命中块本身超过 1200 字，触发中心裁剪）
        let txt_path = tmp.path().join("long_doc.txt");
        fs::write(&txt_path, paras.join("\n")).unwrap();
        let txt_excerpt =
            preview_file_around(&txt_path, 1200, &["唯一尾段词".to_owned()], None, &cancel)
                .unwrap();
        assert!(txt_excerpt.skipped_before > 0, "{txt_excerpt:?}");
        assert!(txt_excerpt.truncated, "{txt_excerpt:?}");
        let joined: String = txt_excerpt
            .segments
            .iter()
            .map(|(_, t)| t.as_str())
            .collect();
        assert!(joined.contains("唯一尾段词"), "长块中心裁剪应包含关键词");
        assert!(joined.chars().count() <= 1200);

        // 3. 优先按 focus_location 定位
        let by_loc = preview_file_around(
            &docx_path,
            600,
            &[],
            Some(&Location::Paragraph { number: 30 }),
            &cancel,
        )
        .unwrap();
        assert_eq!(by_loc.skipped_before, 28);
        assert!(by_loc
            .segments
            .iter()
            .any(|(loc, _)| *loc == Location::Paragraph { number: 30 }));

        // 4. 预先置位 cancel = true 时立刻取消
        let cancelled = AtomicBool::new(true);
        let err = preview_file_around(
            &docx_path,
            1200,
            &["唯一尾段词".to_owned()],
            None,
            &cancelled,
        )
        .unwrap_err();
        assert!(err.to_string().contains("取消"), "unexpected err: {err}");
    }

    #[test]
    fn shred_index_succeeds_on_normal_files_and_propagates_all_failures() {
        // 1. 正常擦除后全部目标文件彻底消失且返回 Ok
        let ok_dir = tempfile::tempdir().unwrap();
        for name in [
            CONTENT_META,
            CONTENT_DB_V2,
            "content_v2.db-wal",
            "content_v2.db-shm",
            LEGACY_CONTENT_IDX,
        ] {
            fs::write(ok_dir.path().join(name), b"sensitive-index-payload").unwrap();
        }
        shred_index(ok_dir.path()).unwrap();
        for name in [
            CONTENT_META,
            CONTENT_DB_V2,
            "content_v2.db-wal",
            "content_v2.db-shm",
            LEGACY_CONTENT_IDX,
        ] {
            assert!(!ok_dir.path().join(name).exists(), "{name} 应已彻底删除");
        }

        // 2. 目标被替换为非空目录 + 只读文件时，shred_index 必须返回 Err 并列出路径与原因
        let fail_dir = tempfile::tempdir().unwrap();
        let meta_path = fail_dir.path().join(CONTENT_META);
        let db_as_dir = fail_dir.path().join(CONTENT_DB_V2);
        let wal_readonly = fail_dir.path().join(format!("{CONTENT_DB_V2}-wal"));

        fs::write(&meta_path, b"normal-meta").unwrap();
        fs::create_dir_all(&db_as_dir).unwrap();
        fs::write(db_as_dir.join("nested.bin"), b"keep").unwrap();
        fs::write(&wal_readonly, b"readonly-wal").unwrap();
        let mut perms = fs::metadata(&wal_readonly).unwrap().permissions();
        perms.set_readonly(true);
        fs::set_permissions(&wal_readonly, perms).unwrap();

        let err = shred_index(fail_dir.path()).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains(CONTENT_DB_V2) && msg.contains("不是普通文件"),
            "应报告被替换为目录的失败原因：{msg}"
        );
        assert!(
            msg.contains(&format!("{CONTENT_DB_V2}-wal")) && msg.contains("打开失败"),
            "应报告只读文件打开失败原因：{msg}"
        );
        // 其他正常目标仍应尽力被擦除删除
        assert!(!meta_path.exists(), "其余正常目标文件应已尽力擦除");

        // 清理只读属性以便 tempdir 正常回收
        let mut rw_perms = fs::metadata(&wal_readonly).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        rw_perms.set_readonly(false);
        fs::set_permissions(&wal_readonly, rw_perms).unwrap();

        // 3. Windows 独占句柄锁定文件导致无法打开覆写/删除时，必须返回 Err
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            let lock_dir = tempfile::tempdir().unwrap();
            let locked_db = lock_dir.path().join(CONTENT_DB_V2);
            fs::write(&locked_db, b"locked-db-content").unwrap();
            let _exclusive_handle = OpenOptions::new()
                .read(true)
                .write(true)
                .share_mode(0)
                .open(&locked_db)
                .unwrap();

            let err = shred_index(lock_dir.path()).unwrap_err();
            let msg = err.to_string();
            assert!(
                msg.contains(CONTENT_DB_V2) && msg.contains("打开失败"),
                "独占句柄锁定时应返回明确错误：{msg}"
            );
            assert!(locked_db.exists());
        }
    }

    #[test]
    fn open_or_recover_wal_db_preserves_db_on_transient_error_and_quarantines_corruption() {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join(CONTENT_DB_V2);

        // 1. 先创建健康的 WAL 库并写入元数据
        {
            let mut db = open_wal_rw(&db_path).unwrap();
            let tx = db.transaction().unwrap();
            write_metadata_row(
                &tx,
                "scope-a",
                7,
                None,
                false,
                EXTRACTOR_VERSION,
                1_700_000_000,
            )
            .unwrap();
            tx.commit().unwrap();
        }
        let original_bytes = fs::read(&db_path).unwrap();

        // 2. 校验错误分流逻辑对 SQLite 瞬态错误与确证损坏的精确分类
        for transient_code in [
            ErrorCode::DatabaseBusy,
            ErrorCode::DatabaseLocked,
            ErrorCode::CannotOpen,
            ErrorCode::DiskFull,
            ErrorCode::PermissionDenied,
            ErrorCode::ReadOnly,
            ErrorCode::SystemIoFailure,
        ] {
            let err: anyhow::Error = rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error {
                    code: transient_code,
                    extended_code: 0,
                },
                None,
            )
            .into();
            assert!(
                !is_confirmed_db_corruption(&err),
                "{transient_code:?} 不得误判为损坏"
            );
        }
        for corrupt_code in [ErrorCode::DatabaseCorrupt, ErrorCode::NotADatabase] {
            let err: anyhow::Error = rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error {
                    code: corrupt_code,
                    extended_code: 0,
                },
                None,
            )
            .into();
            assert!(
                is_confirmed_db_corruption(&err),
                "{corrupt_code:?} 必须识别为确证损坏"
            );
        }

        // 模拟真实 Windows 独占占用错误：必须直接报错且绝不删除或重命名原库
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            let exclusive_lock = OpenOptions::new()
                .read(true)
                .write(true)
                .share_mode(0)
                .open(&db_path)
                .unwrap();

            let transient_err = open_or_recover_wal_db(&db_path).unwrap_err();
            assert!(
                !is_confirmed_db_corruption(&transient_err),
                "瞬态独占锁定错误不得误判为数据库损坏: {transient_err:#}"
            );
            drop(exclusive_lock);
            assert!(db_path.exists(), "瞬态错误绝对不能删除原数据库文件");
            assert_eq!(fs::read(&db_path).unwrap(), original_bytes);
            let has_corrupt_backup = fs::read_dir(tmp.path())
                .unwrap()
                .filter_map(std::result::Result::ok)
                .any(|e| e.file_name().to_string_lossy().contains(".corrupt."));
            assert!(!has_corrupt_backup, "瞬态错误不得触发损坏隔离重命名");
        }
        #[cfg(not(windows))]
        let _ = original_bytes;

        // 解除占用后仍可正常打开并保留原代次 7
        let recovered = open_or_recover_wal_db(&db_path).unwrap();
        assert_eq!(
            existing_metadata(&recovered).unwrap().unwrap().generation,
            7
        );
        drop(recovered);

        // 3. 模拟确证损坏（头部覆盖为非 SQLite 魔数）：必须隔离备份为 *.corrupt.<unix> 并重建健康空库
        let mut broken = fs::read(&db_path).unwrap();
        broken[0..16].fill(0xFF);
        fs::write(&db_path, broken).unwrap();

        let fresh = open_or_recover_wal_db(&db_path).unwrap();
        assert!(existing_metadata(&fresh).unwrap().is_none());
        let quarantined: Vec<String> = fs::read_dir(tmp.path())
            .unwrap()
            .filter_map(std::result::Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with("content_v2.db.corrupt."))
            .collect();
        assert_eq!(
            quarantined.len(),
            1,
            "确证损坏应重命名隔离为 content_v2.db.corrupt.<unix>: {quarantined:?}"
        );
    }

    #[test]
    fn compact_terms_keep_phrases_ranking_and_reused_rowids() {
        let db = Connection::open_in_memory().unwrap();
        ensure_schema(&db).unwrap();
        let count = |text: &str| {
            db.query_row(
                "SELECT count(*) FROM terms WHERE terms MATCH ?1",
                [text],
                |r| r.get::<_, i64>(0),
            )
            .unwrap()
        };
        db.execute(
            "INSERT INTO terms(rowid,tokens) VALUES(1,?1)",
            [search::index_text("正文 甲乙 同志")],
        )
        .unwrap();
        assert_eq!(count("\"甲 乙\""), 1);
        assert!(db
            .query_row(
                "SELECT bm25(terms) FROM terms WHERE terms MATCH '甲乙'",
                [],
                |r| r.get::<_, f64>(0)
            )
            .unwrap()
            .is_finite());
        assert_eq!(
            db.query_row(
                "SELECT count(*) FROM sqlite_master WHERE name='terms_content'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            0
        );
        db.execute("DELETE FROM terms WHERE rowid=1", []).unwrap();
        db.execute(
            "INSERT INTO terms(rowid,tokens) VALUES(1,?1)",
            [search::index_text("丙丁")],
        )
        .unwrap();
        assert_eq!(count("甲乙"), 0);
        assert_eq!(count("丙丁"), 1);
        db.execute("DELETE FROM terms", []).unwrap();
        assert_eq!(count("丙丁"), 0);
    }

    #[test]
    fn ensure_schema_backfills_file_metadata_from_legacy_revision_json() {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join(CONTENT_DB_V2);
        let sample = tmp.path().join("legacy.txt");
        fs::write(&sample, "历史旧库升级自动回填测试文本内容").unwrap();
        let rev = FileRevision::at_path(&sample).unwrap();

        // 构造不含 file_size / modified_secs / created_secs / metadata.updated_at 的历史 schema
        {
            let db = Connection::open(&db_path).unwrap();
            db.execute_batch(
                "CREATE TABLE metadata (
                     scope TEXT NOT NULL,
                     generation INTEGER NOT NULL,
                     model TEXT,
                     ocr_enabled INTEGER NOT NULL DEFAULT 0,
                     extractor_version INTEGER NOT NULL DEFAULT 0
                 );
                 CREATE TABLE documents (
                     id INTEGER PRIMARY KEY,
                     path TEXT NOT NULL UNIQUE,
                     revision TEXT NOT NULL,
                     ext TEXT NOT NULL DEFAULT '',
                     simhash INTEGER NOT NULL DEFAULT 0,
                     doc_no TEXT,
                     issuer TEXT,
                     recipients TEXT,
                     doc_date TEXT,
                     urgency TEXT,
                     title TEXT,
                     sensitivity TEXT NOT NULL DEFAULT 'none',
                     sensitivity_evidence TEXT,
                     partial_warning TEXT,
                     updated_at INTEGER NOT NULL DEFAULT 0
                 );",
            )
            .unwrap();
            db.execute(
                "INSERT INTO documents(path, revision, ext) VALUES (?1, ?2, 'txt')",
                params![
                    sample.to_str().unwrap(),
                    serde_json::to_string(&rev).unwrap()
                ],
            )
            .unwrap();
        }

        let upgraded = open_wal_rw(&db_path).unwrap();
        assert!(table_has_column(&upgraded, "metadata", "updated_at").unwrap());
        assert!(table_has_column(&upgraded, "documents", "file_size").unwrap());
        assert!(table_has_column(&upgraded, "documents", "modified_secs").unwrap());
        assert!(table_has_column(&upgraded, "documents", "created_secs").unwrap());

        let (size, modified, created): (i64, i64, Option<i64>) = upgraded
            .query_row(
                "SELECT file_size, modified_secs, created_secs FROM documents WHERE path = ?1",
                [sample.to_str().unwrap()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(size as u64, rev.size);
        assert_eq!(modified, rev.modified.seconds);
        assert!(
            created.is_some(),
            "磁盘仍存在该文件时应顺带补齐 created_secs"
        );
    }

    #[test]
    fn r21_nocase_prefix_index_plan_batch_children_and_ocr_priority_backoff() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        let root = tmp.path().join("Docs");
        let sub = root.join("SubDir");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&sub).unwrap();
        let doc_a = sub.join("Alpha.txt");
        let doc_b = sub.join("Beta.txt");
        fs::write(&doc_a, "alpha").unwrap();
        fs::write(&doc_b, "beta").unwrap();

        let db_path = data.join(CONTENT_DB_V2);
        let db = open_wal_rw(&db_path).unwrap();
        let rev_a = FileRevision::at_path(&doc_a).unwrap();
        let rev_b = FileRevision::at_path(&doc_b).unwrap();
        let rev_json_a = serde_json::to_string(&rev_a).unwrap();
        let rev_json_b = serde_json::to_string(&rev_b).unwrap();
        db.execute(
            "INSERT INTO documents(path, revision, ext, text_revision, partial_warning) VALUES (?1, ?2, 'txt', 1, NULL)",
            params![doc_a.to_str().unwrap(), rev_json_a],
        )
        .unwrap();
        db.execute(
            "INSERT INTO documents(path, revision, ext, text_revision, partial_warning) VALUES (?1, ?2, 'pdf', 1, '扫描图片未识别')",
            params![doc_b.to_str().unwrap(), rev_json_b],
        )
        .unwrap();

        let settings = xs_platform::Settings {
            content_roots: vec![xs_platform::Scope::new(root.to_str().unwrap())],
            content_enabled: true,
            ocr_enabled: true,
            ..Default::default()
        };
        settings.save(data.join("settings.json")).unwrap();
        let token = Policy::load(&data).unwrap().token;
        let now = unix_now() as i64;
        db.execute(
            "INSERT INTO metadata(scope, generation, model, ocr_enabled, extractor_version, updated_at) VALUES (?1, 1, NULL, 1, ?2, ?3)",
            params![token, EXTRACTOR_VERSION as i64, now],
        )
        .unwrap();

        // 1. EXPLAIN QUERY PLAN 验证 Windows 前缀范围查询走 NOCASE 覆盖索引（非全表扫描）
        #[cfg(windows)]
        {
            let trimmed = sub
                .to_string_lossy()
                .trim_end_matches(['\\', '/'])
                .to_owned();
            let low = format!("{trimmed}\\");
            let high = format!("{trimmed}]");
            let mut stmt = db
                .prepare(
                    "EXPLAIN QUERY PLAN SELECT path FROM documents WHERE path COLLATE NOCASE >= ?1 AND path COLLATE NOCASE < ?2 LIMIT 16",
                )
                .unwrap();
            let details: Vec<String> = stmt
                .query_map(params![low, high], |r| r.get::<_, String>(3))
                .unwrap()
                .map(|r| r.unwrap())
                .collect();
            let joined = details.join(" | ");
            assert!(
                joined.contains("idx_documents_path_nocase") && !joined.contains("SCAN documents"),
                "期望命中 idx_documents_path_nocase 索引，实际计划：{joined}"
            );
        }

        // 2. 批量子目录查询命中大小写变体且支持上限截断
        #[cfg(windows)]
        let query_dir = PathBuf::from(sub.to_string_lossy().to_uppercase());
        #[cfg(not(windows))]
        let query_dir = sub.clone();
        let batch_full =
            indexed_content_children_batch(&data, std::slice::from_ref(&query_dir), 8, 8).unwrap();
        assert_eq!(batch_full.len(), 1);
        assert!(!batch_full[0].2);
        assert_eq!(batch_full[0].1.len(), 2);
        let batch_lim =
            indexed_content_children_batch(&data, std::slice::from_ref(&query_dir), 1, 1).unwrap();
        assert_eq!(batch_lim.len(), 1);
        assert!(batch_lim[0].2);
        assert_eq!(batch_lim[0].1.len(), 1);

        // 3. OCR 升级队列按纯图片/纯扫描优先于混合页排序，并跳过 retry_after 未到期的死信
        let scan_img = sub.join("scan.png");
        let backoff_img = sub.join("backoff.png");
        let scan_pdf = sub.join("scan.pdf");
        db.execute(
            "INSERT INTO dead_letters(path, reason_code, error, failed_at, attempts, retry_after) VALUES (?1, 'needs_ocr', 'need', ?2, 0, 0)",
            params![scan_img.to_str().unwrap(), now],
        )
        .unwrap();
        db.execute(
            "INSERT INTO dead_letters(path, reason_code, error, failed_at, attempts, retry_after) VALUES (?1, 'needs_ocr', 'need', ?2, 2, ?3)",
            params![backoff_img.to_str().unwrap(), now, now + 3600],
        )
        .unwrap();
        db.execute(
            "INSERT INTO dead_letters(path, reason_code, error, failed_at, attempts, retry_after) VALUES (?1, 'needs_ocr', 'need', ?2, 0, 0)",
            params![scan_pdf.to_str().unwrap(), now],
        )
        .unwrap();
        db.execute("UPDATE documents SET text_revision=2 WHERE ext='pdf'", [])
            .unwrap();
        db.execute(
            "UPDATE documents SET partial_warning='纯文本超过 4 MiB 抽取上限' WHERE ext='txt'",
            [],
        )
        .unwrap();
        drop(db);
        assert_eq!(long_text_upgrade_paths(&data, 1).unwrap().len(), 1);
        let db = Connection::open(data.join(CONTENT_DB_V2)).unwrap();
        let slide = sub.join("旧备注.pptx");
        db.execute(
            "INSERT INTO documents(path, revision, ext, text_revision) VALUES (?1,'{}','pptx',1)",
            [slide.to_str().unwrap()],
        )
        .unwrap();
        assert_eq!(presentation_upgrade_paths(&data, 4).unwrap(), [slide]);
        db.execute("UPDATE documents SET text_revision=4 WHERE ext='pptx'", [])
            .unwrap();
        assert!(presentation_upgrade_paths(&data, 4).unwrap().is_empty());
        for file in [
            "会议.OTP",
            "台账.xltm",
            "统计.et",
            "脚本.py",
            "照片.png",
            "备注.xlsm.bak",
        ] {
            db.execute(
                "INSERT INTO dead_letters(path,reason_code,error,failed_at,attempts,retry_after)
                VALUES (?1,'unsupported','格式暂不支持正文提取，仅保留文件名检索',0,1,0)",
                [sub.join(file).to_str().unwrap()],
            )
            .unwrap();
        }
        let retry = newly_supported_office_paths(&data, 32).unwrap();
        assert_eq!(retry.len(), 3);
        assert!(retry.contains(&sub.join("会议.OTP")));
        assert!(retry.contains(&sub.join("台账.xltm")));
        assert!(retry.contains(&sub.join("统计.et")));
        let first = newly_supported_office_paths_after(&data, 1, None).unwrap();
        let next = newly_supported_office_paths_after(&data, 1, first.last().map(PathBuf::as_path))
            .unwrap();
        let last = newly_supported_office_paths_after(&data, 1, next.last().map(PathBuf::as_path))
            .unwrap();
        assert_eq!([first, next, last.clone()].concat(), retry);
        assert!(
            newly_supported_office_paths_after(&data, 1, last.last().map(PathBuf::as_path))
                .unwrap()
                .is_empty()
        );
        let mut gaps = vec![
            sub.join("新建.xlsx"),
            sub.join("旧备注.pptx"),
            sub.join("会议.OTP"),
        ];
        retain_missing_office_paths(&data, &mut gaps).unwrap();
        assert_eq!(gaps, [sub.join("新建.xlsx")]);
        let candidates = ocr_upgrade_paths(&data, 10).unwrap();
        assert!(
            !candidates.contains(&backoff_img),
            "退避未到期的死信不应提前出队"
        );
        assert!(candidates.contains(&scan_img));
        assert!(candidates.contains(&scan_pdf));
        assert!(candidates.contains(&doc_b));
        let idx_img = candidates.iter().position(|p| p == &scan_img).unwrap();
        let idx_mixed = candidates.iter().position(|p| p == &doc_b).unwrap();
        assert!(
            idx_img < idx_mixed,
            "纯扫描图片应优先于已有文本层的混合 PDF"
        );
    }
}
