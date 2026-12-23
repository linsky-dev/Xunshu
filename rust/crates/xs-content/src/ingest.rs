//! 有界正文批处理。枚举成功的文件独立入库，枚举失败不推断文件已删除。

use super::{
    check_reusable_document_with_crc, classify_failure_reason, clear_all_tables,
    compute_content_crc, content_meta_from_stored, delete_dead_letter_by_path,
    delete_document_by_path, existing_metadata, extract, extract_authorized,
    format_partial_warning, insert_indexed_document, is_confirmed_db_corruption, is_on_battery,
    meta_matches_db, next_generation, open_or_recover_wal_db, open_wal_ro, open_wal_rw,
    paths_to_strings, precompute_document_vectors, record_dead_letter_with_revision, search,
    semantic, supports_extension, unix_now, validate_worker_binary, validate_worker_executable,
    worker, write_meta_atomic, write_metadata_row, BuildOptions, BuildReport, FileRevision, Policy,
    PrecomputedVector, StoredMetadata, CONTENT_DB_V2, CONTENT_LOCK, CONTENT_META,
    EXTRACTOR_VERSION, META_PUBLISH_PENDING_MARKER,
};
use anyhow::{anyhow, ensure, Context, Result};
use fs2::FileExt;
use rusqlite::{Connection, OptionalExtension, Transaction};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs::File,
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        LazyLock, Mutex,
    },
    time::{Duration, Instant},
};
use xs_platform::{FileEntry, FileIdentity, PlatformError, Scope, Settings, SpeedMode};

const BATCH_FILES: usize = 32;
const BATCH_TEXT_BYTES: usize = 8 * 1024 * 1024;

/// 增量处理已确认存在的文件。数据按小批提交，每批复用同一提取进程。
/// 调用方用 `remove_file` 处理已确认的删除。未列出的路径不受影响。
pub fn upsert_files(
    dir: &Path,
    executable: &Path,
    paths: &[PathBuf],
    options: &BuildOptions,
    cancel: &AtomicBool,
) -> Result<BuildReport> {
    upsert_files_inner(dir, executable, paths, options, cancel, false)
}

/// 持久待办使用这一入口：先同步 SQLite WAL 提交，再允许调用方推进磁盘游标。
pub fn upsert_files_durable(
    dir: &Path,
    executable: &Path,
    paths: &[PathBuf],
    options: &BuildOptions,
    cancel: &AtomicBool,
) -> Result<BuildReport> {
    upsert_files_inner(dir, executable, paths, options, cancel, true)
}

fn upsert_files_inner(
    dir: &Path,
    executable: &Path,
    paths: &[PathBuf],
    options: &BuildOptions,
    cancel: &AtomicBool,
    durable: bool,
) -> Result<BuildReport> {
    if paths.is_empty() || cancel.load(Ordering::Acquire) {
        return Ok(BuildReport {
            cancelled: cancel.load(Ordering::Acquire),
            complete: !cancel.load(Ordering::Acquire),
            ..BuildReport::default()
        });
    }

    let mut writer = BatchWriter::open(dir, executable, options, cancel, false)?;
    if durable {
        writer.db.execute_batch("PRAGMA synchronous=FULL;")?;
    }
    let mut seen = HashSet::with_capacity(paths.len());
    writer.ingest_with_options(
        paths
            .iter()
            .filter(|path| seen.insert(path.as_path()))
            .map(PathBuf::as_path),
        false,
        false,
    )?;
    writer.finish()
}

/// 长期补扫复用提取进程和连接。重型抽取与推理在写锁外执行，提交前再取得写锁并校验磁盘身份、授权与代次。
pub struct DurableIngest<'a> {
    dir: &'a Path,
    executable: &'a Path,
    options: &'a BuildOptions,
    cancel: &'a AtomicBool,
    cached: Option<(xs_platform::FileIdentity, BatchWriter<'a>)>,
}

impl<'a> DurableIngest<'a> {
    pub fn new(
        dir: &'a Path,
        executable: &'a Path,
        options: &'a BuildOptions,
        cancel: &'a AtomicBool,
    ) -> Self {
        Self {
            dir,
            executable,
            options,
            cancel,
            cached: None,
        }
    }

    pub fn release(&mut self) {
        self.cached = None;
    }

    pub fn upsert(&mut self, paths: &[PathBuf]) -> Result<BuildReport> {
        self.upsert_live(paths, false)
    }

    /// 实时增量写入入口：`force_verify_content == true` 时对同 `(size, mtime)` 命中文件追加
    /// 内容指纹核对，确保同字节长度快速原地覆写不会因粗时间戳粒度被误判未变更。
    pub fn upsert_live(
        &mut self,
        paths: &[PathBuf],
        force_verify_content: bool,
    ) -> Result<BuildReport> {
        if paths.is_empty() || self.cancel.load(Ordering::Acquire) {
            return Ok(BuildReport {
                cancelled: self.cancel.load(Ordering::Acquire),
                ..Default::default()
            });
        }
        let (identity, mut writer) = if let Some((identity, mut writer)) = self.cached.take() {
            writer.policy.verify(self.dir)?;
            ensure!(
                content_db_identity(self.dir) == Some(identity),
                "正文库已更换，保留未提交的待办"
            );
            let snapshot = existing_metadata(&writer.db)?.context("正文代次不可用")?;
            ensure!(
                writer.policy.accepts_read_snapshot(&snapshot)
                    && snapshot.model == writer.model_fp
                    && snapshot.extractor_version == EXTRACTOR_VERSION
                    && snapshot.generation >= writer.generation,
                "正文范围或代次已变更，请重新校准"
            );
            writer.generation = next_generation(self.dir, &writer.db)? - 1;
            writer.snapshot = Some(snapshot);
            writer.decouple_lock = true;
            writer.expected_db_identity = Some(identity);
            (identity, writer)
        } else {
            let mut writer =
                BatchWriter::open(self.dir, self.executable, self.options, self.cancel, false)?;
            writer.db.execute_batch(
                "PRAGMA synchronous=FULL; PRAGMA journal_size_limit=67108864; PRAGMA cache_size=-8192; PRAGMA mmap_size=16777216;",
            )?;
            let identity = content_db_identity(self.dir).context("无法核实正文库身份")?;
            writer.decouple_lock = true;
            writer.expected_db_identity = Some(identity);
            // 释放初始写锁，让重型抽取与推理完全在锁外执行；真正写库提交前再短时加锁校验。
            writer._lock.take();
            (identity, writer)
        };
        let mut seen = HashSet::with_capacity(paths.len());
        writer.ingest_with_options(
            paths
                .iter()
                .filter(|p| seen.insert(p.as_path()))
                .map(PathBuf::as_path),
            false,
            force_verify_content,
        )?;
        let report = writer.finish_batch()?;
        ensure!(
            content_db_identity(self.dir) == Some(identity),
            "提交期间正文库已更换"
        );
        writer._lock.take();
        if !report.cancelled && writer.snapshot.is_some() && !writer.reset && !writer.scope_changed
        {
            self.cached = Some((identity, writer));
        }
        Ok(report)
    }
}

/// 游标仅能复用同一数据库文件的提交记录。数据库被移走或替换时从原队列复核。
pub fn content_db_identity(dir: &Path) -> Option<xs_platform::FileIdentity> {
    FileRevision::at_path(&dir.join(CONTENT_DB_V2))
        .ok()
        .map(|revision| revision.identity)
}

