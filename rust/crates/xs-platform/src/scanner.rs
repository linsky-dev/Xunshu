use crate::local::normalize_path;
use crate::settings::{is_smart_excluded, is_within, same_path, scope_for};
use crate::{FileRevision, FileTimestamp, PlatformError, Result, Scope, Settings, SpeedMode};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct FileEntry {
    pub path: String,
    pub size: u64,
    pub modified: i64,
    pub is_dir: bool,
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<FileRevision>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created: Option<FileTimestamp>,
    /// Windows 原生文件属性。Linux 文件权限不能解释为 DOS 属性。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attributes: Option<u32>,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ScanError {
    pub path: String,
    pub kind: String,
    pub message: String,
}
impl fmt::Display for ScanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {} ({})", self.path, self.message, self.kind)
    }
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScanProgress {
    pub visited: u64,
    pub indexed: u64,
    pub errors: u64,
    pub skipped_links: u64,
    pub current_path: Option<String>,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScanReport {
    pub entries: Vec<FileEntry>,
    pub errors: Vec<ScanError>,
    pub skipped_links: u64,
    pub skipped_non_utf8: u64,
    pub skipped_mounts: u64,
    pub skipped_excluded: u64,
    pub skipped_special: u64,
    pub cancelled: bool,
    pub complete: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_checkpoint: Option<NativeCheckpoint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend_warning: Option<String>,
}

/// 与完整快照一起提交的卷身份、日志标识和续读游标。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct NativeCheckpoint {
    pub volume_id: String,
    pub journal_id: u64,
    pub cursor: i64,
}

/// 多根部分离线容错扫描中单个收录根的独立报告。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RootScanStatus {
    /// 规范化后的收录根路径。
    pub root: PathBuf,
    /// 该根在本次扫描中是否在线且可访问。
    pub online: bool,
    /// 该根本次扫描实际使用的模式（如 `FastService` 不可用自动回退时为 `Standard`）。
    pub mode_used: SpeedMode,
    /// 该根本次产出的有效条目数。
    pub entries_count: u64,
    /// 该根本次跳过的条目总数（排除、符号链接、跨卷、非 UTF-8 与特殊文件合计）。
    pub skipped_count: u64,
    /// 若该根离线、扫描出现局部错误或发生降级诊断，记录可读说明。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// 多根部分离线容错扫描汇总结果。
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResilientScanOutcome {
    /// 全部在线根合并、去重并按路径排序后的文件与目录条目。
    pub entries: Vec<FileEntry>,
    /// 逐根扫描状态明细。
    pub root_statuses: Vec<RootScanStatus>,
    /// 本次扫描时处于离线或不可访问状态的根路径列表。
    pub offline_roots: Vec<PathBuf>,
    /// 本次扫描时在线的根路径列表。
    pub online_roots: Vec<PathBuf>,
    /// 汇总的后端降级或模式诊断告警。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend_warning: Option<String>,
    /// 精确到文件或目录的读取错误，供写入方保留未能核对的历史记录。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scan_errors: Vec<ScanError>,
    /// 仅完整的单卷原生快照可携带续读游标。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_checkpoint: Option<NativeCheckpoint>,
    /// 是否被调用方取消。
    pub cancelled: bool,
    /// 是否所有在线根均无错误完整扫描且未取消（存在离线根时可为 `true`，由上层保留离线根历史快照）。
    pub online_complete: bool,
}
impl ScanReport {
    fn error(&mut self, path: &Path, error: PlatformError) {
        let kind = match &error {
            PlatformError::Io { source, .. } => format!("{:?}", source.kind()),
            PlatformError::InvalidPath(_) => "local_boundary".into(),
            _ => "scan_error".into(),
        };
        self.errors.push(ScanError {
            path: path.to_string_lossy().into_owned(),
            kind,
            message: error.to_string(),
        });
        self.complete = false;
    }
}
/// Metadata-only traversal of explicitly configured filename scopes.
pub fn scan(
    settings: &Settings,
    cancel: &AtomicBool,
    progress: impl FnMut(ScanProgress),
) -> Result<ScanReport> {
    scan_with_exclusions(settings, cancel, progress, &[])
}
/// Hard exclusions take precedence over every root and smart-exclusion policy.
/// Callers should pass the application data directory to prevent self-indexing.
pub fn scan_with_exclusions(
    settings: &Settings,
    cancel: &AtomicBool,
    progress: impl FnMut(ScanProgress),
    excluded_paths: &[PathBuf],
) -> Result<ScanReport> {
    scan_inner(settings, cancel, progress, excluded_paths, None)
}

/// 多根容错扫描的收集式接口，兼容需要一次获得全部条目的调用方。
pub fn scan_resilient_with_exclusions(
    settings: &Settings,
    cancel: &AtomicBool,
    progress: impl FnMut(ScanProgress),
    extra_exclusions: &[PathBuf],
) -> Result<ResilientScanOutcome> {
    let mut entries = Vec::new();
    let mut result = scan_resilient_with_batches(
        settings,
        cancel,
        progress,
        extra_exclusions,
        4096,
        |batch| {
            entries.extend_from_slice(batch);
            Ok(())
        },
    )?;
    if result.online_roots.is_empty() && !result.offline_roots.is_empty() && !result.cancelled {
        let detail = summarize_scan_errors(&result.scan_errors)
            .unwrap_or_else(|| "所有收录根均不可访问".into());
        return Err(PlatformError::InvalidPath(format!(
            "全部收录根均离线或不可访问：{detail}"
        )));
    }
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    result.entries = entries;
    Ok(result)
}

/// 分根遍历，扫描期间逐批交付可读取条目，无需同时保留整个卷的文件清单。
/// 标准模式先扫显式子目录，再扫覆盖它们的根。回调错误立即中断，不能作为某个根离线处理。
pub fn scan_resilient_with_batches(
    settings: &Settings,
    cancel: &AtomicBool,
    on_progress: impl FnMut(ScanProgress),
    extra_exclusions: &[PathBuf],
    batch_size: usize,
    on_batch: impl FnMut(&[FileEntry]) -> Result<()>,
) -> Result<ResilientScanOutcome> {
    scan_resilient_in_order(
        settings,
        cancel,
        on_progress,
        extra_exclusions,
        batch_size,
        ScanOrder::Native,
        on_batch,
    )
}

/// Windows 标准扫描在每一级按文件名排序。由此接口提交的上一条路径可用于续扫。
/// 已略过的前缀不属于本轮覆盖。其索引、范围和卷身份由调用方独立核对。
pub fn scan_resilient_after(
    settings: &Settings,
    cancel: &AtomicBool,
    on_progress: impl FnMut(ScanProgress),
    extra_exclusions: &[PathBuf],
    batch_size: usize,
    after: Option<&Path>,
    on_batch: impl FnMut(&[FileEntry]) -> Result<()>,
) -> Result<ResilientScanOutcome> {
    let order = if cfg!(windows) && settings.mode == SpeedMode::Standard {
        ScanOrder::Ordered(after)
    } else {
        ScanOrder::Native
    };
    scan_resilient_in_order(
        settings,
        cancel,
        on_progress,
        extra_exclusions,
        batch_size,
        order,
        on_batch,
    )
}

#[derive(Clone, Copy)]
enum ScanOrder<'a> {
    Native,
    Ordered(Option<&'a Path>),
}

