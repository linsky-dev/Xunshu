//! Application operations shared by CLI and native UI.
use crate::persistence::{PublicationOutcome, Store};
use crate::{FileProperties, FileRecord, Index, IndexBuilder, JournalCheckpoint};
use anyhow::{bail, ensure, Context, Result};
use serde::Serialize;
mod resume;
mod search_repair;
pub use search_repair::{
    ack_missing_search_hints, load_missing_search_hints, search_verified_page,
};
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::{Instant, SystemTime, UNIX_EPOCH},
};
use xs_platform::{
    FileEntry, FileRevision, LocalWriteOutcome, RootScanStatus, ScanError, ScanProgress,
    ScanReport, Settings,
};

/// 离线根快照记录的来源前缀；非 `"local"` 来源会被 `authorize_open` 天然拒绝打开。
pub const OFFLINE_ROOT_SOURCE_PREFIX: &str = "offline_root:";

pub fn default_data_dir() -> Result<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .map(|p| p.join("XunshuRustV2"))
            .context("LOCALAPPDATA is unavailable; specify --data-dir")
    }
    #[cfg(not(windows))]
    {
        if let Some(path) = std::env::var_os("XDG_DATA_HOME") {
            let p = PathBuf::from(path);
            if p.is_absolute() {
                return Ok(p.join("xunshu-rust-v2"));
            }
        }
        std::env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .map(|p| p.join(".local/share/xunshu-rust-v2"))
            .context("HOME is unavailable; specify --data-dir")
    }
}
pub fn settings_path(dir: &Path) -> PathBuf {
    dir.join("settings.json")
}
pub fn load_settings(dir: &Path) -> Result<Settings> {
    match Settings::load(settings_path(dir)) {
        Ok(s) => Ok(s),
        Err(xs_platform::PlatformError::Io { source, .. })
            if source.kind() == std::io::ErrorKind::NotFound =>
        {
            Ok(Settings::default())
        }
        Err(e) => Err(e.into()),
    }
}
pub fn save_settings(dir: &Path, settings: &Settings) -> Result<LocalWriteOutcome> {
    Store::reject_m1_directory(&dir.join("index"))?;
    xs_platform::create_local_dir_all(dir)?;
    Ok(settings.save(settings_path(dir))?)
}

/// Shared by resident and one-shot readers before and after a query. Empty
/// tokens are reserved for imported metadata and can never authorize local rows.
pub fn validate_index_scope(index: &Index, settings: &Settings) -> Result<()> {
    if index.scope_token().is_empty() {
        ensure!(
            !index.has_local_records(),
            "空范围标记的索引包含本地来源，索引无效。请重新扫描，或重新导入离线目录。"
        );
    } else {
        ensure!(
            index.scope_token() == settings.scope_token()?,
            "搜索范围已变更，旧索引暂不可用。请重新扫描，使结果与当前范围一致。"
        );
    }
    Ok(())
}
pub fn load_index(dir: &Path) -> Result<Index> {
    let settings = load_settings(dir)?;
    let index = Store::open(dir.join("index"))?.load()?;
    validate_index_scope(&index, &settings)?;
    Ok(index)
}

#[derive(Debug, Serialize)]
pub struct MigrationOutcome {
    pub destination: PathBuf,
    pub generation: u64,
    pub indexed: usize,
    pub offline_entries: usize,
    pub durable: bool,
    pub durability_warnings: Vec<String>,
}