/// 校准已索引路径的删除状态。只清理确定缺失或已撤权的路径。
/// 离线、卷身份待确认、拒绝访问或本地路径检查失败时保留索引记录。
pub fn prune_missing_content(
    dir: &Path,
    online_roots: &[PathBuf],
    blocked_roots: &[PathBuf],
    cancel: &AtomicBool,
) -> Result<BuildReport> {
    let mut report = BuildReport::default();
    if cancel.load(Ordering::Acquire) {
        report.cancelled = true;
        return Ok(report);
    }
    let policy = Policy::load(dir)?;
    let _lock = xs_platform::open_or_create_local_lock(&dir.join(CONTENT_LOCK))?;
    FileExt::try_lock_exclusive(&_lock).context("另一个正文索引写入任务正在运行")?;
    let db_path = dir.join(CONTENT_DB_V2);
    if !db_path.is_file() {
        report.complete = true;
        return Ok(report);
    }
    let mut db = open_incremental_writer(&db_path)?;
    let Some(previous) = existing_metadata(&db)? else {
        report.complete = true;
        return Ok(report);
    };
    ensure!(
        (previous.ocr_enabled == policy.settings.ocr_enabled || policy.enables_ocr_from(&previous))
            && previous.extractor_version == EXTRACTOR_VERSION
            && previous.model.is_some() == policy.settings.semantic_enabled,
        "正文范围、OCR 策略、抽取器版本或语义模型已更改，请先执行完整重建"
    );
    let online: Vec<_> = online_roots
        .iter()
        .filter_map(|root| {
            let identity = FileRevision::at_path(root).ok()?.identity;
            policy
                .settings
                .root_identity(root)
                .is_none_or(|expected| expected == identity)
                .then_some((root, identity))
        })
        .collect();
    let blocked = paths_to_strings(blocked_roots);
    let mut revoked = Vec::new();
    let mut missing = Vec::new();
    {
        // 逐表流式读路径。旧正文与失败记录可以共存，仅从失败表排除已有正文的路径，
        // 让 SQLite 通过唯一索引判定，避免先将全库路径写入用于 UNION 去重的临时表。
        let mut stmt = db.prepare(
            "SELECT path FROM documents
             UNION ALL
             SELECT failed.path FROM dead_letters AS failed
             WHERE NOT EXISTS (SELECT 1 FROM documents WHERE path = failed.path)",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            if cancel.load(Ordering::Acquire) {
                report.cancelled = true;
                return Ok(report);
            }
            let path: String = row.get(0)?;
            let file = Path::new(&path);
            if !policy.allows(dir, file)? {
                revoked.push(path);
                continue;
            }
            if search::path_matches_any_prefix(&path, &blocked) {
                continue;
            }
            if let Some((root, identity)) = online
                .iter()
                .filter(|(root, _)| xs_platform::local_path_within(file, root).unwrap_or(false))
                .max_by_key(|(root, _)| root.components().count())
            {
                if is_missing(file) {
                    missing.push((path, *root, *identity));
                }
            }
        }
    }

    let previous_generation = next_generation(dir, &db)? - 1;
    let tx = db.transaction()?;
    let mut changed = previous.scope != policy.token;
    for path in revoked {
        changed |= delete_document_by_path(&tx, &path)? | clear_failure(&tx, &path)?;
    }
    for (path, root, identity) in missing {
        if cancel.load(Ordering::Acquire) {
            report.cancelled = true;
            return Ok(report);
        }
        // 确认目录仍是枚举开始时的对象，且文件没有被并发重新创建。
        if FileRevision::at_path(root).is_ok_and(|revision| revision.identity == identity)
            && is_missing(Path::new(&path))
        {
            changed |= delete_document_by_path(&tx, &path)? | clear_failure(&tx, &path)?;
        }
    }
    let updated = commit_snapshot(
        tx,
        dir,
        &policy,
        cancel,
        previous_generation,
        previous.model.as_deref(),
        changed,
    )?;
    let snapshot = updated.as_ref().unwrap_or(&previous);
    report.generation = Some(snapshot.generation);
    report.cancelled = cancel.load(Ordering::Acquire);
    report.complete = !report.cancelled;
    if !report.cancelled && (updated.is_some() || !meta_matches_db(dir, snapshot)) {
        let outcome = publish_batch_notification(dir, &policy, snapshot, cancel)?;
        report.published = true;
        report.durable = outcome.is_durable();
        report.durability_warning = outcome.warning().map(str::to_owned);
    }
    Ok(report)
}

#[derive(Clone, Default)]
struct PruneCursor {
    checking_failures: bool,
    after: String,
}

struct CatalogPruneCursor {
    db: FileIdentity,
    settings: FileRevision,
    cursor: PruneCursor,
}

/// 进程内只保存少量配置及数据库身份的键集游标。数据库替换或授权变更后从头复核。
static PRUNE_CURSORS: LazyLock<Mutex<VecDeque<CatalogPruneCursor>>> =
    LazyLock::new(|| Mutex::new(VecDeque::new()));
const PRUNE_MAX_PROFILES: usize = 16;
const PRUNE_MAX_STEP: usize = 512;
const PRUNE_PROBE_BUDGET: Duration = Duration::from_millis(125);

/// 在文档和异常表的路径索引中循环前进，每步最多复核 512 条，避免长补扫结束前全表遍历。
/// 仅处理授权且可确认缺失的在线路径，作用于已有索引。撤权由全量校准处理。
pub fn prune_missing_content_step(
    dir: &Path,
    online_roots: &[PathBuf],
    blocked_roots: &[PathBuf],
    max_checks: usize,
    cancel: &AtomicBool,
) -> Result<BuildReport> {
    let mut report = BuildReport::default();
    if cancel.load(Ordering::Acquire) {
        report.cancelled = true;
        return Ok(report);
    }
    let Some(identity) = content_db_identity(dir) else {
        return Ok(report);
    };
    let max_checks = max_checks.min(PRUNE_MAX_STEP);
    if online_roots.is_empty() || max_checks == 0 {
        return Ok(report);
    }
    let policy = Policy::load(dir)?;
    let lock = xs_platform::open_or_create_local_lock(&dir.join(CONTENT_LOCK))?;
    FileExt::try_lock_exclusive(&lock).context("另一个正文索引写入任务正在运行")?;
    ensure!(
        content_db_identity(dir) == Some(identity),
        "缺失校准期间正文库已更换，请重试"
    );
    let db_path = dir.join(CONTENT_DB_V2);
    let mut db = open_incremental_writer(&db_path)?;
    let Some(previous) = existing_metadata(&db)? else {
        return Ok(report);
    };
    ensure!(
        policy.accepts_read_snapshot(&previous) && previous.extractor_version == EXTRACTOR_VERSION,
        "正文范围或抽取策略已更改，请重新校准"
    );
    report.generation = Some(previous.generation);

    let mut cursor = {
        let cursors = PRUNE_CURSORS.lock().unwrap_or_else(|err| err.into_inner());
        cursors
            .iter()
            .find(|entry| entry.db == identity && entry.settings == policy.revision)
            .map_or_else(PruneCursor::default, |entry| entry.cursor.clone())
    };
    let sql = if cursor.checking_failures {
        "SELECT path FROM dead_letters WHERE path > ?1 ORDER BY path LIMIT ?2"
    } else {
        "SELECT path FROM documents WHERE path > ?1 ORDER BY path LIMIT ?2"
    };
    let (missing, roots_to_check, next_cursor, completed_cycle) = {
        let allows = policy.settings.content_filter()?;
        let mut online = online_roots
            .iter()
            .filter_map(|root| {
                let observed = FileRevision::at_path(root).ok()?.identity;
                (policy
                    .settings
                    .root_identity(root)
                    .is_none_or(|expected| expected == observed)
                    && std::fs::symlink_metadata(root).is_ok_and(|meta| meta.is_dir()))
                .then_some((root, observed))
            })
            .collect::<Vec<_>>();
        // 最深的收录根优先，其后按阻断路径复核，避免落实外层在线根时误删内层离线数据。
        online.sort_unstable_by_key(|(root, _)| std::cmp::Reverse(root.components().count()));
        if online.is_empty() {
            return Ok(report);
        }
        let mut blocked: Vec<&Path> = blocked_roots.iter().map(PathBuf::as_path).collect();
        for scope in &policy.settings.content_roots {
            let root = Path::new(&scope.path);
            let verified = online.iter().any(|(candidate, _)| {
                xs_platform::local_path_within(root, candidate).unwrap_or(false)
                    && xs_platform::local_path_within(candidate, root).unwrap_or(false)
            });
            if !verified {
                blocked.push(root);
            }
        }
        let deadline = Instant::now() + PRUNE_PROBE_BUDGET;
        let mut stmt = db.prepare(sql)?;
        let mut rows = stmt.query(rusqlite::params![&cursor.after, max_checks])?;
        let mut missing = Vec::new();
        let mut roots_to_check = HashSet::new();
        let mut checked = 0;
        let mut exhausted = false;
        loop {
            if cancel.load(Ordering::Acquire) {
                report.cancelled = true;
                return Ok(report);
            }
            if checked > 0 && Instant::now() >= deadline {
                break;
            }
            let Some(row) = rows.next()? else {
                exhausted = checked < max_checks;
                break;
            };
            let path: String = row.get(0)?;
            checked += 1;
            let file = Path::new(&path);
            if allows(file, false).unwrap_or(false)
                && !xs_platform::local_path_within(file, dir).unwrap_or(true)
                && !blocked
                    .iter()
                    .any(|root| xs_platform::local_path_within(file, root).unwrap_or(true))
            {
                if let Some((root, root_id)) = online
                    .iter()
                    .find(|(root, _)| xs_platform::local_path_within(file, root).unwrap_or(false))
                {
                    if is_missing(file) {
                        roots_to_check.insert((*root, *root_id));
                        missing.push(path.clone());
                    }
                }
            }
            cursor.after = path;
        }
        let completed_cycle = exhausted && cursor.checking_failures;
        if exhausted {
            cursor.checking_failures = !cursor.checking_failures;
            cursor.after.clear();
        }
        (missing, roots_to_check, cursor, completed_cycle)
    };

    if !missing.is_empty() {
        let previous_generation = next_generation(dir, &db)? - 1;
        let tx = db.transaction()?;
        let mut changed = false;
        for path in &missing {
            if cancel.load(Ordering::Acquire) {
                report.cancelled = true;
                return Ok(report);
            }
            // 重新创建及短暂占用的路径都不可作为删除对象。
            if is_missing(Path::new(path)) {
                changed |= delete_document_by_path(&tx, path)? | clear_failure(&tx, path)?;
            }
        }
        for (root, expected) in roots_to_check {
            ensure!(
                FileRevision::at_path(root).is_ok_and(|revision| revision.identity == expected),
                "正文删除期间收录目录已变更或离线，请重试"
            );
        }
        if let Some(snapshot) = commit_snapshot(
            tx,
            dir,
            &policy,
            cancel,
            previous_generation,
            previous.model.as_deref(),
            changed,
        )? {
            let outcome = publish_batch_notification(dir, &policy, &snapshot, cancel)?;
            report.generation = Some(snapshot.generation);
            report.published = true;
            report.durable = outcome.is_durable();
            report.durability_warning = outcome.warning().map(str::to_owned);
        }
    }
    report.cancelled = cancel.load(Ordering::Acquire);
    if !report.cancelled {
        let mut cursors = PRUNE_CURSORS.lock().unwrap_or_else(|err| err.into_inner());
        cursors.retain(|entry| entry.db != identity);
        if cursors.len() == PRUNE_MAX_PROFILES {
            cursors.pop_front();
        }
        cursors.push_back(CatalogPruneCursor {
            db: identity,
            settings: policy.revision,
            cursor: next_cursor,
        });
        report.complete = completed_cycle;
    }
    Ok(report)
}

