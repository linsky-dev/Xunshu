//! 监听线程只负责收通知和发布状态。扫描、迁移、名称增量及正文提取在各自的后台任务中运行。
//! 每个任务只持有当前订阅的取消标志，切换范围后旧结果不能写回新一轮的队列。
use super::feed;
use super::*;
use std::collections::VecDeque;
const RESCAN_BACKOFF: Duration = Duration::from_secs(60);
use std::sync::atomic::AtomicU64;
use std::thread::JoinHandle;

pub(super) const LIVE_CHUNK: usize = 32;
const NAME_BACKLOG: usize = 16384;

#[derive(Clone, Default)]
struct NameLane {
    volumes: BTreeMap<String, VecDeque<String>>,
    round: VecDeque<String>,
    count: usize,
}

impl NameLane {
    fn push(&mut self, volume: String, key: String) {
        self.volumes
            .entry(volume.clone())
            .or_insert_with(|| {
                self.round.push_back(volume);
                VecDeque::new()
            })
            .push_back(key);
        self.count += 1;
    }

    fn pop(&mut self) -> Option<String> {
        let volume = self.round.pop_front()?;
        let paths = self.volumes.get_mut(&volume)?;
        let next = paths.pop_front()?;
        if paths.is_empty() {
            self.volumes.remove(&volume);
        } else {
            self.round.push_back(volume);
        }
        self.count -= 1;
        Some(next)
    }
}

/// 按收到通知的顺序合并相同路径。不同盘轮转，四个配额中留一个给普通路径。
#[derive(Clone, Default)]
struct NamePaths {
    values: BTreeMap<String, PathBuf>,
    lanes: [NameLane; 2],
    selections: usize,
}

impl NamePaths {
    fn len(&self) -> usize {
        self.values.len()
    }

    fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    fn push(&mut self, path: PathBuf) -> bool {
        let raw = path.to_string_lossy();
        let key = if cfg!(windows) {
            raw.replace('\\', "/").to_lowercase()
        } else {
            raw.into_owned()
        };
        if let Some(previous) = self.values.get_mut(&key) {
            *previous = path;
            return true;
        }
        let priority = feed::office(&path)
            || path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|ext| {
                    ["txt", "md", "markdown", "text"]
                        .iter()
                        .any(|e| ext.eq_ignore_ascii_case(e))
                });
        let lane = usize::from(!priority);
        if self.len() >= NAME_BACKLOG || (lane == 1 && self.lanes[1].count >= NAME_BACKLOG * 3 / 4)
        {
            return false;
        }
        let volume = path
            .components()
            .next()
            .map_or_else(String::new, |component| {
                component.as_os_str().to_string_lossy().to_lowercase()
            });
        self.lanes[lane].push(volume, key.clone());
        self.values.insert(key, path);
        true
    }

    fn take(&mut self, count: usize) -> Vec<PathBuf> {
        let mut out = Vec::with_capacity(count.min(self.len()));
        while out.len() < count {
            let first = usize::from(self.selections % 4 == 3);
            let Some(key) = self.lanes[first]
                .pop()
                .or_else(|| self.lanes[1 - first].pop())
            else {
                break;
            };
            self.selections = self.selections.wrapping_add(1);
            if let Some(path) = self.values.remove(&key) {
                out.push(path);
            }
        }
        out
    }

    fn retain_outside_root(&mut self, root: &Path) {
        let kept: Vec<PathBuf> = self
            .values
            .values()
            .filter(|p| !xs_platform::local_path_within(p, root).unwrap_or(false))
            .cloned()
            .collect();
        *self = Self::default();
        for p in kept {
            let _ = self.push(p);
        }
    }
}

/// 后台长遍历按小时间片主动让出处理器和磁盘，小目录及单次查询不等待。
/// 只在路径计数到达检查点时取时钟，回调不持有正文写锁。
struct ScanPacer(Instant, u64);
impl ScanPacer {
    fn tick(&mut self, visited: u64, stop: &AtomicBool) {
        if visited < 512 || visited.saturating_sub(self.1) < 128 || stop.load(Ordering::Relaxed) {
            return;
        }
        self.1 = visited;
        // 以进程实际 CPU 计费，避免把磁盘等待也按六倍重复休眠。
        if xs_platform::pace_background_scan(stop) {
            self.0 = Instant::now();
            return;
        }
        if self.0.elapsed() >= Duration::from_millis(9) {
            // 原来固定休眠不能补偿大目录或段构建的耗时，按实际工作时长退让，并保持退出响应。
            let until = Instant::now() + (self.0.elapsed() * 6).min(Duration::from_millis(500));
            while !stop.load(Ordering::Acquire) && Instant::now() < until {
                thread::sleep(
                    until
                        .saturating_duration_since(Instant::now())
                        .min(Duration::from_millis(50)),
                );
            }
            self.0 = Instant::now();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn name_queue_rotates_volumes_and_services_both_document_and_other_paths() {
        let mut names = NamePaths::default();
        for n in 0..100 {
            assert!(names.push(PathBuf::from(format!(r"C:\资料\长期任务{n}.pdf"))));
        }
        let zip = PathBuf::from(r"D:\桌面\归档.zip");
        let first_other = PathBuf::from(r"C:\程序\cache.dat");
        let second_other = PathBuf::from(r"D:\资料\目录");
        assert!(names.push(first_other.clone()));
        assert!(names.push(second_other.clone()));
        assert!(names.push(zip.clone()));
        // 同一 Windows 路径的通知归并成一次，保留最新大小写。
        let latest = PathBuf::from(r"D:\桌面\归档.ZIP");
        assert!(names.push(latest.clone()));
        assert_eq!(names.len(), 103);
        let chosen = names.take(8);
        assert_eq!(chosen.len(), 8);
        assert_eq!(chosen[1], latest);
        assert_eq!(chosen[3], first_other);
        assert_eq!(chosen[7], second_other);
        assert_eq!(names.len(), 95);
    }

    #[test]
    fn folder_notification_enumerates_only_allowed_documents_with_a_bound() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("资料");
        let changed = root.join("新目录.v2");
        let data = temp.path().join("data");
        fs::create_dir_all(&changed).unwrap();
        fs::create_dir_all(&data).unwrap();
        let txt1 = changed.join("甲.txt");
        let txt2 = changed.join("乙.TXT");
        fs::write(&txt1, "甲").unwrap();
        fs::write(&txt2, "乙").unwrap();
        fs::write(changed.join("未授权.md"), "范围之外").unwrap();
        let mut scope = xs_platform::Scope::new(root.to_str().unwrap());
        scope.extensions = Some(vec!["txt".into()]);
        let settings = Settings {
            content_roots: vec![scope],
            content_enabled: true,
            ..Settings::default()
        };
        let stop = AtomicBool::new(false);
        let (paths, incomplete) = changed_directory_paths(&data, &settings, &changed, 16, &stop);
        assert!(!incomplete);
        assert_eq!(
            paths.into_iter().collect::<BTreeSet<_>>(),
            [txt1, txt2].into()
        );
        let (first, incomplete) = changed_directory_paths(&data, &settings, &changed, 1, &stop);
        assert!(incomplete);
        assert_eq!(first.len(), 1);
    }

    #[test]
    fn restored_notifications_leave_the_realtime_budget_and_survive_pause() {
        let mut jobs = Jobs::default();
        let mut queue = ContentSyncQueue::default();
        let backlog: Vec<_> = (0..queue.max_pending)
            .map(|i| PathBuf::from(format!("旧材料{i}.txt")))
            .collect();
        jobs.restore_live(backlog);
        let current = PathBuf::from("刚保存.txt");
        let now = Instant::now();
        queue.pending.insert(
            current.clone(),
            PendingPath {
                first_seen: now,
                last_event: now,
                attempts: 0,
                next_retry_at: None,
                direct: false,
            },
        );
        assert!(jobs.restored_batch(&queue).is_none());
        assert_eq!(jobs.restored_live.len(), queue.max_pending);
        assert_eq!(
            queue
                .take_ready(
                    now + FILE_QUIET_DEBOUNCE,
                    FILE_QUIET_DEBOUNCE,
                    FILE_MAX_WAIT
                )
                .unwrap()
                .paths(),
            [current]
        );
        let in_flight = jobs.restored_batch(&queue).unwrap();
        assert_eq!(in_flight.items.len(), 8);
        jobs.in_flight = in_flight.paths();
        jobs.pause();
        assert_eq!(jobs.take_unsynced().len(), queue.max_pending);
    }
}

struct Task<T> {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<Result<T>>>,
}

impl<T: Send + 'static> Task<T> {
    fn start(work: impl FnOnce(&Arc<AtomicBool>) -> Result<T> + Send + 'static) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            let _priority = EcoQosGuard(xs_platform::apply_background_eco_qos());
            work(&flag)
        });
        Self {
            stop,
            handle: Some(handle),
        }
    }
    fn finished(slot: &mut Option<Self>) -> Option<Result<T>> {
        if !slot.as_ref()?.handle.as_ref()?.is_finished() {
            return None;
        }
        let mut job = slot.take()?;
        Some(
            job.handle
                .take()?
                .join()
                .unwrap_or_else(|_| Err(anyhow::anyhow!("后台任务异常退出"))),
        )
    }
}