fn scan_resilient_in_order(
    settings: &Settings,
    cancel: &AtomicBool,
    mut on_progress: impl FnMut(ScanProgress),
    extra_exclusions: &[PathBuf],
    batch_size: usize,
    order: ScanOrder<'_>,
    mut on_batch: impl FnMut(&[FileEntry]) -> Result<()>,
) -> Result<ResilientScanOutcome> {
    check_batch_size(batch_size)?;
    let normalized = settings.normalized()?;
    let exclusions = normalize_exclusions(extra_exclusions)?;
    let mut outcome = ResilientScanOutcome {
        online_complete: true,
        ..ResilientScanOutcome::default()
    };
    let mut roots: Vec<&Scope> = normalized.roots.iter().collect();
    if normalized.mode == SpeedMode::Standard {
        roots.sort_by_key(|scope| std::cmp::Reverse(Path::new(&scope.path).components().count()));
    } else {
        // 单次原生服务请求包含顶层根及其嵌套的各自授权策略。
        roots.retain(|scope| {
            let path = Path::new(&scope.path);
            !normalized.roots.iter().any(|other| {
                let root = Path::new(&other.path);
                !same_path(path, root) && is_within(path, root)
            })
        });
    }
    let single_root = roots.len() == 1;
    // 同一真实路径只属于最具体的已授权根。根顺序保持现有的深度优先顺序。
    let mut resume = match order {
        ScanOrder::Ordered(Some(after)) => {
            let path = normalize_path(after)?;
            if excluded(&path, &exclusions) {
                None
            } else {
                roots
                    .iter()
                    .position(|scope| is_within(&path, Path::new(&scope.path)))
                    .map(|index| (index, path))
            }
        }
        _ => None,
    };
    if resume
        .as_ref()
        .is_some_and(|(index, _)| excluded(Path::new(&roots[*index].path), &exclusions))
    {
        resume = None;
    }
    let mut warnings = Vec::new();
    let mut total = ScanProgress::default();

    for (index, root) in roots.into_iter().enumerate() {
        if resume
            .as_ref()
            .is_some_and(|(resume_index, _)| index < *resume_index)
        {
            continue;
        }
        if cancel.load(Ordering::Acquire) {
            break;
        }
        let root_order = match order {
            ScanOrder::Ordered(_) => ScanOrder::Ordered(
                resume
                    .as_ref()
                    .filter(|(resume_index, _)| index == *resume_index)
                    .map(|(_, path)| path.as_path()),
            ),
            ScanOrder::Native => ScanOrder::Native,
        };
        let root_path = PathBuf::from(&root.path);
        let mut mode = normalized.mode;
        if excluded(&root_path, &exclusions) {
            outcome.root_statuses.push(RootScanStatus {
                root: root_path,
                online: false,
                mode_used: mode,
                entries_count: 0,
                skipped_count: 1,
                error: Some("根目录位于硬排除范围内，已跳过".into()),
            });
            continue;
        }
        let entries = std::cell::Cell::new(0u64);
        let mut callback_error = None;
        let mut last_progress = ScanProgress::default();
        let mut scan_group = |group: &Settings, only_root: Option<&Path>| {
            scan_normalized(
                group,
                cancel,
                |mut sub| {
                    last_progress.visited = sub.visited;
                    last_progress.errors = sub.errors;
                    last_progress.skipped_links = sub.skipped_links;
                    sub.visited += total.visited;
                    sub.indexed += total.indexed;
                    sub.errors += total.errors;
                    sub.skipped_links += total.skipped_links;
                    on_progress(sub);
                },
                &exclusions,
                Some(BatchOutput {
                    size: batch_size,
                    delivered: 0,
                    callback: &mut |batch| {
                        if let Err(error) = on_batch(batch) {
                            callback_error = Some(error);
                            return Err(PlatformError::InvalidSettings(
                                "扫描批次回调未能完成".into(),
                            ));
                        }
                        entries.set(entries.get() + batch.len() as u64);
                        Ok(())
                    },
                }),
                only_root,
                root_order,
            )
        };
        let report_result = (|| {
            probe_root_directory(&root_path)?;
            if mode == SpeedMode::Standard {
                return scan_group(&normalized, Some(&root_path));
            }

            let mut group = Settings {
                roots: normalized
                    .roots
                    .iter()
                    .filter(|scope| is_within(Path::new(&scope.path), &root_path))
                    .cloned()
                    .collect(),
                ..normalized.clone()
            };
            match scan_group(&group, None) {
                Err(PlatformError::UnsupportedMode(reason)) if entries.get() == 0 => {
                    mode = SpeedMode::Standard;
                    group.mode = mode;
                    warnings.push(format!(
                        "根目录 {} 的加速模式不可用，已自动回退标准遍历：{reason}",
                        root_path.display()
                    ));
                    scan_group(&group, None)
                }
                result => result,
            }
        })();
        if let Some(error) = callback_error {
            return Err(error);
        }

        let entries = entries.get();
        total.visited += last_progress.visited;
        total.indexed += entries;
        total.errors += last_progress.errors;
        total.skipped_links += last_progress.skipped_links;

        let result = match report_result {
            Ok(mut report) => {
                let skipped = report.skipped_links
                    + report.skipped_non_utf8
                    + report.skipped_mounts
                    + report.skipped_excluded
                    + report.skipped_special;
                warnings.extend(report.backend_warning);
                outcome.cancelled |= report.cancelled;
                if !report.complete {
                    outcome.online_complete = false;
                    if !report.cancelled && report.errors.is_empty() {
                        report.errors.push(ScanError {
                            path: root_path.to_string_lossy().into_owned(),
                            kind: "incomplete_scan".into(),
                            message: "当前根枚举未结束，覆盖未知".into(),
                        });
                    }
                }
                if single_root && report.complete {
                    outcome.native_checkpoint = report.native_checkpoint;
                }
                let error = summarize_scan_errors(&report.errors);
                let root_failed = entries == 0
                    && !report.cancelled
                    && report
                        .errors
                        .iter()
                        .any(|error| same_path(Path::new(&error.path), &root_path));
                outcome.scan_errors.extend(report.errors);
                if root_failed {
                    Err(error.unwrap_or_else(|| "根目录读取失败".into()))
                } else {
                    Ok((skipped, error))
                }
            }
            Err(error) => {
                let reason = error.to_string();
                outcome.scan_errors.push(ScanError {
                    path: root_path.to_string_lossy().into_owned(),
                    kind: "root_offline".into(),
                    message: reason.clone(),
                });
                Err(reason)
            }
        };
        match result {
            Ok((skipped_count, error)) => {
                outcome.online_roots.push(root_path.clone());
                outcome.root_statuses.push(RootScanStatus {
                    root: root_path,
                    online: true,
                    mode_used: mode,
                    entries_count: entries,
                    skipped_count,
                    error,
                });
            }
            Err(error) => {
                outcome.offline_roots.push(root_path.clone());
                outcome.root_statuses.push(RootScanStatus {
                    root: root_path,
                    online: false,
                    mode_used: mode,
                    entries_count: entries,
                    skipped_count: 0,
                    error: Some(error),
                });
            }
        }
    }

    outcome.cancelled |= cancel.load(Ordering::Acquire);
    outcome.online_complete &= resume.is_none()
        && !outcome.cancelled
        && (outcome.offline_roots.is_empty() || !outcome.online_roots.is_empty());
    if !warnings.is_empty() {
        outcome.backend_warning = Some(warnings.join("；"));
    }
    on_progress(total);
    Ok(outcome)
}

fn summarize_scan_errors(errors: &[ScanError]) -> Option<String> {
    if errors.is_empty() {
        return None;
    }
    let mut message = errors
        .iter()
        .take(3)
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("；");
    if errors.len() > 3 {
        message.push_str(&format!("；共 {} 处读取失败", errors.len()));
    }
    Some(message)
}

fn probe_root_directory(root: &Path) -> Result<()> {
    crate::validate_local_path(root, false)?;
    let meta = std::fs::symlink_metadata(root).map_err(|err| crate::local::io_error(root, err))?;
    if meta.file_type().is_symlink() {
        return Err(PlatformError::InvalidPath(format!(
            "收录根不允许是符号链接：{}",
            root.display()
        )));
    }
    if !meta.is_dir() {
        return Err(PlatformError::InvalidPath(format!(
            "收录根必须是目录：{}",
            root.display()
        )));
    }
    Ok(())
}

#[cfg(windows)]
fn priority_roots(scopes: &[Scope], suggested: &[Scope]) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    for candidate in suggested.iter().chain(scopes) {
        let path = Path::new(&candidate.path);
        let Some(owner) = scope_for(scopes, path) else {
            continue;
        };
        if !is_smart_excluded(owner, path) && !roots.iter().any(|p: &PathBuf| same_path(p, path)) {
            roots.push(path.to_owned());
        }
    }
    roots.sort_by_key(|s| std::cmp::Reverse(s.components().count()));
    roots
}