fn is_missing(path: &Path) -> bool {
    matches!(
        FileRevision::at_path(path),
        Err(PlatformError::Io { source, .. }) if source.kind() == ErrorKind::NotFound
    )
}

/// 将一批已删除或替换为链接的本地文件原子地移出正文库。
/// 仅核查当前授权、卷身份及确实失效的条目。返回已通知读者的代次。
pub fn remove_missing_files(
    dir: &Path,
    paths: &[PathBuf],
    cancel: &AtomicBool,
) -> Result<Option<u64>> {
    ensure!(paths.len() <= 4096, "正文删除批次超过 4096 条");
    if paths.is_empty() || cancel.load(Ordering::Acquire) {
        return Ok(None);
    }
    let policy = Policy::load(dir)?;
    let db_path = dir.join(CONTENT_DB_V2);
    if !db_path.is_file() || !policy.settings.content_enabled {
        return Ok(None);
    }
    let lock = xs_platform::open_or_create_local_lock(&dir.join(CONTENT_LOCK))?;
    FileExt::try_lock_exclusive(&lock).context("另一个正文索引写入任务正在运行")?;
    let mut db = open_incremental_writer(&db_path)?;
    let Some(previous) = existing_metadata(&db)? else {
        return Ok(None);
    };
    ensure!(
        policy.accepts_read_snapshot(&previous) && previous.extractor_version == EXTRACTOR_VERSION,
        "正文范围或抽取策略已更改，请重新校准"
    );
    let previous_generation = next_generation(dir, &db)? - 1;
    let tx = db.transaction()?;
    let mut roots = HashMap::new();
    let mut seen = HashSet::new();
    let mut changed = false;
    for file in paths {
        if cancel.load(Ordering::Acquire) {
            return Ok(None);
        }
        if !seen.insert(file) || !policy.allows(dir, file)? {
            continue;
        }
        let root = policy
            .settings
            .content_roots
            .iter()
            .map(|scope| Path::new(&scope.path))
            .filter(|root| xs_platform::local_path_within(file, root).unwrap_or(false))
            .max_by_key(|root| root.components().count());
        let Some(root) = root else { continue };
        let identity = roots.entry(root).or_insert_with(|| {
            let observed = FileRevision::at_path(root).ok()?.identity;
            policy
                .settings
                .root_identity(root)
                .is_none_or(|expected| expected == observed)
                .then_some(observed)
        });
        if identity.is_none() {
            continue;
        }
        if is_missing(file)
            || std::fs::symlink_metadata(file).is_ok_and(|meta| meta.file_type().is_symlink())
        {
            let path = file.to_str().context("文件路径包含无效 UTF-8 字符")?;
            changed |= delete_document_by_path(&tx, path)? | clear_failure(&tx, path)?;
        }
    }
    // 拔盘或卷重挂发生在本批核查期间时，整体回滚，后续由扫描重试。
    for (root, identity) in roots
        .into_iter()
        .filter_map(|(root, id)| id.map(|id| (root, id)))
    {
        ensure!(
            FileRevision::at_path(root).is_ok_and(|revision| revision.identity == identity),
            "正文删除期间收录目录已变更或离线，请重试"
        );
    }
    let snapshot = if changed {
        commit_snapshot(
            tx,
            dir,
            &policy,
            cancel,
            previous_generation,
            previous.model.as_deref(),
            true,
        )?
    } else {
        // 未产生任何实际删除时直接放弃空写事务，避免对瞬态临时文件风暴产生无意义提交。
        drop(tx);
        None
    };
    if cancel.load(Ordering::Acquire) {
        return Ok(None);
    }
    if let Some(snapshot) = snapshot {
        publish_batch_notification(dir, &policy, &snapshot, cancel)?;
        return Ok(Some(snapshot.generation));
    }
    if previous.scope == policy.token && !meta_matches_db(dir, &previous) {
        publish_batch_notification(dir, &policy, &previous, cancel)?;
        return Ok(Some(previous.generation));
    }
    Ok(None)
}

pub(super) fn open_incremental_writer(path: &Path) -> Result<Connection> {
    // 每批打开时验证 schema。仅出现明确损坏信号时进入完整检查和隔离流程。
    match open_wal_rw(path) {
        Err(error) if is_confirmed_db_corruption(&error) => open_or_recover_wal_db(path),
        result => result,
    }
}