impl<T> Drop for Task<T> {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

enum NameResult {
    Sweep(Box<operations::ResilientRebuildOutcome>),
    Increment(operations::ReconcileBatchOutcome),
}

struct LiveResult {
    updated: u64,
    reused: u64,
    cooldown: Duration,
    had_heavy: bool,
    ordinary_background: bool,
    batch: ReadyContentBatch,
    replies: BTreeMap<PathBuf, SinglePathSyncResult>,
    events: Vec<Value>,
    policy: PowerPolicy,
    related: Vec<PathBuf>,
    removal_continuations: Vec<PathBuf>,
    reconcile_related: bool,
    meta_publish_error: Option<String>,
}

#[derive(Default)]
pub(super) struct Jobs {
    io_budget: Arc<Mutex<feed::IoBudget>>,
    name: Option<Task<NameResult>>,
    name_lease: Option<(Instant, Box<xs_core::Index>)>,
    live: Option<Task<LiveResult>>,
    sweep: Option<Task<feed::SweepReport>>,
    content_scan: Option<Task<()>>,
    upgrade: Option<Task<Vec<PathBuf>>>,
    next_upgrade: Option<Instant>,
    gate: Arc<Mutex<()>>,
    live_waiting: Arc<AtomicBool>,
    history: feed::Pending,
    shared: bool,
    body_partial: bool,
    dirty: NamePaths,
    pending_expansions: Vec<operations::PendingDirExpansion>,
    name_scanning: bool,
    // 单独保存真实监听通知，历史正文线索不能用于删除名称。
    early: Arc<Mutex<NamePaths>>,
    confirmed: Arc<Mutex<std::collections::VecDeque<PathBuf>>>,
    // 仅接收同一授权任务已发布的小段线索，重置任务时与旧线程分离。
    recent_body: Arc<Mutex<Vec<PathBuf>>>,
    dirty_at: Option<Instant>,
    force_followup: bool,
    name_partial: bool,
    live_count: usize,
    pub(super) in_flight: Vec<PathBuf>,
    restored_live: std::collections::VecDeque<PathBuf>,
    restored_processed: u64,
    restoring_batch: usize,
    live_batches_since_restored: u32,
    live_after: Option<Instant>,
    heavy_live_after: Option<Instant>,
    last_dir_reconcile: Option<Instant>,
    sweep_reason: Option<&'static str>,
    progress: Arc<AtomicU64>,
    last_progress: Option<Instant>,
    last_expensive_scan: Option<Instant>,
    model_health: Option<String>,
    model_degraded_reason: Option<String>,
    last_health_probe: Option<Instant>,
    next_missing_hint_poll: Option<Instant>,
    missing_hints: BTreeSet<PathBuf>,
    missing_hint_batch: Vec<PathBuf>,
}

impl Jobs {
    pub(super) fn reset(&mut self) {
        // 先广播取消，再等待任务退出，防止任务之间互等。
        for stop in [
            self.name.as_ref().map(|j| &j.stop),
            self.live.as_ref().map(|j| &j.stop),
            self.sweep.as_ref().map(|j| &j.stop),
            self.content_scan.as_ref().map(|j| &j.stop),
            self.upgrade.as_ref().map(|j| &j.stop),
        ]
        .into_iter()
        .flatten()
        {
            stop.store(true, Ordering::Release);
        }
        *self = Self::default();
    }

    pub(super) fn history_handle(&self) -> &feed::Pending {
        &self.history
    }

    pub(super) fn is_content_busy(&self) -> bool {
        self.live.is_some() || self.sweep.is_some()
    }

    pub(super) fn restore_live(&mut self, paths: Vec<PathBuf>) {
        self.restored_live = paths.into();
    }

    pub(super) fn pause(&mut self) {
        let mut saved = self.take_unsynced();
        self.reset();
        self.restored_live = std::mem::take(&mut saved).into();
    }

    /// 单根离线或身份待确认时仅剔除该根下的未同步项，保留其余健康根的名称脏队列与恢复列表。
    pub(super) fn pause_root(&mut self, root: &Path) {
        let mut kept_dirty = std::mem::take(&mut self.dirty);
        kept_dirty.retain_outside_root(root);
        let kept_dirty_at = (!kept_dirty.is_empty()).then_some(Instant::now());
        let mut kept_expansions = std::mem::take(&mut self.pending_expansions);
        kept_expansions
            .retain(|exp| !xs_platform::local_path_within(&exp.dir, root).unwrap_or(false));
        let mut saved = self.take_unsynced();
        saved.retain(|p| !xs_platform::local_path_within(p, root).unwrap_or(false));
        self.reset();
        self.dirty = kept_dirty;
        self.dirty_at = kept_dirty_at;
        self.pending_expansions = kept_expansions;
        self.restored_live = saved.into();
    }

    pub(super) fn take_unsynced(&mut self) -> Vec<PathBuf> {
        let mut saved = std::mem::take(&mut self.in_flight);
        saved.extend(self.restored_live.drain(..));
        saved
    }

    fn restored_batch(&mut self, queue: &ContentSyncQueue) -> Option<ReadyContentBatch> {
        if self.restored_live.is_empty() {
            return None;
        }
        // 新写入仍优先，但当队列中仅剩退避重试项、或连续消化 3 批实时写入后，
        // 允许插入 1 批小型恢复项，彻底防止历史恢复队列被长期噪声或重试项饿死。
        let fresh_live_waiting = queue.has_fresh_pending();
        if fresh_live_waiting && self.live_batches_since_restored < 3 {
            return None;
        }
        let budget = self.restored_live.len().min(8);
        let count = self
            .restored_live
            .iter()
            .take(budget)
            .position(|p| feed::single_document(p))
            .map_or(budget, |index| index.max(1));
        let items = self
            .restored_live
            .drain(..count)
            .map(|path| ReadyPathItem { path, attempts: 0 })
            .collect();
        self.restoring_batch = count;
        self.live_batches_since_restored = 0;
        Some(ReadyContentBatch {
            items,
            overflowed: false,
            reason: None,
        })
    }

    pub(super) fn note_paths(&mut self, paths: Vec<PathBuf>) {
        if self.name_scanning {
            let mut early = self.early.lock().unwrap_or_else(|p| p.into_inner());
            for path in paths {
                if !early.push(path) {
                    self.force_followup = true;
                }
            }
            return;
        }
        for path in paths {
            if !self.dirty.push(path) {
                self.force_followup = true;
                continue;
            }
            self.dirty_at.get_or_insert_with(Instant::now);
        }
    }

    pub(super) fn timeout(
        &self,
        queue: &ContentSyncQueue,
        policy: Option<PowerPolicy>,
    ) -> Duration {
        if self.live.is_some() {
            return Duration::from_millis(70);
        }
        if !self.pending_expansions.is_empty() && self.name.is_none() {
            return MIN_POLL;
        }
        let now = Instant::now();
        if self.sweep.is_some() && !self.shared {
            return Duration::from_millis(160);
        }
        if let Some(due) = self.live_after.filter(|at| *at > now) {
            // 已到期的文件仍在队列里，等待预算时不因这些文件反复空转。
            return due
                .duration_since(now)
                .clamp(MIN_POLL, Duration::from_millis(160));
        }
        if !self.restored_live.is_empty()
            && queue.background_after.is_none_or(|at| at <= now)
            && policy != Some(PowerPolicy::Deferred)
            && (!queue.has_fresh_pending() || self.live_batches_since_restored >= 3)
        {
            return MIN_POLL;
        }
        let ceiling = if self.name.is_some() || self.sweep.is_some() || !self.dirty.is_empty() {
            Duration::from_millis(160)
        } else {
            POLL
        };
        if policy == Some(PowerPolicy::Deferred) {
            return ceiling;
        }
        queue
            .next_wake_in(
                now,
                FILE_QUIET_DEBOUNCE,
                FILE_MAX_WAIT,
                self.sweep.is_none() && policy != Some(PowerPolicy::BatteryLight),
            )
            .map_or(ceiling, |wait| wait.clamp(MIN_POLL, ceiling))
    }