/// 只读复制 M1 设置和已发布索引。全量验证后以不可覆盖的同父目录改名发布。
pub fn migrate_m1(source: &Path, destination: &Path) -> Result<MigrationOutcome> {
    xs_platform::validate_local_path(source, false)?;
    match xs_platform::validate_local_path(destination, false) {
        Ok(()) => bail!("迁移目标已存在，请使用全新目录"),
        Err(xs_platform::PlatformError::Io { source, .. })
            if source.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let parent = destination.parent().context("迁移目标须有已存在的父目录")?;
    xs_platform::validate_local_path(parent, false)?;
    ensure!(
        !migration_path_key(destination).starts_with(migration_path_key(source)),
        "迁移目标须位于 M1 源目录之外"
    );

    let (original, index) = Store::read_m1(&source.join("index"))?;
    let settings = load_settings(source)?;
    validate_index_scope(&index, &settings)?;
    let token = settings.scope_token()?;
    let mut builder = IndexBuilder::new(index.scope_token().to_owned());
    let mut offline_entries = 0;
    for id in 0..index.len() as u32 {
        offline_entries += usize::from(index.record(id)?.source != "local");
        builder.add_from_index(&index, id)?;
    }
    let migrated = builder.finish(index.generation())?;
    let nonce = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let staged = parent.join(format!(".xunshu-migrate-{}-{nonce}", std::process::id()));
    xs_platform::create_local_dir_new(&staged)?;
    let finalize = || -> Result<MigrationOutcome> {
        let settings_write = save_settings(&staged, &settings)?;
        let staged_store = Store::open(staged.join("index"))?;
        let index_write = staged_store.publish(&migrated)?;
        validate_index_scope(&staged_store.load()?, &load_settings(&staged)?)?;
        ensure!(
            original.current_generation()? == Some(index.generation())
                && load_settings(source)?.scope_token()? == token,
            "迁移期间 M1 的索引或授权范围发生变化，请重试"
        );
        let rename = xs_platform::publish_local_dir_new(&staged, destination)?;
        let durable = settings_write.is_durable() && index_write.durable && rename.is_durable();
        let durability_warnings = settings_write
            .warning()
            .map(ToOwned::to_owned)
            .into_iter()
            .chain(index_write.warning)
            .chain(rename.warning().map(ToOwned::to_owned))
            .collect();
        Ok(MigrationOutcome {
            destination: destination.to_path_buf(),
            generation: migrated.generation(),
            indexed: migrated.len(),
            offline_entries,
            durable,
            durability_warnings,
        })
    };
    finalize().with_context(|| format!("迁移未完成，暂存目录为 {}", staged.display()))
}

fn migration_path_key(path: &Path) -> PathBuf {
    if cfg!(windows) {
        PathBuf::from(path.to_string_lossy().replace('/', "\\").to_lowercase())
    } else {
        path.to_path_buf()
    }
}

#[derive(Serialize)]
pub struct RebuildOutcome {
    pub published: bool,
    pub generation: Option<u64>,
    pub durable: bool,
    pub durability_warning: Option<String>,
    pub indexed: usize,
    pub elapsed_ms: f64,
    pub report: ScanReport,
}

/// 多根部分离线容错重建结果：保留在线根最新条目与离线根非可打开快照。
#[derive(Serialize)]
pub struct ResilientRebuildOutcome {
    pub outcome: RebuildOutcome,
    pub online_roots: Vec<PathBuf>,
    pub offline_roots: Vec<PathBuf>,
    pub root_statuses: Vec<RootScanStatus>,
    pub backend_warning: Option<String>,
}
fn unpublished(start: Instant, indexed: usize, report: ScanReport) -> RebuildOutcome {
    RebuildOutcome {
        published: false,
        generation: None,
        durable: false,
        durability_warning: None,
        indexed,
        elapsed_ms: start.elapsed().as_secs_f64() * 1000.0,
        report,
    }
}

pub fn rebuild(
    dir: &Path,
    cancel: &AtomicBool,
    progress: impl FnMut(ScanProgress),
) -> Result<RebuildOutcome> {
    Ok(rebuild_resilient_if_scope(dir, None, cancel, progress)?.outcome)
}

/// 监听器只校准已经订阅的范围。打开索引前检查设置，发布前再次校验。
pub fn rebuild_if_scope(
    dir: &Path,
    expected_scope: &str,
    cancel: &AtomicBool,
    progress: impl FnMut(ScanProgress),
) -> Result<RebuildOutcome> {
    Ok(rebuild_resilient_if_scope(dir, Some(expected_scope), cancel, progress)?.outcome)
}

/// 逐根校准，发布已核实条目，保留未能访问的历史范围。
pub fn rebuild_resilient_if_scope(
    dir: &Path,
    expected_scope: Option<&str>,
    cancel: &AtomicBool,
    progress: impl FnMut(ScanProgress),
) -> Result<ResilientRebuildOutcome> {
    rebuild_resilient_with_batches(dir, expected_scope, cancel, progress, |_| Ok(()))
}

/// 名称校准向调用方同步报告成功枚举的批次。回调可将合适的文件交给正文队列。
pub fn rebuild_resilient_with_batches(
    dir: &Path,
    expected_scope: Option<&str>,
    cancel: &AtomicBool,
    progress: impl FnMut(ScanProgress),
    on_batch: impl FnMut(&[FileEntry]) -> xs_platform::Result<()>,
) -> Result<ResilientRebuildOutcome> {
    rebuild_resilient::<SCAN_BATCH, INITIAL_PUBLISH>(
        dir,
        expected_scope,
        cancel,
        progress,
        on_batch,
        None,
        None,
        None,
    )
}

/// 同一遍校验顺手交付已发布名称及断点中可能漏掉的历史办公材料。线索不授予读取权限。
pub fn rebuild_with_history(
    dir: &Path,
    expected: &str,
    cancel: &AtomicBool,
    progress: impl FnMut(ScanProgress),
    on_batch: impl FnMut(&[FileEntry]) -> xs_platform::Result<()>,
    mut historical: impl FnMut(Vec<PathBuf>),
    mut changes: impl FnMut() -> Vec<PathBuf>,
) -> Result<ResilientRebuildOutcome> {
    rebuild_resilient::<SCAN_BATCH, INITIAL_PUBLISH>(
        dir,
        Some(expected),
        cancel,
        progress,
        on_batch,
        Some(&mut historical),
        Some(&mut changes),
        None,
    )
}

/// 只把文件系统监听实际收到的路径当作增删改线索。正文历史仍只提供补入提示。
#[allow(clippy::too_many_arguments)]
pub fn rebuild_with_live(
    dir: &Path,
    expected: &str,
    cancel: &AtomicBool,
    progress: impl FnMut(ScanProgress),
    on_batch: impl FnMut(&[FileEntry]) -> xs_platform::Result<()>,
    mut historical: impl FnMut(Vec<PathBuf>),
    mut missing: impl FnMut() -> Vec<PathBuf>,
    mut live: impl FnMut(bool) -> Vec<PathBuf>,
) -> Result<ResilientRebuildOutcome> {
    rebuild_resilient::<1024, INITIAL_PUBLISH>(
        dir,
        Some(expected),
        cancel,
        progress,
        on_batch,
        Some(&mut historical),
        Some(&mut missing),
        Some(&mut live),
    )
}

fn collect_office(index: &Index, cancel: &AtomicBool, hints: &mut BTreeSet<PathBuf>) -> Result<()> {
    // 从旧名称快照提前补录时，给每类办公材料独立名额。TXT 数量大，
    // 仍需给模板、CSV、TSV 及常用文档保留机会，总数继续限制为 16,384。
    const EXTENSIONS: [&[&str]; 8] = [
        &["pptx", "ppt", "pptm", "ppsx", "pps", "ppsm", "dps", "odp"],
        &["xlsx", "xls", "xlsm", "xlsb", "et", "ods"],
        &[
            "docx", "doc", "docm", "wps", "odt", "rtf", "ofd", "pdf", "eml",
        ],
        &[
            "dot", "dotx", "dotm", "wpt", "ott", "xlt", "xltx", "xltm", "ett", "ots", "pot",
            "potx", "potm", "dpt", "otp",
        ],
        &["txt"],
        &["csv"],
        &["tsv"],
        &[
            "zip", "tar", "gz", "tgz", "7z", "rar", "xz", "bz2", "zst", "cab", "iso",
        ],
    ];
    const LIMITS: [usize; EXTENSIONS.len()] = [4096, 3072, 4096, 2048, 1024, 512, 512, 1024];
    let office_lane = |ext: &str| {
        EXTENSIONS
            .iter()
            .position(|group| group.iter().any(|e| ext.eq_ignore_ascii_case(e)))
    };
    // 断点恢复会依次读取多个快照段并共用 hints，已有名额必须继续计入限额。
    let mut initial = [0_usize; EXTENSIONS.len()];
    for path in hints.iter() {
        if let Some(lane) = path
            .extension()
            .and_then(|ext| ext.to_str())
            .and_then(office_lane)
        {
            initial[lane] += 1;
        }
    }
    if hints.len() >= 16384 || initial.iter().zip(LIMITS).all(|(&n, cap)| n >= cap) {
        return Ok(());
    }
    let counts = std::cell::Cell::new(initial);
    let selected_lane = std::cell::Cell::new(0);
    index.visit_local_names(
        cancel,
        |parent, name| {
            let Some((_, ext)) = name.rsplit_once('.') else {
                return false;
            };
            if parent.len() + name.len() > 1024 || ext.len() > 4 {
                return false;
            }
            let Some(lane) = office_lane(ext) else {
                return false;
            };
            selected_lane.set(lane);
            counts.get()[lane] < LIMITS[lane]
        },
        |_, parent, name| {
            if hints.len() < 16384 && hints.insert(PathBuf::from(format!("{parent}{name}"))) {
                let lane = selected_lane.get();
                let mut next = counts.get();
                next[lane] += 1;
                counts.set(next);
            }
        },
    )
}

#[allow(clippy::too_many_arguments)]
fn rebuild_resilient<const BATCH: usize, const FIRST: usize>(
    dir: &Path,
    expected_scope: Option<&str>,
    cancel: &AtomicBool,
    progress: impl FnMut(ScanProgress),
    mut on_batch: impl FnMut(&[FileEntry]) -> xs_platform::Result<()>,
    history: Option<&mut dyn FnMut(Vec<PathBuf>)>,
    mut changes: Option<&mut dyn FnMut() -> Vec<PathBuf>>,
    mut live: Option<&mut dyn FnMut(bool) -> Vec<PathBuf>>,
) -> Result<ResilientRebuildOutcome> {
    let start = Instant::now();
    let settings = load_settings(dir)?;
    let token = settings.scope_token()?;
    ensure!(
        expected_scope.is_none_or(|expected| expected == token),
        "监听范围已变更，请重新订阅后校准。"
    );
    let store = Store::open(dir.join("index"))?;
    let previous = if store.has_snapshot()? {
        Some(store.load()?)
    } else {
        None
    };
    let mut next_generation = previous.as_ref().map_or(Ok(1), |index| {
        index.generation().checked_add(1).context("索引代次耗尽")
    })?;

    let mut builder = IndexBuilder::new(token.clone());
    let preserve_local = previous
        .as_ref()
        .is_some_and(|index| index.scope_token() == token);
    let mut latest = None;
    let mut published_entries = 0;
    let mut publish_limit = FIRST;
    let mut build_error = None;
    let mut hints = BTreeSet::new();
    if let Some(old) = previous
        .as_ref()
        .filter(|_| preserve_local && history.is_some())
    {
        collect_office(old, cancel, &mut hints)?;
    }
    let mut stage = if cfg!(windows)
        && expected_scope.is_some()
        && preserve_local
        && settings.mode == xs_platform::SpeedMode::Standard
        && previous
            .as_ref()
            .is_some_and(|idx| idx.journal_checkpoint().is_none())
    {
        resume::Stage::open(
            &store,
            &settings,
            &token,
            next_generation - 1,
            cancel,
            history.is_some().then_some(&mut hints),
        )?
    } else {
        None
    };
    let after = stage.as_ref().and_then(|s| s.cursor.clone());
    let resumed = after.is_some();
    let ordered = stage.is_some();
    if let Some(send) = history {
        send(hints.into_iter().collect());
    }
    // 启用实时增量时，将旧映射转给本轮续扫。每次仍校验指针，避免通知流中反复解析全库。
    let had_previous = previous.is_some();
    let mut preview = match (&previous, &stage) {
        (Some(old), Some(saved)) if changes.is_some() && !old.coverage_complete() => {
            Some(resume::Preview::start(old, saved, &store, cancel)?)
        }
        _ => None,
    };
    let previous = if let Some(stage) = stage.as_mut() {
        if live.is_some() {
            stage.reader_lease = previous;
        }
        None
    } else {
        previous
    };
    let deliver = |entries: &[FileEntry]| {
        if cancel.load(Ordering::Acquire) {
            if !ordered {
                return Ok(());
            }
            // 正常退出时扫描器仍交付最后不足一批的记录。撤权或换盘时不提交尾批。
            let current = load_settings(dir).ok();
            if !current.as_ref().is_some_and(|s| {
                s.scope_token().ok().as_ref() == Some(&token)
                    && s.root_identities == settings.root_identities
            }) {
                return Ok(());
            }
        }
        // 先交给正文队列。只有已交付的整批才可推进名称断点。
        on_batch(entries)?;
        let add = (|| -> Result<()> {
            add_entries(&mut builder, entries)?;
            if let Some(stage) = stage.as_mut() {
                stage.record_cursor(entries);
                // 长校准期间在同一写线程先提交经过验证的监听事件，再补入历史名称。
                // 仅接受自己从预期代次提交的增量，外部切换代次仍会阻止最终覆盖。
                if !cancel.load(Ordering::Acquire) {
                    if let Some(drain) = live.as_mut() {
                        let mut newest = stage.replay_batch();
                        newest.extend(drain(false));
                        if !newest.is_empty() {
                            if let Some(generation) = reconcile_while_scanning(
                                dir,
                                &settings,
                                &store,
                                stage,
                                next_generation - 1,
                                &newest,
                                cancel,
                                preview.as_mut(),
                            )? {
                                next_generation =
                                    generation.checked_add(1).context("名称代次耗尽")?;
                                stage.next = stage.next.max(next_generation);
                            }
                        }
                    }
                    // 优先发布真实事件，再封存大段，避免新文件名排在磁盘写入之后。
                    if stage.needs_checkpoint(&builder) {
                        stage.checkpoint(&store, &mut builder)?;
                    }
                    if let Some(drain) = changes.as_mut() {
                        let recent = drain();
                        if !recent.is_empty()
                            && publish_missing_inner(
                                dir,
                                &settings,
                                &store,
                                next_generation - 1,
                                &recent,
                                cancel,
                                preview.as_mut(),
                            )
                            .unwrap_or(false)
                        {
                            next_generation =
                                next_generation.checked_add(1).context("名称代次耗尽")?;
                            stage.next = stage.next.max(next_generation);
                        }
                    }
                    let mut pending_live = Vec::new();
                    if let Some(cache) = preview.as_mut() {
                        match cache.advance(
                            &store,
                            stage,
                            dir,
                            &settings,
                            next_generation - 1,
                            cancel,
                            &mut pending_live,
                            || live.as_mut().map_or_else(Vec::new, |drain| drain(false)),
                        ) {
                            Ok(true) => {
                                next_generation =
                                    next_generation.checked_add(1).context("名称代次耗尽")?;
                                stage.next = stage.next.max(next_generation);
                            }
                            Ok(false) => {}
                            // 可见性优化失败不影响完整校准和断点保存。原索引保持未完成标记。
                            Err(_) => preview = None,
                        }
                    }
                    // advance 已取走的通知即使预览失败也必须交回实时通道。
                    if !pending_live.is_empty() {
                        if cancel.load(Ordering::Acquire) {
                            stage.remember_live(&store, &pending_live)?;
                        } else if let Some(generation) = reconcile_while_scanning(
                            dir,
                            &settings,
                            &store,
                            stage,
                            next_generation - 1,
                            &pending_live,
                            cancel,
                            preview.as_mut(),
                        )? {
                            next_generation = generation.checked_add(1).context("名称代次耗尽")?;
                            stage.next = stage.next.max(next_generation);
                        }
                    }
                }
                return Ok(());
            }
            // 常用显式子目录如果不足一整批，也在切换到更大的根之前建立快照。
            let short_first_batch = latest.is_none() && entries.len() < BATCH;
            if had_previous || (builder.len() < publish_limit && !short_first_batch) {
                return Ok(());
            }

            ensure_current_scope(dir, &token)?;
            if cancel.load(Ordering::Acquire) {
                return Ok(());
            }
            let mut segment = std::mem::replace(&mut builder, IndexBuilder::new(token.clone()));
            segment.set_coverage_complete(false);
            let base = latest
                .as_ref()
                .map_or(0, |publication: &PublicationOutcome| publication.generation);
            let additions = segment.finish(base.checked_add(1).context("索引代次耗尽")?)?;
            let publication = if base == 0 {
                store.publish(&additions)?
            } else {
                store.publish_delta(base, &[], &additions)?
            };
            published_entries += additions.len();
            latest = Some(publication);
            publish_limit = publish_limit.saturating_mul(2).min(1_048_576);
            Ok(())
        })();
        capture_batch_error(add, &mut build_error)?;
        Ok(())
    };
    let scanned = if ordered {
        xs_platform::scan_resilient_after(
            &settings,
            cancel,
            progress,
            &[dir.to_path_buf()],
            BATCH,
            after.as_deref(),
            deliver,
        )
    } else {
        xs_platform::scan_resilient_with_batches(
            &settings,
            cancel,
            progress,
            &[dir.to_path_buf()],
            BATCH,
            deliver,
        )
    };
    if let Some(error) = build_error {
        return Err(error);
    }
    let scanned = scanned?;
    if let Some(staged) = stage.as_mut() {
        // 退出时也保留不足一段但已成功交付的尾批。异常退出最多重做未封存的一段。
        if scanned.cancelled || cancel.load(Ordering::Acquire) {
            if let Some(drain) = live.as_mut() {
                // 退出期间新通知保留到下一次启动，避免被已提交扫描段复活。
                staged.remember_live(&store, &drain(true))?;
            }
            staged.checkpoint(&store, &mut builder)?;
            if let Some(cache) = &preview {
                cache.save_order(&store);
            }
        }
        published_entries = staged.count;
    }
    let mut report = ScanReport {
        cancelled: scanned.cancelled || cancel.load(Ordering::Acquire),
        complete: !resumed && scanned.online_complete && scanned.offline_roots.is_empty(),
        backend_warning: scanned.backend_warning.clone(),
        errors: scanned.scan_errors,
        native_checkpoint: scanned.native_checkpoint,
        ..ScanReport::default()
    };
    if resumed {
        report.backend_warning = Some("已从名称断点继续，离线期间的变更待下一轮复核".into());
    }
    let all_offline = scanned.online_roots.is_empty() && !scanned.offline_roots.is_empty();
    for root in &scanned.offline_roots {
        if let Some(status) = scanned
            .root_statuses
            .iter()
            .find(|status| &status.root == root)
        {
            if !report
                .errors
                .iter()
                .any(|error| Path::new(&error.path) == root)
            {
                report.errors.push(ScanError {
                    path: root.to_string_lossy().into_owned(),
                    kind: "root_offline".into(),
                    message: status
                        .error
                        .clone()
                        .unwrap_or_else(|| "根目录不可访问".into()),
                });
            }
        }
    }

    if !report.cancelled && !all_offline {
        let previous = if ordered && had_previous {
            let saved = store.load()?;
            ensure!(
                saved.generation() == next_generation - 1,
                "校准期间旧代次已切换，请重试"
            );
            Some(saved)
        } else {
            previous
        };
        if let Some(previous) = previous {
            let mut incomplete = IncompletePaths::new(&report.errors, &scanned.root_statuses);
            if resumed {
                // 已跳过的历史前缀不能证明删除。未再次见到的旧路径只保留为不可打开快照。
                incomplete.verified_roots.clear();
                for scope in &settings.roots {
                    incomplete
                        .gaps
                        .insert(dedup_path_key(&scope.path), PathBuf::from(&scope.path));
                }
            }
            // 只为存在缺口且此次实际读到的记录分配去重键。正常校准无需额外复制全盘路径。
            let mut fresh_paths = HashSet::new();
            if preserve_local && !incomplete.gaps.is_empty() {
                if let Some(stage) = &stage {
                    stage.collect_gaps(&store, &incomplete, &mut fresh_paths, cancel)?;
                }
                let mut path = String::new();
                for (n, (parent, name)) in builder.pending_paths().enumerate() {
                    if n % 256 == 0 && cancel.load(Ordering::Acquire) {
                        break;
                    }
                    path.clear();
                    path.push_str(parent);
                    path.push_str(name);
                    let key = dedup_path_key(&path);
                    if incomplete.coverage_gap_key(&key).is_some() {
                        fresh_paths.insert(resume::path_digest(&key));
                    }
                }
            }
            for id in 0..previous.len() as u32 {
                if id % 256 == 0 && cancel.load(Ordering::Acquire) {
                    report.cancelled = true;
                    break;
                }
                let record = previous.record(id)?;
                if record.source != "local"
                    && !record.source.starts_with(OFFLINE_ROOT_SOURCE_PREFIX)
                {
                    builder.add_from_index(&previous, id)?;
                    continue;
                }
                if !preserve_local || incomplete.gaps.is_empty() {
                    continue;
                }
                let key = dedup_path_key(&record.path);
                if let Some(root) = incomplete.coverage_gap_key(&key) {
                    if fresh_paths.contains(&resume::path_digest(&key)) {
                        continue;
                    }
                    // 局部读取异常和离线都没有证明旧文件已删除。保留不可打开的名称快照。
                    let offline = FileRecord {
                        source: format_offline_root_source(root),
                        ..record
                    };
                    builder.add_with_metadata(offline, previous.record_metadata(id)?)?;
                }
            }
        }
    }

    // 最后一次枚举后仍可能收到改名或者删除。先完成这一批变更，再发布遮罩和校准段。
    if !report.cancelled && !all_offline {
        if let (Some(stage), Some(drain)) = (stage.as_mut(), live.as_mut()) {
            let mut paths = stage.replay_batch();
            paths.extend(drain(true));
            if !paths.is_empty() {
                if let Some(generation) = reconcile_while_scanning(
                    dir,
                    &settings,
                    &store,
                    stage,
                    next_generation - 1,
                    &paths,
                    cancel,
                    None,
                )? {
                    next_generation = generation.checked_add(1).context("名称代次耗尽")?;
                    stage.next = stage.next.max(next_generation);
                }
            }
            report.complete &= !stage.followup;
        }
    }
    let mut indexed = published_entries + builder.len();
    report.cancelled |= cancel.load(Ordering::Acquire);
    report.complete &= !report.cancelled;
    if !report.cancelled && !all_offline {
        builder.set_coverage_complete(report.complete);
        if report.complete {
            set_native_checkpoint(&mut builder, &report);
        }
        let generation = latest.as_ref().map_or(
            Ok(stage.as_ref().map_or(next_generation, |s| s.next)),
            |publication| {
                publication
                    .generation
                    .checked_add(1)
                    .context("索引代次耗尽")
            },
        )?;
        let index = builder.finish(generation)?;
        ensure_current_scope(dir, &token)?;
        if cancel.load(Ordering::Acquire) {
            report.cancelled = true;
            report.complete = false;
        } else {
            latest = Some(if let Some(staged) = stage {
                let (publication, visible, complete) =
                    staged.publish(&store, dir, next_generation - 1, &index, cancel)?;
                indexed = visible;
                report.complete &= complete;
                publication
            } else if let Some(prior) = latest {
                store.finish_initial_scan(prior.generation, &index)?
            } else {
                store.publish(&index)?
            });
        }
    }
    if report.cancelled && latest.is_some() {
        indexed = published_entries;
    }
    if !report.complete {
        report.native_checkpoint = None;
    }

    let outcome = if let Some(publication) = latest {
        RebuildOutcome {
            published: true,
            generation: Some(publication.generation),
            durable: publication.durable,
            durability_warning: publication.warning,
            indexed,
            elapsed_ms: start.elapsed().as_secs_f64() * 1000.0,
            report,
        }
    } else {
        unpublished(start, indexed, report)
    };
    Ok(ResilientRebuildOutcome {
        outcome,
        online_roots: scanned.online_roots,
        offline_roots: scanned.offline_roots,
        root_statuses: scanned.root_statuses,
        backend_warning: scanned.backend_warning,
    })
}

fn ensure_current_scope(dir: &Path, token: &str) -> Result<()> {
    ensure!(
        load_settings(dir)?.scope_token()? == token,
        "扫描期间范围已更改，本次结果未发布，请重新扫描。"
    );
    Ok(())
}

pub(crate) fn dedup_path_key(path: &str) -> String {
    if cfg!(windows) {
        path.replace('\\', "/").to_lowercase()
    } else {
        path.to_owned()
    }
}

struct IncompletePaths {
    gaps: HashMap<String, PathBuf>,
    verified_roots: HashSet<String>,
}

impl IncompletePaths {
    fn new(errors: &[ScanError], roots: &[RootScanStatus]) -> Self {
        Self {
            gaps: errors
                .iter()
                .map(|error| (dedup_path_key(&error.path), PathBuf::from(&error.path)))
                .collect(),
            verified_roots: roots
                .iter()
                .filter(|root| root.online && root.error.is_none())
                .map(|root| dedup_path_key(&root.root.to_string_lossy()))
                .collect(),
        }
    }

    fn coverage_gap_key(&self, mut key: &str) -> Option<&PathBuf> {
        // 键已统一分隔符。每层只借用同一切片，保留盘符根和 POSIX 根的尾斜线。
        loop {
            if let Some(root) = self.gaps.get(key) {
                return Some(root);
            }
            if self.verified_roots.contains(key) {
                return None;
            }
            let slash = key.rfind('/')?;
            let end = if slash == 0
                || (cfg!(windows) && slash == 2 && key.as_bytes().get(1) == Some(&b':'))
            {
                slash + 1
            } else {
                slash
            };
            if end == key.len() {
                return None;
            }
            key = &key[..end];
        }
    }
}

fn format_offline_root_source(root: &Path) -> String {
    let raw = format!("{OFFLINE_ROOT_SOURCE_PREFIX}{}", root.display());
    if raw.len() <= 4096 {
        return raw;
    }
    let mut end = 4096;
    while end > 0 && !raw.is_char_boundary(end) {
        end -= 1;
    }
    raw[..end].to_owned()
}

const SCAN_BATCH: usize = 4096;
const INITIAL_PUBLISH: usize = 16_384;

fn set_native_checkpoint(builder: &mut IndexBuilder, report: &ScanReport) {
    builder.set_journal_checkpoint(report.native_checkpoint.as_ref().map(|checkpoint| {
        JournalCheckpoint {
            volume_id: checkpoint.volume_id.clone(),
            journal_id: checkpoint.journal_id,
            cursor: checkpoint.cursor,
        }
    }));
}

#[derive(Serialize)]
#[serde(tag = "result", content = "publication", rename_all = "snake_case")]
pub enum ReconcileOutcome {
    NoChange,
    Published(PublicationOutcome),
    /// 已提交可确认的增删，另需低优先级校准有缺口的路径。
    PublishedNeedsScan(PublicationOutcome),
    FullScanRequired,
}

/// 大目录增量展开超出单次预算时保留的续展游标，供调用方继续分批推进。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct PendingDirExpansion {
    /// 尚未展开完的目录路径。
    pub dir: PathBuf,
    /// 上一批已提交的最后一条子项路径；下次续展从此路径之后继续（`None` 表示尚未开始该目录）。
    #[serde(default)]
    pub after: Option<PathBuf>,
}