pub(super) fn rebuild_progressively(
    dir: &Path,
    executable: &Path,
    options: &BuildOptions,
    root_partition: Option<(&[PathBuf], &[PathBuf])>,
    cancel: &AtomicBool,
) -> Result<BuildReport> {
    if cancel.load(Ordering::Acquire) {
        return Ok(BuildReport {
            cancelled: true,
            ..BuildReport::default()
        });
    }
    let mut writer = BatchWriter::open(dir, executable, options, cancel, true)?;
    let (roots, offline_paths) = scan_targets(&writer.policy.settings, root_partition);
    let prefixes: Vec<_> = roots.iter().map(|scope| scope.path.clone()).collect();
    let mut excluded = vec![dir.to_path_buf()];
    excluded.extend(offline_paths.iter().map(PathBuf::from));
    writer.db.execute_batch(
        "CREATE TEMP TABLE content_scan_seen (path TEXT NOT NULL PRIMARY KEY) WITHOUT ROWID;",
    )?;

    let mut ingest_error = None;
    let scan = xs_platform::scan_with_batches(
        &Settings {
            roots,
            mode: SpeedMode::Standard,
            ..Settings::default()
        },
        cancel,
        |_| {},
        &excluded,
        BATCH_FILES,
        |entries: &[FileEntry]| {
            writer
                .ingest_with_options(
                    entries
                        .iter()
                        .filter(|entry| !entry.is_dir)
                        .map(|entry| Path::new(&entry.path)),
                    true,
                    false,
                )
                .map_err(|err| {
                    ingest_error = Some(err);
                    PlatformError::InvalidSettings("写入正文扫描批次失败".into())
                })
        },
    );
    if let Some(err) = ingest_error {
        return Err(err);
    }
    let scan = scan?;
    for failure in scan.errors {
        writer.report.failure(failure.path, failure.message);
    }
    writer.report.cancelled |= scan.cancelled;
    if !writer.report.cancelled && !cancel.load(Ordering::Acquire) {
        writer.reconcile_absent(&prefixes, &offline_paths, scan.complete)?;
    }
    writer.finish()
}

fn scan_targets(
    settings: &Settings,
    partition: Option<(&[PathBuf], &[PathBuf])>,
) -> (Vec<Scope>, Vec<String>) {
    let Some((online, offline)) = partition else {
        return (settings.content_roots.clone(), Vec::new());
    };
    let online = paths_to_strings(online);
    let offline = paths_to_strings(offline);
    let roots: Vec<_> = settings
        .content_roots
        .iter()
        .filter(|scope| {
            !search::path_matches_any_prefix(&scope.path, &offline)
                && (search::path_matches_any_prefix(&scope.path, &online)
                    || online.iter().any(|root| {
                        search::path_matches_any_prefix(root, std::slice::from_ref(&scope.path))
                    }))
        })
        .cloned()
        .collect();
    (roots, offline)
}

enum Change {
    Compatible,
    DeadLetterUnchanged,
    Indexed {
        revision: FileRevision,
        content_crc: Option<i64>,
        extension: String,
        outcome: extract::ExtractionOutcome,
        precomputed_vectors: Option<Vec<Vec<PrecomputedVector>>>,
    },
    FilenameOnly {
        code: &'static str,
        reason: &'static str,
        revision: Option<FileRevision>,
    },
    Failed {
        error: String,
        revision: Option<FileRevision>,
    },
}

struct PathChange {
    path: String,
    change: Change,
}

const CHECKPOINT_BATCH_INTERVAL: usize = 64;
const CHECKPOINT_TIME_INTERVAL: Duration = Duration::from_secs(30);

struct BatchWriter<'a> {
    dir: &'a Path,
    executable: &'a Path,
    options: &'a BuildOptions,
    cancel: &'a AtomicBool,
    _lock: Option<File>,
    decouple_lock: bool,
    expected_db_identity: Option<xs_platform::FileIdentity>,
    db: Connection,
    policy: Policy,
    model: Option<semantic::ModelClient>,
    model_fp: Option<String>,
    extractor: Option<worker::ExtractClient>,
    snapshot: Option<StoredMetadata>,
    generation: u64,
    reset: bool,
    scope_changed: bool,
    on_battery: bool,
    committed_batches: usize,
    last_checkpoint: Instant,
    report: BuildReport,
}

impl<'a> BatchWriter<'a> {
    fn open(
        dir: &'a Path,
        executable: &'a Path,
        options: &'a BuildOptions,
        cancel: &'a AtomicBool,
        allow_reinitialize: bool,
    ) -> Result<Self> {
        let policy = Policy::load(dir)?;
        options.worker.validate()?;
        if allow_reinitialize {
            validate_worker_executable(executable, &policy.settings)?;
        } else {
            // 增量批次可能只含普通文字或复用项。实际需要 OCR 时，抽取进程
            // 会校验并加载模型，避免监听空闲后每次为纯文字任务重读模型。
            validate_worker_binary(executable)?;
        }
        let lock = xs_platform::open_or_create_local_lock(&dir.join(CONTENT_LOCK))?;
        FileExt::try_lock_exclusive(&lock).context("另一个正文索引写入任务正在运行")?;
        let model = if policy.settings.semantic_enabled {
            Some(semantic::ModelClient::start(
                &semantic::adjacent_to(executable),
                &options.worker,
                cancel,
            )?)
        } else {
            None
        };
        let model_fp = model.as_ref().map(|client| client.fingerprint().to_owned());
        let db_path = dir.join(CONTENT_DB_V2);
        let db = if allow_reinitialize {
            open_or_recover_wal_db(&db_path)?
        } else {
            open_incremental_writer(&db_path)?
        };
        let snapshot = existing_metadata(&db)?;
        let reset = snapshot.as_ref().is_none_or(|meta| {
            (meta.ocr_enabled != policy.settings.ocr_enabled && !policy.enables_ocr_from(meta))
                || meta.extractor_version != EXTRACTOR_VERSION
                || meta.model != model_fp
        });
        let scope_changed = snapshot
            .as_ref()
            .is_some_and(|meta| meta.scope != policy.token);
        ensure!(
            allow_reinitialize || snapshot.is_none() || !reset,
            "正文范围、OCR 策略、抽取器版本或语义模型已更改，请先执行完整重建"
        );
        let generation = next_generation(dir, &db)? - 1;
        Ok(Self {
            dir,
            executable,
            options,
            cancel,
            _lock: Some(lock),
            decouple_lock: false,
            expected_db_identity: None,
            db,
            policy,
            model,
            model_fp,
            extractor: None,
            snapshot,
            generation,
            reset,
            scope_changed,
            on_battery: options.respect_battery && is_on_battery(),
            committed_batches: 0,
            last_checkpoint: Instant::now(),
            report: BuildReport::default(),
        })
    }