#[cfg(all(windows, test))]
#[test]
fn redirected_priority_respects_scope_and_deduplicates() {
    let roots = [Scope::new(r"D:\"), Scope::new(r"D:\Data\Desktop")];
    let hints = [
        Scope::new(r"D:\Data\Documents"),
        Scope::new(r"d:\data\desktop"),
        Scope::new(r"C:\Data\Documents"),
        Scope::new(r"D:\node_modules\Documents"),
    ];
    let selected = priority_roots(&roots, &hints);
    assert_eq!(selected.len(), 3);
    assert!(selected.contains(&PathBuf::from(r"D:\Data\Documents")));
    assert!(selected.iter().all(|p| is_within(p, Path::new(r"D:\"))));
}

/// 单独枚举授权范围内的常用目录和收录根直属文件，避免被大盘递归遍历阻塞。
/// 这里只提供优先线索，不以一次短枚举推断文件被删除。
#[cfg(windows)]
pub fn priority_entries(
    settings: &Settings,
    excluded: &Path,
    cancel: &AtomicBool,
) -> Result<Vec<FileEntry>> {
    let settings = settings.normalized()?;
    let mut out = Vec::new();
    for candidate in priority_roots(&settings.roots, &crate::suggested_roots()) {
        let root = candidate.as_path();
        let Some(scope) = scope_for(&settings.roots, root) else {
            continue;
        };
        if cancel.load(Ordering::Acquire) || out.len() >= 16384 {
            break;
        }
        if is_within(root, excluded) {
            continue;
        }
        let Ok(held) = crate::local::imp::guard(root, false) else {
            continue;
        };
        let Some(handle) = held.handles.last() else {
            continue;
        };
        let owner = Path::new(&scope.path);
        if let Some(expected) = settings.root_identity(owner) {
            let revision = if same_path(root, owner) {
                FileRevision::from_file(handle)
            } else {
                FileRevision::at_path(owner)
            };
            if revision.map(|r| r.identity).ok() != Some(expected) {
                continue;
            }
        }
        let Ok(items) = std::fs::read_dir(root) else {
            continue;
        };
        for item in items.take(4096).flatten() {
            if cancel.load(Ordering::Acquire) || out.len() >= 16384 {
                break;
            }
            if !item.file_type().is_ok_and(|f| f.is_file()) {
                continue;
            }
            let path = item.path();
            if is_within(&path, excluded) || is_smart_excluded(scope, &path) {
                continue;
            }
            if let Ok(Some(file)) = implementation::inspect(scope, &path) {
                if !file.is_dir {
                    out.push(file);
                }
            }
        }
    }
    Ok(out)
}

/// 用与标准扫描一致的范围、类型和本地边界核对一条通知路径。
/// 根目录不可用、路径存在链接或读取失败时返回错误，由调用方保留旧代次并校准。
pub fn inspect_scoped_entry(
    settings: &Settings,
    path: &Path,
    excluded_paths: &[PathBuf],
) -> Result<Option<FileEntry>> {
    let settings = settings.normalized()?;
    let path = normalize_path(path)?;
    let Some(scope) = scope_for(&settings.roots, &path) else {
        return Ok(None);
    };
    for excluded in excluded_paths {
        if is_within(&path, &normalize_path(excluded)?) {
            return Ok(None);
        }
    }
    if is_smart_excluded(scope, &path) {
        return Ok(None);
    }
    implementation::inspect(scope, &path)
}

/// 在调用方已完成范围匹配、智能排除与硬排除过滤后，直接按既有本地安全约束读取单条元数据。
#[cfg(windows)]
pub(crate) fn inspect_entry_under_scope(scope: &Scope, path: &Path) -> Result<Option<FileEntry>> {
    implementation::inspect(scope, path)
}

/// 有界批量遍历。结果在回调中交付，返回报告只携带覆盖和错误状态。
/// 中断时交付已完成的最后一批，调用方决定能否将部分结果作为初次索引发布。
pub fn scan_with_batches(
    settings: &Settings,
    cancel: &AtomicBool,
    progress: impl FnMut(ScanProgress),
    excluded_paths: &[PathBuf],
    batch_size: usize,
    mut on_batch: impl FnMut(&[FileEntry]) -> Result<()>,
) -> Result<ScanReport> {
    check_batch_size(batch_size)?;
    scan_inner(
        settings,
        cancel,
        progress,
        excluded_paths,
        Some(BatchOutput {
            size: batch_size,
            delivered: 0,
            callback: &mut on_batch,
        }),
    )
}

fn check_batch_size(batch_size: usize) -> Result<()> {
    if batch_size == 0 {
        return Err(PlatformError::InvalidSettings(
            "扫描批次大小必须大于零".into(),
        ));
    }
    Ok(())
}

type BatchCallback<'a> = dyn FnMut(&[FileEntry]) -> Result<()> + 'a;

struct BatchOutput<'a> {
    size: usize,
    delivered: u64,
    callback: &'a mut BatchCallback<'a>,
}

impl BatchOutput<'_> {
    fn flush(&mut self, entries: &mut Vec<FileEntry>) -> Result<()> {
        if !entries.is_empty() {
            (self.callback)(entries)?;
            self.delivered += entries.len() as u64;
            entries.clear();
        }
        Ok(())
    }
}

fn scan_inner(
    settings: &Settings,
    cancel: &AtomicBool,
    progress: impl FnMut(ScanProgress),
    excluded_paths: &[PathBuf],
    output: Option<BatchOutput<'_>>,
) -> Result<ScanReport> {
    scan_normalized(
        &settings.normalized()?,
        cancel,
        progress,
        &normalize_exclusions(excluded_paths)?,
        output,
        None,
        ScanOrder::Native,
    )
}

fn normalize_exclusions(excluded_paths: &[PathBuf]) -> Result<Vec<PathBuf>> {
    excluded_paths.iter().map(|p| normalize_path(p)).collect()
}

fn scan_normalized(
    settings: &Settings,
    cancel: &AtomicBool,
    mut progress: impl FnMut(ScanProgress),
    exclusions: &[PathBuf],
    mut output: Option<BatchOutput<'_>>,
    only_root: Option<&Path>,
    _order: ScanOrder<'_>,
) -> Result<ScanReport> {
    if !cfg!(windows)
        && matches!(
            settings.mode,
            SpeedMode::FastService | SpeedMode::OnDemandElevated
        )
    {
        return Err(PlatformError::UnsupportedMode(settings.mode.to_string()));
    }
    let mut report = ScanReport {
        complete: true,
        ..ScanReport::default()
    };
    let mut state = ScanProgress::default();
    if cancel.load(Ordering::Acquire) {
        report.cancelled = true;
        report.complete = false;
        progress(state);
        return Ok(report);
    }
    match settings.mode {
        #[cfg(windows)]
        SpeedMode::Standard if matches!(_order, ScanOrder::Ordered(_)) => {
            let ScanOrder::Ordered(after) = _order else {
                unreachable!()
            };
            implementation::walk_ordered(
                &settings.roots,
                only_root,
                exclusions,
                cancel,
                &mut report,
                &mut state,
                &mut progress,
                &mut output,
                after,
            )?;
        }
        SpeedMode::Standard => implementation::walk(
            &settings.roots,
            only_root,
            exclusions,
            cancel,
            &mut report,
            &mut state,
            &mut progress,
            &mut output,
        )?,
        #[cfg(windows)]
        SpeedMode::FastService => implementation::walk_fast_service(
            settings,
            exclusions,
            cancel,
            &mut report,
            &mut state,
            &mut progress,
            &mut output,
        )?,
        #[cfg(windows)]
        SpeedMode::OnDemandElevated => implementation::walk_native(
            settings,
            exclusions,
            cancel,
            &mut report,
            &mut state,
            &mut progress,
            &mut output,
        )?,
        #[cfg(not(windows))]
        _ => return Err(PlatformError::UnsupportedMode(settings.mode.to_string())),
    }
    if let Some(batch) = &mut output {
        batch.flush(&mut report.entries)?;
    }
    if cancel.load(Ordering::Acquire) {
        report.cancelled = true;
    }
    report.complete &= !report.cancelled && report.errors.is_empty();
    if !report.complete {
        report.native_checkpoint = None;
    }
    report.entries.sort_by(|a, b| a.path.cmp(&b.path));
    state.indexed = indexed_count(&report, &output);
    state.errors = report.errors.len() as u64;
    state.skipped_links = report.skipped_links;
    state.current_path = None;
    progress(state);
    Ok(report)
}
fn excluded(path: &Path, hard: &[PathBuf]) -> bool {
    hard.iter().any(|p| is_within(path, p))
}
#[cfg(target_os = "linux")]
fn nested_selected(path: &Path, current_root: &Path, scopes: &[Scope]) -> bool {
    scopes.iter().any(|s| {
        !same_path(Path::new(&s.path), current_root) && same_path(Path::new(&s.path), path)
    })
}

#[cfg(any(target_os = "linux", windows))]
fn ordered_scopes<'a>(scopes: &'a [Scope], only_root: Option<&Path>) -> Vec<&'a Scope> {
    let mut roots: Vec<_> = scopes
        .iter()
        .filter(|scope| only_root.is_none_or(|root| same_path(root, Path::new(&scope.path))))
        .collect();
    roots.sort_by_key(|scope| std::cmp::Reverse(Path::new(&scope.path).components().count()));
    roots
}
fn notify(
    path: &Path,
    state: &mut ScanProgress,
    report: &mut ScanReport,
    progress: &mut impl FnMut(ScanProgress),
    output: &mut Option<BatchOutput<'_>>,
) -> Result<()> {
    notify_with_stride(path, state, report, progress, output, 1)
}

#[cfg(windows)]
fn notify_ordered(
    path: &Path,
    state: &mut ScanProgress,
    report: &mut ScanReport,
    progress: &mut impl FnMut(ScanProgress),
    output: &mut Option<BatchOutput<'_>>,
) -> Result<()> {
    notify_with_stride(path, state, report, progress, output, 128)
}

fn notify_with_stride(
    path: &Path,
    state: &mut ScanProgress,
    report: &mut ScanReport,
    progress: &mut impl FnMut(ScanProgress),
    output: &mut Option<BatchOutput<'_>>,
    stride: u64,
) -> Result<()> {
    if let Some(batch) = output
        .as_mut()
        .filter(|batch| report.entries.len() >= batch.size)
    {
        batch.flush(&mut report.entries)?;
    }
    state.visited += 1;
    if !state.visited.is_multiple_of(stride) {
        return Ok(());
    }
    state.indexed = indexed_count(report, output);
    state.errors = report.errors.len() as u64;
    state.skipped_links = report.skipped_links;
    state.current_path = path.to_str().map(str::to_owned);
    progress(state.clone());
    Ok(())
}

fn indexed_count(report: &ScanReport, output: &Option<BatchOutput<'_>>) -> u64 {
    report.entries.len() as u64 + output.as_ref().map_or(0, |batch| batch.delivered)
}

#[cfg(all(test, windows))]
mod resume_tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new() -> Self {
            let nonce = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path =
                std::env::temp_dir().join(format!("xs-scan-resume-{}-{nonce}", std::process::id()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn scan_paths(
        settings: &Settings,
        after: Option<&Path>,
    ) -> (Vec<PathBuf>, ResilientScanOutcome) {
        let mut paths = Vec::new();
        let report = scan_resilient_after(
            settings,
            &AtomicBool::new(false),
            |_| {},
            &[],
            2,
            after,
            |batch| {
                paths.extend(batch.iter().map(|entry| PathBuf::from(&entry.path)));
                Ok(())
            },
        )
        .unwrap();
        (paths, report)
    }

    #[test]
    fn standard_resume_enters_committed_directory_and_survives_deleted_cursor() {
        let tmp = TestDirectory::new();
        let root = tmp.path();
        let directory = root.join("a");
        fs::create_dir(&directory).unwrap();
        let z = root.join("z.txt");
        let b = directory.join("b.txt");
        let a = directory.join("a.txt");
        for path in [&z, &b, &a] {
            fs::write(path, []).unwrap();
        }
        let settings = Settings {
            roots: vec![Scope::new(root.to_str().unwrap())],
            ..Settings::default()
        };
        let (paths, report) = scan_paths(&settings, None);
        assert!(report.online_complete);
        assert_eq!(
            paths,
            [
                root.to_path_buf(),
                directory.clone(),
                a.clone(),
                b.clone(),
                z.clone()
            ]
        );

        let (paths, report) = scan_paths(&settings, Some(&directory));
        assert_eq!(paths, [a.clone(), b.clone(), z.clone()]);
        assert!(!report.online_complete && report.scan_errors.is_empty());

        fs::remove_file(&a).unwrap();
        let (paths, report) = scan_paths(&settings, Some(&a));
        assert_eq!(paths, [b, z]);
        assert_eq!(report.online_roots, [root.to_path_buf()]);
        assert!(!report.online_complete && report.scan_errors.is_empty());
    }

    #[test]
    fn resume_uses_deepest_scope_and_matches_ancestor_components() {
        let tmp = TestDirectory::new();
        let root = tmp.path();
        let a = root.join("a");
        let extra = root.join("b");
        let aa = a.join("a");
        let same_name_earlier = aa.join("c.txt");
        let earlier_root_doc = extra.join("a.txt");
        for dir in [&aa, &extra] {
            fs::create_dir_all(dir).unwrap();
        }
        let cursor = a.join("c.txt");
        let last = a.join("z.txt");
        let parent_file = root.join("p.txt");
        for file in [
            &earlier_root_doc,
            &same_name_earlier,
            &last,
            &cursor,
            &parent_file,
        ] {
            fs::write(file, []).unwrap();
        }
        let settings = Settings {
            roots: [extra.as_path(), root, a.as_path()]
                .into_iter()
                .map(|root| Scope::new(root.to_str().unwrap()))
                .collect(),
            ..Settings::default()
        };
        let (paths_before, _) = scan_paths(&settings, None);
        let cursor_offset = paths_before
            .iter()
            .position(|path| path == &cursor)
            .unwrap();
        let (paths, report) = scan_paths(&settings, Some(&cursor));
        assert_eq!(paths, paths_before[cursor_offset + 1..]);
        assert!(paths.contains(&last) && paths.contains(&parent_file));
        assert!(!paths.contains(&same_name_earlier));
        assert!(report.online_roots.contains(&a));
        assert!(!report.online_complete && report.scan_errors.is_empty());
    }
}

#[cfg(target_os = "linux")]
mod implementation {
    use super::*;
    use crate::local::imp::{self, Child, DirStream, LocalNode};
    use crate::volume::mount_info;
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    struct Frame {
        node: LocalNode,
        path: PathBuf,
        stream: DirStream,
    }

    pub(super) fn inspect(scope: &Scope, path: &Path) -> Result<Option<FileEntry>> {
        let root = Path::new(&scope.path);
        let mut node = imp::resolve(root, false)?.expect("缺失路径必须返回错误");
        if !node.is_dir() {
            return Err(PlatformError::InvalidPath("收录根必须是目录".into()));
        }
        let root_mount = node.mount_id;
        let root_identity = crate::revision::imp::from_stat(&node.stat).identity;
        let relative = path.strip_prefix(root).expect("已检查范围包含关系");
        let mounts = mount_info()?;
        let mut current = root.to_owned();
        let verify_root = || {
            if FileRevision::at_path(root)?.identity != root_identity {
                return Err(PlatformError::InvalidPath(
                    "收录根目录在核对时发生变化".into(),
                ));
            }
            Ok(())
        };
        for part in relative {
            current.push(part);
            let name = CString::new(part.as_bytes())
                .map_err(|_| PlatformError::InvalidPath("文件名含 NUL".into()))?;
            node = match imp::open_child(&node, &name, &current, Some(root_mount), &mounts) {
                Ok(Child::OtherMount) => return Ok(None),
                Ok(Child::Node(child)) => child,
                Err(PlatformError::Io { source, .. })
                    if source.kind() == std::io::ErrorKind::NotFound =>
                {
                    verify_root()?;
                    return Ok(None);
                }
                Err(error) => return Err(error),
            };
            if node.is_link() {
                return Err(PlatformError::InvalidPath(format!(
                    "不允许使用符号链接：{}",
                    current.display()
                )));
            }
        }
        verify_root()?;
        Ok(
            ((node.is_file() || node.is_dir()) && scope.accepts(path, node.is_dir()))
                .then(|| entry(path, &node, &scope.path)),
        )
    }
    pub fn walk(
        scopes: &[Scope],
        only_root: Option<&Path>,
        hard: &[PathBuf],
        cancel: &AtomicBool,
        report: &mut ScanReport,
        state: &mut ScanProgress,
        progress: &mut impl FnMut(ScanProgress),
        output: &mut Option<BatchOutput<'_>>,
    ) -> Result<()> {
        if scopes.is_empty() {
            return Ok(());
        }
        let mounts = mount_info()?;
        for scope in ordered_scopes(scopes, only_root) {
            if cancel.load(Ordering::Acquire) {
                report.cancelled = true;
                break;
            }
            let root = PathBuf::from(&scope.path);
            if excluded(&root, hard) {
                report.skipped_excluded += 1;
                continue;
            }
            let node = match imp::resolve(&root, false) {
                Ok(Some(n)) => n,
                Ok(None) => unreachable!(),
                Err(e) => {
                    report.error(&root, e);
                    continue;
                }
            };
            if !node.is_dir() {
                report.error(
                    &root,
                    PlatformError::InvalidPath("Selected root is not a directory".into()),
                );
                continue;
            }
            let root_mount = node.mount_id;
            report.entries.push(entry(&root, &node, &scope.path));
            notify(&root, state, report, progress, output)?;
            if cancel.load(Ordering::Acquire) {
                report.cancelled = true;
                break;
            }
            let stream = match DirStream::new(&node, &root) {
                Ok(s) => s,
                Err(e) => {
                    report.error(&root, e);
                    continue;
                }
            };
            let mut stack = vec![Frame {
                node,
                path: root.clone(),
                stream,
            }];
            while !stack.is_empty() {
                if cancel.load(Ordering::Acquire) {
                    report.cancelled = true;
                    break;
                }
                let frame = stack.last_mut().unwrap();
                let name = match frame.stream.next() {
                    None => {
                        stack.pop();
                        continue;
                    }
                    Some(Err(e)) => {
                        report.error(&frame.path, crate::local::io_error(&frame.path, e));
                        stack.pop();
                        continue;
                    }
                    Some(Ok(name)) => name,
                };
                let Some(text) = name.to_str() else {
                    report.skipped_non_utf8 += 1;
                    report.complete = false;
                    report.errors.push(ScanError {
                        path: frame.path.to_string_lossy().into_owned(),
                        kind: "non_utf8".into(),
                        message: format!("文件名不是有效的 UTF-8，已跳过：{name:?}"),
                    });
                    continue;
                };
                let path = frame.path.join(text);
                if excluded(&path, hard) {
                    report.skipped_excluded += 1;
                    continue;
                }
                if nested_selected(&path, &root, scopes) {
                    continue;
                }
                let policy = scope_for(scopes, &path).unwrap_or(scope);
                if is_smart_excluded(policy, &path) {
                    report.skipped_excluded += 1;
                    continue;
                }
                let name = CString::new(name.as_bytes())
                    .map_err(|_| PlatformError::InvalidPath("NUL in filename".into()))?;
                let child =
                    match imp::open_child(&frame.node, &name, &path, Some(root_mount), &mounts) {
                        Ok(Child::OtherMount) => {
                            report.skipped_mounts += 1;
                            continue;
                        }
                        Ok(Child::Node(n)) => n,
                        Err(e) => {
                            report.error(&path, e);
                            notify(&path, state, report, progress, output)?;
                            continue;
                        }
                    };
                if child.is_link() {
                    report.skipped_links += 1;
                    notify(&path, state, report, progress, output)?;
                    continue;
                }
                if !child.is_dir() && !child.is_file() {
                    report.skipped_special += 1;
                    notify(&path, state, report, progress, output)?;
                    continue;
                }
                if policy.accepts(&path, child.is_dir()) {
                    report.entries.push(entry(&path, &child, &policy.path));
                }
                notify(&path, state, report, progress, output)?;
                if child.is_dir() {
                    if cancel.load(Ordering::Acquire) {
                        report.cancelled = true;
                        break;
                    }
                    match DirStream::new(&child, &path) {
                        Ok(stream) => stack.push(Frame {
                            node: child,
                            path,
                            stream,
                        }),
                        Err(e) => report.error(&path, e),
                    }
                }
            }
            if report.cancelled {
                break;
            }
        }
        Ok(())
    }
    fn entry(path: &Path, node: &LocalNode, _source: &str) -> FileEntry {
        FileEntry {
            path: path.to_str().expect("validated UTF-8").into(),
            size: if node.is_file() {
                node.stat.st_size.max(0) as u64
            } else {
                0
            },
            modified: node.stat.st_mtime,
            is_dir: node.is_dir(),
            source: "local".into(),
            revision: Some(crate::revision::imp::from_stat(&node.stat)),
            created: None,
            attributes: None,
        }
    }
}

#[cfg(windows)]
mod implementation {
    use super::*;
    use crate::local::imp::{file_info, guard, open_scanner_child};
    use crate::settings::smart_excluded_name;
    use std::ffi::OsString;
    use std::io;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
    };
    struct Frame {
        _guard: Option<std::fs::File>,
        path: PathBuf,
        stream: DirectoryNames,
        // 只有和断点前缀完全相同的目录才需要比较剩余组件。
        boundary_depth: Option<usize>,
    }

    // 遍历单个目录时只持有一个迭代器，避免每个目录为 Windows 枚举句柄另作堆分配。
    #[allow(clippy::large_enum_variant)]
    enum DirectoryNames {
        Native(std::fs::ReadDir),
        Sorted(std::vec::IntoIter<OsString>),
    }

    impl DirectoryNames {
        fn open(
            path: &Path,
            cancel: &AtomicBool,
            report: &mut ScanReport,
            ordered: bool,
        ) -> io::Result<Self> {
            let stream = std::fs::read_dir(path)?;
            if !ordered {
                return Ok(Self::Native(stream));
            }
            // 只保留本目录下的相对名称，不复制整棵子树的路径或元数据。
            let mut names = Vec::new();
            for item in stream {
                if cancel.load(Ordering::Acquire) {
                    break;
                }
                match item {
                    Ok(entry) => names.push(entry.file_name()),
                    Err(error) => {
                        report.error(path, crate::local::io_error(path, error));
                        break;
                    }
                }
            }
            names.sort_unstable();
            Ok(Self::Sorted(names.into_iter()))
        }

        fn next(&mut self) -> Option<io::Result<OsString>> {
            match self {
                Self::Native(stream) => stream
                    .next()
                    .map(|item| item.map(|entry| entry.file_name())),
                Self::Sorted(names) => names.next().map(Ok),
            }
        }
    }

    pub(super) fn inspect(scope: &Scope, path: &Path) -> Result<Option<FileEntry>> {
        let root = Path::new(&scope.path);
        let root_guard = guard(root, false)?;
        let root_info = file_info(root_guard.handles.last().expect("已验证根目录"), root)?;
        if root_info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY == 0 {
            return Err(PlatformError::InvalidPath("收录根必须是目录".into()));
        }
        let held = match guard(path, false) {
            Ok(guard) => guard,
            Err(PlatformError::Io { source, .. })
                if source.kind() == std::io::ErrorKind::NotFound =>
            {
                return Ok(None)
            }
            Err(error) => return Err(error),
        };
        let file = held.handles.last().expect("已验证文件");
        let info = file_info(file, path)?;
        if info.dwVolumeSerialNumber != root_info.dwVolumeSerialNumber {
            return Ok(None);
        }
        Ok(scope
            .accepts(path, info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0)
            .then(|| entry(path, &info, file)))
    }

    pub(super) fn walk_native(
        settings: &Settings,
        hard: &[PathBuf],
        cancel: &AtomicBool,
        report: &mut ScanReport,
        state: &mut ScanProgress,
        progress: &mut impl FnMut(ScanProgress),
        output: &mut Option<BatchOutput<'_>>,
    ) -> Result<()> {
        let [scope] = settings.roots.as_slice() else {
            return Err(PlatformError::UnsupportedMode(
                "极速模式每次只接受一个显式授权的完整卷".into(),
            ));
        };
        let root = Path::new(&scope.path);
        if root.components().count() != 2 {
            return Err(PlatformError::UnsupportedMode(
                "极速模式要求完整盘符根，目录范围请使用标准模式".into(),
            ));
        }
        if hard
            .iter()
            .any(|path| is_within(path, root) || is_within(root, path))
        {
            return Err(PlatformError::UnsupportedMode(
                "极速模式的数据目录与硬排除目录必须在所选卷以外".into(),
            ));
        }
        let opened = crate::NativeVolume::open(settings, root).and_then(|mut volume| {
            // 不同盘符也可能指向同一个文件系统对象。输出目录必须在实际卷外。
            for excluded in hard {
                let drive: PathBuf = excluded.components().take(2).collect();
                if FileRevision::at_path(&drive)?.identity.volume == volume.volume_id() {
                    return Err(PlatformError::UnsupportedMode(
                        "极速模式的数据目录必须在另一个本地卷上".into(),
                    ));
                }
            }
            let start = volume.journal_status()?;
            let page = volume.enumerate_page(0)?;
            Ok((volume, start, page))
        });
        let (mut volume, start, mut page) = match opened {
            Ok(opened) => opened,
            Err(error) => {
                // 目录扫描的授权范围与设置一致。只在 ReFS 设备明确报告无原生支持时回落。
                if matches!(error, PlatformError::Io { ref source, .. } if native_unavailable(source))
                    && crate::volume::windows_volume(scope.path.clone())
                        .filesystem
                        .eq_ignore_ascii_case("ReFS")
                {
                    report.backend_warning =
                        Some(format!("ReFS 原生日志不可用，已使用目录扫描：{error}"));
                    let mut fallback_exclusions = hard.to_vec();
                    fallback_exclusions.push(root.join("System Volume Information"));
                    return walk(
                        &settings.roots,
                        None,
                        &fallback_exclusions,
                        cancel,
                        report,
                        state,
                        progress,
                        output,
                    );
                }
                return Err(error);
            }
        };
        if let Some(entry) = inspect(scope, root)? {
            report.entries.push(entry);
            notify(root, state, report, progress, output)?;
        }
        while let Some(batch) = page {
            for record in batch.records {
                if cancel.load(Ordering::Acquire) {
                    report.cancelled = true;
                    return Ok(());
                }
                if record.attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                    report.skipped_links += 1;
                    continue;
                }
                let paths = match volume.record_paths(&record) {
                    Ok(paths) => paths,
                    Err(error) => {
                        report.error(root, error);
                        return Ok(());
                    }
                };
                if paths.is_empty() {
                    report.skipped_excluded += 1;
                }
                for path in paths {
                    if same_path(&path, root) {
                        continue;
                    }
                    match inspect(scope, &path) {
                        Ok(Some(entry))
                            if entry.revision.is_some_and(|revision| {
                                revision.identity.object == record.object
                            }) =>
                        {
                            report.entries.push(entry);
                        }
                        Err(PlatformError::InvalidPath(message))
                            if message.starts_with("Reparse point refused") =>
                        {
                            report.skipped_links += 1;
                        }
                        Ok(_) => {
                            report.error(
                                &path,
                                PlatformError::InvalidPath(
                                    "原生目录记录与当前文件对象不一致".into(),
                                ),
                            );
                            return Ok(());
                        }
                        Err(error) => {
                            report.error(&path, error);
                            return Ok(());
                        }
                    }
                    notify(&path, state, report, progress, output)?;
                }
            }
            page = match volume.enumerate_page(batch.next) {
                Ok(page) => page,
                Err(error) => {
                    report.error(root, error);
                    return Ok(());
                }
            };
        }
        let finish = match volume.journal_status() {
            Ok(status) => status,
            Err(error) => {
                report.error(root, error);
                return Ok(());
            }
        };
        if start != finish {
            report.error(
                root,
                PlatformError::InvalidPath("原生日志在扫描期间发生变化，需要重新校准".into()),
            );
            return Ok(());
        }
        report.native_checkpoint = Some(NativeCheckpoint {
            volume_id: volume.device_id().to_owned(),
            journal_id: finish.id,
            cursor: finish.next,
        });
        Ok(())
    }

    pub(super) fn walk_fast_service(
        settings: &Settings,
        hard: &[PathBuf],
        cancel: &AtomicBool,
        report: &mut ScanReport,
        state: &mut ScanProgress,
        progress: &mut impl FnMut(ScanProgress),
        output: &mut Option<BatchOutput<'_>>,
    ) -> Result<()> {
        walk_fast_service_at(
            crate::service_windows::FAST_SERVICE_PIPE_NAME,
            settings,
            hard,
            cancel,
            report,
            state,
            progress,
            output,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn walk_fast_service_at(
        pipe_name: &str,
        settings: &Settings,
        hard: &[PathBuf],
        cancel: &AtomicBool,
        report: &mut ScanReport,
        state: &mut ScanProgress,
        progress: &mut impl FnMut(ScanProgress),
        output: &mut Option<BatchOutput<'_>>,
    ) -> Result<()> {
        const FAST_SERVICE_SCAN_TIMEOUT_MS: u32 = 120_000;

        // 1. 先检查只读常驻服务连通性与只读协议版本，服务不可达时明确报错，绝不伪造空结果。
        let ping =
            crate::service_windows::query_service_pipe_ping_at(pipe_name).map_err(|err| {
                PlatformError::UnsupportedMode(format!(
                "极速只读服务未安装或未运行，请安装启动服务或切回标准遍历模式（连接失败：{err}）"
            ))
            })?;
        if ping.protocol_version != crate::service_windows::FAST_SERVICE_PROTOCOL_VERSION
            || !ping.read_only
        {
            return Err(PlatformError::UnsupportedMode(format!(
                "极速只读服务协议不匹配（版本 {}，只读={}），请升级服务或切回标准遍历模式",
                ping.protocol_version, ping.read_only
            )));
        }

        if settings.roots.is_empty() {
            return Err(PlatformError::UnsupportedMode(
                "极速只读服务模式需要至少一个显式授权目录或卷根".into(),
            ));
        }

        // 2. 提取顶层授权根（嵌套子 Scope 由覆盖其的顶层请求一并携带并按最长前缀套用规则）。
        let top_roots: Vec<&Scope> = settings
            .roots
            .iter()
            .filter(|scope| {
                let p = Path::new(&scope.path);
                !settings.roots.iter().any(|other| {
                    let o = Path::new(&other.path);
                    !same_path(p, o) && is_within(p, o)
                })
            })
            .collect();

        let mut seen_paths = std::collections::BTreeSet::new();
        let mut warnings = Vec::new();
        let mut single_checkpoint = None;

        // 3. 逐授权根通过命名管道发起流式只读扫描，并在客户端二次执行扩展名、智能排除与硬排除边界过滤。
        for scope in &top_roots {
            if cancel.load(Ordering::Acquire) {
                report.cancelled = true;
                report.complete = false;
                break;
            }
            let request = crate::service_windows::ServiceRequest::ScanRoot {
                settings: settings.clone(),
                root: scope.path.clone(),
                excluded_paths: hard.to_vec(),
            };
            let sub = match crate::service_windows::client_scan_root_at(
                pipe_name,
                &request,
                cancel,
                FAST_SERVICE_SCAN_TIMEOUT_MS,
            ) {
                Ok(streamed) => streamed.report,
                Err(PlatformError::Io { ref source, .. })
                    if source.kind() == std::io::ErrorKind::Interrupted
                        && cancel.load(Ordering::Acquire) =>
                {
                    report.cancelled = true;
                    report.complete = false;
                    break;
                }
                Err(PlatformError::UnsupportedMode(message)) => {
                    report.error(
                        Path::new(&scope.path),
                        PlatformError::UnsupportedMode(message),
                    );
                    continue;
                }
                Err(err) => {
                    return Err(PlatformError::UnsupportedMode(format!(
                        "极速只读服务流式通信中断，请检查服务状态或切回标准遍历模式（{err}）"
                    )));
                }
            };

            report.skipped_links += sub.skipped_links;
            report.skipped_non_utf8 += sub.skipped_non_utf8;
            report.skipped_mounts += sub.skipped_mounts;
            report.skipped_excluded += sub.skipped_excluded;
            report.skipped_special += sub.skipped_special;
            if !sub.errors.is_empty() {
                report.errors.extend(sub.errors);
                report.complete = false;
            }
            if sub.cancelled {
                report.cancelled = true;
                report.complete = false;
            }
            if !sub.complete {
                report.complete = false;
            }
            if let Some(warning) = sub.backend_warning {
                warnings.push(warning);
            }
            if top_roots.len() == 1 && sub.complete {
                single_checkpoint = sub.native_checkpoint;
            }
            for entry in sub.entries {
                if cancel.load(Ordering::Acquire) {
                    report.cancelled = true;
                    report.complete = false;
                    break;
                }
                let Ok(path) = normalize_path(Path::new(&entry.path)) else {
                    report.skipped_excluded += 1;
                    continue;
                };
                if excluded(&path, hard) {
                    report.skipped_excluded += 1;
                    continue;
                }
                let Some(policy) = scope_for(&settings.roots, &path) else {
                    report.skipped_excluded += 1;
                    continue;
                };
                if is_smart_excluded(policy, &path) || !policy.accepts(&path, entry.is_dir) {
                    report.skipped_excluded += 1;
                    continue;
                }
                let key = entry.path.to_ascii_lowercase();
                if !seen_paths.insert(key) {
                    continue;
                }
                report.entries.push(entry);
                notify(&path, state, report, progress, output)?;
            }
        }

        if !warnings.is_empty() {
            report.backend_warning = Some(warnings.join("；"));
        }
        report.native_checkpoint = single_checkpoint;
        Ok(())
    }

    fn native_unavailable(error: &std::io::Error) -> bool {
        use windows_sys::Win32::Foundation::{
            ERROR_INVALID_FUNCTION, ERROR_JOURNAL_NOT_ACTIVE, ERROR_NOT_SUPPORTED,
        };
        error.raw_os_error().is_some_and(|code| {
            matches!(
                code as u32,
                ERROR_INVALID_FUNCTION | ERROR_JOURNAL_NOT_ACTIVE | ERROR_NOT_SUPPORTED
            )
        })
    }
    // 各平台遍历接口统一传递范围、取消和进度回调。
    #[allow(clippy::too_many_arguments)]
    pub fn walk(
        scopes: &[Scope],
        only_root: Option<&Path>,
        hard: &[PathBuf],
        cancel: &AtomicBool,
        report: &mut ScanReport,
        state: &mut ScanProgress,
        progress: &mut impl FnMut(ScanProgress),
        output: &mut Option<BatchOutput<'_>>,
    ) -> Result<()> {
        walk_with_order(
            scopes,
            only_root,
            hard,
            cancel,
            report,
            state,
            progress,
            output,
            ScanOrder::Native,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn walk_ordered(
        scopes: &[Scope],
        only_root: Option<&Path>,
        hard: &[PathBuf],
        cancel: &AtomicBool,
        report: &mut ScanReport,
        state: &mut ScanProgress,
        progress: &mut impl FnMut(ScanProgress),
        output: &mut Option<BatchOutput<'_>>,
        after: Option<&Path>,
    ) -> Result<()> {
        walk_with_order(
            scopes,
            only_root,
            hard,
            cancel,
            report,
            state,
            progress,
            output,
            ScanOrder::Ordered(after),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn walk_with_order(
        scopes: &[Scope],
        only_root: Option<&Path>,
        hard: &[PathBuf],
        cancel: &AtomicBool,
        report: &mut ScanReport,
        state: &mut ScanProgress,
        progress: &mut impl FnMut(ScanProgress),
        output: &mut Option<BatchOutput<'_>>,
        order: ScanOrder<'_>,
    ) -> Result<()> {
        let ordered = matches!(order, ScanOrder::Ordered(_));
        for scope in ordered_scopes(scopes, only_root) {
            if cancel.load(Ordering::Acquire) {
                report.cancelled = true;
                break;
            }
            let root = PathBuf::from(&scope.path);
            if excluded(&root, hard) {
                report.skipped_excluded += 1;
                continue;
            }
            let held = match guard(&root, false) {
                Ok(g) => g,
                Err(e) => {
                    report.error(&root, e);
                    continue;
                }
            };
            let root_file = held.handles.last().expect("已验证收录根");
            let info = match file_info(root_file, &root) {
                Ok(i) => i,
                Err(e) => {
                    report.error(&root, e);
                    continue;
                }
            };
            if info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY == 0 {
                report.error(
                    &root,
                    PlatformError::InvalidPath("Selected root must be a directory".into()),
                );
                continue;
            }
            let serial = info.dwVolumeSerialNumber;
            let boundary = match order {
                ScanOrder::Ordered(Some(after)) if is_within(after, &root) => Some(
                    after
                        .components()
                        .skip(root.components().count())
                        .map(|part| part.as_os_str())
                        .collect::<Vec<_>>(),
                ),
                _ => None,
            };
            if boundary.is_none() {
                report.entries.push(entry(&root, &info, root_file));
                notify(&root, state, report, progress, output)?;
            }
            if cancel.load(Ordering::Acquire) {
                report.cancelled = true;
                break;
            }
            let stream = match DirectoryNames::open(&root, cancel, report, ordered) {
                Ok(s) => s,
                Err(e) => {
                    report.error(&root, crate::local::io_error(&root, e));
                    continue;
                }
            };
            let mut stack = vec![Frame {
                _guard: None,
                path: root.clone(),
                stream,
                boundary_depth: boundary.as_ref().map(|_| 0),
            }];
            let nested_roots: Vec<&Path> = scopes
                .iter()
                .map(|scope| Path::new(&scope.path))
                .filter(|path| !same_path(path, &root) && is_within(path, &root))
                .collect();
            while !stack.is_empty() {
                if cancel.load(Ordering::Acquire) {
                    report.cancelled = true;
                    break;
                }
                let frame = stack.last_mut().unwrap();
                let name = match frame.stream.next() {
                    None => {
                        stack.pop();
                        continue;
                    }
                    Some(Err(e)) => {
                        report.error(&frame.path, crate::local::io_error(&frame.path, e));
                        stack.pop();
                        continue;
                    }
                    Some(Ok(v)) => v,
                };
                let depth = frame.boundary_depth;
                let cutoff = depth.and_then(|depth| boundary.as_ref()?.get(depth));
                let child_boundary_depth = match cutoff.map(|cutoff| name.as_os_str().cmp(cutoff)) {
                    Some(std::cmp::Ordering::Less) => continue,
                    Some(std::cmp::Ordering::Equal) => depth.map(|depth| depth + 1),
                    _ => None,
                };
                if name.to_str().is_none() {
                    report.skipped_non_utf8 += 1;
                    report.complete = false;
                    report.errors.push(ScanError {
                        path: frame.path.to_string_lossy().into_owned(),
                        kind: "non_utf8".into(),
                        message: format!("文件名不是有效的 UTF-16，已跳过：{name:?}"),
                    });
                    continue;
                }
                let path = frame.path.join(&name);
                if excluded(&path, hard) {
                    report.skipped_excluded += 1;
                    continue;
                }
                if nested_roots.iter().any(|nested| same_path(nested, &path)) {
                    continue;
                }
                if scope.smart_excludes && smart_excluded_name(&name) {
                    report.skipped_excluded += 1;
                    continue;
                }
                // 根及祖先句柄由 held 保持，栈中每帧保持其目录句柄。
                let (child, info) = match open_scanner_child(&path) {
                    Ok(opened) => opened,
                    Err(PlatformError::InvalidPath(message))
                        if message.starts_with("Reparse point refused") =>
                    {
                        report.skipped_links += 1;
                        continue;
                    }
                    Err(e) => {
                        report.error(&path, e);
                        continue;
                    }
                };
                if info.dwVolumeSerialNumber != serial {
                    report.skipped_mounts += 1;
                    continue;
                }
                let is_dir = info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0;
                if child_boundary_depth.is_none() && scope.accepts(&path, is_dir) {
                    report.entries.push(entry(&path, &info, &child));
                }
                if ordered {
                    notify_ordered(&path, state, report, progress, output)?;
                } else {
                    notify(&path, state, report, progress, output)?;
                }
                if is_dir {
                    if cancel.load(Ordering::Acquire) {
                        report.cancelled = true;
                        break;
                    }
                    match DirectoryNames::open(&path, cancel, report, ordered) {
                        Ok(stream) => stack.push(Frame {
                            _guard: Some(child),
                            path,
                            stream,
                            boundary_depth: child_boundary_depth,
                        }),
                        Err(e) => report.error(&path, crate::local::io_error(&path, e)),
                    }
                }
            }
            if report.cancelled {
                break;
            }
        }
        Ok(())
    }
    fn entry(
        path: &Path,
        info: &windows_sys::Win32::Storage::FileSystem::BY_HANDLE_FILE_INFORMATION,
        file: &std::fs::File,
    ) -> FileEntry {
        let is_dir = info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0;
        let ticks = ((info.ftLastWriteTime.dwHighDateTime as u64) << 32)
            | info.ftLastWriteTime.dwLowDateTime as u64;
        let created = (u64::from(info.ftCreationTime.dwHighDateTime) << 32)
            | u64::from(info.ftCreationTime.dwLowDateTime);
        FileEntry {
            path: path.to_str().expect("validated UTF-8").into(),
            size: if is_dir {
                0
            } else {
                ((info.nFileSizeHigh as u64) << 32) | info.nFileSizeLow as u64
            },
            modified: (ticks / 10_000_000) as i64 - 11_644_473_600,
            is_dir,
            source: "local".into(),
            revision: crate::revision::imp::from_info(file, path, info).ok(),
            created: (created != 0).then(|| crate::revision::imp::time(created as i64)),
            attributes: Some(info.dwFileAttributes),
        }
    }
}
#[cfg(not(any(target_os = "linux", windows)))]
mod implementation {
    use super::*;
    pub(super) fn inspect(_: &Scope, _: &Path) -> Result<Option<FileEntry>> {
        Err(PlatformError::InvalidPath(
            "当前平台不支持本地文件元数据核对".into(),
        ))
    }
    pub fn walk(
        _: &[Scope],
        _: Option<&Path>,
        _: &[PathBuf],
        _: &AtomicBool,
        _: &mut ScanReport,
        _: &mut ScanProgress,
        _: &mut impl FnMut(ScanProgress),
        _: &mut Option<BatchOutput<'_>>,
    ) -> Result<()> {
        Err(PlatformError::InvalidPath(
            "Safe local traversal is implemented only on Linux and Windows".into(),
        ))
    }
}

#[cfg(all(test, windows))]
mod fast_service_tests {
    use super::*;
    use std::collections::BTreeSet;
    use std::fs;
    use std::sync::Arc;

    #[test]
    fn fast_service_mode_reports_clear_error_when_service_is_unreachable() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let missing_pipe = format!(
            r"\\.\pipe\Xunshu.FastIndex.Missing.{}.{nonce}",
            std::process::id()
        );
        let settings = Settings {
            mode: SpeedMode::FastService,
            roots: vec![Scope::new(r"C:\")],
            ..Settings::default()
        }
        .normalized()
        .unwrap();
        let cancel = AtomicBool::new(false);
        let mut report = ScanReport {
            complete: true,
            ..ScanReport::default()
        };
        let mut state = ScanProgress::default();
        let mut progress = |_| {};
        let mut output = None;
        let err = implementation::walk_fast_service_at(
            &missing_pipe,
            &settings,
            &[],
            &cancel,
            &mut report,
            &mut state,
            &mut progress,
            &mut output,
        )
        .unwrap_err();
        assert!(matches!(err, PlatformError::UnsupportedMode(_)), "{err}");
        assert!(
            err.to_string()
                .contains("极速只读服务未安装或未运行，请安装启动服务或切回标准遍历模式"),
            "{err}"
        );
    }

    #[test]
    fn fast_service_mode_scans_multiple_authorized_roots_and_applies_filters_via_named_pipe() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = std::env::temp_dir().join(format!(
            "xs-fast-service-scan-{}-{nonce}",
            std::process::id()
        ));
        let root_a = temp_root.join("vol_a");
        let root_b = temp_root.join("vol_b");
        let excluded_dir = root_a.join("data_excluded");
        let explicit_deep = root_a.join("node_modules").join("explicit");
        fs::create_dir_all(&excluded_dir).unwrap();
        fs::create_dir_all(&explicit_deep).unwrap();
        fs::create_dir_all(root_a.join("node_modules").join("ignored")).unwrap();
        fs::create_dir_all(root_b.join(".git")).unwrap();

        fs::write(root_a.join("keep.txt"), b"a").unwrap();
        fs::write(root_a.join("skip.bin"), b"b").unwrap();
        fs::write(excluded_dir.join("secret.txt"), b"c").unwrap();
        fs::write(
            root_a.join("node_modules").join("ignored").join("drop.txt"),
            b"d",
        )
        .unwrap();
        fs::write(explicit_deep.join("override.md"), b"e").unwrap();
        fs::write(root_b.join("report.pdf"), b"f").unwrap();
        fs::write(root_b.join(".git").join("HEAD.pdf"), b"g").unwrap();

        let mut scope_a = Scope::new(root_a.to_str().unwrap());
        scope_a.extensions = Some(vec!["txt".into()]);
        scope_a.smart_excludes = true;

        let mut scope_deep = Scope::new(explicit_deep.to_str().unwrap());
        scope_deep.extensions = Some(vec!["md".into()]);
        scope_deep.smart_excludes = false;

        let mut scope_b = Scope::new(root_b.to_str().unwrap());
        scope_b.extensions = Some(vec!["pdf".into()]);
        scope_b.smart_excludes = true;

        let settings = Settings {
            mode: SpeedMode::FastService,
            roots: vec![scope_a, scope_deep, scope_b],
            ..Settings::default()
        }
        .normalized()
        .unwrap();

        let pipe_name = format!(
            r"\\.\pipe\Xunshu.FastIndex.ScanTest.{}.{nonce}",
            std::process::id()
        );
        let stop = Arc::new(AtomicBool::new(false));
        let server_stop = stop.clone();
        let server_pipe = pipe_name.clone();
        let server = std::thread::spawn(move || {
            crate::service_windows::run_service_pipe_server_at(&server_pipe, &server_stop)
        });

        // 等待隔离命名管道服务端就绪。
        let mut ready = false;
        let mut permission_denied_by_sandbox = false;
        for _ in 0..25 {
            match crate::service_windows::query_service_pipe_ping_at(&pipe_name) {
                Ok(_) => {
                    ready = true;
                    break;
                }
                Err(PlatformError::Io { ref source, .. })
                    if source.kind() == std::io::ErrorKind::PermissionDenied =>
                {
                    permission_denied_by_sandbox = true;
                    break;
                }
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(20)),
            }
        }

        if ready {
            let cancel = AtomicBool::new(false);
            let mut report = ScanReport {
                complete: true,
                ..ScanReport::default()
            };
            let mut state = ScanProgress::default();
            let mut progress = |_| {};
            let mut output = None;
            let hard = vec![normalize_path(&excluded_dir).unwrap()];

            implementation::walk_fast_service_at(
                &pipe_name,
                &settings,
                &hard,
                &cancel,
                &mut report,
                &mut state,
                &mut progress,
                &mut output,
            )
            .unwrap();

            assert!(report.complete, "errors={:?}", report.errors);
            let files: BTreeSet<String> = report
                .entries
                .iter()
                .filter(|e| !e.is_dir)
                .map(|e| {
                    Path::new(&e.path)
                        .file_name()
                        .unwrap()
                        .to_str()
                        .unwrap()
                        .to_owned()
                })
                .collect();
            assert_eq!(
                files,
                BTreeSet::from(["keep.txt".into(), "override.md".into(), "report.pdf".into(),])
            );
            let unique_paths: BTreeSet<&str> =
                report.entries.iter().map(|e| e.path.as_str()).collect();
            assert_eq!(unique_paths.len(), report.entries.len());
        } else {
            assert!(permission_denied_by_sandbox, "隔离命名管道服务端未能就绪");
        }

        crate::service_windows::signal_service_pipe_stop(&pipe_name, &stop);
        server.join().unwrap().unwrap();
        let _ = fs::remove_dir_all(&temp_root);
    }
}

#[cfg(test)]
mod resilient_scan_tests {
    use super::*;
    use std::fs;

    #[test]
    fn resilient_scan_isolates_offline_root_and_falls_back_when_fast_service_unavailable() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root =
            std::env::temp_dir().join(format!("xs-resilient-scan-{}-{nonce}", std::process::id()));
        let root_a = temp_root.join("online_a");
        let root_b = temp_root.join("offline_b_missing");
        fs::create_dir_all(&root_a).unwrap();
        fs::write(root_a.join("alpha.txt"), b"ok").unwrap();

        // 1. A 在线、B 缺失：容错扫描必须成功返回 A 条目并将 B 标为离线。
        let settings = Settings {
            mode: SpeedMode::Standard,
            roots: vec![
                Scope::new(root_a.to_str().unwrap()),
                Scope::new(root_b.to_str().unwrap()),
            ],
            ..Settings::default()
        };
        let cancel = AtomicBool::new(false);
        let outcome = scan_resilient_with_exclusions(&settings, &cancel, |_| {}, &[]).unwrap();
        assert!(outcome.online_complete);
        assert!(!outcome.cancelled);
        assert_eq!(outcome.online_roots.len(), 1);
        assert!(same_path(&outcome.online_roots[0], &root_a));
        assert_eq!(outcome.offline_roots.len(), 1);
        assert!(same_path(&outcome.offline_roots[0], &root_b));
        assert!(outcome
            .entries
            .iter()
            .any(|e| Path::new(&e.path).file_name().and_then(|n| n.to_str()) == Some("alpha.txt")));
        let status_b = outcome
            .root_statuses
            .iter()
            .find(|s| same_path(&s.root, &root_b))
            .unwrap();
        assert!(!status_b.online);
        assert!(status_b.error.is_some());

        // 2. 全部根均离线时必须返回明确错误，绝不静默伪造空成功。
        let all_missing = Settings {
            roots: vec![Scope::new(root_b.to_str().unwrap())],
            ..Settings::default()
        };
        assert!(scan_resilient_with_exclusions(&all_missing, &cancel, |_| {}, &[]).is_err());

        // 3. FastService 在无服务运行时自动回退标准遍历并明确标明 mode_used 与 backend_warning。
        let fast_settings = Settings {
            mode: SpeedMode::FastService,
            roots: vec![
                Scope::new(root_a.to_str().unwrap()),
                Scope::new(root_b.to_str().unwrap()),
            ],
            ..Settings::default()
        };
        let fallback =
            scan_resilient_with_exclusions(&fast_settings, &cancel, |_| {}, &[]).unwrap();
        assert!(fallback.online_complete);
        let status_a = fallback
            .root_statuses
            .iter()
            .find(|s| same_path(&s.root, &root_a))
            .unwrap();
        assert!(status_a.online);
        assert_eq!(status_a.mode_used, SpeedMode::Standard);
        assert!(
            fallback
                .backend_warning
                .as_deref()
                .is_some_and(|w| w.contains("自动回退标准遍历")),
            "warning={:?}",
            fallback.backend_warning
        );

        let _ = fs::remove_dir_all(&temp_root);
    }
}