/// 支持大目录分批续展的监听路径增量核对结果。
#[derive(Serialize)]
pub struct ReconcileBatchOutcome {
    /// 本批次增量发布结果（仅因单次目录展开预算暂停时保持 `Published`，不强行降级为整盘重扫）。
    pub outcome: ReconcileOutcome,
    /// 尚未展开完的目录续展游标列表；为空表示本轮目录展开已全部完成。
    pub pending_expansions: Vec<PendingDirExpansion>,
    /// 本批目录展开实际发现的文件。仅供同进程监听器按正文范围再次授权，不写入状态日志。
    #[serde(skip)]
    pub expanded_files: Vec<PathBuf>,
    /// 由监听器短期保留不可变段的映射。下一次仍读取最新指针并逐段核实文件修订。
    #[serde(skip)]
    pub reader_lease: Option<Box<Index>>,
}

impl ReconcileBatchOutcome {
    /// 返回尚未展开完的目录路径清单。
    pub fn pending_dirs(&self) -> Vec<PathBuf> {
        self.pending_expansions
            .iter()
            .map(|item| item.dir.clone())
            .collect()
    }
}

const EXPAND_ENTRY_LIMIT: usize = 2048;
const EXPAND_TIME_LIMIT: std::time::Duration = std::time::Duration::from_millis(450);

/// 线索来自正文库或本轮通知，不信任其中的路径。每次均验证范围、卷身份和文件元数据。
pub fn publish_missing(
    dir: &Path,
    settings: &Settings,
    store: &Store,
    base: u64,
    hints: &[PathBuf],
    cancel: &AtomicBool,
) -> Result<bool> {
    publish_missing_inner(dir, settings, store, base, hints, cancel, None)
}

fn publish_missing_inner(
    dir: &Path,
    settings: &Settings,
    store: &Store,
    base: u64,
    hints: &[PathBuf],
    cancel: &AtomicBool,
    mut preview: Option<&mut resume::Preview>,
) -> Result<bool> {
    if hints.is_empty() || cancel.load(Ordering::Acquire) {
        return Ok(false);
    }
    let token = settings.scope_token()?;
    ensure_current_scope(dir, &token)?;
    let current = store.load()?;
    if current.generation() != base
        || current.scope_token() != token
        || current.journal_checkpoint().is_some()
    {
        return Ok(false);
    }
    let mut builder = IndexBuilder::new(token.clone());
    let mut candidates = HashMap::new();
    let mut checked = HashSet::new();
    for path in hints.iter().take(512) {
        if cancel.load(Ordering::Acquire) {
            return Ok(false);
        }
        let Some(text) = path.to_str() else { continue };
        if settings.allows_name(path, false).unwrap_or(false) {
            candidates.insert(dedup_path_key(text), path);
        }
    }
    // 同名项多时逐条倒排会耗尽共享时限，导致排在后面的新文件每一轮都被跳过。
    current.exclude_known_names(&mut candidates, cancel)?;
    for path in candidates.into_values() {
        if cancel.load(Ordering::Acquire) {
            return Ok(false);
        }
        let Some(root) = settings
            .roots
            .iter()
            .map(|s| Path::new(&s.path))
            .filter(|root| xs_platform::local_path_within(path, root).unwrap_or(false))
            .max_by_key(|root| root.as_os_str().len())
        else {
            continue;
        };
        if !checked.contains(root) {
            if settings
                .root_identity(root)
                .is_some_and(|id| FileRevision::at_path(root).map(|r| r.identity).ok() != Some(id))
            {
                continue;
            }
            checked.insert(root.to_path_buf());
        }
        if let Ok(Some(entry)) =
            xs_platform::inspect_scoped_entry(settings, path, &[dir.to_owned()])
        {
            if !entry.is_dir {
                if let Some(cache) = preview.as_deref_mut() {
                    cache.note(&entry.path);
                }
                add_entries(&mut builder, &[entry])?;
            }
        }
    }
    if builder.is_empty() || cancel.load(Ordering::Acquire) {
        return Ok(false);
    }
    let delta = builder.finish(base.checked_add(1).context("名称代次耗尽")?)?;
    ensure_current_scope(dir, &token)?;
    // 保持 current 存活至 publish_delta 完成，确保写锁内命中 READERS 弱引用段缓存。
    store.publish_delta(base, &[], &delta)?;
    drop(current);
    Ok(true)
}

/// 旧代次尚未覆盖全盘时，常用目录优先发布；后续完整校准独立进行。
/// 已有记录只用同一路径的新修订替换，绝不按这份有限清单清理其他目录。
#[cfg(windows)]
pub fn refresh_priority(
    dir: &Path,
    expected: &str,
    cancel: &AtomicBool,
) -> Result<(usize, Vec<PathBuf>)> {
    refresh_priority_with_recent(dir, expected, cancel, None)
}

/// 复用已加载的旧目录，为前次已发布名称、未完成正文的文件提供有界线索。
#[cfg(windows)]
pub fn refresh_priority_with_recent(
    dir: &Path,
    expected: &str,
    cancel: &AtomicBool,
    recent: Option<&mut Vec<PathBuf>>,
) -> Result<(usize, Vec<PathBuf>)> {
    let settings = load_settings(dir)?;
    ensure!(settings.scope_token()? == expected, "优先收录范围已变更");
    let store = Store::open(dir.join("index"))?;
    let entries = xs_platform::priority_entries(&settings, dir, cancel)?;
    let paths = entries.iter().map(|e| PathBuf::from(&e.path)).collect();
    if cancel.load(Ordering::Acquire) {
        return Ok((0, paths));
    }
    if !store.has_snapshot()? {
        let mut first = IndexBuilder::new(expected.to_owned());
        first.set_coverage_complete(false);
        add_entries(&mut first, &entries)?;
        ensure_current_scope(dir, expected)?;
        if !cancel.load(Ordering::Acquire) {
            store.publish(&first.finish(1)?)?;
            return Ok((entries.len(), paths));
        }
        return Ok((0, paths));
    }
    let current = store.load()?;
    if current.scope_token() != expected || current.journal_checkpoint().is_some() {
        return Ok((0, paths));
    }
    let recently_published: Vec<_> = current
        .recent_small_deltas(cancel)?
        .into_iter()
        .map(|r| PathBuf::from(r.path))
        .filter(|p| {
            settings.allows_name(p, false).unwrap_or(false)
                && !xs_platform::local_path_within(p, dir).unwrap_or(true)
        })
        .collect();
    // 上次运行期间可能未处理到删除通知。只复核有界小增量中的真实文件，
    // 明确缺失才清理。不会根据有限的优先目录列表推断整个目录已经扫完。
    let mut verified = verify_name_changes(dir, &settings, &recently_published, cancel)?;
    if let Some(out) = recent {
        out.extend(
            verified
                .entries
                .values()
                .flatten()
                .map(|e| PathBuf::from(&e.path)),
        );
    }
    for entry in entries {
        let key = dedup_path_key(&entry.path);
        if !verified.entries.contains_key(&key) {
            verified.paths.push(PathBuf::from(&entry.path));
            verified.entries.insert(key, Some(entry));
        }
    }
    let (changed, removed, touched) =
        build_watcher_delta(dir, &settings, &current, &mut verified, cancel)?;
    let count = changed.len();
    if (count == 0 && removed.is_empty()) || cancel.load(Ordering::Acquire) {
        return Ok((0, paths));
    }
    let generation = current.generation();
    resume::retain_changes(&store, &settings, expected, &touched)?;
    let delta = changed.finish(generation.checked_add(1).context("索引代次耗尽")?)?;
    ensure_current_scope(dir, expected)?;
    if cancel.load(Ordering::Acquire) {
        return Ok((0, paths));
    }
    // 保持 current 存活至 publish_delta 完成，确保写锁内复用未变段的弱引用缓存。
    store.publish_delta(generation, &removed, &delta)?;
    drop(current);
    Ok((count, paths))
}

/// 监听路径仅为提示。以当前授权和重新打开的文件身份决定增删，
/// 无法确定目录覆盖、代次或权限时保留原索引并要求校准。
pub fn reconcile_changed_paths(
    dir: &Path,
    expected_scope_token: &str,
    paths: &[PathBuf],
    cancel: &AtomicBool,
) -> Result<ReconcileOutcome> {
    Ok(reconcile(
        dir,
        expected_scope_token,
        ReconcileSource::Watcher {
            paths,
            continuations: &[],
            allow_continuation: false,
            entry_limit: EXPAND_ENTRY_LIMIT,
            time_limit: EXPAND_TIME_LIMIT,
        },
        cancel,
    )?
    .outcome)
}

/// 支持大目录分批展开的监听路径增量核对入口。
///
/// 新移入或改名的目录超过单次预算（2048 条 / 450ms）时，提交已采集条目并在
/// `pending_expansions` 返回剩余目录与游标，供调用方继续分批推进，而非立刻标成
/// 覆盖缺失并等待 120s 后的全盘重扫。
pub fn reconcile_changed_paths_batched(
    dir: &Path,
    expected_scope_token: &str,
    paths: &[PathBuf],
    continuations: &[PendingDirExpansion],
    cancel: &AtomicBool,
) -> Result<ReconcileBatchOutcome> {
    reconcile(
        dir,
        expected_scope_token,
        ReconcileSource::Watcher {
            paths,
            continuations,
            allow_continuation: true,
            entry_limit: EXPAND_ENTRY_LIMIT,
            time_limit: EXPAND_TIME_LIMIT,
        },
        cancel,
    )
}