    fn ingest_with_options<'p>(
        &mut self,
        paths: impl Iterator<Item = &'p Path>,
        track_scan: bool,
        force_verify_content: bool,
    ) -> Result<()> {
        let mut changes = Vec::with_capacity(BATCH_FILES);
        let mut text_bytes = 0_usize;
        for path in paths {
            if self.cancel.load(Ordering::Acquire) {
                self.report.cancelled = true;
                return Ok(());
            }
            let Some(path_str) = path.to_str() else {
                self.report.failure(
                    path.to_string_lossy().into_owned(),
                    "文件路径包含无法表示的字符".into(),
                );
                continue;
            };
            // 全盘枚举先按办公类型过滤，避免对每个源码文件核验身份或写入失败表。
            if track_scan
                && !supports_extension(
                    path.extension()
                        .and_then(|e| e.to_str())
                        .unwrap_or_default(),
                    self.policy.settings.ocr_enabled,
                )
            {
                continue;
            }
            match self.policy.allows(self.dir, path) {
                Ok(true) => (),
                Ok(false) if track_scan => continue,
                Ok(false) => {
                    self.report
                        .failure(path_str.into(), "文件不在正文授权范围".into());
                    continue;
                }
                Err(error) => {
                    self.report.failure(path_str.into(), error.to_string());
                    continue;
                }
            }
            self.report.enumerated_files += 1;
            self.policy.verify(self.dir)?;
            let change = self.prepare(path, path_str, force_verify_content)?;
            if let Change::Indexed { outcome, .. } = &change {
                text_bytes = outcome.segments.iter().fold(text_bytes, |total, segment| {
                    total.saturating_add(segment.text.len())
                });
            }
            changes.push(PathChange {
                path: path_str.to_owned(),
                change,
            });
            // 小压缩包也可能展开为大正文，先提交已展开的大包再处理下一份。
            let large_zip = path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("zip"))
                && text_bytes >= 256 * 1024;
            if changes.len() == BATCH_FILES || text_bytes >= BATCH_TEXT_BYTES || large_zip {
                self.commit(std::mem::take(&mut changes), track_scan)?;
                text_bytes = 0;
            }
        }
        self.commit(changes, track_scan)
    }

    fn prepare(
        &mut self,
        path: &Path,
        path_str: &str,
        force_verify_content: bool,
    ) -> Result<Change> {
        if let Err(err) = self.policy.verify_root_identity_for_path(path) {
            return Ok(Change::Failed {
                error: format!("{err:#}"),
                revision: None,
            });
        }
        let extension = path
            .extension()
            .and_then(std::ffi::OsStr::to_str)
            .unwrap_or_default()
            .to_ascii_lowercase();
        let current_rev = FileRevision::at_path(path).ok();
        if !supports_extension(&extension, self.policy.settings.ocr_enabled) {
            self.report.unsupported += 1;
            if !extract::is_image(&extension) {
                return Ok(Change::DeadLetterUnchanged);
            }
            return Ok(Change::FilenameOnly {
                code: "needs_ocr",
                reason: "图片文件需要开启 OCR 识别，正文未收录",
                revision: current_rev,
            });
        }

        if !self.reset {
            if let Some(revision) = current_rev {
                if let Some((segments, vectors)) = check_reusable_document_with_crc(
                    &self.db,
                    path_str,
                    &revision,
                    self.policy.settings.ocr_enabled,
                    force_verify_content,
                )? {
                    self.report.documents += 1;
                    self.report.segments += segments;
                    self.report.semantic_vectors += vectors;
                    self.report.reused_documents += 1;
                    self.report.reused_segments += segments;
                    self.report.reused_vectors += vectors;
                    return Ok(Change::Compatible);
                }
                // 历史回填遇到修订未变的已知损坏/加密/空内容/退避中文件，直接跳过不再重复读盘或跑 OCR。
                if !force_verify_content
                    && is_dead_letter_skippable(
                        &self.db,
                        path_str,
                        &revision,
                        self.policy.settings.ocr_enabled,
                    )?
                {
                    return Ok(Change::DeadLetterUnchanged);
                }
            }
        }

        if self.on_battery {
            std::thread::sleep(Duration::from_millis(8));
        }
        if self.extractor.is_none() {
            self.extractor = Some(worker::ExtractClient::start(
                self.executable,
                &self.options.worker,
                self.policy.settings.ocr_enabled,
                self.cancel,
            )?);
        }
        let extracted = extract_authorized(
            &self.policy,
            self.dir,
            path,
            self.extractor.as_mut().context("正文提取进程尚未启动")?,
            &extension,
            self.options.worker.timeout_ms,
            self.cancel,
        );
        match extracted {
            Ok((revision, outcome)) => {
                let content_crc = compute_content_crc(path, revision.size);
                // 在写锁与 SQLite 写事务之外预计算 ONNX 语义向量，避免持锁阻塞查询和实时更新。
                let precomputed_vectors = if !outcome.segments.is_empty() {
                    if let Some(model_client) = self.model.as_mut() {
                        Some(precompute_document_vectors(
                            &self.policy,
                            self.dir,
                            &outcome.segments,
                            model_client,
                            self.cancel,
                        )?)
                    } else {
                        None
                    }
                } else {
                    None
                };
                Ok(Change::Indexed {
                    revision,
                    content_crc,
                    extension,
                    outcome,
                    precomputed_vectors,
                })
            }
            Err(error) => {
                if error.is::<worker::WorkerFault>() {
                    self.extractor = None;
                }
                Ok(Change::Failed {
                    error: format!("{error:#}"),
                    revision: current_rev,
                })
            }
        }
    }

    fn commit(&mut self, changes: Vec<PathChange>, track_scan: bool) -> Result<()> {
        if changes.is_empty() || self.cancel.load(Ordering::Acquire) {
            return Ok(());
        }
        // 解耦模式：仅在真正写入 SQLite 前短时加锁并复核 DB 身份与代次，提交发布后立刻释放锁。
        let temp_lock = if self.decouple_lock && self._lock.is_none() {
            let lock = xs_platform::open_or_create_local_lock(&self.dir.join(CONTENT_LOCK))?;
            FileExt::try_lock_exclusive(&lock).context("另一个正文索引写入任务正在运行")?;
            self.policy.verify(self.dir)?;
            if let Some(expected_id) = self.expected_db_identity {
                ensure!(
                    content_db_identity(self.dir) == Some(expected_id),
                    "正文库已更换，保留未提交的待办"
                );
            }
            if let Some(snapshot) = existing_metadata(&self.db)? {
                ensure!(
                    self.policy.accepts_read_snapshot(&snapshot)
                        && snapshot.model == self.model_fp
                        && snapshot.extractor_version == EXTRACTOR_VERSION
                        && snapshot.generation >= self.generation,
                    "正文范围或代次已变更，请重新校准"
                );
                self.generation = next_generation(self.dir, &self.db)? - 1;
                self.snapshot = Some(snapshot);
            }
            Some(lock)
        } else {
            None
        };

        let tx = self.db.transaction()?;
        let needs_initialization = self.reset || self.scope_changed;
        if self.reset {
            clear_all_tables(&tx)?;
        } else if self.scope_changed {
            prune(
                &tx,
                self.dir,
                &self.policy,
                self.cancel,
                None,
                &mut self.report,
            )?;
        }

        let mut changed = needs_initialization;
        for item in changes {
            if self.cancel.load(Ordering::Acquire) {
                return Ok(());
            }
            if track_scan {
                tx.prepare_cached(
                    "INSERT OR IGNORE INTO temp.content_scan_seen(path) VALUES (?1)",
                )?
                .execute([&item.path])?;
            }
            changed |= apply_change(
                &tx,
                self.dir,
                &self.policy,
                item,
                &mut self.report,
                self.cancel,
            )?;
        }
        let pending = commit_snapshot(
            tx,
            self.dir,
            &self.policy,
            self.cancel,
            self.generation,
            self.model_fp.as_deref(),
            changed,
        )?;
        if let Some(snapshot) = pending {
            self.publish(snapshot)?;
            self.committed_batches = self.committed_batches.saturating_add(1);
            if self.committed_batches >= CHECKPOINT_BATCH_INTERVAL
                || self.last_checkpoint.elapsed() >= CHECKPOINT_TIME_INTERVAL
            {
                let _ = self.db.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
                self.committed_batches = 0;
                self.last_checkpoint = Instant::now();
            }
        }
        drop(temp_lock);
        Ok(())
    }

    fn reconcile_absent(
        &mut self,
        scanned: &[String],
        offline: &[String],
        complete: bool,
    ) -> Result<()> {
        if !self.reset && !self.scope_changed && !complete {
            return Ok(());
        }
        let tx = self.db.transaction()?;
        if self.reset {
            clear_all_tables(&tx)?;
        }
        let removed = prune(
            &tx,
            self.dir,
            &self.policy,
            self.cancel,
            complete.then_some((scanned, offline)),
            &mut self.report,
        )?;
        let pending = commit_snapshot(
            tx,
            self.dir,
            &self.policy,
            self.cancel,
            self.generation,
            self.model_fp.as_deref(),
            removed || self.reset || self.scope_changed,
        )?;
        if let Some(snapshot) = pending {
            self.publish(snapshot)?;
        }
        Ok(())
    }

    fn publish(&mut self, snapshot: StoredMetadata) -> Result<()> {
        // 数据库已经提交。后续仍在运行的读者可使用权威代次，外侧通知可独立补发。
        self.generation = snapshot.generation;
        self.snapshot = Some(snapshot);
        self.reset = false;
        self.scope_changed = false;
        let snapshot = self.snapshot.as_ref().context("缺少正文快照")?;
        self.report.generation = Some(snapshot.generation);
        let outcome = publish_batch_notification(self.dir, &self.policy, snapshot, self.cancel)?;
        let first = !self.report.published;
        self.report.published = true;
        self.report.durable = (first || self.report.durable) && outcome.is_durable();
        if let Some(warning) = outcome.warning() {
            self.report.durability_warning = Some(warning.to_owned());
        }
        Ok(())
    }

    fn finish(mut self) -> Result<BuildReport> {
        let report = self.finish_batch()?;
        let _ = self.db.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
        Ok(report)
    }

    fn finish_batch(&mut self) -> Result<BuildReport> {
        self.report.cancelled |= self.cancel.load(Ordering::Acquire);
        self.report.complete = !self.report.cancelled && self.report.failed == 0;
        if let Some(snapshot) = self
            .snapshot
            .as_ref()
            .filter(|_| !self.reset && !self.scope_changed)
        {
            self.report.generation = Some(snapshot.generation);
            if !self.report.cancelled && !meta_matches_db(self.dir, snapshot) {
                let temp_lock = if self.decouple_lock && self._lock.is_none() {
                    let lock =
                        xs_platform::open_or_create_local_lock(&self.dir.join(CONTENT_LOCK))?;
                    FileExt::try_lock_exclusive(&lock).context("另一个正文索引写入任务正在运行")?;
                    Some(lock)
                } else {
                    None
                };
                let outcome =
                    publish_batch_notification(self.dir, &self.policy, snapshot, self.cancel)?;
                drop(temp_lock);
                self.report.published = true;
                self.report.durable = outcome.is_durable();
                self.report.durability_warning = outcome.warning().map(str::to_owned);
            }
        }
        Ok(std::mem::take(&mut self.report))
    }
}