    pub(super) fn decorate(&self, snap: &mut WatchStatusSnapshot) {
        snap.pending_content += self.live_count;
        let history = self.history.history();
        snap.history_pending_content = history.pending.map(|n| {
            n.saturating_add(self.restored_live.len())
                .saturating_add(self.restoring_batch)
        });
        snap.history_processed_content = history.processed.saturating_add(self.restored_processed);
        snap.history_round_processed = history
            .round_processed
            .saturating_add(self.restored_processed);
        snap.history_cumulative_processed = history
            .cumulative_processed
            .saturating_add(self.restored_processed);
        snap.history_unique_pending = history.unique_pending.map(|n| {
            n.saturating_add(self.restored_live.len())
                .saturating_add(self.restoring_batch)
        });
        snap.history_unreadable_batches = history.unreadable;
        snap.history_discovered_new = history.discovered_new;
        snap.history_confirmed_unchanged = history.confirmed_unchanged;
        snap.history_actually_updated = history.actually_updated;
        snap.history_retrying = history.deferred_retrying;
        snap.oldest_history_pending_age_secs = history.oldest_pending_age_secs;
        snap.minute_processed = history.minute_processed;
        snap.minute_updated = history.minute_updated;
        snap.minute_unchanged = history.minute_unchanged;
        snap.minute_failed = history.minute_failed;
        if let Some(gen) = history.last_generation {
            if snap.last_content_generation.is_none_or(|cur| gen > cur) {
                snap.last_content_generation = Some(gen);
            }
        }
        snap.model_health = self.model_health.clone();
        snap.model_degraded_reason = self.model_degraded_reason.clone();
        if !matches!(snap.state.as_str(), "synced" | "partial" | "syncing") {
            return;
        }
        if self.name.is_some()
            || self.sweep.is_some()
            || self.live.is_some()
            || !self.dirty.is_empty()
            || !self.pending_expansions.is_empty()
            || !self.restored_live.is_empty()
        {
            snap.state = "syncing".into();
        } else if (self.name_partial
            || self.body_partial
            || history.pending.is_some_and(|n| n != 0)
            || history.unreadable != 0)
            && snap.state == "synced"
        {
            snap.state = "partial".into();
        }
    }
}

fn failed_path(error: String) -> SinglePathSyncResult {
    if xs_content::is_meta_publish_error(&error) {
        SinglePathSyncResult::MetaPublishPending { error }
    } else if classify_content_error_message(&error) == ContentErrorKind::TransientLock {
        SinglePathSyncResult::TransientFailure { error }
    } else {
        SinglePathSyncResult::PermanentFailure { error }
    }
}

fn scan_content_feed(
    mut writer: feed::Producer,
    dir: &Path,
    mut settings: Settings,
    online: &[PathBuf],
    offline: &[PathBuf],
    stop: &AtomicBool,
) -> Result<()> {
    settings.roots = std::mem::take(&mut settings.content_roots);
    settings.roots.retain(|scope| {
        let path = Path::new(&scope.path);
        online
            .iter()
            .any(|root| xs_platform::local_path_within(path, root).unwrap_or(false))
            && !offline
                .iter()
                .any(|root| xs_platform::local_path_within(path, root).unwrap_or(true))
    });
    settings.mode = xs_platform::SpeedMode::Standard;
    let mut excluded = vec![dir.to_path_buf()];
    excluded.extend_from_slice(offline);
    let mut pacer = ScanPacer(Instant::now(), 0);
    let scan = xs_platform::scan_with_batches(
        &settings,
        stop,
        |p| pacer.tick(p.visited, stop),
        &excluded,
        1024,
        |entries| writer.push(entries),
    );
    writer.finish(scan.as_ref().is_ok_and(|report| report.complete));
    scan?;
    Ok(())
}

const MAX_RELATED_PATHS: usize = 128;
// 目录新增单独限额。旧前缀删除仍使用小事务，避免千条 FTS 删除长时间独占写锁。
const MAX_DIRECTORY_FILES: usize = 2048;

/// 系统只报告目录名时，优先核对小目录。大型目录由可断点的后台校准接手。
fn changed_directory_paths(
    dir: &Path,
    settings: &Settings,
    path: &Path,
    room: usize,
    stop: &AtomicBool,
) -> (Vec<PathBuf>, bool) {
    if room == 0 {
        return (Vec::new(), true);
    }
    let Some(scope) = settings
        .content_roots
        .iter()
        .filter(|scope| {
            xs_platform::local_path_within(path, Path::new(&scope.path)).unwrap_or(false)
        })
        .max_by_key(|scope| Path::new(&scope.path).components().count())
    else {
        return (Vec::new(), false);
    };
    let Ok(accepts) = settings.content_filter() else {
        return (Vec::new(), true);
    };
    if !accepts(path, true).unwrap_or(false) {
        return (Vec::new(), false);
    }
    let mut scope = scope.clone();
    scope.path = path.to_string_lossy().into_owned();
    let mut roots = vec![scope];
    roots.extend(
        settings
            .content_roots
            .iter()
            .filter(|nested| {
                let nested_path = Path::new(&nested.path);
                !same_local_path(nested_path, path)
                    && xs_platform::local_path_within(nested_path, path).unwrap_or(false)
            })
            .cloned(),
    );
    let scan_settings = Settings {
        roots,
        ..Settings::default()
    };
    let mut related = Vec::new();
    let probe_limit = room.saturating_add(1);
    let started = Instant::now();
    let report = xs_platform::scan_with_batches(
        &scan_settings,
        stop,
        |_| {},
        &[dir.to_owned()],
        32,
        |entries| {
            related.extend(
                entries
                    .iter()
                    .filter(|entry| !entry.is_dir)
                    .filter_map(|entry| {
                        let path = Path::new(&entry.path);
                        (xs_content::supports_extension(
                            path.extension()
                                .and_then(|e| e.to_str())
                                .unwrap_or_default(),
                            true,
                        ) && accepts(path, false).unwrap_or(false))
                        .then(|| path.to_owned())
                    })
                    .take(probe_limit.saturating_sub(related.len())),
            );
            if related.len() > room || started.elapsed() > Duration::from_millis(450) {
                return Err(xs_platform::PlatformError::InvalidSettings(
                    "实时目录变化超出批次预算".into(),
                ));
            }
            Ok(())
        },
    );
    let exceeded = related.len() > room;
    related.truncate(room);
    (related, exceeded || !report.is_ok_and(|r| r.complete))
}

fn live_path_allowed(path: &Path, online: &[(PathBuf, FileIdentity)], offline: &[PathBuf]) -> bool {
    !offline
        .iter()
        .any(|root| xs_platform::local_path_within(path, root).unwrap_or(true))
        && online.iter().any(|(root, expected)| {
            xs_platform::local_path_within(path, root).unwrap_or(false)
                && FileRevision::at_path(root).is_ok_and(|revision| revision.identity == *expected)
        })
}

/// 新增/修改复用同一批次的工作进程，删除和符号链接继续走单路径身份检查。
#[allow(clippy::too_many_arguments)]
fn run_live(
    dir: &Path,
    batch: ReadyContentBatch,
    policy: PowerPolicy,
    settings: &Settings,
    online: &[(PathBuf, FileIdentity)],
    offline: &[PathBuf],
    cancel: &AtomicBool,
    gate: &Mutex<()>,
) -> Result<LiveResult> {
    let started = Instant::now();
    let initial_io = xs_platform::process_io_bytes();
    let mut replies = BTreeMap::new();
    let mut updated = 0_u64;
    let mut reused = 0_u64;
    let mut events = Vec::new();
    let mut paths = Vec::new();
    let mut worker = None;
    let mut related = Vec::new();
    let mut removals = Vec::new();
    let mut removed_notifications = Vec::new();
    let mut missing_parents = Vec::new();
    let mut removal_continuations = Vec::new();
    let mut reconcile_related = false;
    let mut meta_publish_error = None;
    let mut had_heavy = false;
    for item in &batch.items {
        if cancel.load(Ordering::Acquire) {
            break;
        }
        let path = &item.path;
        if policy == PowerPolicy::BatteryLight && is_heavy_content_path(path, settings.ocr_enabled)
        {
            continue;
        }
        if !live_path_allowed(path, online, offline)
            || !settings.allows_content(path, true).unwrap_or(false)
            || xs_platform::local_path_within(path, dir).unwrap_or(true)
        {
            continue;
        }
        let supported = xs_content::supports_extension(
            path.extension()
                .and_then(|e| e.to_str())
                .unwrap_or_default(),
            true,
        );
        let meta = fs::symlink_metadata(path);
        let related_room = MAX_DIRECTORY_FILES.saturating_sub(related.len());
        if meta
            .as_ref()
            .is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink())
        {
            let (mut children, partial) =
                changed_directory_paths(dir, settings, path, related_room, cancel);
            children.retain(|p| live_path_allowed(p, online, offline));
            let _ = xs_content::retain_unaccounted_hints(dir, &mut children);
            related.extend(children);
            reconcile_related |= partial;
            continue;
        }
        if meta
            .as_ref()
            .is_ok_and(|m| m.is_file() && !m.file_type().is_symlink())
        {
            if supported && settings.allows_content(path, false).unwrap_or(false) {
                if feed::single_document(path) || is_heavy_content_path(path, settings.ocr_enabled)
                {
                    had_heavy = true;
                }
                paths.push(path.clone());
            }
            continue;
        }
        let removed_or_replaced = meta
            .as_ref()
            .is_err_and(|e| e.kind() == ErrorKind::NotFound)
            || meta.as_ref().is_ok_and(|m| m.file_type().is_symlink());
        if removed_or_replaced {
            missing_parents.push(path.clone());
            removals.push(path.clone());
            removed_notifications.push(path.clone());
            continue;
        }
        if supported {
            let _guard = gate.lock().unwrap_or_else(|p| p.into_inner());
            if live_path_allowed(path, online, offline) {
                let result = sync_single_content_path(
                    dir,
                    &mut worker,
                    path,
                    policy != PowerPolicy::Full,
                    cancel,
                    &mut |v| events.push(v),
                );
                replies.insert(path.clone(), result);
            }
        }
    }
    if !missing_parents.is_empty() && !cancel.load(Ordering::Acquire) {
        let removal_room = MAX_RELATED_PATHS;
        match xs_content::indexed_content_children_batch(
            dir,
            &missing_parents,
            removal_room,
            removal_room,
        ) {
            Ok(batch_children) => {
                for (parent, children, truncated) in batch_children {
                    // 已删除目录超过一批时，提交后继续从仍存的旧路径取下一批，避免全盘重扫。
                    // 旧目录在此期间重建也会走实时目录分支，重新核实范围与文件身份。
                    if truncated {
                        removal_continuations.push(parent);
                    }
                    removals.extend(children);
                }
            }
            Err(_) => {
                reconcile_related = true;
            }
        }
    }
    if !removals.is_empty() && !cancel.load(Ordering::Acquire) {
        let _guard = gate.lock().unwrap_or_else(|p| p.into_inner());
        removals.retain(|path| live_path_allowed(path, online, offline));
        let result = xs_content::remove_missing_files(dir, &removals, cancel);
        if let Ok(Some(generation)) = result.as_ref() {
            events.push(json!({
                "event": "content_paths_removed",
                "generation": generation
            }));
        }
        for path in removed_notifications {
            // 非原子替换窗口修复：如果路径刚才短暂 NotFound 而此刻已重新出现在磁盘上，
            // 立即回送至 related 触发正文写入，绝不静默标为 Skipped 丢失新正文！
            let reappeared_file = fs::symlink_metadata(&path)
                .is_ok_and(|m| m.is_file() && !m.file_type().is_symlink());
            if reappeared_file
                && xs_content::supports_extension(
                    path.extension()
                        .and_then(|e| e.to_str())
                        .unwrap_or_default(),
                    true,
                )
                && settings.allows_content(&path, false).unwrap_or(false)
            {
                related.push(path.clone());
            }
            let reply = match result.as_ref() {
                Ok(Some(generation)) => SinglePathSyncResult::Synced {
                    generation: Some(*generation),
                },
                Ok(None) => SinglePathSyncResult::Skipped,
                Err(error) if is_scope_mismatch_error(error) => {
                    SinglePathSyncResult::NeedsFullReconcile {
                        reason: "scope_changed",
                    }
                }
                Err(error) => failed_path(format!("{error:#}")),
            };
            replies.insert(path, reply);
        }
    }
    let options = xs_content::BuildOptions {
        strict_fail_fast: false,
        respect_battery: true,
        ..Default::default()
    };
    // 实时通知也隔离重型文件，每次提交后都释放同步锁，避免整批档案长期占用写入通道。
    let indices: Vec<_> = (0..paths.len()).collect();
    let executable = content_worker_path();
    let mut ingest = executable
        .as_ref()
        .ok()
        .map(|exe| xs_content::DurableIngest::new(dir, exe, &options, cancel));
    let mut offset = 0;
    while offset < paths.len() {
        let count = feed::next_batch(&paths, &indices[offset..], LIVE_CHUNK);
        let chunk = &paths[offset..offset + count];
        offset += count;
        if cancel.load(Ordering::Acquire) {
            break;
        }
        let _guard = gate.lock().unwrap_or_else(|p| p.into_inner());
        let current: Vec<_> = chunk
            .iter()
            .filter(|path| live_path_allowed(path, online, offline))
            .cloned()
            .collect();
        if current.is_empty() {
            continue;
        }
        let trace_id = crate::trace::next_event_id();
        let extract_start_ms = if crate::trace::enabled() {
            let now_ms = xs_platform::monotonic_ms();
            crate::trace::record(
                trace_id,
                "extract_started",
                if had_heavy { "heavy" } else { "light" },
                current.len(),
                now_ms,
                None,
                None,
            );
            now_ms
        } else {
            0
        };
        let res = match ingest.as_mut() {
            Some(ingest) => ingest.upsert_live(&current, true),
            None => Err(anyhow::anyhow!(executable
                .as_ref()
                .unwrap_err()
                .to_string())),
        };
        match res {
            Ok(report) => {
                if !report.cancelled {
                    updated += report.documents.saturating_sub(report.reused_documents) as u64;
                    reused += report.reused_documents as u64;
                }
                if crate::trace::enabled() && report.published {
                    let done_ms = xs_platform::monotonic_ms();
                    crate::trace::record(
                        trace_id,
                        "committed_published",
                        if had_heavy { "heavy" } else { "light" },
                        current.len(),
                        done_ms,
                        Some(done_ms.saturating_sub(extract_start_ms)),
                        report.generation,
                    );
                }
                let failures: BTreeMap<_, _> = report
                    .all_failed_paths
                    .into_iter()
                    .map(|(p, err)| (PathBuf::from(p), err))
                    .collect();
                for p in &current {
                    let result = if let Some(reason) = failures.get(p) {
                        failed_path(reason.clone())
                    } else if report.cancelled {
                        SinglePathSyncResult::TransientFailure {
                            error: "正文同步已中断".into(),
                        }
                    } else {
                        SinglePathSyncResult::Synced {
                            generation: report.generation,
                        }
                    };
                    replies.insert(p.clone(), result);
                }
            }
            Err(e) => {
                let err_text = format!("{e:#}");
                if xs_content::is_meta_publish_error(&err_text) {
                    // 整批 SQLite 事务已提交、仅 content.meta.json 补发失败时按批去重记录 1 次，
                    // 禁止把同一错误复制 32 份到每条路径触发 32 次重试事件刷屏。
                    meta_publish_error.get_or_insert(err_text);
                    for p in &current {
                        replies
                            .insert(p.clone(), SinglePathSyncResult::Synced { generation: None });
                    }
                } else {
                    for p in &current {
                        let reply = if is_scope_mismatch_error(&e) {
                            SinglePathSyncResult::NeedsFullReconcile {
                                reason: "scope_mismatch",
                            }
                        } else {
                            failed_path(err_text.clone())
                        };
                        replies.insert(p.clone(), reply);
                    }
                }
            }
        }
    }
    // 普通缓存与程序日志洪峰按实际 I/O 退让，办公文档与目录移动保留短响应时间。
    let elapsed = started.elapsed();
    // 混合批的目录通知不能抵消日志的读写成本。只对实际送入正文写入器的路径计费。
    let ordinary_background = paths.iter().any(|path| background_content(path));
    let raw_cooldown = feed::io_pause(initial_io, xs_platform::process_io_bytes(), elapsed)
        .max(elapsed.saturating_sub(Duration::from_millis(100)));
    let cooldown = if ordinary_background {
        raw_cooldown.clamp(Duration::from_millis(200), Duration::from_secs(6))
    } else if had_heavy {
        raw_cooldown.min(Duration::from_secs(5))
    } else {
        raw_cooldown.min(Duration::from_millis(150))
    };
    Ok(LiveResult {
        updated,
        reused,
        cooldown,
        had_heavy,
        ordinary_background,
        batch,
        replies,
        events,
        policy,
        related,
        removal_continuations,
        reconcile_related,
        meta_publish_error,
    })
}