#[cfg(windows)]
/// 从当前已发布游标增量读取 Windows 卷日志。不能安全解释的事件要求完整校准。
pub fn reconcile_native_journal(
    dir: &Path,
    expected_scope_token: &str,
    cancel: &AtomicBool,
) -> Result<ReconcileOutcome> {
    Ok(reconcile(
        dir,
        expected_scope_token,
        ReconcileSource::NativeJournal,
        cancel,
    )?
    .outcome)
}

enum ReconcileSource<'a> {
    Watcher {
        paths: &'a [PathBuf],
        continuations: &'a [PendingDirExpansion],
        allow_continuation: bool,
        entry_limit: usize,
        time_limit: std::time::Duration,
    },
    #[cfg(windows)]
    NativeJournal,
}

pub(super) struct VerifiedNameChanges {
    pub(super) entries: HashMap<String, Option<FileEntry>>,
    pub(super) paths: Vec<PathBuf>,
    pub(super) incomplete: bool,
    pub(super) pending_expansions: Vec<PendingDirExpansion>,
}

fn path_separator() -> char {
    if cfg!(windows) {
        '/'
    } else {
        std::path::MAIN_SEPARATOR
    }
}

fn path_for_parent_key(sample_child: &Path, parent_key: &str) -> Option<PathBuf> {
    sample_child
        .ancestors()
        .find(|ancestor| dedup_path_key(&ancestor.to_string_lossy()) == parent_key)
        .map(Path::to_path_buf)
}

fn same_path_as_scope(path: &Path, root: &Path) -> bool {
    path.to_str()
        .zip(root.to_str())
        .is_some_and(|(path, root)| dedup_path_key(path) == dedup_path_key(root))
}

/// 原始通知可能来自已换卷、失效目录或者程序自身。只使用经过当前元数据验证的路径。
fn verify_name_changes(
    dir: &Path,
    settings: &Settings,
    paths: &[PathBuf],
    cancel: &AtomicBool,
) -> Result<VerifiedNameChanges> {
    let accepts = settings.name_filter()?;
    let exclusions = [dir.to_path_buf()];
    let mut result = VerifiedNameChanges {
        entries: HashMap::new(),
        paths: Vec::new(),
        incomplete: false,
        pending_expansions: Vec::new(),
    };
    let mut roots = HashMap::new();
    let mut seen = HashSet::new();
    for path in paths.iter().rev() {
        if cancel.load(Ordering::Acquire) {
            break;
        }
        let Some(text) = path.to_str() else { continue };
        let key = dedup_path_key(text);
        if !seen.insert(key.clone())
            || !accepts(path, true).unwrap_or(false)
            || xs_platform::local_path_within(path, dir).unwrap_or(true)
        {
            continue;
        }
        let Some(root) = settings
            .roots
            .iter()
            .map(|s| Path::new(&s.path))
            .filter(|root| xs_platform::local_path_within(path, root).unwrap_or(false))
            .max_by_key(|root| root.as_os_str().len())
        else {
            continue;
        };
        if same_path_as_scope(path, root)
            || !*roots.entry(root).or_insert_with(|| {
                FileRevision::at_path(root).is_ok_and(|r| {
                    settings
                        .root_identity(root)
                        .is_none_or(|id| id == r.identity)
                })
            })
        {
            result.incomplete = true;
            continue;
        }
        match xs_platform::inspect_scoped_entry(settings, path, &exclusions) {
            Ok(entry) => {
                result.paths.push(path.clone());
                result.entries.insert(key, entry);
            }
            // 单个路径不可读时保留该路径旧记录，其余已验证的变化仍可发布。
            Err(_) => result.incomplete = true,
        }
    }
    resolve_transient_missing_parents(dir, settings, &mut result, cancel);
    Ok(result)
}

/// 当父目录在批内被观测为缺失但同批内仍有子项存在时，复核子项与父目录的磁盘实际存在性，
/// 防止父目录瞬态缺失无差别抹掉仍真实存在的有效子项。
fn resolve_transient_missing_parents(
    dir: &Path,
    settings: &Settings,
    result: &mut VerifiedNameChanges,
    cancel: &AtomicBool,
) {
    let separator = path_separator();
    let exclusions = [dir.to_path_buf()];
    let missing_parents: Vec<(String, PathBuf)> = result
        .paths
        .iter()
        .filter_map(|path| {
            let key = dedup_path_key(&path.to_string_lossy());
            matches!(result.entries.get(&key), Some(None)).then(|| (key, path.clone()))
        })
        .collect();
    if missing_parents.is_empty() {
        return;
    }
    let mut remove_keys = HashSet::new();
    for (parent_key, parent_path) in missing_parents {
        if cancel.load(Ordering::Acquire) {
            result.incomplete = true;
            break;
        }
        let prefix = format!("{}{separator}", parent_key.trim_end_matches(separator));
        let child_paths: Vec<(String, PathBuf)> = result
            .entries
            .iter()
            .filter_map(|(k, v)| {
                (k != &parent_key && k.starts_with(&prefix))
                    .then(|| {
                        v.as_ref()
                            .map(|entry| (k.clone(), PathBuf::from(&entry.path)))
                    })
                    .flatten()
            })
            .collect();
        if child_paths.is_empty() {
            continue;
        }
        let mut preserve_parent = false;
        for (child_key, child_path) in child_paths {
            if cancel.load(Ordering::Acquire) {
                preserve_parent = true;
                result.incomplete = true;
                break;
            }
            match xs_platform::inspect_scoped_entry(settings, &child_path, &exclusions) {
                Ok(Some(live)) => {
                    result.entries.insert(child_key, Some(live));
                    preserve_parent = true;
                }
                Ok(None) => {
                    result.entries.insert(child_key, None);
                }
                Err(_) => {
                    result.entries.remove(&child_key);
                    remove_keys.insert(child_key);
                    preserve_parent = true;
                    result.incomplete = true;
                }
            }
        }
        if preserve_parent {
            match xs_platform::inspect_scoped_entry(settings, &parent_path, &exclusions) {
                Ok(Some(live_parent)) => {
                    result.entries.insert(parent_key, Some(live_parent));
                }
                Ok(None) | Err(_) => {
                    result.entries.remove(&parent_key);
                    remove_keys.insert(parent_key);
                    result.incomplete = true;
                }
            }
        }
    }
    if !remove_keys.is_empty() {
        result
            .paths
            .retain(|path| !remove_keys.contains(&dedup_path_key(&path.to_string_lossy())));
    }
}

fn dir_unchanged_in_indexes(
    existing: &[&Index],
    path: &Path,
    raw_path: &str,
    identity: xs_platform::FileIdentity,
    start: Instant,
    cancel: &AtomicBool,
) -> Result<bool> {
    for index in existing {
        if let Some(ids) = index.find_local_path(path, start, cancel)? {
            if let [id] = ids.as_slice() {
                let row = index.record(*id)?;
                if row.source == "local"
                    && row.path == raw_path
                    && row.is_dir
                    && index
                        .record_revision(*id)?
                        .is_some_and(|r| r.identity == identity)
                {
                    return Ok(true);
                }
            }
        }
    }
    Ok(false)
}