fn commit_snapshot(
    tx: Transaction<'_>,
    dir: &Path,
    policy: &Policy,
    cancel: &AtomicBool,
    previous_generation: u64,
    model: Option<&str>,
    changed: bool,
) -> Result<Option<StoredMetadata>> {
    if cancel.load(Ordering::Acquire) {
        return Ok(None);
    }
    policy.verify(dir)?;
    if !changed {
        // 未变文件仅登记本轮已见路径，不更新正文代次或通知。
        tx.commit()?;
        return Ok(None);
    }
    let generation = previous_generation
        .checked_add(1)
        .filter(|generation| *generation <= i64::MAX as u64)
        .context("正文索引代次耗尽")?;
    let updated_at = unix_now();
    write_metadata_row(
        &tx,
        &policy.token,
        generation,
        model,
        policy.settings.ocr_enabled,
        EXTRACTOR_VERSION,
        updated_at,
    )?;
    policy.verify(dir)?;
    if cancel.load(Ordering::Acquire) {
        return Ok(None);
    }
    tx.commit()?;
    Ok(Some(StoredMetadata {
        scope: policy.token.clone(),
        generation,
        model: model.map(str::to_owned),
        ocr_enabled: policy.settings.ocr_enabled,
        extractor_version: EXTRACTOR_VERSION,
        updated_at,
    }))
}

/// 每批只核验新连接可读取已提交的正文代次。完整性检查在打开写入会话时做一次。
fn publish_batch_notification(
    dir: &Path,
    policy: &Policy,
    snapshot: &StoredMetadata,
    cancel: &AtomicBool,
) -> Result<xs_platform::LocalWriteOutcome> {
    let meta = content_meta_from_stored(snapshot);
    let outcome = write_meta_atomic(dir, policy, &meta, cancel).map_err(|error| {
        anyhow!(
            "{META_PUBLISH_PENDING_MARKER}: 正文代次 {} 已提交，{} 待补发（{error:#}）",
            meta.generation,
            CONTENT_META
        )
    })?;
    let reader = open_wal_ro(&dir.join(CONTENT_DB_V2))?;
    let read_snapshot = existing_metadata(&reader)?.context("读者缺少已提交的正文代次")?;
    ensure!(
        read_snapshot.generation == meta.generation && read_snapshot.scope == policy.token,
        "读者读取的正文代次与本次提交不一致"
    );
    Ok(outcome)
}

/// 仅用于目录枚举和历史提示，绝不用于直接保存通知。已入库的同修订文件由常规校准
/// 检查升级；未知、读库失败或修订变化均保留，避免目录通知反复解析相同损坏文件。
pub fn retain_unaccounted_hints(dir: &Path, paths: &mut Vec<PathBuf>) -> Result<()> {
    if paths.is_empty() {
        return Ok(());
    }
    let policy = Policy::load(dir)?;
    let Some(db) = super::open_maintenance_db(dir, &policy)? else {
        return Ok(());
    };
    let allows = policy.settings.content_filter()?;
    let mut lookup = db.prepare_cached("SELECT revision FROM documents WHERE path=?1 LIMIT 1")?;
    paths.retain(|p| {
        if !allows(p, false).unwrap_or(false)
            || xs_platform::local_path_within(p, dir).unwrap_or(true)
        {
            return false;
        }
        let (Some(path), Ok(rev)) = (p.to_str(), FileRevision::at_path(p)) else {
            return true;
        };
        if lookup
            .query_row([path], |r| r.get::<_, String>(0))
            .ok()
            .and_then(|s| serde_json::from_str::<FileRevision>(&s).ok())
            == Some(rev)
        {
            return false;
        }
        !is_dead_letter_skippable(&db, path, &rev, policy.settings.ocr_enabled).unwrap_or(false)
    });
    Ok(())
}

fn is_dead_letter_skippable(
    db: &Connection,
    path: &str,
    revision: &FileRevision,
    ocr_enabled: bool,
) -> Result<bool> {
    #[cfg(windows)]
    let sql = "SELECT reason_code, revision, COALESCE(retry_after, 0) FROM dead_letters WHERE path COLLATE NOCASE = ?1 LIMIT 1";
    #[cfg(not(windows))]
    let sql = "SELECT reason_code, revision, COALESCE(retry_after, 0) FROM dead_letters WHERE path = ?1 LIMIT 1";
    let row: Option<(String, Option<String>, i64)> = db
        .query_row(sql, [path], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .optional()?;
    let Some((reason_code, stored_rev_json, retry_after)) = row else {
        return Ok(false);
    };
    let Some(stored_rev_json) = stored_rev_json else {
        return Ok(false);
    };
    let Ok(stored_rev) = serde_json::from_str::<FileRevision>(&stored_rev_json) else {
        return Ok(false);
    };
    if stored_rev != *revision {
        return Ok(false);
    }
    if reason_code == "unsupported"
        && Path::new(path)
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| crate::extract::OFFICE.contains(&e.to_ascii_lowercase().as_str()))
    {
        return Ok(retry_after > unix_now() as i64 || !db.query_row(
            "SELECT error='格式暂不支持正文提取，仅保留文件名检索' FROM dead_letters WHERE path=?1 COLLATE NOCASE LIMIT 1",
            [path], |r| r.get::<_,bool>(0))?);
    }
    // 开启 OCR 后，旧的 needs_ocr 不可跳过（除非仍处于指数退避期内）。
    if reason_code == "needs_ocr" && ocr_enabled {
        return Ok(retry_after > unix_now() as i64);
    }
    if reason_code == "empty_text"
        && ocr_enabled
        && Path::new(path)
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| crate::directional_ocr(&ext.to_ascii_lowercase()))
    {
        // 仅允许旧版空结果再试一次。新结果仍为空也不要重复占用模型。
        return Ok(retry_after > unix_now() as i64 || db.query_row(
            "SELECT instr(error,'四向识别')>0 FROM dead_letters WHERE path=?1 COLLATE NOCASE LIMIT 1",
            [path], |r| r.get::<_,bool>(0))?);
    }
    if matches!(
        reason_code.as_str(),
        "corrupted" | "encrypted" | "empty_text" | "unsupported"
    ) {
        return Ok(true);
    }
    Ok(retry_after > unix_now() as i64)
}