// 只有主监听循环更新队列状态。工作线程返回结果时不得覆盖运行期间新收到的事件。
impl Jobs {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn drive(
        &mut self,
        dir: &Path,
        active: &Authorization,
        watcher: &ScopeWatcher,
        queue: &mut ContentSyncQueue,
        policy: PowerPolicy,
        cancel: &AtomicBool,
        reconcile_at: &mut Instant,
        urgent: &mut bool,
        last_ok: &mut Option<Instant>,
        last_increment: &mut Option<Instant>,
        status: &mut impl FnMut(Value),
    ) {
        let settings = &active.settings;
        let blocked = watcher.pending_identity_roots();
        let (online, offline) =
            live_root_partition(&watcher.online_roots(), &watcher.offline_roots(), &blocked);
        let now = Instant::now();
        // 搜索预览发现的失效记录持久留存。每五秒检查一次，磁盘离线时保留以便恢复。
        if self.next_missing_hint_poll.is_none_or(|due| now >= due) {
            self.next_missing_hint_poll = Some(now + Duration::from_secs(5));
            if let Ok(hints) = operations::load_missing_search_hints(dir) {
                // 扫描线程提交后会独立确认，及时释放本地去重项，同一路径日后再次失效仍可重投。
                let outstanding: BTreeSet<_> = hints.iter().collect();
                self.missing_hints.retain(|p| outstanding.contains(p));
                let paths = filter_name_scope_paths(dir, settings, &hints);
                let paths: Vec<_> = paths
                    .into_iter()
                    .filter(|path| {
                        !offline
                            .iter()
                            .any(|root| xs_platform::local_path_within(path, root).unwrap_or(true))
                            && online.iter().any(|root| {
                                xs_platform::local_path_within(path, root).unwrap_or(false)
                            })
                    })
                    .collect();
                let fresh: Vec<_> = paths
                    .iter()
                    .filter(|p| !self.missing_hints.contains(*p))
                    .cloned()
                    .collect();
                if !fresh.is_empty() {
                    let _ = queue.enqueue_with_overflow(dir, settings, &fresh, now);
                    queue.prioritize_notices(&fresh);
                    if self.name_scanning {
                        // 全盘校准进行时也由现有 early 回调校准，不等本轮遍历完成。
                        self.note_paths(fresh.clone());
                    }
                    self.missing_hints.extend(fresh);
                }
                if !self.name_scanning {
                    let next = paths
                        .into_iter()
                        .filter(|p| !self.missing_hint_batch.contains(p))
                        .collect();
                    self.note_paths(next);
                }
            }
        }
        // 增量任务间保留一代只读映射，避免每批通知重新打开并校验百万条名称。
        // 空闲、换库、暂停或切换授权后释放；新任务仍从磁盘读取最新代次。
        if self.name.is_none()
            && self
                .name_lease
                .as_ref()
                .is_some_and(|(at, _)| at.elapsed() >= Duration::from_secs(15))
        {
            self.name_lease = None;
        }
        // 名称已经可查、正文仍可能缺失。每次仅回送少量文件，保留通知队列容量，
        // 并且不重置真实写入的防抖时间。授权或卷身份不确定时不接管旧线索。
        if blocked.is_empty() && offline.is_empty() && !active.cancel.load(Ordering::Acquire) {
            // 历史名称线索由持久队列兜底，不与当前编辑争用实时队列。
            let room = if self.live.is_none() && queue.pending.is_empty() {
                queue.max_pending.min(4)
            } else {
                0
            };
            let paths = {
                let mut recent = self.recent_body.lock().unwrap_or_else(|p| p.into_inner());
                let from = recent.len().saturating_sub(room);
                recent.split_off(from)
            };
            if !paths.is_empty() {
                let fresh: Vec<_> = paths
                    .into_iter()
                    .filter(|p| !queue.pending.contains_key(p) && !self.in_flight.contains(p))
                    .collect();
                queue.enqueue(dir, settings, &fresh, now);
            }
        }
        let ctx = ContentBatchContext {
            dir,
            settings,
            power_policy: policy,
            online_roots: &online,
            offline_roots: &offline,
            all_roots_offline: online.is_empty() && blocked.is_empty(),
            has_identity_changed_roots: !blocked.is_empty(),
            scope_cancel: &active.cancel,
            global_cancel: cancel,
        };
        if let Some(Err(error)) = Task::finished(&mut self.content_scan) {
            status(json!({"event":"content_enumeration_error","message":error.to_string()}));
        }
        if let Some(result) = Task::finished(&mut self.upgrade) {
            match result {
                Ok(paths) => {
                    let fresh: Vec<_> = paths
                        .into_iter()
                        .filter(|p| !queue.pending.contains_key(p) && !self.in_flight.contains(p))
                        .collect();
                    queue.enqueue(dir, settings, &fresh, now);
                }
                Err(error) => {
                    status(json!({"event":"content_upgrade_error","message":error.to_string()}))
                }
            }
        }
        if let Some(done) = Task::finished(&mut self.name) {
            let was_scanning = std::mem::replace(&mut self.name_scanning, false);
            if was_scanning {
                let leftover = {
                    let mut early = self.early.lock().unwrap_or_else(|p| p.into_inner());
                    let n = early.len();
                    early.take(n)
                };
                for path in leftover {
                    if !self.dirty.push(path) {
                        self.force_followup = true;
                        break;
                    }
                    self.dirty_at.get_or_insert_with(Instant::now);
                }
            }
            match done {
                Ok(NameResult::Sweep(result)) => {
                    self.name_partial =
                        !result.outcome.report.complete || !result.outcome.published;
                    if result.outcome.elapsed_ms >= 10_000.0 {
                        self.last_expensive_scan = Some(now);
                    }
                    if result.outcome.published {
                        *last_ok = Some(now);
                    }
                    if !*urgent {
                        *reconcile_at = now
                            + if result
                                .outcome
                                .report
                                .backend_warning
                                .as_deref()
                                .is_some_and(|s| s.starts_with("已从名称断点继续"))
                            {
                                // 断点前缀在关机期间可能已变化，短暂让出资源后立即排入复核。
                                Duration::from_secs(15)
                            } else if result.outcome.published {
                                RECONCILE
                            } else {
                                RESCAN_BACKOFF
                            };
                    }
                    status(json!({"event":"reconcile","outcome":result.outcome,
                        "online_roots":result.online_roots,"offline_roots":result.offline_roots,
                        "backend_warning":result.backend_warning}));
                }
                Ok(NameResult::Increment(batch_outcome)) => {
                    if matches!(
                        &batch_outcome.outcome,
                        ReconcileOutcome::Published(_) | ReconcileOutcome::NoChange
                    ) {
                        let mut completed = std::mem::take(&mut self.missing_hint_batch);
                        completed.retain(|path| {
                            online.iter().any(|root| {
                                xs_platform::local_path_within(path, root).unwrap_or(false)
                            }) && !offline.iter().any(|root| {
                                xs_platform::local_path_within(path, root).unwrap_or(true)
                            })
                        });
                        if !completed.is_empty()
                            && operations::ack_missing_search_hints(dir, &completed).is_ok()
                        {
                            for path in completed {
                                self.missing_hints.remove(&path);
                            }
                        }
                    } else {
                        self.missing_hint_batch.clear();
                    }
                    self.name_lease = batch_outcome.reader_lease.map(|lease| (now, lease));
                    if settings.content_enabled && !batch_outcome.expanded_files.is_empty() {
                        let candidates: Vec<_> = batch_outcome
                            .expanded_files
                            .into_iter()
                            .filter(|p| {
                                !queue.pending.contains_key(p) && !self.in_flight.contains(p)
                            })
                            .filter(|p| {
                                xs_content::supports_extension(
                                    p.extension().and_then(|s| s.to_str()).unwrap_or_default(),
                                    true,
                                )
                            })
                            .filter(|p| settings.allows_content(p, false).unwrap_or(false))
                            .collect();
                        let (accepted, _, overflow) =
                            queue.enqueue_with_overflow(dir, settings, &candidates, now);
                        if !overflow.is_empty() {
                            if let Some(scope) = active.content_token.as_deref() {
                                // 入队时已检查正文授权；写满或落盘失败时保留原队列的补扫标记。
                                let _ = feed::spill_live_overflow(
                                    dir,
                                    scope,
                                    &overflow,
                                    true,
                                    &self.history,
                                );
                            }
                        }
                        status(
                            json!({"event":"directory_content_queued","accepted":accepted,"overflow":overflow.len()}),
                        );
                    }
                    if !batch_outcome.pending_expansions.is_empty() {
                        self.pending_expansions
                            .extend(batch_outcome.pending_expansions);
                    }
                    match batch_outcome.outcome {
                        ReconcileOutcome::Published(publication) => {
                            *last_increment = Some(now);
                            status(json!({"event":"incremental","publication":publication}));
                        }
                        ReconcileOutcome::NoChange => {}
                        result @ (ReconcileOutcome::FullScanRequired
                        | ReconcileOutcome::PublishedNeedsScan(_)) => {
                            if let ReconcileOutcome::PublishedNeedsScan(publication) = result {
                                *last_increment = Some(now);
                                status(json!({"event":"incremental","publication":publication}));
                            }
                            // 仅在大目录尚未由分批展开接管时才退化为全根重扫。
                            if self.pending_expansions.is_empty() {
                                let cooldown = self
                                    .last_expensive_scan
                                    .map(|at| at + Duration::from_secs(120));
                                *reconcile_at = compute_non_urgent_reconcile_at(
                                    now,
                                    *last_ok,
                                    *last_increment,
                                    *reconcile_at,
                                );
                                if let Some(earliest) = cooldown.filter(|_| !*urgent) {
                                    *reconcile_at = (*reconcile_at).max(earliest);
                                }
                            }
                        }
                    }
                }
                Err(error) => {
                    self.missing_hint_batch.clear();
                    self.name_partial = true;
                    *reconcile_at = now + RESCAN_BACKOFF;
                    status(json!({"event":"reconcile_error","message":error.to_string()}));
                }
            }
        }
        if let Some(sweep_result) = Task::finished(&mut self.sweep) {
            drop(self.content_scan.take());
            let reason = self.sweep_reason.take().unwrap_or("periodic_reconcile");
            self.shared = false;
            queue.sweep_running = false;
            let (power_deferred, result) = match sweep_result {
                Ok(sr) => {
                    if let Some((health, degraded)) = sr.model_health {
                        self.model_health = Some(health);
                        self.model_degraded_reason = degraded;
                        self.last_health_probe = Some(now);
                    }
                    (sr.power_deferred, Ok(sr.report))
                }
                Err(err) if feed::is_power_deferred_error(&err) => {
                    (true, Ok(xs_content::BuildReport::default()))
                }
                Err(err) => (false, Err(err)),
            };
            if power_deferred {
                // 切电池/节能策略正常延后：保留未完成批次，严禁触发 content_reconcile_error。
                self.body_partial = true;
                queue.requeue_overflow("history_pending", now + Duration::from_secs(30));
            } else {
                let finished = ReadyContentBatch {
                    items: vec![],
                    overflowed: true,
                    reason: Some(reason),
                };
                // 已结束的工作按发起时的全速策略确认，不能因切换电源而重复执行。
                let finished_ctx = ContentBatchContext {
                    power_policy: PowerPolicy::Full,
                    ..ctx
                };
                if result.as_ref().is_ok_and(|r| !r.cancelled && !r.complete) {
                    self.body_partial = true;
                }
                if result.as_ref().is_ok_and(|r| r.complete) {
                    self.body_partial = false;
                }
                process_ready_content_batch(
                    &finished_ctx,
                    finished,
                    queue,
                    status,
                    |_, _| unreachable!(),
                    |_, _, _, _| result,
                );
                let history = self.history.history();
                if policy == PowerPolicy::Full
                    && !online.is_empty()
                    && offline.is_empty()
                    && history.pending.is_some_and(|n| n != 0)
                    && !queue.overflowed
                {
                    // 遇到临时拒读时重试持久小批，无需重新枚举磁盘。等待真实通知的常规退避先结束。
                    queue.requeue_overflow("history_pending", now + Duration::from_secs(90));
                }
            }
        }
        if let Some(result) = Task::finished(&mut self.live) {
            self.live_waiting.store(false, Ordering::Release);
            self.live_count = 0;
            let restoring = std::mem::take(&mut self.restoring_batch);
            self.in_flight.clear();
            match result {
                Ok(mut done) => {
                    // 以实际提取报告统计更新，不能把同批共享代次误认为每个文件都发生了改写。
                    let failed = done
                        .replies
                        .values()
                        .filter(|reply| {
                            matches!(
                                reply,
                                SinglePathSyncResult::TransientFailure { .. }
                                    | SinglePathSyncResult::PermanentFailure { .. }
                                    | SinglePathSyncResult::NeedsFullReconcile { .. }
                            )
                        })
                        .count() as u64;
                    let removed = done
                        .replies
                        .values()
                        .filter(|reply| matches!(reply, SinglePathSyncResult::Removed))
                        .count() as u64;
                    self.history.record_live_outcome(
                        done.replies.len() as u64,
                        done.updated + removed,
                        done.reused,
                        failed,
                    );
                    // 临时失败已转给正常退避队列，不计作补扫完成。
                    if restoring != 0 {
                        let processed = done
                            .replies
                            .values()
                            .filter(|reply| {
                                matches!(
                                    reply,
                                    SinglePathSyncResult::Synced { .. }
                                        | SinglePathSyncResult::Removed
                                )
                            })
                            .count();
                        self.restored_processed =
                            self.restored_processed.saturating_add(processed as u64);
                        if let Some(scope) = active.content_token.as_deref() {
                            let remaining: Vec<PathBuf> =
                                self.restored_live.iter().cloned().collect();
                            let _ = feed::save_live(dir, scope, remaining);
                        }
                    } else if !self.restored_live.is_empty() {
                        self.live_batches_since_restored =
                            self.live_batches_since_restored.saturating_add(1);
                    }
                    let shared_pause = {
                        let mut budget = self.io_budget.lock().unwrap_or_else(|p| p.into_inner());
                        budget.sample().max(budget.write_wait(Instant::now()))
                    };
                    if done.ordinary_background || restoring != 0 {
                        queue.background_after = Some(now + done.cooldown.max(shared_pause));
                        self.live_after = Some(now + done.cooldown.min(Duration::from_millis(120)));
                    } else if done.had_heavy {
                        self.heavy_live_after = Some(now + done.cooldown);
                        self.live_after = Some(now + done.cooldown.min(Duration::from_millis(120)));
                    } else {
                        self.live_after = Some(now + done.cooldown);
                    }
                    if let Some(meta_err) = done.meta_publish_error.take() {
                        let (attempt, backoff) = queue.schedule_meta_retry(now);
                        status(json!({
                            "event": "content_meta_retry_scheduled",
                            "attempt": attempt,
                            "backoff_ms": backoff.as_millis() as u64,
                            "message": meta_err
                        }));
                    }
                    // 旧目录一次只删除有限条，续批不能排到数千个补扫文件后面。
                    if !done.removal_continuations.is_empty() {
                        queue.enqueue(dir, settings, &done.removal_continuations, now);
                        queue.prioritize_notices(&done.removal_continuations);
                    }
                    queue.enqueue(dir, settings, &done.related, now);
                    if done.reconcile_related {
                        // 短窗口内合并连续大目录变动，但绝不静默丢弃：冷却期内排期在窗口结束后立即补扫。
                        let cooldown_until = self
                            .last_dir_reconcile
                            .map(|last| last + Duration::from_secs(5));
                        if let Some(due) = cooldown_until.filter(|due| *due > now) {
                            queue.requeue_overflow("content_directory_changed", due);
                        } else {
                            self.last_dir_reconcile = Some(now);
                            queue.mark_overflowed("content_directory_changed", now);
                        }
                    }
                    if self.name.is_some() {
                        let mut saved = self.confirmed.lock().unwrap_or_else(|p| p.into_inner());
                        for (path, reply) in &done.replies {
                            if matches!(reply, SinglePathSyncResult::Synced { .. }) {
                                if saved.len() >= 128 {
                                    saved.pop_front();
                                }
                                saved.push_back(path.clone());
                            }
                        }
                    }
                    for event in done.events {
                        status(event);
                    }
                    let live_ctx = ContentBatchContext {
                        power_policy: done.policy,
                        ..ctx
                    };
                    process_ready_content_batch(
                        &live_ctx,
                        done.batch,
                        queue,
                        status,
                        |p, _| {
                            done.replies
                                .remove(p)
                                .unwrap_or(SinglePathSyncResult::Skipped)
                        },
                        |_, _, _, _| unreachable!(),
                    );
                }
                Err(error) => {
                    queue.mark_overflowed("live_error", now);
                    status(json!({"event":"content_sync_error","message":error.to_string()}));
                }
            }
        }
        if self.name.is_some()
            && self
                .last_progress
                .is_none_or(|last| last.elapsed() >= Duration::from_secs(4))
        {
            self.last_progress = Some(now);
            status(
                json!({"event":"name_progress","visited":self.progress.load(Ordering::Relaxed),"queued_changes":self.dirty.len()}),
            );
        }

        if self.force_followup && self.name.is_none() {
            self.force_followup = false;
            *urgent = true;
            *reconcile_at = self
                .last_expensive_scan
                .map_or(now, |at| now.max(at + Duration::from_secs(30)));
        }
        // 单根身份待确认不应阻断其余健康根的名称增量与校准。
        let can_scan_name = !settings.roots.is_empty()
            && settings.roots.iter().any(|s| {
                !blocked
                    .iter()
                    .any(|root| same_local_path(Path::new(&s.path), root))
            });
        let name_due = self.name.is_none() && can_scan_name && now >= *reconcile_at;
        let can_sync =
            settings.content_enabled && !online.is_empty() && policy.allows_light_content_sync();
        if self.model_health.is_none()
            || self
                .last_health_probe
                .is_some_and(|t| now.saturating_duration_since(t) >= Duration::from_secs(60))
        {
            let (health, reason) =
                xs_content::probe_model_health(settings.ocr_enabled, settings.semantic_enabled);
            self.model_health = Some(health);
            self.model_degraded_reason = reason;
            self.last_health_probe = Some(now);
        }
        if can_sync && self.sweep.is_none() {
            // 同范围到期时共用一次枚举，避免两条链路因完成时间差重复遍历。
            if name_due
                && settings.roots == settings.content_roots
                && !queue.overflowed
                && blocked.is_empty()
                && queue
                    .last_content_reconcile_at
                    .is_none_or(|last| now.saturating_duration_since(last) >= RECONCILE / 2)
            {
                queue.mark_overflowed("periodic_reconcile", now);
            }
            queue.schedule_periodic_content(now);
        }
        let mut feed = None;
        if can_sync
            && policy == PowerPolicy::Full
            && self.sweep.is_none()
            && self.content_scan.is_none()
            && self.live.is_none()
            && queue.overflowed
            && queue.overflow_retry_at.is_none_or(|at| now >= at)
            && (name_due
                || queue
                    .overflow_last_event
                    .is_none_or(|at| now.saturating_duration_since(at) >= FILE_QUIET_DEBOUNCE)
                || queue
                    .overflow_first_seen
                    .is_some_and(|at| now.saturating_duration_since(at) >= FILE_MAX_WAIT))
        {
            let reason = queue.overflow_reason.take().unwrap_or("periodic_reconcile");
            queue.overflowed = false;
            queue.overflow_first_seen = None;
            queue.overflow_last_event = None;
            queue.overflow_retry_at = None;
            self.sweep_reason = Some(reason);
            queue.sweep_running = true;
            self.history.begin_round();
            // 同范围复用名称枚举，独立范围也使用可断点的小批清单，避免持有整轮写锁。
            let share_name =
                name_due && settings.roots == settings.content_roots && blocked.is_empty();
            let root_identities: BTreeMap<String, FileIdentity> = watcher
                .root_identities()
                .into_iter()
                .map(|(root, id)| (root.to_string_lossy().into_owned(), id))
                .collect();
            let mut recovery = None;
            let reader = if let Some(token) = active.content_token.as_deref() {
                match feed::previous(dir) {
                    Ok(previous) => {
                        // 旧清单解析交给补扫线程，监听线程继续接收新增和改名事件。
                        let ready = feed::RecoveryGate::new();
                        recovery = Some(feed::RecoveryGateGuard::new(ready.clone()));
                        let (mut writer, incoming) =
                            feed::Producer::start(dir, token, settings.ocr_enabled);
                        writer = writer
                            .with_last_synced_at(queue.last_catchup_unix)
                            .with_recovery_gate(ready.clone());
                        let pending = self.history.clone();
                        writer.pending = pending.clone();
                        let recovery_only =
                            !name_due && matches!(reason, "history_pending" | "live_overflow");
                        if share_name {
                            feed = Some(writer);
                        } else {
                            let dir = dir.to_owned();
                            let settings = settings.clone();
                            let online = online.clone();
                            let offline = offline.clone();
                            self.content_scan = Some(Task::start(move |stop| {
                                writer.set_stop(stop.clone());
                                if recovery_only && ready.wait(Some(stop)) == Some(true) {
                                    writer.finish(true);
                                    return Ok(());
                                }
                                scan_content_feed(writer, &dir, settings, &online, &offline, stop)
                            }));
                        }
                        Some(feed::Reader {
                            io_budget: Arc::clone(&self.io_budget),
                            pending,
                            incoming,
                            previous,
                            scope: token.to_owned(),
                            gate: Arc::clone(&self.gate),
                            live_waiting: Arc::clone(&self.live_waiting),
                            recovery_only,
                            root_identities,
                            prepared: None,
                        })
                    }
                    Err(_) => {
                        self.history.discovery_failed();
                        None
                    }
                }
            } else {
                None
            };
            self.shared = reader.is_some();
            let gate = Arc::clone(&self.gate);
            let live_waiting_sweep = Arc::clone(&self.live_waiting);
            let dir = dir.to_owned();
            let online = online.clone();
            let offline = offline.clone();
            status(json!({"event":"content_scan_started","shared":feed.is_some(),"reason":reason}));
            self.sweep = Some(Task::start(move |stop| {
                let mut reader = reader;
                if let (Some(reader), Some(ready)) = (reader.as_mut(), recovery) {
                    let prepared = feed::prepare_recovery(
                        &reader.pending,
                        &dir,
                        &reader.previous,
                        &reader.scope,
                        stop,
                    );
                    reader.recovery_only &= prepared.has_pending_batches();
                    ready.notify(prepared.has_pending_batches());
                    reader.prepared = Some(prepared);
                    reader.warm_missing_office(&dir, &online, &offline, stop)?;
                }
                if xs_content::archive_member_metadata_needs_backfill(&dir)? {
                    let mut last_id = 0_i64;
                    while !stop.load(Ordering::Acquire) {
                        if live_waiting_sweep.load(Ordering::Acquire) {
                            thread::sleep(Duration::from_millis(25));
                            continue;
                        }
                        let (_, has_more) = {
                            let _guard = gate.lock().unwrap_or_else(|p| p.into_inner());
                            xs_content::backfill_archive_member_metadata_step(
                                &dir,
                                &mut last_id,
                                stop,
                            )?
                        };
                        if !has_more {
                            break;
                        }
                    }
                }
                if let Some(reader) = reader {
                    match reader.consume(&dir, &online, &offline, stop) {
                        Err(err) if is_scope_mismatch_error(&err) => {}
                        other => return other,
                    }
                }
                let _guard = gate.lock().unwrap_or_else(|p| p.into_inner());
                let report = reconcile_content_resilient(&dir, &online, &offline, stop)?;
                Ok(feed::SweepReport {
                    report,
                    power_deferred: false,
                    model_health: None,
                })
            }));
        }
        if name_due {
            self.name_scanning = true;
            *urgent = false;
            *reconcile_at = now + RECONCILE;
            {
                let mut early = self.early.lock().unwrap_or_else(|p| p.into_inner());
                *early = std::mem::take(&mut self.dirty);
            }
            self.dirty_at = None;
            self.pending_expansions.clear();
            self.progress.store(0, Ordering::Relaxed);
            let progress = Arc::clone(&self.progress);
            let early = Arc::clone(&self.early);
            let confirmed = Arc::clone(&self.confirmed);
            #[cfg(windows)]
            let recent_body = Arc::clone(&self.recent_body);
            let with_body = settings.content_enabled;
            let dir = dir.to_owned();
            let token = active.token.clone();
            self.name = Some(Task::start(move |stop| {
                if let Some(writer) = feed.as_mut() {
                    writer.set_stop(stop.clone());
                }
                // 目录首次校准不应让早已存在的桌面文件等到整盘扫描结束。
                #[cfg(windows)]
                let priority = {
                    let mut recent = Vec::new();
                    let paths = operations::refresh_priority_with_recent(
                        &dir,
                        &token,
                        stop,
                        feed.is_some().then_some(&mut recent),
                    )
                    .map(|(_, paths)| paths)
                    .unwrap_or_default();
                    // 全部有限候选交回实时队列，不再固定截取开头六项。先处理普通材料，
                    // 跳过最近已经写入的路径，原有持久补扫仍独立核验这些文件的修订。
                    let known: BTreeSet<_> = if recent.is_empty() {
                        BTreeSet::new()
                    } else {
                        xs_content::recent_name_hints(&dir)
                            .unwrap_or_default()
                            .into_iter()
                            .collect()
                    };
                    let mut hints: Vec<_> = recent
                        .into_iter()
                        .filter(|p| {
                            !known.contains(p)
                                && xs_content::supports_extension(
                                    p.extension().and_then(|e| e.to_str()).unwrap_or(""),
                                    false,
                                )
                        })
                        .collect();
                    hints.sort_by_key(|p| is_churning_format(p));
                    hints.reverse();
                    *recent_body.lock().unwrap_or_else(|p| p.into_inner()) = hints;
                    paths
                };
                #[cfg(not(windows))]
                let priority = Vec::new();
                if let Some(writer) = feed.as_mut() {
                    writer.start_priority(priority);
                }
                let mut pacer = ScanPacer(Instant::now(), 0);
                let mut recent =
                    with_body.then(|| xs_content::recent_name_hints(&dir).unwrap_or_default());
                let mut next_check = Instant::now() + Duration::from_secs(10);
                let sender = feed.as_ref().map(|w| w.tx.clone());
                let mut next_live = Instant::now();
                let result = operations::rebuild_with_live(
                    &dir,
                    &token,
                    stop,
                    |p| {
                        progress.store(p.visited, Ordering::Relaxed);
                        pacer.tick(p.visited, stop);
                    },
                    |entries| {
                        if let Some(writer) = feed.as_mut() {
                            writer.push(entries)?;
                        }
                        Ok(())
                    },
                    |paths| {
                        if let Some(sender) = &sender {
                            let _ = sender.send(feed::Notice::History(paths));
                        }
                    },
                    || {
                        if let Some(hints) = recent.take() {
                            return hints;
                        }
                        if Instant::now() < next_check {
                            return Vec::new();
                        }
                        next_check = Instant::now() + Duration::from_secs(20);
                        let mut names: Vec<_> = confirmed
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .drain(..)
                            .rev()
                            .collect();
                        if with_body {
                            names.extend(
                                xs_content::recent_name_hints(&dir)
                                    .unwrap_or_default()
                                    .into_iter()
                                    .take(128),
                            );
                        }
                        names
                    },
                    |all| {
                        if !all && !stop.load(Ordering::Acquire) && Instant::now() < next_live {
                            return Vec::new();
                        }
                        next_live = Instant::now() + Duration::from_secs(2);
                        let mut hot = early.lock().unwrap_or_else(|p| p.into_inner());
                        // 退出时不遗漏还没有提交的真实事件；正常扫描中限制每次事务大小。
                        let count = if all || stop.load(Ordering::Acquire) {
                            hot.len()
                        } else {
                            128
                        };
                        hot.take(count)
                    },
                );
                if let Some(writer) = feed {
                    writer.finish(result.as_ref().is_ok_and(|r| r.outcome.report.complete));
                }
                Ok(NameResult::Sweep(Box::new(result?)))
            }));
        } else if self.name.is_none()
            && can_scan_name
            && (!self.pending_expansions.is_empty()
                || self
                    .dirty_at
                    .is_some_and(|t| t.elapsed() >= FILE_QUIET_DEBOUNCE))
        {
            let paths = self.dirty.take(256);
            self.missing_hint_batch = paths
                .iter()
                .filter(|p| self.missing_hints.contains(*p))
                .cloned()
                .collect();
            if self.dirty.is_empty() {
                self.dirty_at = None;
            }
            let continuations = std::mem::take(&mut self.pending_expansions);
            let dir = dir.to_owned();
            let settings = settings.clone();
            let token = active.token.clone();
            self.name = Some(Task::start(move |stop| {
                incremental(&dir, &settings, &token, &paths, &continuations, stop)
                    .map(NameResult::Increment)
            }));
        }
        if !can_sync
            || self.live.is_some()
            || self.live_after.is_some_and(|at| now < at)
            || (self.sweep.is_some() && !self.shared)
        {
            return;
        }
        // 溢出标志归全量任务负责，新到的路径不得被正在运行的补扫吞掉。
        let overflow = std::mem::take(&mut queue.overflowed);
        let allow_heavy = self.heavy_live_after.is_none_or(|at| now >= at);
        // 恢复任务累计等待三批实时事务后必须得到一个时隙。先判断恢复项，
        // 防止 take_ready_filtered 提前消费实时路径并使恢复队列始终饥饿。
        let restored = if queue.background_after.is_some_and(|at| now < at) {
            None
        } else {
            self.restored_batch(queue)
        };
        let ready = restored.or_else(|| {
            queue.take_ready_filtered(now, FILE_QUIET_DEBOUNCE, FILE_MAX_WAIT, allow_heavy)
        });
        queue.overflowed = overflow;
        if let Some(batch) = ready {
            self.live_count = batch.items.len();
            self.in_flight = batch.items.iter().map(|i| i.path.clone()).collect();
            let dir = dir.to_owned();
            let gate = Arc::clone(&self.gate);
            let settings = settings.clone();
            let online = online
                .into_iter()
                .filter_map(|root| watcher.root_identity(&root).map(|id| (root, id)))
                .collect::<Vec<_>>();
            self.live_waiting.store(true, Ordering::Release);
            self.live = Some(Task::start(move |stop| {
                run_live(
                    &dir, batch, policy, &settings, &online, &offline, stop, &gate,
                )
            }));
        } else if self.sweep.is_none()
            && self.upgrade.is_none()
            && policy != PowerPolicy::Deferred
            && self.next_upgrade.is_none_or(|due| now >= due)
        {
            // 按电源策略与模型健康状态动态调度待 OCR 与旧版工作簿增量升级。
            let (ocr_limit, workbook_limit, interval, (health, reason)) =
                feed::adaptive_upgrade_plan(
                    policy,
                    settings.ocr_enabled,
                    settings.semantic_enabled,
                );
            self.model_health = Some(health);
            self.model_degraded_reason = reason;
            self.last_health_probe = Some(now);
            self.next_upgrade = Some(now + interval);
            if ocr_limit > 0 || workbook_limit > 0 {
                let dir = dir.to_owned();
                self.upgrade = Some(Task::start(move |stop| {
                    let mut paths = if workbook_limit > 0 {
                        xs_content::workbook_upgrade_paths(&dir, workbook_limit)?
                    } else {
                        Vec::new()
                    };
                    if ocr_limit > 0 && !stop.load(Ordering::Acquire) {
                        paths.extend(xs_content::ocr_upgrade_paths(&dir, ocr_limit)?);
                    }
                    Ok(paths)
                }));
            }
        }
    }
}