/// 目录移入或改名可能只有父目录的通知。沿用标准扫描的授权和本地边界检查，
/// 在放宽后的本地预算内（2048 条 / 450ms）补入子项；超出单次预算的目录/游标记录至
/// `changes.pending_expansions`，供调用方继续分批推进。
fn expand_new_directories(
    current: &Index,
    dir: &Path,
    settings: &Settings,
    changes: &mut VerifiedNameChanges,
    continuations: &[PendingDirExpansion],
    cancel: &AtomicBool,
) -> Result<()> {
    expand_new_directories_with_budget(
        &[current],
        dir,
        settings,
        changes,
        continuations,
        EXPAND_ENTRY_LIMIT,
        EXPAND_TIME_LIMIT,
        cancel,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn expand_new_directories_for_indexes(
    existing: &[&Index],
    dir: &Path,
    settings: &Settings,
    changes: &mut VerifiedNameChanges,
    cancel: &AtomicBool,
) -> Result<()> {
    expand_new_directories_with_budget(
        existing,
        dir,
        settings,
        changes,
        &[],
        EXPAND_ENTRY_LIMIT,
        EXPAND_TIME_LIMIT,
        cancel,
    )
}

#[allow(clippy::too_many_arguments)]
fn expand_new_directories_with_budget(
    existing: &[&Index],
    dir: &Path,
    settings: &Settings,
    changes: &mut VerifiedNameChanges,
    continuations: &[PendingDirExpansion],
    entry_limit: usize,
    time_limit: std::time::Duration,
    cancel: &AtomicBool,
) -> Result<()> {
    let start = Instant::now();
    let base_exclusions = [dir.to_owned()];
    let mut candidates: Vec<(FileEntry, Option<PathBuf>, bool)> = Vec::new();
    let mut seen_candidates = HashSet::new();

    // 先纳入调用方回传的续展目录游标；若目录在两批之间被删除、替换或不可访问则走对应分支。
    for cont in continuations {
        if cancel.load(Ordering::Acquire) {
            changes.incomplete = true;
            break;
        }
        let Some(text) = cont.dir.to_str() else {
            continue;
        };
        let key = dedup_path_key(text);
        if !seen_candidates.insert(key.clone()) {
            continue;
        }
        match xs_platform::inspect_scoped_entry(settings, &cont.dir, &base_exclusions) {
            Ok(Some(entry)) if entry.is_dir => {
                // 若同路径目录在两批之间对象身份发生变化，重置游标从头展开新目录。
                let after = match (&cont.after, entry.revision.as_ref()) {
                    (Some(cursor), Some(rev))
                        if dir_unchanged_in_indexes(
                            existing,
                            &cont.dir,
                            &entry.path,
                            rev.identity,
                            start,
                            cancel,
                        )? =>
                    {
                        Some(cursor.clone())
                    }
                    _ => None,
                };
                if let std::collections::hash_map::Entry::Vacant(slot) = changes.entries.entry(key)
                {
                    changes.paths.push(PathBuf::from(&entry.path));
                    slot.insert(Some(entry.clone()));
                }
                candidates.push((entry, after, true));
            }
            Ok(Some(entry)) => {
                if let std::collections::hash_map::Entry::Vacant(slot) = changes.entries.entry(key)
                {
                    changes.paths.push(PathBuf::from(&entry.path));
                    slot.insert(Some(entry));
                }
            }
            Ok(None) => {
                if let std::collections::hash_map::Entry::Vacant(slot) = changes.entries.entry(key)
                {
                    changes.paths.push(cont.dir.clone());
                    slot.insert(None);
                }
            }
            Err(_) => {
                changes.incomplete = true;
            }
        }
    }

    for entry in changes
        .entries
        .values()
        .flatten()
        .filter(|entry| entry.is_dir)
    {
        let key = dedup_path_key(&entry.path);
        if seen_candidates.insert(key) {
            candidates.push((entry.clone(), None, false));
        }
    }
    candidates.sort_unstable_by_key(|(entry, _, is_cont)| {
        (
            Path::new(&entry.path).components().count(),
            usize::from(!*is_cont),
        )
    });

    let mut visited = Vec::<PathBuf>::new();
    let mut remaining = entry_limit;
    let mut iter = candidates.into_iter();
    while let Some((entry, after, is_continuation)) = iter.next() {
        let path = Path::new(&entry.path);
        if visited
            .iter()
            .any(|p| xs_platform::local_path_within(path, p).unwrap_or(false))
        {
            continue;
        }
        if cancel.load(Ordering::Acquire) {
            changes.incomplete = true;
            break;
        }
        if remaining == 0 || start.elapsed() >= time_limit {
            changes.pending_expansions.push(PendingDirExpansion {
                dir: path.to_owned(),
                after,
            });
            for (rest_entry, rest_after, _) in iter {
                let rest_path = Path::new(&rest_entry.path);
                if !visited
                    .iter()
                    .any(|p| xs_platform::local_path_within(rest_path, p).unwrap_or(false))
                {
                    changes.pending_expansions.push(PendingDirExpansion {
                        dir: rest_path.to_owned(),
                        after: rest_after,
                    });
                }
            }
            break;
        }
        let Some(revision) = entry.revision.as_ref() else {
            changes.incomplete = true;
            continue;
        };
        if !is_continuation
            && dir_unchanged_in_indexes(
                existing,
                path,
                &entry.path,
                revision.identity,
                start,
                cancel,
            )?
        {
            continue;
        }
        let Some(owner) = settings
            .roots
            .iter()
            .filter(|root| {
                xs_platform::local_path_within(path, Path::new(&root.path)).unwrap_or(false)
            })
            .max_by_key(|root| Path::new(&root.path).components().count())
        else {
            continue;
        };
        let mut scoped = settings.clone();
        scoped.mode = xs_platform::SpeedMode::Standard;
        scoped.roots.retain(|root| {
            xs_platform::local_path_within(Path::new(&root.path), path).unwrap_or(false)
        });
        let mut root = owner.clone();
        root.path.clone_from(&entry.path);
        scoped.roots.push(root);
        let mut exclusions = vec![dir.to_owned()];
        let mut identities = Vec::new();
        for root in &scoped.roots {
            let root = Path::new(&root.path);
            let actual = FileRevision::at_path(root).ok().map(|r| r.identity);
            let expected = if root == path {
                Some(revision.identity)
            } else {
                settings.root_identity(root)
            };
            if let Some(actual) =
                actual.filter(|id| expected.is_none_or(|expected| *id == expected))
            {
                identities.push((root, actual));
            } else {
                exclusions.push(root.to_owned());
                changes.incomplete = true;
            }
        }
        let owner_path = Path::new(&owner.path);
        let Ok(owner_revision) = FileRevision::at_path(owner_path) else {
            changes.incomplete = true;
            continue;
        };
        if settings
            .root_identity(owner_path)
            .is_some_and(|id| id != owner_revision.identity)
        {
            changes.incomplete = true;
            continue;
        }
        identities.push((owner_path, owner_revision.identity));

        // 非 Windows 平台无有序游标遍历时，续展阶段跳过已在索引中的子项以保证稳定前进。
        let already_indexed: Option<HashSet<String>> =
            if !cfg!(windows) && is_continuation && after.is_some() {
                let sep = path_separator();
                let key = dedup_path_key(&entry.path);
                let prefix = format!("{}{sep}", key.trim_end_matches(sep));
                let mut known = HashSet::new();
                known.insert(key);
                for index in existing {
                    for id in index.matching_local_paths_and_descendants(
                        &HashSet::new(),
                        std::slice::from_ref(&prefix),
                        cancel,
                    )? {
                        known.insert(dedup_path_key(&index.record(id)?.path));
                    }
                }
                Some(known)
            } else {
                None
            };

        let mut collected = Vec::new();
        let stop = AtomicBool::new(false);
        let report = xs_platform::scan_resilient_after(
            &scoped,
            &stop,
            |_| {
                if cancel.load(Ordering::Acquire) || start.elapsed() >= time_limit {
                    stop.store(true, Ordering::Release);
                }
            },
            &exclusions,
            32,
            after.as_deref(),
            |batch| {
                let mut available = remaining.saturating_sub(collected.len());
                let mut truncated = false;
                for row in batch {
                    if already_indexed
                        .as_ref()
                        .is_some_and(|known| known.contains(&dedup_path_key(&row.path)))
                    {
                        continue;
                    }
                    if available == 0 {
                        truncated = true;
                        break;
                    }
                    collected.push(row.clone());
                    available -= 1;
                }
                if truncated
                    || remaining.saturating_sub(collected.len()) == 0
                    || cancel.load(Ordering::Acquire)
                    || start.elapsed() >= time_limit
                {
                    stop.store(true, Ordering::Release);
                }
                Ok(())
            },
        );
        let user_cancelled = cancel.load(Ordering::Acquire);
        let budget_hit = !user_cancelled && stop.load(Ordering::Acquire);
        let had_scan_error = match &report {
            Ok(r) => {
                !r.scan_errors.is_empty()
                    || !r.offline_roots.is_empty()
                    || r.root_statuses
                        .iter()
                        .any(|s| !s.online || s.error.is_some())
            }
            Err(_) => true,
        };
        if !identities
            .into_iter()
            .all(|(root, id)| FileRevision::at_path(root).is_ok_and(|r| r.identity == id))
        {
            changes.incomplete = true;
            continue;
        }
        if user_cancelled || had_scan_error {
            changes.incomplete = true;
        }
        let last_path = collected.last().map(|row| PathBuf::from(&row.path));
        remaining = remaining.saturating_sub(collected.len());
        for row in collected {
            let key = dedup_path_key(&row.path);
            if let std::collections::hash_map::Entry::Vacant(slot) = changes.entries.entry(key) {
                changes.paths.push(PathBuf::from(&row.path));
                slot.insert(Some(row));
            }
        }
        visited.push(path.to_owned());
        if budget_hit && !had_scan_error && !user_cancelled {
            changes.pending_expansions.push(PendingDirExpansion {
                dir: path.to_owned(),
                after: last_path.or(after),
            });
        }
    }
    Ok(())
}

/// 在按父目录缺失前缀裁除索引子项前，先探测父目录与代表性子项的实际存在性；
/// 仅确认磁盘不存在的子项才允许裁除，仍存在的子项保留并标记覆盖未完成。
fn filter_live_missing_descendants(
    dir: &Path,
    settings: &Settings,
    current: &Index,
    changes: &mut VerifiedNameChanges,
    missing_dirs: &mut Vec<String>,
    by_key: &mut HashMap<String, Vec<u32>>,
    cancel: &AtomicBool,
) -> Result<()> {
    const SAMPLE_LIMIT: usize = 16;
    const FULL_PROBE_LIMIT: usize = 512;
    if missing_dirs.is_empty() {
        return Ok(());
    }
    let exclusions = [dir.to_path_buf()];
    let separator = path_separator();
    let mut protected_prefixes = HashSet::new();
    let mut live_keys = HashSet::new();
    for prefix in missing_dirs.iter() {
        if cancel.load(Ordering::Acquire) {
            changes.incomplete = true;
            protected_prefixes.insert(prefix.clone());
            continue;
        }
        let descendant_keys: Vec<String> = by_key
            .keys()
            .filter(|k| k.starts_with(prefix))
            .cloned()
            .collect();
        if descendant_keys.is_empty() {
            continue;
        }
        let parent_key = prefix.trim_end_matches(separator);
        let mut transient_detected = false;
        let mut probed = HashMap::<String, Option<bool>>::new();
        // 先核对父目录本身；若父目录此刻仍可访问或状态不确定，则按瞬态缺失处理。
        let parent_path = by_key
            .get(parent_key)
            .and_then(|ids| ids.first())
            .and_then(|&id| current.record(id).ok().map(|r| PathBuf::from(r.path)))
            .or_else(|| {
                by_key
                    .get(&descendant_keys[0])
                    .and_then(|ids| ids.first())
                    .and_then(|&id| current.record(id).ok())
                    .and_then(|r| path_for_parent_key(Path::new(&r.path), parent_key))
            });
        if let Some(parent_path) = parent_path {
            if !matches!(
                xs_platform::inspect_scoped_entry(settings, &parent_path, &exclusions),
                Ok(None)
            ) {
                transient_detected = true;
            }
        }
        if !transient_detected {
            for key in descendant_keys.iter().take(SAMPLE_LIMIT) {
                if cancel.load(Ordering::Acquire) {
                    transient_detected = true;
                    changes.incomplete = true;
                    break;
                }
                let Some(&id) = by_key.get(key).and_then(|ids| ids.first()) else {
                    continue;
                };
                let row = current.record(id)?;
                match xs_platform::inspect_scoped_entry(settings, Path::new(&row.path), &exclusions)
                {
                    Ok(None) => {
                        probed.insert(key.clone(), Some(false));
                    }
                    Ok(Some(_)) => {
                        probed.insert(key.clone(), Some(true));
                        transient_detected = true;
                    }
                    Err(_) => {
                        probed.insert(key.clone(), None);
                        transient_detected = true;
                    }
                }
            }
        }
        if !transient_detected {
            continue;
        }
        changes.incomplete = true;
        protected_prefixes.insert(prefix.clone());
        live_keys.insert(parent_key.to_owned());
        for (seen, key) in descendant_keys.into_iter().enumerate() {
            let keep = if let Some(cached) = probed.get(&key) {
                !matches!(cached, Some(false))
            } else if seen >= FULL_PROBE_LIMIT || cancel.load(Ordering::Acquire) {
                true
            } else if let Some(&id) = by_key.get(&key).and_then(|ids| ids.first()) {
                let row = current.record(id)?;
                !matches!(
                    xs_platform::inspect_scoped_entry(settings, Path::new(&row.path), &exclusions),
                    Ok(None)
                )
            } else {
                false
            };
            if keep {
                live_keys.insert(key);
            }
        }
    }
    if !protected_prefixes.is_empty() {
        missing_dirs.retain(|p| !protected_prefixes.contains(p));
        for key in &live_keys {
            by_key.remove(key);
        }
        for prefix in &protected_prefixes {
            let parent_key = prefix.trim_end_matches(separator);
            if matches!(changes.entries.get(parent_key), Some(None)) {
                changes.entries.remove(parent_key);
            }
        }
        changes.paths.retain(|path| {
            changes
                .entries
                .contains_key(&dedup_path_key(&path.to_string_lossy()))
        });
    }
    Ok(())
}

/// 供续扫终态发布复核 `missing_dirs` 命中的分段 ID，防止父目录瞬态缺失误删真实存在的子项。
pub(super) fn filter_live_missing_ids(
    dir: &Path,
    settings: &Settings,
    segment: &Index,
    ids: &mut Vec<u32>,
    missing_dirs: &[String],
    cancel: &AtomicBool,
) -> Result<bool> {
    const SAMPLE_LIMIT: usize = 16;
    const FULL_PROBE_LIMIT: usize = 512;
    if missing_dirs.is_empty() || ids.is_empty() {
        return Ok(false);
    }
    let exclusions = [dir.to_path_buf()];
    let separator = path_separator();
    let mut records: Vec<(u32, String, String)> = Vec::with_capacity(ids.len());
    for &id in ids.iter() {
        let row = segment.record(id)?;
        let key = dedup_path_key(&row.path);
        records.push((id, key, row.path));
    }
    let mut keep_ids = HashSet::new();
    let mut transient_any = false;
    for prefix in missing_dirs {
        let parent_key = prefix.trim_end_matches(separator);
        if cancel.load(Ordering::Acquire) {
            transient_any = true;
            for (id, key, _) in &records {
                if key.starts_with(prefix) || key == parent_key {
                    keep_ids.insert(*id);
                }
            }
            continue;
        }
        let descendants: Vec<usize> = records
            .iter()
            .enumerate()
            .filter_map(|(idx, (_, key, _))| key.starts_with(prefix).then_some(idx))
            .collect();
        if descendants.is_empty() {
            continue;
        }
        let mut transient_detected = false;
        let mut probed = HashMap::<usize, Option<bool>>::new();
        let parent_path = records
            .iter()
            .find_map(|(_, key, raw)| (key == parent_key).then(|| PathBuf::from(raw)))
            .or_else(|| path_for_parent_key(Path::new(&records[descendants[0]].2), parent_key));
        if let Some(parent_path) = parent_path {
            if !matches!(
                xs_platform::inspect_scoped_entry(settings, &parent_path, &exclusions),
                Ok(None)
            ) {
                transient_detected = true;
            }
        }
        if !transient_detected {
            for &idx in descendants.iter().take(SAMPLE_LIMIT) {
                if cancel.load(Ordering::Acquire) {
                    transient_detected = true;
                    break;
                }
                match xs_platform::inspect_scoped_entry(
                    settings,
                    Path::new(&records[idx].2),
                    &exclusions,
                ) {
                    Ok(None) => {
                        probed.insert(idx, Some(false));
                    }
                    Ok(Some(_)) => {
                        probed.insert(idx, Some(true));
                        transient_detected = true;
                    }
                    Err(_) => {
                        probed.insert(idx, None);
                        transient_detected = true;
                    }
                }
            }
        }
        if !transient_detected {
            continue;
        }
        transient_any = true;
        for (id, key, _) in &records {
            if key == parent_key {
                keep_ids.insert(*id);
            }
        }
        for (seen, idx) in descendants.into_iter().enumerate() {
            let keep = if let Some(cached) = probed.get(&idx) {
                !matches!(cached, Some(false))
            } else if seen >= FULL_PROBE_LIMIT || cancel.load(Ordering::Acquire) {
                true
            } else {
                !matches!(
                    xs_platform::inspect_scoped_entry(
                        settings,
                        Path::new(&records[idx].2),
                        &exclusions,
                    ),
                    Ok(None)
                )
            };
            if keep {
                keep_ids.insert(records[idx].0);
            }
        }
    }
    if !keep_ids.is_empty() {
        ids.retain(|id| !keep_ids.contains(id));
    }
    Ok(transient_any)
}

fn changed_name_ids(
    current: &Index,
    changes: &VerifiedNameChanges,
    cancel: &AtomicBool,
) -> Result<(Vec<u32>, Vec<String>)> {
    if changes.entries.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let start = Instant::now();
    let mut matched = Vec::new();
    let mut narrow = changes.paths.len() <= 64;
    if narrow {
        for path in &changes.paths {
            if let Some(ids) = current.find_local_path(path, start, cancel)? {
                matched.extend(ids);
            } else {
                narrow = false;
                break;
            }
        }
    }
    if !narrow {
        matched =
            current.matching_local_paths(&changes.entries.keys().cloned().collect(), cancel)?;
    }
    // 目录可能还没有出现在已发布的分段里，但其子项已存在。只在确有相关子目录时，
    // 使用前缀去除子项。普通删除不需要额外逐段核查全盘父路径。
    let separator = if cfg!(windows) {
        '/'
    } else {
        std::path::MAIN_SEPARATOR
    };
    let mut missing_dirs = Vec::new();
    let mut replaced_dirs = Vec::new();
    let mut matched_keys = HashSet::new();
    for &id in &matched {
        let row = current.record(id)?;
        let key = dedup_path_key(&row.path);
        matched_keys.insert(key.clone());
        if !row.is_dir {
            continue;
        }
        let prefix = format!("{}{separator}", key.trim_end_matches(separator));
        match changes.entries.get(&key) {
            Some(None) => missing_dirs.push(prefix),
            Some(Some(entry))
                if !entry.is_dir
                    || row.path != entry.path
                    || current
                        .record_revision(id)?
                        .zip(entry.revision)
                        .is_some_and(|(before, after)| before.identity != after.identity) =>
            {
                replaced_dirs.push(prefix);
            }
            _ => {}
        }
    }
    for (key, entry) in &changes.entries {
        if entry.is_none() && !matched_keys.contains(key) {
            missing_dirs.push(format!("{}{separator}", key.trim_end_matches(separator)));
        }
    }
    if !missing_dirs.is_empty() || !replaced_dirs.is_empty() {
        missing_dirs.sort_unstable();
        missing_dirs.dedup();
        replaced_dirs.extend(missing_dirs.iter().cloned());
        replaced_dirs.sort_unstable();
        replaced_dirs.dedup();
        matched.extend(current.matching_local_paths_and_descendants(
            &HashSet::new(),
            &replaced_dirs,
            cancel,
        )?);
    }
    matched.sort_unstable();
    matched.dedup();
    Ok((matched, missing_dirs))
}

fn build_watcher_delta(
    dir: &Path,
    settings: &Settings,
    current: &Index,
    changes: &mut VerifiedNameChanges,
    cancel: &AtomicBool,
) -> Result<(IndexBuilder, Vec<u32>, Vec<PathBuf>)> {
    let (matched, mut missing_dirs) = changed_name_ids(current, changes, cancel)?;
    let mut delta = IndexBuilder::new(current.scope_token().to_owned());
    let mut by_key: HashMap<String, Vec<u32>> = HashMap::new();
    for id in matched {
        let row = current.record(id)?;
        by_key
            .entry(dedup_path_key(&row.path))
            .or_default()
            .push(id);
    }
    filter_live_missing_descendants(
        dir,
        settings,
        current,
        changes,
        &mut missing_dirs,
        &mut by_key,
        cancel,
    )?;
    let mut deletes = Vec::new();
    let mut changed = Vec::new();
    for path in &changes.paths {
        let key = dedup_path_key(&path.to_string_lossy());
        let Some(entry_opt) = changes.entries.get(&key) else {
            continue;
        };
        let Some(entry) = entry_opt else {
            if let Some(ids) = by_key.remove(&key) {
                deletes.extend(ids);
            }
            // 路径可能仅存在于扫描暂存段，仍须在最终发布时核对。
            changed.push(path.clone());
            continue;
        };
        if missing_dirs.iter().any(|prefix| key.starts_with(prefix)) {
            continue;
        }
        if let Some(ids) = by_key.remove(&key) {
            if let [id] = ids.as_slice() {
                let record = current.record(*id)?;
                let properties = FileProperties {
                    created: entry.created,
                    attributes: entry.attributes,
                };
                if record.source == "local"
                    && record.path == entry.path
                    && record.is_dir == entry.is_dir
                    && record.size == entry.size
                    && record.modified == entry.modified
                    && current.record_revision(*id)? == entry.revision
                    && current.record_properties(*id)? == properties
                {
                    continue;
                }
            }
            deletes.extend(ids);
        }
        add_entries(&mut delta, std::slice::from_ref(entry))?;
        changed.push(path.clone());
    }
    deletes.extend(by_key.into_values().flatten());
    deletes.sort_unstable();
    deletes.dedup();
    Ok((delta, deletes, changed))
}

#[allow(clippy::too_many_arguments)]
fn reconcile_while_scanning(
    dir: &Path,
    settings: &Settings,
    store: &Store,
    stage: &mut resume::Stage,
    base: u64,
    paths: &[PathBuf],
    cancel: &AtomicBool,
    mut preview: Option<&mut resume::Preview>,
) -> Result<Option<u64>> {
    let current = store.load()?;
    ensure!(current.generation() == base, "校准期间名称快照已切换");
    let latest = load_settings(dir)?;
    ensure!(
        latest.scope_token()? == settings.scope_token()?,
        "监听范围已变化"
    );
    let mut changes = verify_name_changes(dir, &latest, paths, cancel)?;
    expand_new_directories(&current, dir, &latest, &mut changes, &[], cancel)?;
    let (delta, deleted, _) = build_watcher_delta(dir, &latest, &current, &mut changes, cancel)?;
    stage.followup |= changes.incomplete || !changes.pending_expansions.is_empty();
    if cancel.load(Ordering::Acquire) {
        return Ok(None);
    }
    stage.remember_live(store, &changes.paths)?;
    stage.reader_lease = Some(current);
    if let Some(cache) = preview.as_mut() {
        for path in &changes.paths {
            if let Some(path) = path.to_str() {
                cache.note(path);
            }
        }
    }
    // 仅在代次已核对且校准成功后确认。失败、未验证、未完成扩展的批次保留到下一轮。
    let confirm = || {
        if !changes.incomplete
            && changes.pending_expansions.is_empty()
            && !cancel.load(Ordering::Acquire)
        {
            if let Ok(scope) = latest.scope_token() {
                let _ = search_repair::ack_in_scope(dir, &scope, &changes.paths);
            }
        }
    };
    if delta.is_empty() && deleted.is_empty() {
        confirm();
        return Ok(None);
    }
    ensure_current_scope(dir, &latest.scope_token()?)?;
    let generation = base.checked_add(1).context("名称代次耗尽")?;
    // stage 持有本次已验证的段，发布时仍独立检查代次。
    let published = store
        .publish_delta(base, &deleted, &delta.finish(generation)?)?
        .generation;
    confirm();
    Ok(Some(published))
}

fn reconcile(
    dir: &Path,
    expected_scope_token: &str,
    source: ReconcileSource<'_>,
    cancel: &AtomicBool,
) -> Result<ReconcileBatchOutcome> {
    let simple = |outcome| ReconcileBatchOutcome {
        outcome,
        pending_expansions: Vec::new(),
        expanded_files: Vec::new(),
        reader_lease: None,
    };
    if cancel.load(Ordering::Acquire)
        || matches!(
            source,
            ReconcileSource::Watcher {
                paths,
                continuations,
                ..
            } if paths.is_empty() && continuations.is_empty()
        )
    {
        return Ok(simple(ReconcileOutcome::NoChange));
    }
    let settings = load_settings(dir)?;
    let token = settings.scope_token()?;
    if token != expected_scope_token {
        return Ok(simple(ReconcileOutcome::FullScanRequired));
    }
    let store = Store::open(dir.join("index"))?;
    if !store.has_snapshot()? {
        return Ok(simple(ReconcileOutcome::FullScanRequired));
    }
    let current = store.load()?;
    if validate_index_scope(&current, &settings).is_err() {
        return Ok(simple(ReconcileOutcome::FullScanRequired));
    }
    match source {
        ReconcileSource::Watcher {
            paths,
            continuations,
            allow_continuation,
            entry_limit,
            time_limit,
        } => {
            if current.journal_checkpoint().is_some()
                || paths.len().saturating_add(continuations.len()) > 4096
            {
                return Ok(simple(ReconcileOutcome::FullScanRequired));
            }
            let mut changes = verify_name_changes(dir, &settings, paths, cancel)?;
            let direct_count = changes.paths.len();
            expand_new_directories_with_budget(
                &[&current],
                dir,
                &settings,
                &mut changes,
                continuations,
                entry_limit,
                time_limit,
                cancel,
            )?;
            // 目录重命名通常只有父目录通知。新增和续展发现的子文件都需要送往正文队列。
            let expanded_files = changes
                .paths
                .iter()
                .skip(direct_count)
                .filter(|path| {
                    matches!(changes.entries.get(&dedup_path_key(&path.to_string_lossy())),
                        Some(Some(entry)) if !entry.is_dir)
                })
                .cloned()
                .collect();
            let (mut delta, deleted, _) =
                build_watcher_delta(dir, &settings, &current, &mut changes, cancel)?;
            if cancel.load(Ordering::Acquire) {
                return Ok(simple(ReconcileOutcome::NoChange));
            }
            // 普通增量可能发生在上一轮扫描中断之后。先保存路径，再提交可见增量。
            resume::retain_changes(&store, &settings, &token, &changes.paths)?;
            let effective_incomplete = changes.incomplete
                || (!allow_continuation && !changes.pending_expansions.is_empty());
            let pending_expansions = if allow_continuation && !changes.incomplete {
                changes.pending_expansions
            } else {
                Vec::new()
            };
            if delta.is_empty() && deleted.is_empty() {
                let outcome = if effective_incomplete {
                    ReconcileOutcome::FullScanRequired
                } else {
                    ReconcileOutcome::NoChange
                };
                return Ok(ReconcileBatchOutcome {
                    outcome,
                    pending_expansions,
                    expanded_files,
                    reader_lease: Some(Box::new(current)),
                });
            }
            let generation = current.generation();
            ensure_current_scope(dir, &token)?;
            delta.set_coverage_complete(!effective_incomplete);
            let delta = delta.finish(generation.checked_add(1).context("名称代次耗尽")?)?;
            // 保持 current 存活至 publish_delta 完成，确保写锁内命中 READERS 弱引用段缓存。
            let publication = store.publish_delta(generation, &deleted, &delta)?;
            let outcome = if effective_incomplete {
                ReconcileOutcome::PublishedNeedsScan(publication)
            } else {
                ReconcileOutcome::Published(publication)
            };
            Ok(ReconcileBatchOutcome {
                outcome,
                pending_expansions,
                expanded_files,
                reader_lease: Some(Box::new(current)),
            })
        }
        #[cfg(windows)]
        ReconcileSource::NativeJournal => {
            if !current.coverage_complete() {
                return Ok(simple(ReconcileOutcome::FullScanRequired));
            }
            let Some(previous) = current.journal_checkpoint() else {
                return Ok(simple(ReconcileOutcome::FullScanRequired));
            };
            let previous = xs_platform::NativeCheckpoint {
                volume_id: previous.volume_id.clone(),
                journal_id: previous.journal_id,
                cursor: previous.cursor,
            };
            let changes = xs_platform::read_scoped_journal_changes(&settings, &previous)?;
            if changes.requires_rebuild || changes.paths.len() > 4096 {
                return Ok(simple(ReconcileOutcome::FullScanRequired));
            }
            let checkpoint = JournalCheckpoint {
                volume_id: changes.checkpoint.volume_id,
                journal_id: changes.checkpoint.journal_id,
                cursor: changes.checkpoint.cursor,
            };
            let start = Instant::now();
            let mut deleted = BTreeSet::new();
            let mut seen_paths = BTreeSet::new();
            let mut builder = IndexBuilder::new(token.clone());
            for path in &changes.paths {
                if cancel.load(Ordering::Acquire) {
                    return Ok(simple(ReconcileOutcome::NoChange));
                }
                // 大小写改名可能同时给出旧名、新名。同一 Windows 键的多个提示
                // 需要校准，防止按旧拼写生成重复路径。
                let key = if cfg!(windows) {
                    path.to_string_lossy().replace('\\', "/").to_lowercase()
                } else {
                    path.to_string_lossy().into_owned()
                };
                if !seen_paths.insert(key) {
                    return Ok(simple(ReconcileOutcome::FullScanRequired));
                }
                let Some(prior_ids) = current.find_local_path(path, start, cancel)? else {
                    return Ok(simple(ReconcileOutcome::FullScanRequired));
                };
                if prior_ids.len() > 1 {
                    return Ok(simple(ReconcileOutcome::FullScanRequired));
                }
                let entry =
                    xs_platform::inspect_scoped_entry(&settings, path, &[dir.to_path_buf()])?;
                if entry.as_ref().is_some_and(|entry| entry.is_dir) {
                    return Ok(simple(ReconcileOutcome::FullScanRequired));
                }
                if let Some(&id) = prior_ids.first() {
                    let record = current.record(id)?;
                    if record.is_dir
                        || (cfg!(windows)
                            && record.path.replace('\\', "/")
                                != path.to_string_lossy().replace('\\', "/"))
                    {
                        return Ok(simple(ReconcileOutcome::FullScanRequired));
                    }
                    if let Some(entry) = &entry {
                        let properties = FileProperties {
                            created: entry.created,
                            attributes: entry.attributes,
                        };
                        if record.source == "local"
                            && record.path == entry.path
                            && record.size == entry.size
                            && record.modified == entry.modified
                            && current.record_revision(id)? == entry.revision
                            && current.record_properties(id)? == properties
                        {
                            continue;
                        }
                    }
                    deleted.insert(id);
                }
                if let Some(entry) = entry {
                    add_entries(&mut builder, std::slice::from_ref(&entry))?;
                }
            }
            if deleted.is_empty() && builder.is_empty() {
                // 不为自己的索引文件等范围外写入重复发布空代次，避免制造日志反馈循环。
                // 未移动的持久游标保守地覆盖下次仍需复核的事件。
                return Ok(simple(ReconcileOutcome::NoChange));
            }
            if load_settings(dir)?.scope_token()? != token {
                return Ok(simple(ReconcileOutcome::FullScanRequired));
            }
            if cancel.load(Ordering::Acquire) {
                return Ok(simple(ReconcileOutcome::NoChange));
            }
            let generation = current.generation();
            builder.set_journal_checkpoint(Some(checkpoint));
            let additions =
                builder.finish(generation.checked_add(1).context("generation exhausted")?)?;
            let publication = store.publish_delta(
                generation,
                &deleted.into_iter().collect::<Vec<_>>(),
                &additions,
            )?;
            drop(current);
            Ok(simple(ReconcileOutcome::Published(publication)))
        }
    }
}

fn add_entries(builder: &mut IndexBuilder, entries: &[FileEntry]) -> Result<()> {
    for entry in entries {
        builder.add_record_with_properties(
            FileRecord {
                path: entry.path.clone(),
                size: entry.size,
                modified: entry.modified,
                is_dir: entry.is_dir,
                source: entry.source.clone(),
            },
            None,
            entry.revision,
            FileProperties {
                created: entry.created,
                attributes: entry.attributes,
            },
        )?;
    }
    Ok(())
}

fn capture_batch_error(
    result: Result<()>,
    slot: &mut Option<anyhow::Error>,
) -> xs_platform::Result<()> {
    if let Err(error) = result {
        *slot = Some(error);
        return Err(xs_platform::PlatformError::InvalidSettings(
            "索引批次未能写入".into(),
        ));
    }
    Ok(())
}

/// Scope checks are lexical and happen before any filesystem probe. Local-path
/// and actual-type checks follow immediately before handing a path to the OS.
pub fn authorize_open(settings: &Settings, record: &FileRecord) -> Result<PathBuf> {
    ensure!(
        record.source == "local",
        "离线目录仅提供文件信息；请先将真实本地目录加入范围并重新扫描。"
    );
    let path = PathBuf::from(&record.path);
    ensure!(
        settings.allows_filename(&path, record.is_dir)?,
        "文件已不在当前授权目录、文件类型或排除策略内。"
    );
    xs_platform::validate_local_path(&path, false)?;
    let metadata = std::fs::symlink_metadata(&path)?;
    ensure!(
        (metadata.is_file() || metadata.is_dir()) && metadata.is_dir() == record.is_dir,
        "文件类型已发生变化，请重新扫描。"
    );
    ensure!(
        settings.allows_filename(&path, metadata.is_dir())?,
        "文件已不在当前授权目录、文件类型或排除策略内。"
    );
    Ok(path)
}

/// 对当前搜索代次的结果再次确认授权和原文件对象，防止打开同名替换的文件。
pub fn authorize_indexed_open(dir: &Path, index: &Index, id: u32) -> Result<PathBuf> {
    let settings = load_settings(dir)?;
    validate_index_scope(index, &settings)?;
    let record = index.record(id)?;
    let path = authorize_open(&settings, &record)?;
    if let Some(expected) = index.record_revision(id)? {
        ensure!(
            FileRevision::at_path(&path)? == expected,
            "文件已被替换或修改，请刷新搜索结果。"
        );
    }
    validate_index_scope(index, &load_settings(dir)?)?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn office_history_hints_keep_template_and_tabular_text_slots_under_txt_backlog() {
        let fixture = tempfile::tempdir().unwrap();
        let mut builder = IndexBuilder::new("office-history-test".into());
        let mut add = |name: &str| {
            builder
                .add(FileRecord {
                    path: fixture.path().join(name).to_str().unwrap().to_owned(),
                    size: 20,
                    modified: 0,
                    is_dir: false,
                    source: "local".into(),
                })
                .unwrap();
        };
        for i in 0..1100 {
            add(&format!("附件{i}.TXT"));
        }
        for ext in ["csv", "tsv"] {
            for i in 0..520 {
                add(&format!("记录{i}.{ext}"));
            }
        }
        for name in [
            "模板.DOTM",
            "工作簿.xltx",
            "母版.dpt",
            "放映.ppsx",
            "政策.pdf",
            "来函.eml",
            "压缩.zip",
            "脚本.rs",
        ] {
            add(name);
        }
        let index = builder.finish(1).unwrap();
        let mut hints = BTreeSet::new();
        collect_office(&index, &AtomicBool::new(false), &mut hints).unwrap();
        // 部分快照与续扫段可能重叠，重复收集时仍不得突破全局分类限额。
        collect_office(&index, &AtomicBool::new(false), &mut hints).unwrap();
        for (ext, count) in [("TXT", 1024), ("csv", 512), ("tsv", 512)] {
            assert_eq!(
                hints
                    .iter()
                    .filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case(ext)))
                    .count(),
                count
            );
        }
        for name in [
            "模板.DOTM",
            "工作簿.xltx",
            "母版.dpt",
            "放映.ppsx",
            "政策.pdf",
            "来函.eml",
            "压缩.zip",
        ] {
            assert!(hints.contains(&fixture.path().join(name)), "{name}");
        }
        assert!(!hints.contains(&fixture.path().join("脚本.rs")));
    }

    #[test]
    fn cancelled_first_scan_keeps_only_committed_batches_marked_partial() {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().join("fixture");
        let data = temporary.path().join("data");
        std::fs::create_dir(&root).unwrap();
        for number in 0..6 {
            std::fs::write(root.join(format!("fixture-{number}.txt")), b"synthetic").unwrap();
        }
        let settings = Settings {
            roots: vec![xs_platform::Scope::new(root.to_str().unwrap())],
            ..Default::default()
        };
        save_settings(&data, &settings).unwrap();
        let store = Store::open(data.join("index")).unwrap();
        let cancel = AtomicBool::new(false);
        let outcome = rebuild_resilient::<2, 2>(
            &data,
            None,
            &cancel,
            |progress| {
                if progress.indexed >= 2 {
                    let index = store.load().unwrap();
                    assert_eq!(index.len(), 2);
                    assert!(!index.coverage_complete());
                    cancel.store(true, Ordering::Release);
                }
            },
            |_| Ok(()),
            None,
            None,
            None,
        )
        .unwrap()
        .outcome;
        assert!(outcome.published && outcome.report.cancelled);
        let response = load_index(&data)
            .unwrap()
            .search("", &Default::default(), None)
            .unwrap();
        assert!(!response.coverage_complete && !response.complete);
        assert_eq!(response.total_relation, "at_least");
        assert_eq!(response.total, 2);
        let added = root.join("watcher-added-after-interruption.txt");
        std::fs::write(&added, b"new file").unwrap();
        let incremental = reconcile_changed_paths(
            &data,
            &settings.scope_token().unwrap(),
            &[added],
            &AtomicBool::new(false),
        )
        .unwrap();
        assert!(matches!(incremental, ReconcileOutcome::Published(_)));
        let after_event = load_index(&data).unwrap();
        assert!(!after_event.coverage_complete());
        assert_eq!(
            after_event
                .search(
                    "watcher-added-after-interruption",
                    &Default::default(),
                    None
                )
                .unwrap()
                .total,
            1
        );
        let outcome = rebuild(&data, &AtomicBool::new(false), |_| {}).unwrap();
        assert!(outcome.published && outcome.report.complete);
        let fresh = load_index(&data).unwrap();
        assert!(fresh.coverage_complete());
        assert_eq!(fresh.len(), 8);
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn directory_rename_without_child_events_reconciles_its_names() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("names");
        let data = fixture.path().join("data");
        let old = root.join("before");
        let new = root.join("after");
        std::fs::create_dir_all(old.join("nested")).unwrap();
        std::fs::write(old.join("nested/present.txt"), b"indexed").unwrap();
        std::fs::write(old.join("excluded.dat"), b"filter").unwrap();
        let settings = Settings {
            roots: vec![xs_platform::Scope {
                extensions: Some(vec!["txt".into()]),
                ..xs_platform::Scope::new(root.to_str().unwrap())
            }],
            ..Default::default()
        };
        save_settings(&data, &settings).unwrap();
        let cancel = AtomicBool::new(false);
        assert!(rebuild(&data, &cancel, |_| {}).unwrap().report.complete);
        std::fs::rename(&old, &new).unwrap();
        let batch = reconcile_changed_paths_batched(
            &data,
            &settings.scope_token().unwrap(),
            &[old.clone(), new.clone()],
            &[],
            &cancel,
        )
        .unwrap();
        assert_eq!(
            batch.expanded_files,
            vec![new.join("nested").join("present.txt")]
        );
        let result = batch.outcome;
        assert!(matches!(result, ReconcileOutcome::Published(_)));
        let current = load_index(&data).unwrap();
        let paths: Vec<_> = current
            .records()
            .map(|row| PathBuf::from(row.path))
            .collect();
        assert!(paths.iter().all(|p| !p.starts_with(&old)));
        assert!(paths.contains(&new.join("nested").join("present.txt")));
        assert!(!paths.contains(&new.join("excluded.dat")));
        assert!(current.coverage_complete());

        // 目录路径不变、对象身份已变时，旧子项也必须立即撤销。
        drop(current);
        let moved = fixture.path().join("moved-outside-scope");
        std::fs::rename(&new, &moved).unwrap();
        std::fs::create_dir(&new).unwrap();
        let replacement = new.join("replacement.txt");
        std::fs::write(&replacement, b"new directory").unwrap();
        let result = reconcile_changed_paths(
            &data,
            &settings.scope_token().unwrap(),
            std::slice::from_ref(&new),
            &cancel,
        )
        .unwrap();
        assert!(matches!(result, ReconcileOutcome::Published(_)));
        let current = load_index(&data).unwrap();
        let paths: Vec<_> = current
            .records()
            .map(|row| PathBuf::from(row.path))
            .collect();
        assert!(!paths.contains(&new.join("nested").join("present.txt")));
        assert!(paths.contains(&replacement));
    }

    #[cfg(windows)]
    #[test]
    fn a_locked_file_does_not_block_other_paths_or_erase_its_previous_record() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("fixture");
        let data = temp.path().join("data");
        std::fs::create_dir(&root).unwrap();
        let blocked = root.join("temporarily-busy");
        std::fs::create_dir(&blocked).unwrap();
        let locked = blocked.join("locked.txt");
        let removed = root.join("removed.txt");
        let added = root.join("added.txt");
        std::fs::write(&locked, "locked file").unwrap();
        std::fs::write(&removed, "later removed").unwrap();
        let settings = Settings {
            roots: vec![xs_platform::Scope::new(root.to_str().unwrap())],
            ..Default::default()
        };
        save_settings(&data, &settings).unwrap();
        let cancel = AtomicBool::new(false);
        assert!(rebuild(&data, &cancel, |_| {}).unwrap().report.complete);

        // 只读属性句柄不一定触发共享冲突。独占子目录的列举权，明确验证故障已注入。
        use std::os::windows::fs::OpenOptionsExt;
        let writer = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .custom_flags(0x0200_0000)
            .open(&blocked)
            .unwrap();
        assert!(std::fs::read_dir(&blocked).is_err());
        std::fs::remove_file(&removed).unwrap();
        std::fs::write(&added, "new visible file").unwrap();
        let outcome = rebuild(&data, &cancel, |_| {}).unwrap();
        assert!(outcome.published && !outcome.report.complete);
        assert!(outcome
            .report
            .errors
            .iter()
            .any(|error| Path::new(&error.path) == blocked));

        let partial = load_index(&data).unwrap();
        assert!(!partial.coverage_complete());
        assert!(partial
            .records()
            .any(|record| Path::new(&record.path) == added));
        assert!(!partial
            .records()
            .any(|record| Path::new(&record.path) == removed));
        let prior = partial
            .records()
            .find(|record| Path::new(&record.path) == locked)
            .unwrap();
        assert!(prior.source.starts_with(OFFLINE_ROOT_SOURCE_PREFIX));
        assert!(authorize_open(&settings, &prior).is_err());

        drop(writer);
        let token = settings.scope_token().unwrap();
        let update =
            reconcile_changed_paths(&data, &token, std::slice::from_ref(&locked), &cancel).unwrap();
        assert!(matches!(update, ReconcileOutcome::Published(_)));
        let partial = load_index(&data).unwrap();
        let recovered: Vec<_> = partial
            .records()
            .filter(|record| Path::new(&record.path) == locked)
            .collect();
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].source, "local");
        assert!(!partial.coverage_complete());
        assert!(rebuild(&data, &cancel, |_| {}).unwrap().report.complete);
        assert!(load_index(&data).unwrap().coverage_complete());
    }

    #[test]
    fn rebuild_resilient_preserves_offline_root_as_non_openable_and_recovers_without_duplicates() {
        let temporary = tempfile::tempdir().unwrap();
        let root_a = temporary.path().join("root_a");
        let root_b = temporary.path().join("root_b");
        let root_b_moved = temporary.path().join("root_b_offline");
        let data = temporary.path().join("data");
        std::fs::create_dir_all(&root_a).unwrap();
        std::fs::create_dir_all(&root_b).unwrap();

        let alpha_keep = root_a.join("alpha_keep.txt");
        let alpha_remove = root_a.join("alpha_remove.txt");
        let beta_old = root_b.join("beta_old.txt");
        std::fs::write(&alpha_keep, b"alpha").unwrap();
        std::fs::write(&alpha_remove, b"remove").unwrap();
        std::fs::write(&beta_old, b"beta").unwrap();

        let settings = Settings {
            roots: vec![
                xs_platform::Scope::new(root_a.to_str().unwrap()),
                xs_platform::Scope::new(root_b.to_str().unwrap()),
            ],
            ..Default::default()
        };
        save_settings(&data, &settings).unwrap();
        let token = settings.scope_token().unwrap();
        let cancel = AtomicBool::new(false);

        // 先构造含导入离线目录（offline:catalog）的历史索引，验证后续容错重建始终保留非本地来源。
        let first = rebuild_resilient_if_scope(&data, Some(&token), &cancel, |_| {}).unwrap();
        assert!(first.outcome.published);
        assert_eq!(first.online_roots.len(), 2);
        assert!(first.offline_roots.is_empty());

        let store = Store::open(data.join("index")).unwrap();
        let initial = store.load().unwrap();
        let mut with_catalog = IndexBuilder::new(token.clone());
        with_catalog
            .add(FileRecord {
                path: "/virtual/imported_catalog.txt".into(),
                size: 42,
                modified: 1_700_000_000,
                is_dir: false,
                source: "offline:catalog".into(),
            })
            .unwrap();
        let delta = with_catalog.finish(initial.generation() + 1).unwrap();
        store
            .publish_delta(initial.generation(), &[], &delta)
            .unwrap();

        // 模拟根 B 离线（改名移走），同时在在线根 A 执行新增和删除。
        std::fs::rename(&root_b, &root_b_moved).unwrap();
        let alpha_new = root_a.join("alpha_new.txt");
        std::fs::write(&alpha_new, b"new-in-a").unwrap();
        std::fs::remove_file(&alpha_remove).unwrap();

        let partial = rebuild_resilient_if_scope(&data, Some(&token), &cancel, |_| {}).unwrap();
        assert!(partial.outcome.published);
        assert_eq!(partial.online_roots.len(), 1);
        assert_eq!(partial.offline_roots.len(), 1);

        let idx_partial = load_index(&data).unwrap();
        let partial_records: Vec<FileRecord> = idx_partial.records().collect();
        // 在线根 A 增删已生效
        assert!(partial_records
            .iter()
            .any(|r| Path::new(&r.path) == alpha_new && r.source == "local"));
        assert!(!partial_records
            .iter()
            .any(|r| Path::new(&r.path) == alpha_remove));
        // 导入目录记录原样保留
        assert!(partial_records
            .iter()
            .any(|r| r.path == "/virtual/imported_catalog.txt" && r.source == "offline:catalog"));
        // 离线根 B 的既有记录保留为 offline_root:<B> 且不可打开
        let expected_offline_source = format!(
            "{OFFLINE_ROOT_SOURCE_PREFIX}{}",
            partial.offline_roots[0].display()
        );
        let beta_rec = partial_records
            .iter()
            .find(|r| Path::new(&r.path) == beta_old)
            .expect("离线根 B 的历史快照记录不得丢失");
        assert_eq!(beta_rec.source, expected_offline_source);
        assert!(
            authorize_open(&settings, beta_rec).is_err(),
            "离线根快照记录严禁冒充本地文件被直接打开"
        );
        // 在线根 A 的本地记录仍可正常授权打开
        let alpha_rec = partial_records
            .iter()
            .find(|r| Path::new(&r.path) == alpha_new)
            .unwrap();
        assert!(authorize_open(&settings, alpha_rec).is_ok());

        // 恢复根 B 上线，并在恢复前删除旧文件 beta_old、放入新文件 beta_recovered。
        std::fs::rename(&root_b_moved, &root_b).unwrap();
        std::fs::remove_file(&beta_old).unwrap();
        let beta_recovered = root_b.join("beta_recovered.txt");
        std::fs::write(&beta_recovered, b"recovered").unwrap();

        let recovered = rebuild_resilient_if_scope(&data, Some(&token), &cancel, |_| {}).unwrap();
        assert!(recovered.outcome.published);
        assert_eq!(recovered.online_roots.len(), 2);
        assert!(recovered.offline_roots.is_empty());

        let idx_recovered = load_index(&data).unwrap();
        let recovered_records: Vec<FileRecord> = idx_recovered.records().collect();
        assert!(
            !recovered_records
                .iter()
                .any(|r| r.source.starts_with(OFFLINE_ROOT_SOURCE_PREFIX)),
            "根 B 恢复上线后不得残留任何 offline_root: 记录"
        );
        assert!(
            !recovered_records
                .iter()
                .any(|r| Path::new(&r.path) == beta_old),
            "根 B 恢复上线后旧文件记录必须已清理"
        );
        let beta_new_rec = recovered_records
            .iter()
            .find(|r| Path::new(&r.path) == beta_recovered)
            .expect("根 B 恢复上线后新文件必须以 local 来源入库");
        assert_eq!(beta_new_rec.source, "local");
        assert!(authorize_open(&settings, beta_new_rec).is_ok());
        assert!(recovered_records
            .iter()
            .any(|r| r.path == "/virtual/imported_catalog.txt" && r.source == "offline:catalog"));

        // 验证整个索引无任何重复路径
        let mut seen = BTreeSet::new();
        for rec in &recovered_records {
            assert!(
                seen.insert(dedup_path_key(&rec.path)),
                "恢复后发现重复路径：{}",
                rec.path
            );
        }
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn reconcile_changed_paths_reuses_cached_segments_without_reopening_unchanged_parts() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("names");
        let data = fixture.path().join("data");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("seed.txt"), b"seed").unwrap();
        let settings = Settings {
            roots: vec![xs_platform::Scope::new(root.to_str().unwrap())],
            ..Default::default()
        };
        save_settings(&data, &settings).unwrap();
        let token = settings.scope_token().unwrap();
        let cancel = AtomicBool::new(false);
        assert!(rebuild(&data, &cancel, |_| {}).unwrap().report.complete);

        // 外部读者持有第 1 轮索引时，增量核对与写锁内 publish_delta 应零重复开盘（每段各命中 2 次缓存）。
        let held1 = load_index(&data).unwrap();
        let delta1 = root.join("delta1.txt");
        std::fs::write(&delta1, b"d1").unwrap();
        let m0 = crate::persistence::thread_segment_load_metrics();
        assert!(matches!(
            reconcile_changed_paths(&data, &token, std::slice::from_ref(&delta1), &cancel).unwrap(),
            ReconcileOutcome::Published(_)
        ));
        let m1 = crate::persistence::thread_segment_load_metrics();
        assert_eq!(m1.snapshot_disk_opens - m0.snapshot_disk_opens, 0);
        let hits1 = m1.cache_hits - m0.cache_hits;
        assert!(
            hits1 >= 2 && hits1.is_multiple_of(2),
            "unexpected cache hits: {hits1}"
        );
        let parts_after_rebuild = hits1 / 2;

        // 释放所有外部读者后，reconcile 内部保留 current 跨过 publish_delta，
        // 首次加载各段开盘 1 次，写锁内全部命中缓存，同一批次内零重复打开与 CRC。
        drop(held1);
        let delta2 = root.join("delta2.txt");
        std::fs::write(&delta2, b"d2").unwrap();
        let m2 = crate::persistence::thread_segment_load_metrics();
        assert!(matches!(
            reconcile_changed_paths(&data, &token, std::slice::from_ref(&delta2), &cancel).unwrap(),
            ReconcileOutcome::Published(_)
        ));
        let m3 = crate::persistence::thread_segment_load_metrics();
        assert_eq!(
            m3.snapshot_disk_opens - m2.snapshot_disk_opens,
            parts_after_rebuild + 1
        );
        assert_eq!(m3.cache_hits - m2.cache_hits, parts_after_rebuild + 1);
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn large_directory_expansion_respects_raised_budget_and_continues_in_batches() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("names");
        let data = fixture.path().join("data");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("base.txt"), b"base").unwrap();
        let settings = Settings {
            roots: vec![xs_platform::Scope::new(root.to_str().unwrap())],
            ..Default::default()
        };
        save_settings(&data, &settings).unwrap();
        let token = settings.scope_token().unwrap();
        let cancel = AtomicBool::new(false);
        assert!(rebuild(&data, &cancel, |_| {}).unwrap().report.complete);

        // 1. 超过旧 512 上限但处于新 2048 预算内的目录应单批完整展开，不退化为覆盖缺失。
        let medium_src = fixture.path().join("medium-src");
        std::fs::create_dir_all(&medium_src).unwrap();
        for i in 0..600 {
            std::fs::write(medium_src.join(format!("m-{i:04}.txt")), b"x").unwrap();
        }
        let medium_dst = root.join("medium-moved");
        std::fs::rename(&medium_src, &medium_dst).unwrap();
        let single_batch =
            reconcile_changed_paths(&data, &token, std::slice::from_ref(&medium_dst), &cancel)
                .unwrap();
        assert!(
            matches!(single_batch, ReconcileOutcome::Published(_)),
            "600 文件目录应在新 2048 预算内一次展开完成"
        );
        let idx = load_index(&data).unwrap();
        assert!(idx.coverage_complete());
        assert!(idx
            .records()
            .any(|r| Path::new(&r.path) == medium_dst.join("m-0599.txt")));
        drop(idx);

        // 2. 超出单次展开预算时，分批接口返回 pending_expansions 并在多批内收口，
        //    不把整次增量标成覆盖缺失，也不遗漏或重复任何子文件。
        let big_src = fixture.path().join("big-src");
        std::fs::create_dir_all(big_src.join("sub-a")).unwrap();
        std::fs::create_dir_all(big_src.join("sub-b")).unwrap();
        for i in 0..70 {
            std::fs::write(big_src.join("sub-a").join(format!("a-{i:03}.txt")), b"a").unwrap();
        }
        for i in 0..60 {
            std::fs::write(big_src.join("sub-b").join(format!("b-{i:03}.txt")), b"b").unwrap();
        }
        let big_dst = root.join("big-moved");
        std::fs::rename(&big_src, &big_dst).unwrap();

        let mut pending = Vec::new();
        let mut initial_paths = vec![big_dst.clone()];
        let mut expanded = BTreeSet::new();
        let mut rounds = 0usize;
        loop {
            rounds += 1;
            assert!(rounds <= 10, "分批续展未收敛，pending={pending:?}");
            let batch = reconcile(
                &data,
                &token,
                ReconcileSource::Watcher {
                    paths: &initial_paths,
                    continuations: &pending,
                    allow_continuation: true,
                    entry_limit: 48,
                    time_limit: std::time::Duration::from_secs(5),
                },
                &cancel,
            )
            .unwrap();
            initial_paths.clear();
            for file in batch.expanded_files {
                assert!(file.starts_with(&big_dst) && file.is_file());
                assert!(expanded.insert(file), "续展重复派发了同一个子文件");
            }
            assert!(
                matches!(
                    batch.outcome,
                    ReconcileOutcome::Published(_) | ReconcileOutcome::NoChange
                ),
                "分批续展预算暂停不应强行降级为覆盖缺失或全盘重扫"
            );
            pending = batch.pending_expansions;
            if pending.is_empty() {
                break;
            }
        }
        assert!(
            rounds >= 2,
            "测试应覆盖多批次续展路径，实际 rounds={rounds}"
        );

        let final_idx = load_index(&data).unwrap();
        assert!(final_idx.coverage_complete());
        let mut seen = BTreeSet::new();
        let mut big_files = 0usize;
        for rec in final_idx.records() {
            if !rec.is_dir && Path::new(&rec.path).starts_with(&big_dst) {
                assert!(expanded.contains(Path::new(&rec.path)), "续展遗漏正文任务");
            }
            assert!(
                seen.insert(dedup_path_key(&rec.path)),
                "发现重复路径: {}",
                rec.path
            );
            if !rec.is_dir && Path::new(&rec.path).starts_with(&big_dst) {
                big_files += 1;
            }
        }
        assert_eq!(big_files, 130);
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn transient_missing_parent_does_not_erase_existing_children() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("names");
        let data = fixture.path().join("data");
        let folder = root.join("transient-folder");
        let alive = folder.join("alive.txt");
        let gone = folder.join("gone.txt");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(&alive, b"still here").unwrap();
        std::fs::write(&gone, b"deleted").unwrap();

        let settings = Settings {
            roots: vec![xs_platform::Scope::new(root.to_str().unwrap())],
            ..Default::default()
        };
        save_settings(&data, &settings).unwrap();
        let token = settings.scope_token().unwrap();
        let cancel = AtomicBool::new(false);
        assert!(rebuild(&data, &cancel, |_| {}).unwrap().report.complete);

        // 仅删除 gone.txt；folder 与 alive.txt 仍在磁盘真实存在。
        std::fs::remove_file(&gone).unwrap();

        // 1. 同批内出现父目录瞬态 None 与子项 Some 冲突时，复核后不得保留父目录的裁除标记。
        let alive_entry =
            xs_platform::inspect_scoped_entry(&settings, &alive, std::slice::from_ref(&data))
                .unwrap()
                .unwrap();
        let folder_key = dedup_path_key(folder.to_str().unwrap());
        let alive_key = dedup_path_key(alive.to_str().unwrap());
        let mut contradictory = VerifiedNameChanges {
            entries: HashMap::from([
                (folder_key.clone(), None),
                (alive_key.clone(), Some(alive_entry)),
            ]),
            paths: vec![folder.clone(), alive.clone()],
            incomplete: false,
            pending_expansions: Vec::new(),
        };
        resolve_transient_missing_parents(&data, &settings, &mut contradictory, &cancel);
        assert!(
            !matches!(contradictory.entries.get(&folder_key), Some(None)),
            "存在真实子项时父目录不得维持缺失裁除状态"
        );
        assert!(matches!(
            contradictory.entries.get(&alive_key),
            Some(Some(_))
        ));

        // 2. 即使增量集合仅含父目录瞬态 None，build_watcher_delta 也必须探测子项实际存在性，
        //    保留仍存在的 alive.txt 与父目录，仅裁除确认缺失的 gone.txt。
        let current = load_index(&data).unwrap();
        let mut transient_only = VerifiedNameChanges {
            entries: HashMap::from([(folder_key.clone(), None)]),
            paths: vec![folder.clone()],
            incomplete: false,
            pending_expansions: Vec::new(),
        };
        let (_, deletes, _) =
            build_watcher_delta(&data, &settings, &current, &mut transient_only, &cancel).unwrap();
        assert!(transient_only.incomplete);
        let deleted_paths: Vec<PathBuf> = deletes
            .iter()
            .map(|&id| PathBuf::from(current.record(id).unwrap().path))
            .collect();
        assert!(!deleted_paths.contains(&folder));
        assert!(!deleted_paths.contains(&alive));
        assert!(deleted_paths.contains(&gone));
        drop(current);

        // 3. 真实删除目录及剩余子项后，reconcile_changed_paths 正常整树裁除且覆盖保持完整。
        std::fs::remove_file(&alive).unwrap();
        std::fs::remove_dir(&folder).unwrap();
        let outcome =
            reconcile_changed_paths(&data, &token, std::slice::from_ref(&folder), &cancel).unwrap();
        assert!(matches!(outcome, ReconcileOutcome::Published(_)));
        let after = load_index(&data).unwrap();
        assert!(after.coverage_complete());
        assert!(after
            .records()
            .all(|r| !Path::new(&r.path).starts_with(&folder)));
    }
}