/// 追加日志的抽取前缀可能完全相同。逐段核对位置、原文和倒排行，不能仅凭大小或抽样指纹跳过写入。
/// 只复用完整匹配的普通文本。少段、多段、内容或位置变更均回到原事务替换流程。
fn identical_plain_document(
    tx: &Transaction<'_>,
    path: &str,
    extension: &str,
    segments: &[extract::Segment],
    cancel: &AtomicBool,
) -> Result<Option<i64>> {
    if segments.is_empty() || !extract::is_plain_text_or_code(extension) {
        return Ok(None);
    }
    let id: Option<i64> = tx
        .prepare_cached(
            "SELECT id FROM documents WHERE path=?1 AND ext=?2
         AND NOT EXISTS (SELECT 1 FROM vectors WHERE doc=documents.id)",
        )?
        .query_row([path, extension], |r| r.get(0))
        .optional()?;
    let Some(id) = id else { return Ok(None) };
    let mut stmt = tx.prepare_cached(
        "SELECT location, body, EXISTS(SELECT 1 FROM terms WHERE rowid=segments.id)
         FROM segments WHERE doc=?1 ORDER BY id",
    )?;
    let mut rows = stmt.query([id])?;
    for segment in segments {
        ensure!(!cancel.load(Ordering::Acquire), "正文任务已取消");
        let Some(row) = rows.next()? else {
            return Ok(None);
        };
        if row.get::<_, String>(1)? != segment.text
            || row.get::<_, String>(0)? != serde_json::to_string(&segment.location)?
            || !row.get::<_, bool>(2)?
        {
            return Ok(None);
        }
    }
    Ok(rows.next()?.is_none().then_some(id))
}

fn apply_change(
    tx: &Transaction<'_>,
    dir: &Path,
    policy: &Policy,
    item: PathChange,
    report: &mut BuildReport,
    cancel: &AtomicBool,
) -> Result<bool> {
    let path = &item.path;
    let changed = match item.change {
        Change::Compatible => clear_failure(tx, path)?,
        Change::DeadLetterUnchanged => false,
        Change::FilenameOnly {
            code,
            reason,
            revision,
        } => {
            let removed = delete_document_by_path(tx, path)?;
            let logged = record_failure_if_changed(tx, path, code, reason, revision.as_ref())?;
            removed || logged
        }
        Change::Failed { error, revision } => {
            report.failure(path.clone(), error.clone());
            // 文件可能暂时无法访问。保留旧记录供恢复，并按指数退避更新 retry_after 避免队头死循环。
            record_failure_if_changed(
                tx,
                path,
                classify_failure_reason(&error),
                &error,
                revision.as_ref(),
            )?
        }
        Change::Indexed {
            revision,
            content_crc,
            extension,
            outcome,
            precomputed_vectors,
        } => {
            if FileRevision::at_path(Path::new(path)).ok() != Some(revision) {
                let error = "正文提交前文件已更改或无法读取，请重试";
                report.failure(path.clone(), error.into());
                return record_failure_if_changed(tx, path, "locked", error, Some(&revision));
            }
            if outcome.segments.is_empty() {
                let removed = delete_document_by_path(tx, path)?;
                let logged = if outcome.needs_ocr {
                    record_failure_if_changed(
                        tx,
                        path,
                        "needs_ocr",
                        "扫描文档无文字层，需要开启 OCR 识别",
                        Some(&revision),
                    )?
                } else {
                    // 提取成功但没有可检索段时仍保留可核对的状态，不能静默消失。
                    record_failure_if_changed(
                        tx,
                        path,
                        "empty_text",
                        if policy.settings.ocr_enabled && crate::directional_ocr(&extension) {
                            "四向识别后未取得可检索正文，文件可能为空或仅包含非文字内容"
                        } else {
                            "未取得可检索正文，文件可能为空或仅包含非文字内容"
                        },
                        Some(&revision),
                    )?
                };
                removed || logged
            } else {
                clear_failure(tx, path)?;
                let mut partial_warning = format_partial_warning(&outcome.warnings);
                if outcome.needs_ocr && partial_warning.is_none() {
                    partial_warning = Some("含未识别的扫描图片页，开启 OCR 后可补录".to_owned());
                }
                if precomputed_vectors.is_none() && revision.size >= 256 * 1024 {
                    if let Some(id) =
                        identical_plain_document(tx, path, &extension, &outcome.segments, cancel)?
                    {
                        ensure!(
                            FileRevision::at_path(Path::new(path)).ok() == Some(revision),
                            "复用正文期间文件已更改"
                        );
                        // 即使收录段不变，文件修订、告警、时间和实时复核指纹也必须一起发布。
                        tx.execute(
                            "UPDATE documents SET revision=?2, file_size=?3, modified_secs=?4, created_secs=?5,
                             updated_at=?6, partial_warning=?7, content_crc=?8 WHERE id=?1",
                            rusqlite::params![id, serde_json::to_string(&revision)?, revision.size as i64,
                            revision.modified.seconds, super::file_created_unix_secs(Path::new(path)),
                            unix_now() as i64, partial_warning, content_crc],
                        )?;
                        report.documents += 1;
                        report.segments += outcome.segments.len();
                        report.reused_documents += 1;
                        report.reused_segments += outcome.segments.len();
                        return Ok(true);
                    }
                }
                delete_document_by_path(tx, path)?;
                let (segments, vectors) = insert_indexed_document(
                    tx,
                    policy,
                    dir,
                    path,
                    &extension,
                    &revision,
                    content_crc,
                    outcome.segments,
                    partial_warning.as_deref(),
                    precomputed_vectors.as_deref(),
                    None,
                    cancel,
                )?;
                report.documents += 1;
                report.segments += segments;
                report.semantic_vectors += vectors;
                true
            }
        }
    };
    Ok(changed)
}

fn clear_failure(tx: &Transaction<'_>, path: &str) -> Result<bool> {
    delete_dead_letter_by_path(tx, path)
}

fn is_workbook_upgrade_failure(path: &str, code: &str, error: &str) -> bool {
    code == "oversized"
        && Path::new(path).extension().is_some_and(|ext| {
            ["xlsx", "xlsb", "xlsm", "xls", "ods", "et"]
                .iter()
                .any(|kind| ext.eq_ignore_ascii_case(kind))
        })
        && (error.contains("工作表单元格数超出抽取预算") || error.contains("文档正文超出抽取预算"))
}

fn compute_failure_retry_after(retryable: bool, next_attempts: i64, now: i64) -> i64 {
    if !retryable {
        return 0;
    }
    let exp = (next_attempts.saturating_sub(1)).clamp(0, 6) as u32;
    let delay = (60_i64.saturating_mul(1_i64 << exp)).min(3600);
    now.saturating_add(delay)
}

fn record_failure_if_changed(
    tx: &Transaction<'_>,
    path: &str,
    code: &str,
    error: &str,
    revision: Option<&FileRevision>,
) -> Result<bool> {
    let truncated: String = error.chars().take(512).collect();
    let rev_json = revision.map(serde_json::to_string).transpose()?;
    #[cfg(windows)]
    let sql = "SELECT reason_code, error, revision, COALESCE(attempts, 1) FROM dead_letters WHERE path COLLATE NOCASE = ?1 LIMIT 1";
    #[cfg(not(windows))]
    let sql = "SELECT reason_code, error, revision, COALESCE(attempts, 1) FROM dead_letters WHERE path = ?1 LIMIT 1";
    let existing: Option<(String, String, Option<String>, i64)> = tx
        .prepare_cached(sql)?
        .query_row([path], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .optional()?;
    let now = unix_now() as i64;
    let retryable = matches!(
        code,
        "timeout" | "locked" | "ocr_model_unavailable" | "extract_failed"
    ) || is_workbook_upgrade_failure(path, code, &truncated);
    if let Some((old_code, old_error, old_rev, old_attempts)) = existing {
        let same_content = old_code == code && old_error == truncated && old_rev == rev_json;
        if same_content && !retryable {
            return Ok(false);
        }
        let next_attempts = if old_rev.is_some() && rev_json.is_some() && old_rev != rev_json {
            1
        } else {
            old_attempts.saturating_add(1)
        };
        // 旧版工作簿升级再次遇到同一抽取上限，也延后重试，避免它永久占住升级队头。
        let retry_after = compute_failure_retry_after(retryable, next_attempts, now);
        record_dead_letter_with_revision(tx, path, code, error, revision, retry_after)?;
        return Ok(true);
    }
    let retry_after = compute_failure_retry_after(retryable, 1, now);
    record_dead_letter_with_revision(tx, path, code, error, revision, retry_after)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unchanged_log_keeps_postings_but_publishes_new_revision_and_changed_text_replaces_it() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("data");
        let root = temp.path().join("docs");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(&root).unwrap();
        let settings = Settings {
            content_enabled: true,
            content_roots: vec![Scope::new(root.to_str().unwrap())],
            ..Settings::default()
        };
        settings.save(dir.join("settings.json")).unwrap();
        let policy = Policy::load(&dir).unwrap();
        let mut db = open_wal_rw(&dir.join(CONTENT_DB_V2)).unwrap();
        let file = root.join("append.log");
        let tx = db.transaction().unwrap();
        let write = |text: &str, size: usize| {
            let mut content = vec![b' '; size];
            content[..text.len()].copy_from_slice(text.as_bytes());
            std::fs::write(&file, content).unwrap();
            let mut report = BuildReport::default();
            let revision = FileRevision::at_path(&file).unwrap();
            let item = PathChange {
                path: file.to_str().unwrap().to_owned(),
                change: Change::Indexed {
                    revision,
                    content_crc: compute_content_crc(&file, revision.size),
                    extension: "log".into(),
                    precomputed_vectors: None,
                    outcome: extract::ExtractionOutcome {
                        segments: vec![extract::Segment {
                            location: extract::Location::Text { line: 1 },
                            text: text.to_owned(),
                        }],
                        ..Default::default()
                    },
                },
            };
            assert!(apply_change(
                &tx,
                &dir,
                &policy,
                item,
                &mut report,
                &AtomicBool::new(false)
            )
            .unwrap());
            assert_eq!(
                tx.query_row("SELECT file_size FROM documents", [], |r| r
                    .get::<_, i64>(0))
                    .unwrap(),
                size as i64
            );
            report.reused_segments
        };
        assert_eq!(write("oldsample", 300000), 0);
        assert_eq!(write("oldsample", 301000), 1);
        assert_eq!(write("newsample", 301000), 0);
        let count = |q: &str| {
            tx.query_row(
                "SELECT count(*) FROM terms WHERE terms MATCH ?1",
                [q],
                |r| r.get::<_, i64>(0),
            )
            .unwrap()
        };
        assert_eq!(count("oldsample"), 0);
        assert_eq!(count("newsample"), 1);
    }

    #[test]
    fn log_reuse_rejects_same_length_edits_missing_postings_and_changed_locations() {
        let mut db = Connection::open_in_memory().unwrap();
        crate::ensure_schema(&db).unwrap();
        let tx = db.transaction().unwrap();
        tx.execute(
            "INSERT INTO documents(id,path,revision,ext,updated_at) VALUES(1,'a.log','{}','log',1)",
            [],
        )
        .unwrap();
        let mut data = vec![extract::Segment {
            location: extract::Location::Text { line: 1 },
            text: "旧值".into(),
        }];
        tx.execute(
            "INSERT INTO segments(id,doc,location,body) VALUES(9,1,?1,'旧值')",
            [serde_json::to_string(&data[0].location).unwrap()],
        )
        .unwrap();
        let check = |segments: &[extract::Segment]| {
            identical_plain_document(&tx, "a.log", "log", segments, &AtomicBool::new(false))
                .unwrap()
        };
        assert_eq!(check(&data), None);
        tx.execute("INSERT INTO terms(rowid,tokens) VALUES(9,'旧值')", [])
            .unwrap();
        assert_eq!(check(&data), Some(1));
        data[0].text = "新值".into();
        assert_eq!(check(&data), None);
        data[0].text = "旧值".into();
        data[0].location = extract::Location::Text { line: 2 };
        assert_eq!(check(&data), None);
        data[0].location = extract::Location::Text { line: 1 };
        data.push(extract::Segment {
            location: extract::Location::Text { line: 2 },
            text: "新增".into(),
        });
        assert_eq!(check(&data), None);
    }

    #[test]
    fn failed_workbook_upgrade_leaves_room_for_the_next_workbook() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("data");
        let root = temp.path().join("docs");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(&root).unwrap();
        let settings = Settings {
            content_enabled: true,
            content_roots: vec![Scope::new(root.to_str().unwrap())],
            ..Settings::default()
        };
        settings.save(dir.join("settings.json")).unwrap();
        let policy = Policy::load(&dir).unwrap();
        let mut db = open_wal_rw(&dir.join(CONTENT_DB_V2)).unwrap();
        let first = root.join("first.XLSX");
        let second = root.join("second.xlsx");
        let first_str = first.to_str().unwrap();
        let second_str = second.to_str().unwrap();
        let error = "工作表单元格数超出抽取预算";
        std::fs::write(&first, "旧修订").unwrap();
        let revision = FileRevision::at_path(&first).unwrap();
        let tx = db.transaction().unwrap();
        write_metadata_row(&tx, &policy.token, 1, None, false, EXTRACTOR_VERSION, 1).unwrap();
        record_dead_letter_with_revision(&tx, first_str, "oversized", error, Some(&revision), 0)
            .unwrap();
        record_dead_letter_with_revision(&tx, second_str, "oversized", error, None, 0).unwrap();
        tx.commit().unwrap();
        // 模拟最早待升级工作簿再次触发同一预算上限。
        db.execute(
            "UPDATE dead_letters SET failed_at = 0 WHERE path = ?1",
            [first_str],
        )
        .unwrap();
        assert_eq!(
            crate::workbook_upgrade_paths(&dir, 1).unwrap(),
            vec![first.clone()]
        );
        let tx = db.transaction().unwrap();
        assert!(
            record_failure_if_changed(&tx, first_str, "oversized", error, Some(&revision),)
                .unwrap()
        );
        tx.commit().unwrap();

        assert_eq!(crate::workbook_upgrade_paths(&dir, 1).unwrap(), [second]);
        assert!(is_dead_letter_skippable(&db, first_str, &revision, false).unwrap());
        let mut hints = vec![first.clone()];
        retain_unaccounted_hints(&dir, &mut hints).unwrap();
        assert!(hints.is_empty());
        std::fs::write(first_str, "更新过的不同长度修订").unwrap();
        hints.push(first.clone());
        retain_unaccounted_hints(&dir, &mut hints).unwrap();
        assert_eq!(hints, [first.clone()]);
        let updated = FileRevision::at_path(Path::new(first_str)).unwrap();
        assert!(!is_dead_letter_skippable(&db, first_str, &updated, false).unwrap());
    }
}

fn prune(
    tx: &Transaction<'_>,
    dir: &Path,
    policy: &Policy,
    cancel: &AtomicBool,
    complete_scan: Option<(&[String], &[String])>,
    report: &mut BuildReport,
) -> Result<bool> {
    let mut changed = false;
    for table in ["documents", "dead_letters"] {
        let sql = if complete_scan.is_some() {
            format!(
                "SELECT path FROM {table} AS stored WHERE NOT EXISTS (
                SELECT 1 FROM temp.content_scan_seen AS seen WHERE seen.path = stored.path
            )"
            )
        } else {
            format!("SELECT path FROM {table}")
        };
        let mut stmt = tx.prepare(&sql)?;
        let mut rows = stmt.query([])?;
        let mut removals = Vec::new();
        while let Some(row) = rows.next()? {
            if cancel.load(Ordering::Acquire) {
                return Ok(false);
            }
            let path: String = row.get(0)?;
            let allowed = policy.allows(dir, Path::new(&path))?;
            let missing = complete_scan.is_some_and(|(scanned, offline)| {
                search::path_matches_any_prefix(&path, scanned)
                    && !search::path_matches_any_prefix(&path, offline)
            });
            if !allowed || missing {
                removals.push(path);
            } else if table == "documents" && complete_scan.is_some() {
                report.documents += 1;
                report.reused_documents += 1;
            }
        }
        drop(rows);
        drop(stmt);
        for path in removals {
            if cancel.load(Ordering::Acquire) {
                return Ok(false);
            }
            changed |= if table == "documents" {
                delete_document_by_path(tx, &path)?
            } else {
                clear_failure(tx, &path)?
            };
        }
    }
    Ok(changed)
}
