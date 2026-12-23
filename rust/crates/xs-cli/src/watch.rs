mod feed;
mod jobs;
use anyhow::Result;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use xs_core::operations::{self, ReconcileOutcome};
use xs_platform::{
    open_local_read, write_watch_status_atomic, FileIdentity, FileRevision, PowerPolicy,
    PowerStatus, ScopeWatcher, Settings, WatchEvent, WatchIdentityChangedRoot, WatchNotice,
    WatchOfflineRoot, WatchScanStats, WatchStatusSnapshot, WatchedRootStatus,
    WATCH_STATUS_SCHEMA_VERSION,
};

const POLL: Duration = Duration::from_secs(1);
const MIN_POLL: Duration = Duration::from_millis(50);
const RETRY: Duration = Duration::from_secs(5);
// 已订阅变更的正常运行期减少周期全盘遍历，丢通知与卷恢复沿用独立的即时补扫。
const RECONCILE: Duration = Duration::from_secs(6 * 60 * 60);
/// 非故障/非事件丢弃触发的全根重扫冷却窗口：防止启动抖动或小批次更新在 15s 内反复全盘重扫。
const FULL_RECONCILE_COOLDOWN: Duration = Duration::from_secs(15);
/// 短时增量更新成功后若偶发需要校准，稍作合并等待以吞并连续抖动。
const INCREMENTAL_BURST_COALESCE: Duration = Duration::from_secs(3);
/// 单文件静默防抖时长：文件安静 400ms 即可出队同步，绝不被其他活跃写入文件饿死。
const FILE_QUIET_DEBOUNCE: Duration = Duration::from_millis(400);
/// 单文件最大等待时限：即使日志持续高频追加，距首次变更满 2.5s 也允许限频刷出。
const FILE_MAX_WAIT: Duration = Duration::from_millis(2_500);
/// 防抖队列默认单批最大唯一路径数；超出后置位 `overflowed` 并在排空时自动触发容错增量补扫。
const MAX_PENDING_CONTENT_PATHS: usize = 4096;
const MIN_MAX_PENDING_CONTENT_PATHS: usize = 16;
const MAX_MAX_PENDING_CONTENT_PATHS: usize = 8192;
const ENV_MAX_PENDING_CONTENT: &str = "XS_WATCH_MAX_PENDING_CONTENT";
/// 临时文件锁/占用退避序列（秒）：2、5、15、30s，最多重试 6 轮。
const RETRY_BACKOFF_SECS: [u64; 4] = [2, 5, 15, 30];
const MAX_TRANSIENT_RETRY_ATTEMPTS: u32 = 6;
/// `content.meta.json` 补发有界快速退避序列（毫秒）：500ms、1s、1.5s、2s，达上限后持续周期重试直至恢复，永不放弃。
const META_RETRY_BACKOFF_MS: [u64; 4] = [500, 1_000, 1_500, 2_000];
/// 后台正文全量/补扫连续出错时的指数退避序列（秒）：5s -> 15s -> 45s -> 120s -> 300s，成功后清零。
const RECONCILE_ERROR_BACKOFF_SECS: [u64; 5] = [5, 15, 45, 120, 300];
const STATUS_HEARTBEAT_SECS: u64 = 4;
const ROOT_IDENTITY_CHANGED_REASON: &str =
    "同路径目录或存储介质身份已变更，已暂停自动收录，需用户确认";

struct Authorization {
    settings: Settings,
    token: String,
    content_token: Option<String>,
    cancel: AtomicBool,
}

/// 退出监听线程时恢复 Windows 后台线程优先级，避免污染同进程后续工作。
struct EcoQosGuard(bool);

impl Drop for EcoQosGuard {
    fn drop(&mut self) {
        if self.0 {
            let _ = xs_platform::restore_background_thread_priority();
        }
    }
}

/// 正文单文件同步错误分类：区分可自愈的临时文件锁/占用与永久性失败。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ContentErrorKind {
    TransientLock,
    Permanent,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct WatchStatusFingerprint {
    state: String,
    paused: bool,
    pending_content: usize,
    history_pending_content: Option<usize>,
    history_processed_content: u64,
    history_round_processed: u64,
    history_cumulative_processed: u64,
    history_unique_pending: Option<usize>,
    history_unreadable_batches: usize,
    retrying_content: usize,
    failed_content: usize,
    meta_publish_pending: bool,
    model_health: Option<String>,
    model_degraded_reason: Option<String>,
    offline_roots: Vec<WatchOfflineRoot>,
    identity_changed_roots: Vec<WatchIdentityChangedRoot>,
    power_policy: String,
    power_defer_reason: Option<String>,
    last_content_generation: Option<u64>,
    last_content_synced_at: Option<u64>,
    last_scan_stats: Option<WatchScanStats>,
}

/// 去重写入，慢扫描期间也要维持独立心跳。
struct WatchStatusWriter {
    last_fingerprint: Option<WatchStatusFingerprint>,
    last_write_at: Option<Instant>,
}

impl WatchStatusWriter {
    fn new() -> Self {
        Self {
            last_fingerprint: None,
            last_write_at: None,
        }
    }

    fn write_if_changed(&mut self, dir: &Path, snapshot: &WatchStatusSnapshot) {
        let fp = WatchStatusFingerprint {
            state: snapshot.state.clone(),
            paused: snapshot.paused,
            pending_content: snapshot.pending_content,
            history_pending_content: snapshot.history_pending_content,
            history_processed_content: snapshot.history_processed_content,
            history_round_processed: snapshot.history_round_processed,
            history_cumulative_processed: snapshot.history_cumulative_processed,
            history_unique_pending: snapshot.history_unique_pending,
            history_unreadable_batches: snapshot.history_unreadable_batches,
            retrying_content: snapshot.retrying_content,
            failed_content: snapshot.failed_content,
            meta_publish_pending: snapshot.meta_publish_pending,
            model_health: snapshot.model_health.clone(),
            model_degraded_reason: snapshot.model_degraded_reason.clone(),
            offline_roots: snapshot.offline_roots.clone(),
            identity_changed_roots: snapshot.identity_changed_roots.clone(),
            power_policy: snapshot.power_policy.clone(),
            power_defer_reason: snapshot.power_defer_reason.clone(),
            last_content_generation: snapshot.last_content_generation,
            last_content_synced_at: snapshot.last_content_synced_at,
            last_scan_stats: snapshot.last_scan_stats.clone(),
        };
        let heartbeat_due = self
            .last_write_at
            .is_none_or(|t| t.elapsed() >= Duration::from_secs(STATUS_HEARTBEAT_SECS));
        if self.last_fingerprint.as_ref() == Some(&fp) && !heartbeat_due {
            return;
        }
        if self
            .last_write_at
            .is_some_and(|last| last.elapsed() < Duration::from_millis(750))
            && self.last_fingerprint.as_ref().is_some_and(|old| {
                old.state == fp.state
                    && old.paused == fp.paused
                    && old.offline_roots == fp.offline_roots
                    && old.identity_changed_roots == fp.identity_changed_roots
                    && old.power_policy == fp.power_policy
                    && old.meta_publish_pending == fp.meta_publish_pending
            })
        {
            // 进度/代次密集提交时合并为界面可见的最新快照；状态和卷身份变化仍立即通知。
            return;
        }
        if write_watch_status_atomic(dir, snapshot).is_ok() {
            self.last_fingerprint = Some(fp);
            self.last_write_at = Some(Instant::now());
        }
    }
}

fn power_policy_label(policy: PowerPolicy) -> &'static str {
    match policy {
        PowerPolicy::Full => "full",
        PowerPolicy::BatteryLight => "battery_light",
        PowerPolicy::Deferred => "deferred",
    }
}

fn offline_roots_from_statuses(statuses: &[WatchedRootStatus]) -> Vec<WatchOfflineRoot> {
    statuses
        .iter()
        .filter(|status| !status.online && !status.identity_changed)
        .map(|status| WatchOfflineRoot {
            path: status.path.to_string_lossy().into_owned(),
            label: None,
            last_online_unix: status.last_online_unix,
            reason: status.last_error.clone(),
        })
        .collect()
}

/// 将 `ScopeWatcher` 当前的 `identity_changed` 根同步到持久化追踪表，保留首次检测时间。
fn sync_identity_changed_roots(
    tracker: &mut BTreeMap<PathBuf, WatchIdentityChangedRoot>,
    statuses: &[WatchedRootStatus],
) -> Vec<WatchIdentityChangedRoot> {
    let active_changed: Vec<&PathBuf> = statuses
        .iter()
        .filter(|status| status.identity_changed)
        .map(|status| &status.path)
        .collect();
    tracker.retain(|path, _| {
        active_changed
            .iter()
            .any(|candidate| same_local_path(path, candidate))
    });
    let now = unix_now_secs();
    for path in active_changed {
        let already_present = tracker
            .keys()
            .any(|existing| same_local_path(existing, path));
        if !already_present {
            tracker.insert(
                path.clone(),
                WatchIdentityChangedRoot {
                    path: path.to_string_lossy().into_owned(),
                    detected_at: now,
                    reason: ROOT_IDENTITY_CHANGED_REASON.to_owned(),
                },
            );
        }
    }
    tracker.values().cloned().collect()
}

fn build_watch_status_snapshot(
    queue: &ContentSyncQueue,
    root_statuses: &[WatchedRootStatus],
    identity_changed_roots: &[WatchIdentityChangedRoot],
    power: PowerStatus,
    state_override: Option<&str>,
) -> WatchStatusSnapshot {
    let policy = power.policy();
    let offline_roots = offline_roots_from_statuses(root_statuses);
    let has_online_roots = root_statuses.iter().any(|status| status.online);
    let all_roots_offline =
        !root_statuses.is_empty() && !has_online_roots && identity_changed_roots.is_empty();
    let state = state_override
        .unwrap_or_else(|| {
            queue.state_label(
                policy,
                !offline_roots.is_empty(),
                all_roots_offline,
                !identity_changed_roots.is_empty(),
            )
        })
        .to_owned();
    WatchStatusSnapshot {
        schema_version: WATCH_STATUS_SCHEMA_VERSION,
        pid: std::process::id(),
        state,
        paused: false,
        updated_at: unix_now_secs(),
        pending_content: queue.pending_count(),
        history_pending_content: None,
        history_processed_content: 0,
        history_round_processed: 0,
        history_cumulative_processed: 0,
        history_unique_pending: None,
        history_unreadable_batches: 0,
        retrying_content: queue.retrying_count(),
        failed_content: queue.failed_count(),
        meta_publish_pending: queue.meta_publish_pending,
        model_health: None,
        model_degraded_reason: None,
        offline_roots,
        identity_changed_roots: identity_changed_roots.to_vec(),
        power_policy: power_policy_label(policy).to_owned(),
        power_defer_reason: power.defer_reason(),
        last_content_generation: queue.last_content_generation,
        last_content_synced_at: queue.last_catchup_unix,
        last_scan_stats: queue.last_scan_stats.clone(),
        oldest_live_pending_age_secs: queue
            .pending
            .values()
            .map(|p| p.first_seen.elapsed().as_secs())
            .max(),
        ..Default::default()
    }
}

/// 解析 `XS_WATCH_MAX_PENDING_CONTENT` 队列上限覆盖值（合法范围 `16..=8192`，非法时回退 4096）。
fn parse_max_pending_limit(raw: Option<&str>) -> usize {
    raw.and_then(|s| s.trim().parse::<usize>().ok())
        .filter(|limit| {
            (MIN_MAX_PENDING_CONTENT_PATHS..=MAX_MAX_PENDING_CONTENT_PATHS).contains(limit)
        })
        .unwrap_or(MAX_PENDING_CONTENT_PATHS)
}

fn configured_max_pending_limit() -> usize {
    let raw = std::env::var(ENV_MAX_PENDING_CONTENT).ok();
    parse_max_pending_limit(raw.as_deref())
}

fn retry_backoff_secs(attempt: u32) -> u64 {
    let idx = attempt
        .saturating_sub(1)
        .min((RETRY_BACKOFF_SECS.len() - 1) as u32) as usize;
    RETRY_BACKOFF_SECS[idx]
}

fn meta_retry_backoff(attempt: u32) -> Duration {
    let idx = attempt
        .saturating_sub(1)
        .min((META_RETRY_BACKOFF_MS.len() - 1) as u32) as usize;
    Duration::from_millis(META_RETRY_BACKOFF_MS[idx])
}

fn reconcile_error_backoff_secs(streak: u32) -> u64 {
    let idx = streak
        .saturating_sub(1)
        .min((RECONCILE_ERROR_BACKOFF_SECS.len() - 1) as u32) as usize;
    RECONCILE_ERROR_BACKOFF_SECS[idx]
}

/// 单个待同步文件路径的按文件防抖与退避重试状态。
#[derive(Clone, Debug, PartialEq, Eq)]
struct PendingPath {
    first_seen: Instant,
    last_event: Instant,
    attempts: u32,
    next_retry_at: Option<Instant>,
    // 系统直接通知或被分批接管的目录删除，优先于目录补扫发现的存量文件。
    direct: bool,
}

/// 从队列取出的单条就绪路径及其历史重试计数。
#[derive(Clone, Debug, PartialEq, Eq)]
struct ReadyPathItem {
    path: PathBuf,
    attempts: u32,
}

/// 防抖排空后的待同步正文批次。
#[derive(Debug, PartialEq, Eq)]
struct ReadyContentBatch {
    items: Vec<ReadyPathItem>,
    overflowed: bool,
    reason: Option<&'static str>,
}

impl ReadyContentBatch {
    #[cfg(test)]
    fn paths(&self) -> Vec<PathBuf> {
        self.items.iter().map(|item| item.path.clone()).collect()
    }
}

/// 按文件防抖、支持最大等待时限、有限退避重试与分层电源延后的正文同步队列。
struct ContentSyncQueue {
    pending: BTreeMap<PathBuf, PendingPath>,
    // 频繁被重写的日志与程序数据单独合并，不延后首次保存的普通文档。
    recent_writes: BTreeMap<PathBuf, Instant>,
    // 大量后台变更独立退让。新到的公文、文本、目录通知不受这段退让影响。
    background_after: Option<Instant>,
    /// 常规电池低并发模式下暂缓的重型文件（> 8 MiB / 归档 / OCR 图片），恢复交流后立即追赶。
    deferred_heavy: BTreeSet<PathBuf>,
    /// 永久失败或超过重试上限的文件清单，避免误报完全同步。
    permanent_failures: BTreeMap<PathBuf, String>,
    max_pending: usize,
    overflowed: bool,
    overflow_reason: Option<&'static str>,
    overflow_first_seen: Option<Instant>,
    overflow_last_event: Option<Instant>,
    overflow_retry_at: Option<Instant>,
    /// 外侧通知文件 `content.meta.json` 是否待独立补发（SQLite 已提交但元数据未对齐）。
    meta_publish_pending: bool,
    /// 下次自动尝试 `xs_content::ensure_meta_published` 的唤醒时刻。
    next_meta_retry_at: Option<Instant>,
    /// 元数据补发累计尝试次数（达退避上限后仍持续周期重试，永不放弃）。
    meta_retry_attempt: u32,
    last_catchup_unix: Option<u64>,
    last_content_generation: Option<u64>,
    last_scan_stats: Option<WatchScanStats>,
    last_content_reconcile_at: Option<Instant>,
    reconcile_error_streak: u32,
    sweep_running: bool,
    coverage_gap: bool,
}

impl Default for ContentSyncQueue {
    fn default() -> Self {
        Self::with_limit(MAX_PENDING_CONTENT_PATHS)
    }
}

impl ContentSyncQueue {
    fn from_env() -> Self {
        Self::with_limit(configured_max_pending_limit())
    }

    fn with_limit(max_pending: usize) -> Self {
        Self {
            pending: BTreeMap::new(),
            recent_writes: BTreeMap::new(),
            background_after: None,
            deferred_heavy: BTreeSet::new(),
            permanent_failures: BTreeMap::new(),
            max_pending: max_pending.max(1),
            overflowed: false,
            overflow_reason: None,
            overflow_first_seen: None,
            overflow_last_event: None,
            overflow_retry_at: None,
            meta_publish_pending: false,
            next_meta_retry_at: None,
            meta_retry_attempt: 0,
            last_catchup_unix: None,
            last_content_generation: None,
            last_scan_stats: None,
            last_content_reconcile_at: None,
            reconcile_error_streak: 0,
            sweep_running: false,
            coverage_gap: false,
        }
    }

    /// 过滤并按路径登记授权正文范围内的变更事件（自动排除数据目录自身）。
    /// - 正在退避重试中的文件若再次收到变更事件，立即清除退避计时以便安静 400ms 后快速重试；
    /// - 当待同步唯一路径数超出上限时置位 `overflowed = true`，返回 `(accepted, queue_overflow_triggered)`。
    fn enqueue(
        &mut self,
        dir: &Path,
        settings: &Settings,
        paths: &[PathBuf],
        now: Instant,
    ) -> (usize, bool) {
        let (accepted, triggered, _) = self.enqueue_with_overflow(dir, settings, paths, now);
        (accepted, triggered)
    }

    /// 登记变更事件并收集超出内存上限的溢出路径，供主循环溢写到 `pending-body-*.json`。
    fn enqueue_with_overflow(
        &mut self,
        dir: &Path,
        settings: &Settings,
        paths: &[PathBuf],
        now: Instant,
    ) -> (usize, bool, Vec<PathBuf>) {
        if !settings.content_enabled {
            return (0, false, Vec::new());
        }
        let mut accepted = 0;
        let mut queue_overflow_triggered = false;
        let mut overflow_paths = Vec::new();
        let Ok(accepts) = settings.content_filter() else {
            return (0, false, Vec::new());
        };
        for path in paths {
            if xs_platform::local_path_within(path, dir).unwrap_or(true) {
                continue;
            }
            if !accepts(path, false).unwrap_or(false) && !accepts(path, true).unwrap_or(false) {
                continue;
            }
            self.permanent_failures.remove(path);
            self.deferred_heavy.remove(path);
            if let Some(entry) = self.pending.get_mut(path) {
                entry.last_event = now;
                if entry.next_retry_at.is_some() {
                    // 退避中的锁定文件收到新保存/解锁事件时，立即重置退避计时提前重试。
                    entry.next_retry_at = None;
                    entry.first_seen = now;
                }
                accepted += 1;
            } else if self.pending.len() < self.max_pending {
                self.pending.insert(
                    path.clone(),
                    PendingPath {
                        first_seen: now,
                        last_event: now,
                        attempts: 0,
                        next_retry_at: None,
                        direct: false,
                    },
                );
                accepted += 1;
            } else {
                if self.overflow_reason != Some("queue_overflow") {
                    queue_overflow_triggered = true;
                }
                self.overflowed = true;
                self.overflow_reason = Some("queue_overflow");
                self.overflow_first_seen.get_or_insert(now);
                self.overflow_last_event = Some(now);
                overflow_paths.push(path.clone());
            }
        }
        (accepted, queue_overflow_triggered, overflow_paths)
    }

    fn prioritize_notices(&mut self, paths: &[PathBuf]) {
        for path in paths {
            if let Some(state) = self.pending.get_mut(path) {
                state.direct = true;
            }
        }
    }

    fn has_fresh_pending(&self) -> bool {
        self.pending
            .values()
            .any(|state| state.next_retry_at.is_none())
    }

    /// 收到队列溢出、监听丢事件、离线根恢复或周期校准信号时置位待补扫标记。
    fn mark_overflowed(&mut self, reason: &'static str, now: Instant) {
        self.overflowed = true;
        self.overflow_reason.get_or_insert(reason);
        self.overflow_first_seen.get_or_insert(now);
        self.overflow_last_event = Some(now);
    }

    /// 正文与名称扫描完成时刻不同。单独检查正文期限，防止名称先到期
    /// 几百毫秒就让正文错过本轮检查，再等一个完整周期。
    fn schedule_periodic_content(&mut self, now: Instant) {
        if !self.overflowed
            && self
                .last_content_reconcile_at
                .is_none_or(|last| now.saturating_duration_since(last) >= RECONCILE)
        {
            self.mark_overflowed("periodic_reconcile", now);
        }
    }

    /// 补扫失败或被中断时重新登记待补扫标记，并按退避时间延后重试。
    fn requeue_overflow(&mut self, reason: &'static str, retry_at: Instant) {
        self.overflowed = true;
        self.overflow_reason = Some(reason);
        self.overflow_retry_at = Some(retry_at);
        self.overflow_first_seen.get_or_insert(retry_at);
        self.overflow_last_event = Some(retry_at);
    }

    /// 将临时锁/占用文件登记到有限退避重试队列（`[2, 5, 15, 30]s`，最多 6 轮）。
    /// 返回 `Some((attempt, backoff_secs))` 表示已排期重试；返回 `None` 表示重试耗尽已转为永久失败。
    fn schedule_transient_retry(
        &mut self,
        path: PathBuf,
        prev_attempts: u32,
        error: String,
        now: Instant,
    ) -> Option<(u32, u64)> {
        let next_attempt = prev_attempts.saturating_add(1);
        if next_attempt > MAX_TRANSIENT_RETRY_ATTEMPTS {
            self.permanent_failures.insert(path, error);
            return None;
        }
        // 若上一批执行期间已有更新的实时写入事件入队（next_retry_at 为 None），
        // 绝不用旧失败的 2–30s 退避将其覆盖，保留快速重试窗口。
        if let Some(existing) = self.pending.get_mut(&path) {
            if existing.next_retry_at.is_none() {
                existing.attempts = existing.attempts.max(next_attempt);
                return Some((next_attempt, 0));
            }
        }
        let backoff_secs = retry_backoff_secs(next_attempt);
        let retry_at = now + Duration::from_secs(backoff_secs);
        self.pending.insert(
            path,
            PendingPath {
                first_seen: now,
                last_event: now,
                attempts: next_attempt,
                next_retry_at: Some(retry_at),
                direct: false,
            },
        );
        Some((next_attempt, backoff_secs))
    }

    fn record_permanent_failure(&mut self, path: PathBuf, error: String) {
        self.permanent_failures.insert(path, error);
    }

    fn record_success(&mut self, path: &Path) {
        self.permanent_failures.remove(path);
        self.deferred_heavy.remove(path);
    }

    fn defer_heavy_path(&mut self, path: PathBuf) {
        self.deferred_heavy.insert(path);
    }

    /// 交流供电恢复后，将此前延后的重型文件立即放回待同步队列。
    fn release_deferred_heavy(&mut self, now: Instant) -> usize {
        if self.deferred_heavy.is_empty() {
            return 0;
        }
        let ready_ts = now.checked_sub(FILE_QUIET_DEBOUNCE).unwrap_or(now);
        let deferred = std::mem::take(&mut self.deferred_heavy);
        let mut released = 0;
        for path in deferred {
            if self.pending.contains_key(&path) || self.pending.len() < self.max_pending {
                self.pending.entry(path).or_insert(PendingPath {
                    first_seen: ready_ts,
                    last_event: ready_ts,
                    attempts: 0,
                    next_retry_at: None,
                    direct: false,
                });
                released += 1;
            } else {
                self.mark_overflowed("power_resume", now);
            }
        }
        released
    }

    /// 某个收录根离线时，清理其挂起的单文件任务，避免离线期间反复重试报错；上线后由 `RootOnline` 自动对账。
    fn drop_paths_under_root(&mut self, root: &Path) {
        self.pending
            .retain(|p, _| !xs_platform::local_path_within(p, root).unwrap_or(false));
        self.deferred_heavy
            .retain(|p| !xs_platform::local_path_within(p, root).unwrap_or(false));
        self.permanent_failures
            .retain(|p, _| !xs_platform::local_path_within(p, root).unwrap_or(false));
    }

    /// 在全量/增量在线根补扫完成后，先清理本次已在线扫描的根内旧失败条目（仍失败的会按最新报告重新写入）。
    fn clear_failures_under_roots(&mut self, online_roots: &[PathBuf]) {
        if online_roots.is_empty() {
            return;
        }
        self.permanent_failures.retain(|p, _| {
            !online_roots
                .iter()
                .any(|root| xs_platform::local_path_within(p, root).unwrap_or(false))
        });
    }

    /// 仅取出已经到期（单文件安静 `>= quiet_debounce` 或距首次变更 `>= max_wait`，且不在退避期）的路径；
    /// 其余尚在高频写入或等待退避的文件继续留在队列中，互不阻塞。
    #[cfg_attr(not(test), allow(dead_code))]
    fn take_ready(
        &mut self,
        now: Instant,
        quiet_debounce: Duration,
        max_wait: Duration,
    ) -> Option<ReadyContentBatch> {
        self.take_ready_filtered(now, quiet_debounce, max_wait, true)
    }

    /// 按轻重车道隔离取出就绪路径：`allow_heavy=false` 时跳过归档/重型单文档，让普通小文档立即出队。
    fn take_ready_filtered(
        &mut self,
        now: Instant,
        quiet_debounce: Duration,
        max_wait: Duration,
        allow_heavy: bool,
    ) -> Option<ReadyContentBatch> {
        let mut ready_keys = Vec::new();
        self.recent_writes.retain(|_, until| *until > now);
        for (path, state) in &self.pending {
            if !allow_heavy && feed::single_document(path) {
                continue;
            }
            if self.background_after.is_some_and(|at| now < at) && background_content(path) {
                continue;
            }
            let is_ready = now >= content_due(path, state, quiet_debounce, max_wait);
            if is_ready && (state.next_retry_at.is_some() || !self.recent_writes.contains_key(path))
            {
                ready_keys.push((path, state.first_seen, state.direct));
            }
        }

        // 一次只下发一个事务。优先处理刚保存的文档，日志和程序缓存仍按到达
        // 时间逐批消化。积压时为普通路径保留四分之一的批次容量。
        if ready_keys.len() > jobs::LIVE_CHUNK || ready_keys.iter().any(|(p, _, _)| archive_path(p))
        {
            ready_keys.sort_by_cached_key(|&(path, since, direct)| {
                let ext = path
                    .extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or_default();
                let document = feed::office(path)
                    || archive_path(path)
                    || ["txt", "md", "csv", "eml"]
                        .iter()
                        .any(|kind| ext.eq_ignore_ascii_case(kind));
                (
                    !(direct && (document || path.extension().is_none())),
                    !document,
                    since,
                    archive_path(path),
                    is_churning_format(path),
                )
            });
            if ready_keys.len() > jobs::LIVE_CHUNK {
                let reserved = jobs::LIVE_CHUNK / 4;
                let head = jobs::LIVE_CHUNK - reserved;
                ready_keys[head..].select_nth_unstable_by_key(reserved, |(_, since, _)| *since);
                ready_keys.truncate(jobs::LIVE_CHUNK);
            }
            if let Some(at) = ready_keys.iter().position(|(p, _, _)| archive_path(p)) {
                ready_keys.truncate(at.max(1));
            }
        }
        // 大量待办时只复制本批路径，不为每轮筛选重复分配数千条路径。
        let keys: Vec<_> = ready_keys.into_iter().map(|(p, _, _)| p.clone()).collect();
        let mut items = Vec::with_capacity(keys.len());
        for key in keys {
            if let Some(state) = self.pending.remove(&key) {
                if self.recent_writes.len() < self.max_pending && is_churning_format(&key) {
                    self.recent_writes
                        .insert(key.clone(), now + Duration::from_secs(20));
                }
                items.push(ReadyPathItem {
                    path: key,
                    attempts: state.attempts,
                });
            }
        }

        let overflow_ready = self.overflowed
            && self.overflow_retry_at.is_none_or(|t| now >= t)
            && self.overflow_last_event.is_some_and(|last| {
                now >= last
                    && (now.saturating_duration_since(last) >= quiet_debounce
                        || self
                            .overflow_first_seen
                            .is_some_and(|first| now.saturating_duration_since(first) >= max_wait))
            });

        if items.is_empty() && !overflow_ready {
            return None;
        }

        let reason = if overflow_ready {
            self.overflowed = false;
            self.overflow_first_seen = None;
            self.overflow_last_event = None;
            self.overflow_retry_at = None;
            self.overflow_reason.take()
        } else {
            None
        };

        Some(ReadyContentBatch {
            items,
            overflowed: overflow_ready,
            reason,
        })
    }

    /// 计算下一次队列项或溢出补扫到期的最短等待时间，以便主循环及时唤醒而不空转。
    fn next_wake_in(
        &self,
        now: Instant,
        quiet_debounce: Duration,
        max_wait: Duration,
        include_overflow: bool,
    ) -> Option<Duration> {
        let mut earliest: Option<Instant> = None;
        let mut consider = |target: Instant| {
            earliest = Some(match earliest {
                Some(cur) => cur.min(target),
                None => target,
            });
        };

        for (path, state) in &self.pending {
            let due = match state.next_retry_at {
                Some(retry_at) => retry_at,
                None => content_due(path, state, quiet_debounce, max_wait).max(
                    self.recent_writes
                        .get(path)
                        .copied()
                        .unwrap_or(state.first_seen),
                ),
            };
            consider(match self.background_after {
                Some(at) if at > due && background_content(path) => at,
                _ => due,
            });
        }

        if include_overflow && self.overflowed {
            if let Some(retry_at) = self.overflow_retry_at {
                consider(retry_at);
            } else if let Some(last) = self.overflow_last_event {
                let quiet_due = last + quiet_debounce;
                let max_due = self
                    .overflow_first_seen
                    .map_or(quiet_due, |first| first + max_wait);
                consider(quiet_due.min(max_due));
            }
        }

        if self.meta_publish_pending {
            consider(self.next_meta_retry_at.unwrap_or(now));
        }

        earliest.map(|due| due.saturating_duration_since(now))
    }

    /// 标记启动即需尽快补发 `content.meta.json`。
    fn mark_meta_publish_immediate(&mut self, now: Instant) {
        self.meta_publish_pending = true;
        self.next_meta_retry_at = Some(now);
    }

    /// 按有界快速退避调度下一次 `content.meta.json` 补发尝试（永不放弃恢复）。
    fn schedule_meta_retry(&mut self, now: Instant) -> (u32, Duration) {
        self.meta_publish_pending = true;
        self.meta_retry_attempt = self.meta_retry_attempt.saturating_add(1);
        let backoff = meta_retry_backoff(self.meta_retry_attempt);
        self.next_meta_retry_at = Some(now + backoff);
        (self.meta_retry_attempt, backoff)
    }

    /// 补发并通过真实只读核验后清除待补发状态，并更新已核验代次与同步时间。
    fn clear_meta_publish_pending(&mut self, generation: Option<u64>, synced_at: Option<u64>) {
        self.meta_publish_pending = false;
        self.next_meta_retry_at = None;
        self.meta_retry_attempt = 0;
        if let Some(gen) = generation {
            self.last_content_generation = Some(gen);
        }
        if let Some(ts) = synced_at {
            self.last_catchup_unix = Some(ts);
        }
    }

    fn meta_retry_due(&self, now: Instant) -> bool {
        self.meta_publish_pending && self.next_meta_retry_at.is_none_or(|due| now >= due)
    }

    fn pending_count(&self) -> usize {
        self.pending
            .values()
            .filter(|state| state.next_retry_at.is_none())
            .count()
            + self.deferred_heavy.len()
    }

    fn retrying_count(&self) -> usize {
        self.pending
            .values()
            .filter(|state| state.next_retry_at.is_some())
            .count()
    }

    fn failed_count(&self) -> usize {
        self.permanent_failures.len()
    }

    fn is_fully_synced(&self, has_offline_roots: bool, has_identity_changed_roots: bool) -> bool {
        self.pending.is_empty()
            && self.deferred_heavy.is_empty()
            && self.permanent_failures.is_empty()
            && !self.overflowed
            && !self.sweep_running
            && !self.coverage_gap
            && !self.meta_publish_pending
            && !has_offline_roots
            && !has_identity_changed_roots
    }

    fn state_label(
        &self,
        power_policy: PowerPolicy,
        has_offline_roots: bool,
        all_roots_offline: bool,
        has_identity_changed_roots: bool,
    ) -> &'static str {
        if self.meta_publish_pending {
            "recovering_meta"
        } else if self.retrying_count() > 0 {
            "retrying"
        } else if (power_policy == PowerPolicy::Deferred
            && (!self.pending.is_empty() || self.overflowed))
            || !self.deferred_heavy.is_empty()
            || (power_policy == PowerPolicy::BatteryLight
                && self.overflowed
                && self.pending.is_empty())
        {
            "deferred"
        } else if !self.pending.is_empty() || self.overflowed || self.sweep_running {
            "syncing"
        } else if has_identity_changed_roots {
            "identity_confirm_required"
        } else if all_roots_offline {
            "offline"
        } else if has_offline_roots {
            "offline_partial"
        } else if !self.permanent_failures.is_empty() || self.coverage_gap {
            "partial"
        } else {
            "synced"
        }
    }

    fn record_catchup(&mut self, unix_secs: u64) {
        self.last_catchup_unix = Some(unix_secs);
    }

    fn clear(&mut self) {
        self.recent_writes.clear();
        self.background_after = None;
        self.pending.clear();
        self.deferred_heavy.clear();
        self.permanent_failures.clear();
        self.overflowed = false;
        self.overflow_reason = None;
        self.overflow_first_seen = None;
        self.overflow_last_event = None;
        self.overflow_retry_at = None;
        self.meta_publish_pending = false;
        self.next_meta_retry_at = None;
        self.meta_retry_attempt = 0;
        self.last_content_reconcile_at = None;
        self.reconcile_error_streak = 0;
        self.sweep_running = false;
        self.coverage_gap = false;
    }
}

// 频繁追加的日志若每几秒重建一次，会反复改写同一批全文索引页。
// 单次保存仍走快速路径。连续写入等安静后合并，最长两分钟处理一次。
fn content_due(path: &Path, state: &PendingPath, quiet: Duration, max_wait: Duration) -> Instant {
    if let Some(at) = state.next_retry_at {
        return at;
    }
    let appending = state.last_event > state.first_seen
        && path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("log") || e.eq_ignore_ascii_case("jsonl"));
    let (quiet, max_wait) = if appending {
        (Duration::from_secs(12), Duration::from_secs(120))
    } else {
        (quiet, max_wait)
    };
    (state.last_event + quiet).min(state.first_seen + max_wait)
}

fn background_content(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            !ext.is_empty()
                && !feed::office(path)
                && !["txt", "md", "markdown", "text", "csv", "eml", "rtf"]
                    .iter()
                    .any(|e| ext.eq_ignore_ascii_case(e))
        })
}

fn is_churning_format(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            ["log", "jsonl", "json", "ini", "xml"]
                .iter()
                .any(|s| ext.eq_ignore_ascii_case(s))
        })
}

fn classify_io_error(err: &std::io::Error) -> ContentErrorKind {
    // Windows OS error 32 (ERROR_SHARING_VIOLATION), 33 (ERROR_LOCK_VIOLATION), 5 (临时拒绝访问)
    if matches!(err.raw_os_error(), Some(32 | 33 | 5)) || err.kind() == ErrorKind::WouldBlock {
        return ContentErrorKind::TransientLock;
    }
    classify_content_error_message(&err.to_string())
}

fn classify_content_error_message(message: &str) -> ContentErrorKind {
    let lower = message.to_ascii_lowercase();
    if lower.contains("being used by another process")
        || lower.contains("sharing violation")
        || lower.contains("lock violation")
        || lower.contains("os error 32")
        || lower.contains("os error 33")
        || lower.contains("os error 5")
        || lower.contains("os error 13")
        || lower.contains("access is denied")
        || lower.contains("permission denied")
        || lower.contains("changed before commit")
        || lower.contains("locked")
        || lower.contains("busy")
        || message.contains("另一个程序正在使用")
        || message.contains("另一个程序已锁定")
        || message.contains("另一个正文索引写入任务正在运行")
        || message.contains("另一个正文重建任务正在运行")
        || message.contains("拒绝访问")
        || message.contains("锁定")
        || message.contains("占用")
        || message.contains("正在写入")
        || message.contains("读取期间发生变化")
        || message.contains("抽取期间发生变化")
        || message.contains("文件在提取过程中发生变化")
        || message.contains("正文提交前文件已更改或无法读取")
        || message.contains("期间文件已替换或更改")
        || message.contains("复用正文索引期间文件已变更")
    {
        ContentErrorKind::TransientLock
    } else {
        ContentErrorKind::Permanent
    }
}

fn classify_content_error(error: &anyhow::Error) -> ContentErrorKind {
    for cause in error.chain() {
        if let Some(io_err) = cause.downcast_ref::<std::io::Error>() {
            if classify_io_error(io_err) == ContentErrorKind::TransientLock {
                return ContentErrorKind::TransientLock;
            }
        }
        if let Some(xs_platform::PlatformError::Io { source, .. }) =
            cause.downcast_ref::<xs_platform::PlatformError>()
        {
            if classify_io_error(source) == ContentErrorKind::TransientLock {
                return ContentErrorKind::TransientLock;
            }
        }
    }
    classify_content_error_message(&format!("{error:#}"))
}

fn is_scope_mismatch_error(error: &anyhow::Error) -> bool {
    let text = format!("{error:#}");
    text.contains("请先执行完整重建")
        || text.contains("正文授权设置已更改")
        || text.contains("正文范围或抽取策略已更改")
        || text.contains("正文范围或代次已变更")
}

/// 识别构建产物、Office 临时锁、浏览器下载中间文件与数据库日志等纯临时瞬态文件名。
/// 这些文件在消失（NotFound）时绝不会是已索引目录，提前过滤可避免删除风暴冲击正文队列。
fn is_ephemeral_temp_path(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    if lower.starts_with("~$")
        || lower.ends_with('~')
        || lower.ends_with("-wal")
        || lower.ends_with("-shm")
        || lower.ends_with("-journal")
    {
        return true;
    }
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "tmp"
            | "temp"
            | "part"
            | "crdownload"
            | "lock"
            | "lck"
            | "bak"
            | "swp"
            | "swo"
            | "o"
            | "obj"
            | "d"
            | "rmeta"
            | "rlib"
            | "pdb"
            | "ilk"
            | "log-journal"
    )
}

fn content_notice_candidate(path: &Path, ocr: bool) -> bool {
    if is_ephemeral_temp_path(path) {
        return false;
    }
    // 只为办公格式安排正文更新，图片随 OCR 开关联动。
    if xs_content::supports_extension(
        path.extension()
            .and_then(|ext| ext.to_str())
            .unwrap_or_default(),
        ocr,
    ) {
        return true;
    }
    // 不支持的在盘普通文件无需在实时热路径触碰 SQLite（由后台补扫按需记账）。缺失路径保留常规目录。
    match fs::symlink_metadata(path) {
        Ok(meta) => meta.is_dir() || meta.file_type().is_symlink(),
        Err(err) => err.kind() == ErrorKind::NotFound,
    }
}

/// 判断文件在常规电池低并发模式（`PowerPolicy::BatteryLight`）下是否属于重负载任务：
/// 大于 8 MiB、归档容器或开启 OCR 时的图片文件留待恢复交流电后处理，常规小/中文档继续低并发同步。
fn archive_path(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
        matches!(
            e.to_ascii_lowercase().as_str(),
            "zip" | "7z" | "rar" | "tar" | "gz" | "tgz" | "bz2" | "xz" | "zst" | "iso" | "cab"
        )
    })
}

fn is_heavy_content_path(path: &Path, ocr_enabled: bool) -> bool {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if archive_path(path) {
        return true;
    }
    if ocr_enabled
        && matches!(
            ext.as_str(),
            "png" | "jpg" | "jpeg" | "bmp" | "tif" | "tiff" | "webp" | "gif"
        )
    {
        return true;
    }
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => meta.len() > xs_platform::LIGHT_SYNC_MAX_BYTES,
        _ => false,
    }
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 基于 `xs_platform::local_path_within` 的双向等价路径比对（兼容 Windows 大小写折叠与路径归一化）。
fn same_local_path(a: &Path, b: &Path) -> bool {
    xs_platform::local_path_within(a, b).unwrap_or(false)
        && xs_platform::local_path_within(b, a).unwrap_or(false)
}

/// 在身份映射表中按平台等价路径语义查找已持久化的 `FileIdentity`。
fn lookup_identity_in_map(
    map: &BTreeMap<String, FileIdentity>,
    path: &Path,
) -> Option<FileIdentity> {
    map.iter()
        .find_map(|(raw, identity)| same_local_path(Path::new(raw), path).then_some(*identity))
}

/// 启动建立初始基线时，将尚未写入 `Settings.root_identities` 的在线根真实身份回写落盘。
/// 绝不覆盖已有身份基线！
fn persist_initial_root_identities(
    dir: &Path,
    watcher: &ScopeWatcher,
) -> Result<BTreeMap<String, FileIdentity>> {
    let mut settings = operations::load_settings(dir)?;
    let online_roots = watcher.online_roots();
    let mut changed = false;
    for (root, identity) in watcher.root_identities() {
        let is_online = online_roots
            .iter()
            .any(|candidate| same_local_path(candidate, &root));
        if !is_online {
            continue;
        }
        if settings.root_identity(&root).is_none() {
            settings.set_root_identity(&root, identity)?;
            changed = true;
        }
    }
    if changed {
        operations::save_settings(dir, &settings)?;
    }
    Ok(settings.root_identities)
}

/// 检查当前文件名授权根中是否存在处于身份变更待确认拦截态的目录。
fn has_identity_changed_name_root(
    settings: &Settings,
    identity_changed_roots: &[WatchIdentityChangedRoot],
) -> bool {
    if settings.roots.is_empty() || identity_changed_roots.is_empty() {
        return false;
    }
    settings.roots.iter().any(|scope| {
        let scope_path = Path::new(&scope.path);
        identity_changed_roots
            .iter()
            .any(|changed| same_local_path(scope_path, Path::new(&changed.path)))
    })
}

/// 为非故障/非事件丢弃触发的全根名称重扫计算带冷却窗口的下次执行时间，
/// 避免启动首次 `reconcile` 刚完成或短时增量成功后因初始文件系统抖动在 15 秒内反复全盘重扫。
fn compute_non_urgent_reconcile_at(
    now: Instant,
    last_name_reconcile_ok: Option<Instant>,
    last_name_incremental_ok: Option<Instant>,
    current_reconcile_at: Instant,
) -> Instant {
    if let Some(last_ok) = last_name_reconcile_ok {
        let cooldown_until = last_ok + FULL_RECONCILE_COOLDOWN;
        if now < cooldown_until {
            return cooldown_until.min(current_reconcile_at);
        }
    }
    if let Some(last_inc) = last_name_incremental_ok {
        if now.saturating_duration_since(last_inc) < INCREMENTAL_BURST_COALESCE {
            return (now + INCREMENTAL_BURST_COALESCE).min(current_reconcile_at);
        }
    }
    now
}

/// 过滤掉位于离线根或身份待确认根下的路径，确保未确认替代目录的任何变更绝不被摄入。
fn filter_excluded_roots(paths: &[PathBuf], blocked_roots: &[PathBuf]) -> Vec<PathBuf> {
    if blocked_roots.is_empty() {
        return paths.to_vec();
    }
    paths
        .iter()
        .filter(|path| {
            !blocked_roots
                .iter()
                .any(|root| xs_platform::local_path_within(path, root).unwrap_or(false))
        })
        .cloned()
        .collect()
}

/// 仅提取属于文件名授权范围（`settings.roots`）且不在数据目录内的变更路径，
/// 确保独立正文根（`content_roots`）的实时监听绝不会污染文件名索引。
fn filter_name_scope_paths(dir: &Path, settings: &Settings, paths: &[PathBuf]) -> Vec<PathBuf> {
    if settings.roots.is_empty() {
        return Vec::new();
    }
    let Ok(accepts) = settings.name_filter() else {
        return Vec::new();
    };
    paths
        .iter()
        .filter(|path| {
            !xs_platform::local_path_within(path, dir).unwrap_or(true)
                && accepts(path, true).unwrap_or(false)
        })
        .cloned()
        .collect()
}

enum SettingsUpdate {
    Authorized(Arc<Authorization>),
    /// 仅 `root_identities` 发生变化（授权范围令牌未变），无需重建或中断在线监听句柄。
    RootIdentitiesUpdated(BTreeMap<String, FileIdentity>),
    Revoked(String),
}

#[derive(PartialEq, Eq)]
enum SettingsRevision {
    Readable(FileRevision),
    Unavailable(String),
}

// Windows 原子替换已完成但写句柄尚未释放时，严格打开可能短暂返回共享冲突。
// 只在设置观察线程重试这两种错误，仍坚持验证本地路径，不放宽共享模式。
fn settings_handle(path: &Path) -> xs_platform::Result<fs::File> {
    #[cfg(windows)]
    for delay in [2, 4, 8, 16] {
        match open_local_read(path) {
            Err(xs_platform::PlatformError::Io { source, .. })
                if matches!(source.raw_os_error(), Some(32 | 33)) =>
            {
                thread::sleep(Duration::from_millis(delay));
            }
            other => return other,
        }
    }
    open_local_read(path)
}

fn file_revision(path: &Path) -> xs_platform::Result<FileRevision> {
    FileRevision::from_file(&settings_handle(path)?)
}

fn read_settings_revision(
    path: &Path,
    last: &mut Option<SettingsRevision>,
) -> Option<Result<Settings>> {
    read_settings_once(path, last, true)
}

fn read_settings_once(
    path: &Path,
    last: &mut Option<SettingsRevision>,
    retry_replacement: bool,
) -> Option<Result<Settings>> {
    let mut opened = settings_handle(path)
        .and_then(|file| FileRevision::from_file(&file).map(|revision| (file, revision)));
    let observed = match &opened {
        Ok((_, revision)) => SettingsRevision::Readable(*revision),
        Err(error) => SettingsRevision::Unavailable(error.to_string()),
    };
    if last.as_ref() == Some(&observed) {
        return None;
    }
    let result = match &mut opened {
        Ok((file, revision)) => {
            let loaded = Settings::load_open_file(file);
            let stable_handle = FileRevision::from_file(file).ok() == Some(*revision);
            let actual = file_revision(path).ok();
            if !stable_handle || actual != Some(*revision) {
                *last = None;
                // 只有旧句柄内容有效且稳定、路径明确被原子换成另一个文件时，立刻重开一次。
                // 无效、缺失、拒读或连续替换均沿用撤权路径，不接受旧句柄的结果。
                if retry_replacement
                    && stable_handle
                    && loaded.is_ok()
                    && actual.is_some_and(|r| r.identity != revision.identity)
                {
                    return read_settings_once(path, last, false);
                }
                return Some(Err(anyhow::anyhow!("设置在读取期间发生变化")));
            }
            loaded.map_err(Into::into)
        }
        Err(error) => Err(anyhow::anyhow!("{error}")),
    };
    *last = Some(observed);
    Some(result)
}

// 独立于索引扫描接收设置通知，撤权时可取消仍在执行的旧范围操作。
fn observe_settings(
    path: &Path,
    shutdown: &AtomicBool,
    stopped: &AtomicBool,
    pending: &Mutex<Option<SettingsUpdate>>,
) {
    let mut active: Option<Arc<Authorization>> = None;
    let mut active_identities: BTreeMap<String, FileIdentity> = BTreeMap::new();
    // 同一撤权期内只发一次失效通知。原子保存可能先触发旧句柄变动，再触发新文件通知。
    let mut revoked = false;
    let mut last = None;
    let mut watcher = None;
    let mut check_at = Instant::now();
    let mut subscribe_at = check_at;
    while !shutdown.load(Ordering::Acquire) && !stopped.load(Ordering::Acquire) {
        if Instant::now() >= check_at {
            if watcher.is_none() && Instant::now() >= subscribe_at {
                watcher = ScopeWatcher::for_file(path).ok();
                subscribe_at = Instant::now() + RETRY;
            }
            if let Some(result) = read_settings_revision(path, &mut last) {
                let result = result.and_then(|settings| {
                    let token = settings.scope_token()?;
                    let content_token = if settings.content_enabled {
                        Some(settings.content_scope_token()?)
                    } else {
                        None
                    };
                    Ok((token, content_token, settings))
                });
                match result {
                    Ok((token, content_token, settings))
                        if active.as_ref().is_some_and(|old| {
                            old.token == token && old.content_token == content_token
                        }) =>
                    {
                        if active_identities != settings.root_identities {
                            active_identities = settings.root_identities.clone();
                            let mut slot = pending.lock().unwrap();
                            if matches!(*slot, Some(SettingsUpdate::Authorized(_))) {
                                // 前一条 Authorized 尚未被消费，用含最新身份基线的 Authorized 替换，避免丢失授权切换。
                                if let Some(old) = active.take() {
                                    old.cancel.store(true, Ordering::Release);
                                }
                                let next = Arc::new(Authorization {
                                    settings,
                                    token,
                                    content_token,
                                    cancel: AtomicBool::new(false),
                                });
                                active = Some(Arc::clone(&next));
                                *slot = Some(SettingsUpdate::Authorized(next));
                            } else {
                                *slot = Some(SettingsUpdate::RootIdentitiesUpdated(
                                    settings.root_identities,
                                ));
                            }
                        }
                    }
                    Ok((token, content_token, settings)) => {
                        revoked = false;
                        active_identities = settings.root_identities.clone();
                        if let Some(old) = active.take() {
                            old.cancel.store(true, Ordering::Release);
                        }
                        let next = Arc::new(Authorization {
                            settings,
                            token,
                            content_token,
                            cancel: AtomicBool::new(false),
                        });
                        active = Some(Arc::clone(&next));
                        *pending.lock().unwrap() = Some(SettingsUpdate::Authorized(next));
                    }
                    Err(error) => {
                        active_identities.clear();
                        if let Some(old) = active.take() {
                            old.cancel.store(true, Ordering::Release);
                        }
                        if !revoked {
                            *pending.lock().unwrap() =
                                Some(SettingsUpdate::Revoked(error.to_string()));
                            revoked = true;
                        }
                    }
                }
            }
            check_at = Instant::now()
                + if last.is_none() || revoked {
                    POLL
                } else {
                    RETRY
                };
        }
        if let Some(notifications) = &mut watcher {
            match notifications.poll(POLL) {
                Ok(WatchEvent::Idle) => (),
                Ok(WatchEvent::Changed) => check_at = Instant::now(),
                _ => {
                    // 丢失通知时先核对一次，下一次低频检查再尝试订阅。
                    watcher = None;
                    active_identities.clear();
                    if let Some(old) = active.take() {
                        old.cancel.store(true, Ordering::Release);
                    }
                    if !revoked {
                        *pending.lock().unwrap() = Some(SettingsUpdate::Revoked(
                            "设置监听已断开，等待重新核对".into(),
                        ));
                        revoked = true;
                    }
                    last = None;
                    check_at = Instant::now();
                    subscribe_at = check_at + RETRY;
                }
            }
        } else {
            thread::sleep(POLL);
        }
    }
    if let Some(active) = active {
        active.cancel.store(true, Ordering::Release);
    }
}

struct StopObserver<'a>(&'a AtomicBool);

impl Drop for StopObserver<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

/// 先订阅再校准，避免重订阅与扫描之间出现监听空窗。
pub(crate) fn run(dir: &Path, cancel: &AtomicBool, status: impl FnMut(Value)) -> Result<()> {
    let pending = Mutex::new(None);
    let settings = operations::settings_path(dir);
    let stopped = AtomicBool::new(false);
    thread::scope(|threads| {
        let _observer = StopObserver(&stopped);
        threads.spawn(|| observe_settings(&settings, cancel, &stopped, &pending));
        run_watcher(dir, cancel, &pending, status);
    });
    Ok(())
}

// 在数据盘保留可用空间，恢复阈值高于暂停阈值，避免在临界点反复启动全盘校准。
fn storage_paused(available: u64, capacity: u64, was_paused: bool) -> bool {
    let reserve = (capacity / 10).min(4 * 1024 * 1024 * 1024);
    available
        < if was_paused {
            reserve + reserve / 4
        } else {
            reserve
        }
}

fn run_watcher(
    dir: &Path,
    cancel: &AtomicBool,
    pending: &Mutex<Option<SettingsUpdate>>,
    mut status: impl FnMut(Value),
) {
    // 监听循环启动即启用平台低功耗 EcoQoS 后台调度策略，降低常驻 CPU 与磁盘 I/O 占用。
    let eco_qos_applied = xs_platform::apply_background_eco_qos();
    let _eco_guard = EcoQosGuard(eco_qos_applied);
    status(json!({"event": "eco_qos", "applied": eco_qos_applied}));

    let mut authorized = None;
    let mut state: Option<ScopeWatcher> = None;
    let mut latest_root_identities: BTreeMap<String, FileIdentity> = BTreeMap::new();
    let mut identity_changed_map: BTreeMap<PathBuf, WatchIdentityChangedRoot> = BTreeMap::new();
    let mut jobs = jobs::Jobs::default();
    let mut next_storage_check = Instant::now();
    let mut disk_paused = false;
    let mut content_queue = ContentSyncQueue::from_env();
    if let Ok(Some(summary)) = xs_content::content_status_summary(dir) {
        content_queue.last_content_generation = Some(summary.generation);
        content_queue.last_catchup_unix = Some(summary.updated_at);
        if summary.meta_publish_pending {
            content_queue.mark_meta_publish_immediate(Instant::now());
        }
    }
    if xs_content::content_meta_needs_sync(dir).unwrap_or(false) {
        content_queue.mark_meta_publish_immediate(Instant::now());
    }
    let mut status_writer = WatchStatusWriter::new();
    let mut last_power_policy: Option<PowerPolicy> = None;
    let mut retry_at = Instant::now();
    let mut reconcile_at = Instant::now();
    let mut reconcile_urgent = true;
    let mut last_name_reconcile_ok: Option<Instant> = None;
    let mut last_name_incremental_ok: Option<Instant> = None;
    // 通知溢出时先核对同一卷刚才活动的局部目录，不影响其他卷的订阅。
    let mut recent_parents = BTreeMap::<PathBuf, Instant>::new();
    let mut lost_roots = BTreeMap::<PathBuf, Instant>::new();
    let mut cached_power = xs_platform::query_power_status();
    let mut power_checked_at = Instant::now();
    // 连续收到双盘通知时仍逐批接收路径，合并昂贵的全队列调度和状态统计。
    let mut last_dispatch = Instant::now();
    let mut dispatch_pending = false;

    while !cancel.load(Ordering::Acquire) {
        let update = pending.lock().unwrap().take();
        if let Some(update) = update {
            recent_parents.clear();
            lost_roots.clear();
            match update {
                SettingsUpdate::Authorized(value) => {
                    jobs.reset();
                    state = None;
                    content_queue.clear();
                    identity_changed_map.clear();
                    last_name_reconcile_ok = None;
                    last_name_incremental_ok = None;
                    reconcile_urgent = true;
                    retry_at = Instant::now();
                    latest_root_identities = value.settings.root_identities.clone();
                    if let Some(scope) = &value.content_token {
                        let paths = feed::restore_live(dir, scope);
                        jobs.restore_live(paths);
                        content_queue.mark_overflowed("startup_backfill", Instant::now());
                    }
                    if value.settings.content_enabled
                        && xs_content::content_meta_needs_sync(dir).unwrap_or(false)
                    {
                        content_queue.mark_meta_publish_immediate(Instant::now());
                    }
                    authorized = Some(value);
                }
                SettingsUpdate::RootIdentitiesUpdated(new_identities) => {
                    latest_root_identities = new_identities.clone();
                    if let (Some(active), Some(watcher)) = (authorized.as_ref(), state.as_mut()) {
                        for pending_root in watcher.pending_identity_roots() {
                            let expected = lookup_identity_in_map(&new_identities, &pending_root);
                            let disk_id = FileRevision::at_path(&pending_root)
                                .ok()
                                .map(|rev| rev.identity);
                            if expected.is_some() && expected == disk_id {
                                if let Ok(confirmed) = watcher.confirm_root_identity(&pending_root)
                                {
                                    identity_changed_map
                                        .retain(|path, _| !same_local_path(path, &pending_root));
                                    status(json!({
                                        "event": "root_identity_confirmed",
                                        "root": pending_root,
                                        "identity": confirmed
                                    }));
                                    status(json!({
                                        "event": "root_online",
                                        "root": pending_root,
                                        "identity_changed": false
                                    }));
                                    if !active.settings.roots.is_empty() {
                                        reconcile_urgent = true;
                                        reconcile_at = Instant::now();
                                    }
                                    if active.settings.content_enabled {
                                        content_queue.mark_overflowed(
                                            "root_identity_confirmed",
                                            Instant::now(),
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
                SettingsUpdate::Revoked(message) => {
                    jobs.reset();
                    state = None;
                    content_queue.clear();
                    identity_changed_map.clear();
                    latest_root_identities.clear();
                    last_name_reconcile_ok = None;
                    last_name_incremental_ok = None;
                    reconcile_urgent = true;
                    retry_at = Instant::now();
                    status(json!({"event":"settings_unavailable","message":message}));
                    authorized = None;
                }
            }
        }
        let Some(active) = authorized
            .as_ref()
            .filter(|active| !active.cancel.load(Ordering::Acquire))
        else {
            jobs.reset();
            state = None;
            content_queue.clear();
            thread::sleep(POLL);
            continue;
        };

        if state.is_none() && Instant::now() >= retry_at {
            let mut effective_settings = active.settings.clone();
            effective_settings.root_identities = latest_root_identities.clone();
            match ScopeWatcher::new_with_content(&effective_settings, &[dir.to_owned()]) {
                Ok(watcher) => {
                    if let Ok(updated_map) = persist_initial_root_identities(dir, &watcher) {
                        latest_root_identities = updated_map;
                    }
                    let statuses = watcher.root_statuses();
                    let identity_changed_roots =
                        sync_identity_changed_roots(&mut identity_changed_map, &statuses);
                    status(json!({
                        "event": "subscribed",
                        "online_roots": watcher.online_roots(),
                        "offline_roots": watcher.offline_roots(),
                        "identity_changed_roots": identity_changed_roots,
                    }));
                    let power = xs_platform::query_power_status();
                    let mut snap = build_watch_status_snapshot(
                        &content_queue,
                        &statuses,
                        &identity_changed_roots,
                        power,
                        None,
                    );
                    jobs.decorate(&mut snap);
                    status_writer.write_if_changed(dir, &snap);
                    state = Some(watcher);
                    if last_name_reconcile_ok.is_none() || reconcile_urgent {
                        reconcile_at = Instant::now();
                    }
                }
                Err(error) => {
                    status(json!({"event":"watch_error","message":error.to_string()}));
                    retry_at = Instant::now() + RETRY;
                }
            }
        }
        let Some(watcher) = state.as_mut() else {
            thread::sleep(POLL);
            continue;
        };

        let poll_timeout = if dispatch_pending {
            MIN_POLL.saturating_sub(last_dispatch.elapsed())
        } else if disk_paused {
            POLL
        } else {
            jobs.timeout(&content_queue, last_power_policy)
        };
        let timed_notice = watcher.poll_notice_timed(poll_timeout);
        if active.cancel.load(Ordering::Acquire) || cancel.load(Ordering::Acquire) {
            jobs.reset();
            continue;
        }

        match timed_notice {
            Ok((WatchNotice::Paths(paths), captured_ms)) => {
                let now = Instant::now();
                let trace_id = if crate::trace::enabled() && !paths.is_empty() {
                    let id = crate::trace::next_event_id();
                    crate::trace::record(
                        id,
                        "os_notify",
                        "watch",
                        paths.len(),
                        captured_ms,
                        None,
                        None,
                    );
                    id
                } else {
                    0
                };
                let mut blocked_roots = watcher.offline_roots();
                for pending_root in watcher.pending_identity_roots() {
                    if !blocked_roots
                        .iter()
                        .any(|r| same_local_path(r, &pending_root))
                    {
                        blocked_roots.push(pending_root);
                    }
                }
                let allowed_paths = filter_excluded_roots(&paths, &blocked_roots);
                if active.settings.content_enabled && !allowed_paths.is_empty() {
                    // 普通不支持的文件只更新名称。目录变化可能影响其子文档，不能按目录名后缀过滤。
                    let candidates: Vec<_> = allowed_paths
                        .iter()
                        .filter(|p| {
                            !xs_platform::local_path_within(p, dir).unwrap_or(true)
                                && content_notice_candidate(p, active.settings.ocr_enabled)
                        })
                        .cloned()
                        .collect();
                    recent_parents.retain(|_, at| {
                        now.saturating_duration_since(*at) < Duration::from_secs(4)
                    });
                    for p in &candidates {
                        if let Some(parent) = p.parent() {
                            if recent_parents.len() < 128
                                && parent.parent().is_some()
                                && !active
                                    .settings
                                    .content_roots
                                    .iter()
                                    .any(|s| same_local_path(parent, Path::new(&s.path)))
                            {
                                recent_parents.insert(parent.to_owned(), now);
                            }
                        }
                    }
                    let (accepted, queue_overflow_triggered, overflow_paths) = content_queue
                        .enqueue_with_overflow(dir, &active.settings, &candidates, now);
                    content_queue.prioritize_notices(&candidates);
                    if !overflow_paths.is_empty() {
                        if let Some(scope) = active.content_token.as_deref() {
                            if let Ok(spilled) = feed::spill_live_overflow(
                                dir,
                                scope,
                                &overflow_paths,
                                active.settings.ocr_enabled,
                                jobs.history_handle(),
                            ) {
                                if spilled.spilled > 0 && spilled.dropped == 0 {
                                    content_queue.overflow_reason = Some("live_overflow");
                                }
                            }
                        }
                    }
                    if crate::trace::enabled() && accepted > 0 {
                        let enq_ms = xs_platform::monotonic_ms();
                        crate::trace::record(
                            trace_id,
                            "scope_enqueued",
                            "content",
                            accepted,
                            enq_ms,
                            Some(enq_ms.saturating_sub(captured_ms)),
                            None,
                        );
                    }
                    if queue_overflow_triggered {
                        status(json!({
                            "event": "content_queue_overflow",
                            "limit": content_queue.max_pending,
                            "reason": "queue_overflow"
                        }));
                    }
                }
                if !active.settings.roots.is_empty() {
                    jobs.note_paths(filter_name_scope_paths(
                        dir,
                        &active.settings,
                        &allowed_paths,
                    ));
                }
                if last_dispatch.elapsed() < MIN_POLL {
                    dispatch_pending = true;
                    continue;
                }
            }
            Ok((WatchNotice::RootOffline { root, reason }, _)) => {
                jobs.pause_root(&root);
                content_queue.last_content_reconcile_at = None;
                content_queue.sweep_running = false;
                status(json!({
                    "event": "root_offline",
                    "root": root,
                    "reason": reason
                }));
                identity_changed_map.retain(|path, _| !same_local_path(path, &root));
                content_queue.drop_paths_under_root(&root);
                let statuses = watcher.root_statuses();
                let id_changed = sync_identity_changed_roots(&mut identity_changed_map, &statuses);
                if !active.settings.roots.is_empty()
                    && !has_identity_changed_name_root(&active.settings, &id_changed)
                {
                    reconcile_urgent = true;
                    reconcile_at = Instant::now();
                }
            }
            Ok((
                WatchNotice::RootOnline {
                    root,
                    identity_changed: true,
                },
                _,
            )) => {
                jobs.pause_root(&root);
                content_queue.last_content_reconcile_at = None;
                content_queue.sweep_running = false;
                // 严格拦截：身份已变更的根目录绝不加入在线重建/正文扫描列表，也不允许自动摄入替代目录的新文件。
                content_queue.drop_paths_under_root(&root);
                let already_present = identity_changed_map
                    .keys()
                    .any(|existing| same_local_path(existing, &root));
                if !already_present {
                    identity_changed_map.insert(
                        root.clone(),
                        WatchIdentityChangedRoot {
                            path: root.to_string_lossy().into_owned(),
                            detected_at: unix_now_secs(),
                            reason: ROOT_IDENTITY_CHANGED_REASON.to_owned(),
                        },
                    );
                }
                status(json!({
                    "event": "root_identity_changed",
                    "root": root,
                    "reason": ROOT_IDENTITY_CHANGED_REASON
                }));
            }
            Ok((
                WatchNotice::RootOnline {
                    root,
                    identity_changed: false,
                },
                _,
            )) => {
                identity_changed_map.retain(|path, _| !same_local_path(path, &root));
                status(json!({
                    "event": "root_online",
                    "root": root,
                    "identity_changed": false
                }));
                if !active.settings.roots.is_empty() {
                    reconcile_urgent = true;
                    reconcile_at = Instant::now();
                }
                if active.settings.content_enabled {
                    content_queue.mark_overflowed("root_online", Instant::now());
                }
            }
            Ok((WatchNotice::Idle, _)) => (),
            Ok((WatchNotice::RootRescanRequired { root }, _)) => {
                let now = Instant::now();
                lost_roots.entry(root).or_insert(now);
                reconcile_urgent = true;
                reconcile_at = now;
                if active.settings.content_enabled {
                    content_queue.mark_overflowed("root_events_lost", now);
                }
                status(json!({"event":"root_events_lost"}));
            }
            Ok((WatchNotice::RescanRequired, _)) => {
                let pending_roots = watcher.pending_identity_roots();
                if !pending_roots.is_empty() {
                    // 单根模式下身份变化也会触发粘性 RescanRequired：绝不由此自动重建/摄入替代目录；
                    // 仅在原目录/原介质换回或替换目录被拔出时平滑恢复状态。
                    let mut replacement_removed = false;
                    for pending_root in pending_roots {
                        match FileRevision::at_path(&pending_root) {
                            Ok(cur)
                                if watcher.root_identity(&pending_root) == Some(cur.identity) =>
                            {
                                if watcher.confirm_root_identity(&pending_root).is_ok() {
                                    identity_changed_map
                                        .retain(|path, _| !same_local_path(path, &pending_root));
                                    status(json!({
                                        "event": "root_online",
                                        "root": pending_root,
                                        "identity_changed": false
                                    }));
                                    if !active.settings.roots.is_empty() {
                                        reconcile_urgent = true;
                                        reconcile_at = Instant::now();
                                    }
                                    if active.settings.content_enabled {
                                        content_queue
                                            .mark_overflowed("root_online", Instant::now());
                                    }
                                }
                            }
                            Err(_) => {
                                replacement_removed = true;
                            }
                            Ok(_) => {}
                        }
                    }
                    if replacement_removed {
                        identity_changed_map.clear();
                        state = None;
                        retry_at = Instant::now();
                        continue;
                    }
                    // 仍处于身份待确认拦截态：按 poll_timeout 温和等待，避免空转并保证 meta 自愈准时唤醒。
                    thread::sleep(poll_timeout);
                } else {
                    status(json!({"event": "watch_rescan_required"}));
                    reconcile_urgent = true;
                    if active.settings.content_enabled {
                        content_queue.mark_overflowed("watch_rescan_required", Instant::now());
                    }
                    state = None;
                    retry_at = Instant::now() + POLL;
                    continue;
                }
            }
            Err(error) => {
                status(json!({"event": "watch_error", "message": error.to_string()}));
                reconcile_urgent = true;
                if active.settings.content_enabled {
                    content_queue.mark_overflowed("watch_error", Instant::now());
                }
                state = None;
                retry_at = Instant::now() + POLL;
                continue;
            }
        }

        last_dispatch = Instant::now();
        dispatch_pending = false;
        if !lost_roots.is_empty() {
            let now = Instant::now();
            // 一并接收溢出后的首批路径，避免首包即丢时无目录线索。根级校准仍负责兜底。
            lost_roots.retain(|root, since| {
                if now.saturating_duration_since(*since) < Duration::from_millis(550) {
                    return true;
                }
                if watcher.root_identity(root).is_some() {
                    let affected: Vec<_> = recent_parents
                        .iter()
                        .filter(|(p, at)| {
                            now.saturating_duration_since(**at) < Duration::from_secs(4)
                                && xs_platform::local_path_within(p, root).unwrap_or(false)
                        })
                        .map(|(p, _)| p.clone())
                        .collect();
                    content_queue.enqueue(dir, &active.settings, &affected, now);
                    jobs.note_paths(filter_name_scope_paths(dir, &active.settings, &affected));
                }
                false
            });
        }
        if power_checked_at.elapsed() >= Duration::from_secs(1) {
            cached_power = xs_platform::query_power_status();
            power_checked_at = Instant::now();
        }
        let power = cached_power;
        let policy = power.policy();
        let prev_power_policy = last_power_policy;
        if prev_power_policy != Some(policy) {
            status(json!({
                "event": "power_policy",
                "policy": power_policy_label(policy),
                "defer_reason": power.defer_reason()
            }));
            last_power_policy = Some(policy);
        }
        if policy == PowerPolicy::Full {
            if prev_power_policy.is_some_and(|prev| prev != PowerPolicy::Full)
                && content_queue.overflowed
            {
                // 交流供电恢复时立即解除电池/节电延后的补扫等待计时。
                content_queue.overflow_retry_at = None;
            }
            let released = content_queue.release_deferred_heavy(Instant::now());
            if released > 0 {
                status(json!({
                    "event": "content_power_resumed",
                    "released_heavy_count": released
                }));
            }
        }

        if Instant::now() >= next_storage_check {
            next_storage_check =
                Instant::now() + Duration::from_secs(if disk_paused { 10 } else { 2 });
            if let Ok(space) = fs2::statvfs(dir) {
                let paused =
                    storage_paused(space.available_space(), space.total_space(), disk_paused);
                if paused != disk_paused {
                    disk_paused = paused;
                    if paused {
                        jobs.pause();
                        content_queue.sweep_running = false;
                        status(
                            json!({"event":"low_disk","available_bytes":space.available_space()}),
                        );
                    } else {
                        reconcile_at = Instant::now();
                        reconcile_urgent = true;
                        if active.settings.content_enabled {
                            content_queue.mark_overflowed("storage_resumed", Instant::now());
                        }
                        status(json!({"event":"storage_resumed"}));
                    }
                }
            }
        }
        if disk_paused {
            let roots = watcher.root_statuses();
            let blocked = sync_identity_changed_roots(&mut identity_changed_map, &roots);
            let mut snap =
                build_watch_status_snapshot(&content_queue, &roots, &blocked, power, None);
            jobs.decorate(&mut snap);
            snap.state = "low_disk".to_owned();
            status_writer.write_if_changed(dir, &snap);
            continue;
        }

        // P0-1：独立自主元数据发布自愈——即使外部不再写入任何新文件，也按退避定时器自动补发并核验 content.meta.json。
        // 当实时写入或后台补扫正在持写锁时让行，避免无效争锁刷屏。
        if active.settings.content_enabled
            && !jobs.is_content_busy()
            && !active.cancel.load(Ordering::Acquire)
            && !cancel.load(Ordering::Acquire)
            && content_queue.meta_retry_due(Instant::now())
        {
            let root_statuses = watcher.root_statuses();
            let id_changed = sync_identity_changed_roots(&mut identity_changed_map, &root_statuses);
            let has_offline = root_statuses
                .iter()
                .any(|s| !s.online && !s.identity_changed);
            let all_offline = !root_statuses.is_empty()
                && !root_statuses.iter().any(|s| s.online)
                && id_changed.is_empty();
            try_recover_meta_publish(
                dir,
                &mut content_queue,
                policy,
                has_offline,
                all_offline,
                !id_changed.is_empty(),
                &active.cancel,
                cancel,
                &mut status,
                xs_content::ensure_meta_published,
            );
        }

        jobs.drive(
            dir,
            active,
            watcher,
            &mut content_queue,
            policy,
            cancel,
            &mut reconcile_at,
            &mut reconcile_urgent,
            &mut last_name_reconcile_ok,
            &mut last_name_incremental_ok,
            &mut status,
        );
        let root_statuses = watcher.root_statuses();
        let id_changed = sync_identity_changed_roots(&mut identity_changed_map, &root_statuses);
        let mut snap =
            build_watch_status_snapshot(&content_queue, &root_statuses, &id_changed, power, None);
        jobs.decorate(&mut snap);
        status_writer.write_if_changed(dir, &snap);
    }
    if let Some(scope) = authorized.as_ref().and_then(|a| a.content_token.as_ref()) {
        let mut paths = jobs.take_unsynced();
        paths.extend(content_queue.pending.into_keys());
        paths.extend(content_queue.deferred_heavy);
        if let Err(error) = feed::save_live(dir, scope, paths) {
            status(json!({"event":"live_resume_error","message":error.to_string()}));
        }
    }
    jobs.reset();
}

/// 在执行正文在线根补扫前做一次轻量目录探测，并强制将身份变更待确认根排除在 `online_roots` 之外、
/// 归入 `offline_roots` 以保护历史正文索引不被误删，绝不扫描未确认替代目录。
fn live_root_partition(
    watcher_online: &[PathBuf],
    watcher_offline: &[PathBuf],
    identity_changed_roots: &[PathBuf],
) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let mut online = Vec::with_capacity(watcher_online.len());
    let mut offline = watcher_offline.to_vec();
    for root in identity_changed_roots {
        if !offline
            .iter()
            .any(|existing| same_local_path(existing, root))
        {
            offline.push(root.clone());
        }
    }
    for root in watcher_online {
        if identity_changed_roots
            .iter()
            .any(|changed| same_local_path(changed, root))
        {
            continue;
        }
        let accessible = fs::symlink_metadata(root)
            .is_ok_and(|meta| !meta.file_type().is_symlink() && meta.is_dir());
        if accessible {
            online.push(root.clone());
        } else if !offline
            .iter()
            .any(|existing| same_local_path(existing, root))
        {
            offline.push(root.clone());
        }
    }
    (online, offline)
}

/// 执行一次自主 `content.meta.json` 补发自愈尝试：
/// - 补发并通过真实只读核验后清除 `meta_publish_pending`，发射 `content_meta_recovered`，
///   且仅在无待办、无重试、无失败、无离线根、无身份变更根时才发射 `content_synced`；
/// - 若仍被占用则按有界快速退避继续调度下一次补发，永不放弃恢复且绝不伪报 `synced`。
#[allow(clippy::too_many_arguments)]
fn try_recover_meta_publish<S, E>(
    dir: &Path,
    queue: &mut ContentSyncQueue,
    power_policy: PowerPolicy,
    has_offline_roots: bool,
    all_roots_offline: bool,
    has_identity_changed_roots: bool,
    scope_cancel: &AtomicBool,
    global_cancel: &AtomicBool,
    status: &mut S,
    ensure_fn: E,
) -> bool
where
    S: FnMut(Value),
    E: FnOnce(&Path, &AtomicBool) -> Result<Option<u64>>,
{
    let now = Instant::now();
    if !queue.meta_retry_due(now)
        || scope_cancel.load(Ordering::Acquire)
        || global_cancel.load(Ordering::Acquire)
    {
        return false;
    }

    match ensure_fn(dir, scope_cancel) {
        Ok(Some(gen)) => {
            let synced_at = unix_now_secs();
            queue.clear_meta_publish_pending(Some(gen), Some(synced_at));
            status(json!({
                "event": "content_meta_recovered",
                "generation": gen,
                "caught_up_at_unix": synced_at
            }));
            let state = queue.state_label(
                power_policy,
                has_offline_roots,
                all_roots_offline,
                has_identity_changed_roots,
            );
            if queue.is_fully_synced(has_offline_roots, has_identity_changed_roots) {
                status(json!({
                    "event": "content_synced",
                    "state": state,
                    "generation": gen,
                    "count": 0,
                    "pending_count": queue.pending_count(),
                    "retrying_count": queue.retrying_count(),
                    "failed_count": queue.failed_count(),
                    "caught_up_at_unix": synced_at
                }));
            }
            true
        }
        Ok(None) => {
            queue.clear_meta_publish_pending(None, None);
            true
        }
        Err(error) => {
            let msg = format!("{error:#}");
            if is_scope_mismatch_error(&error) {
                // 授权范围或策略变更时由整库重建统一更新 DB 与 meta，避免在旧库上空转补发元数据。
                queue.clear_meta_publish_pending(None, None);
                queue.mark_overflowed("scope_changed", Instant::now());
                return false;
            }
            let (attempt, backoff) = queue.schedule_meta_retry(Instant::now());
            status(json!({
                "event": "content_meta_retry_scheduled",
                "attempt": attempt,
                "backoff_ms": backoff.as_millis() as u64,
                "message": msg
            }));
            false
        }
    }
}

/// 定位相邻的正文抽取子进程（失败时仅影响正文同步，不中断文件名监听）。
fn content_worker_path() -> Result<PathBuf> {
    let worker = std::env::current_exe()?
        .with_file_name(format!("xs-content-worker{}", std::env::consts::EXE_SUFFIX));
    xs_platform::validate_local_path(&worker, false)?;
    Ok(worker)
}

/// 执行一次面向在线根的 WAL 复用容错增量补扫，同时保护离线根历史正文索引不被删除。
fn reconcile_content_resilient(
    dir: &Path,
    online_roots: &[PathBuf],
    offline_roots: &[PathBuf],
    scope_cancel: &AtomicBool,
) -> Result<xs_content::BuildReport> {
    let worker = content_worker_path()?;
    let options = xs_content::BuildOptions {
        strict_fail_fast: false,
        respect_battery: true,
        ..Default::default()
    };
    xs_content::rebuild_resilient_for_online_roots(
        dir,
        &worker,
        &options,
        online_roots,
        offline_roots,
        scope_cancel,
    )
}

/// 单文件正文同步结果分类，供退避重试调度器与状态快照精确核算。
#[derive(Debug, PartialEq, Eq)]
enum SinglePathSyncResult {
    Synced {
        generation: Option<u64>,
    },
    Removed,
    Skipped,
    /// SQLite 已提交但 `content.meta.json` 补发受阻，需走独立元数据自愈恢复，严禁误报 `synced`。
    MetaPublishPending {
        error: String,
    },
    TransientFailure {
        error: String,
    },
    PermanentFailure {
        error: String,
    },
    NeedsFullReconcile {
        reason: &'static str,
    },
}

/// 排空单批正文同步任务所需的上下文参数。
struct ContentBatchContext<'a> {
    dir: &'a Path,
    settings: &'a Settings,
    power_policy: PowerPolicy,
    online_roots: &'a [PathBuf],
    offline_roots: &'a [PathBuf],
    all_roots_offline: bool,
    has_identity_changed_roots: bool,
    scope_cancel: &'a AtomicBool,
    global_cancel: &'a AtomicBool,
}

/// 统一排空单批正文同步队列：
/// 1. 常规电池低并发模式下自动将重型文件（> 8 MiB / 归档 / OCR 图片）转入 `deferred_heavy`，小/中文件立即低并发同步；
/// 2. 只在真实事件溢出、定期校准或首建时补扫，普通事件不因数量而触发全盘重扫，
///    遍历未截断的 `report.all_failed_paths` 将全部临时锁失败项纳入 `[2, 5, 15, 30]s` 有限退避重试；
/// 3. 单文件失败按元数据待补发、临时占用与永久损坏精准分流；只要仍存在待重试、失败、离线、身份变更或元数据待补发，绝不误报 `content_synced`。
fn process_ready_content_batch<S, F, R>(
    ctx: &ContentBatchContext<'_>,
    batch: ReadyContentBatch,
    queue: &mut ContentSyncQueue,
    status: &mut S,
    mut sync_one_fn: F,
    reconcile_fn: R,
) where
    S: FnMut(Value),
    F: FnMut(&Path, &mut S) -> SinglePathSyncResult,
    R: FnOnce(&Path, &[PathBuf], &[PathBuf], &AtomicBool) -> Result<xs_content::BuildReport>,
{
    let now = Instant::now();
    if ctx.power_policy == PowerPolicy::Deferred {
        for item in batch.items {
            queue.pending.insert(
                item.path,
                PendingPath {
                    first_seen: now,
                    last_event: now,
                    attempts: item.attempts,
                    next_retry_at: None,
                    direct: false,
                },
            );
        }
        if batch.overflowed {
            queue.requeue_overflow(batch.reason.unwrap_or("power_deferred"), now + RETRY);
        }
        return;
    }

    let mut light_items = Vec::with_capacity(batch.items.len());
    if ctx.power_policy == PowerPolicy::BatteryLight {
        let mut deferred_count = 0usize;
        for item in batch.items {
            if is_heavy_content_path(&item.path, ctx.settings.ocr_enabled) {
                queue.defer_heavy_path(item.path);
                deferred_count += 1;
            } else {
                light_items.push(item);
            }
        }
        if deferred_count > 0 {
            status(json!({
                "event": "content_heavy_deferred",
                "count": deferred_count,
                "reason": "电池供电：小文件低并发同步中，大文件与 OCR 已延后"
            }));
        }
        if batch.overflowed {
            // 常规电池模式下暂缓整库重型补扫，待交流电恢复后立即追平。
            queue.requeue_overflow(batch.reason.unwrap_or("battery_light"), now + RETRY);
        }
    } else {
        light_items = batch.items;
    }

    let use_fast_batch_reconcile = ctx.power_policy == PowerPolicy::Full && batch.overflowed;
    if use_fast_batch_reconcile {
        let reason = batch.reason.unwrap_or("batch_fast_reconcile");
        if ctx.scope_cancel.load(Ordering::Acquire) || ctx.global_cancel.load(Ordering::Acquire) {
            queue.requeue_overflow(reason, Instant::now() + RETRY);
            return;
        }
        if ctx.online_roots.is_empty()
            && (!ctx.offline_roots.is_empty() || ctx.has_identity_changed_roots)
        {
            // 全部正文根均离线或处于身份待确认拦截态：跳过空扫描，保留原索引。
            return;
        }
        let prior_attempts: BTreeMap<PathBuf, u32> = light_items
            .iter()
            .map(|item| (item.path.clone(), item.attempts))
            .collect();

        match reconcile_fn(
            ctx.dir,
            ctx.online_roots,
            ctx.offline_roots,
            ctx.scope_cancel,
        ) {
            Ok(report)
                if !report.cancelled
                    && (report.published
                        || report.complete
                        || report.generation.is_some()
                        || report.failed == 0) =>
            {
                let finish_now = Instant::now();
                let recorded_at_unix = unix_now_secs();
                let meta_still_pending =
                    xs_content::content_meta_needs_sync(ctx.dir).unwrap_or(false);
                if meta_still_pending {
                    let (attempt, backoff) = queue.schedule_meta_retry(finish_now);
                    status(json!({
                        "event": "content_meta_retry_scheduled",
                        "reason": reason,
                        "attempt": attempt,
                        "backoff_ms": backoff.as_millis() as u64,
                        "message": "content.meta.json 与已提交正文代次尚未对齐，已安排自动补发"
                    }));
                } else {
                    if let Some(gen) = report.generation {
                        queue.last_content_generation = Some(gen);
                    }
                    if queue.meta_publish_pending {
                        queue.clear_meta_publish_pending(report.generation, Some(recorded_at_unix));
                        if let Some(gen) = report.generation {
                            status(json!({
                                "event": "content_meta_recovered",
                                "generation": gen,
                                "caught_up_at_unix": recorded_at_unix
                            }));
                        }
                    }
                }
                // 仅当本轮补扫真正完整覆盖范围时才推进周期校准时间戳；
                // 断点续扫或局部覆盖结束后不压住 15s 名称复核的协同正文补扫。
                if report.complete {
                    queue.last_content_reconcile_at = Some(finish_now);
                }
                queue.reconcile_error_streak = 0;
                queue.clear_failures_under_roots(ctx.online_roots);
                let all_failures: Vec<(String, String)> = if !report.all_failed_paths.is_empty() {
                    report.all_failed_paths.clone()
                } else {
                    report
                        .failures
                        .iter()
                        .map(|f| (f.path.clone(), f.error.clone()))
                        .collect()
                };
                for (raw_path, err_msg) in all_failures {
                    let fail_path = PathBuf::from(&raw_path);
                    match classify_content_error_message(&err_msg) {
                        ContentErrorKind::TransientLock => {
                            if !prior_attempts.contains_key(&fail_path)
                                && queue
                                    .pending
                                    .get(&fail_path)
                                    .is_some_and(|p| p.next_retry_at.is_some())
                            {
                                // 已在退避调度队列中等待下轮重试的文件，保留其原有退避轮次。
                                continue;
                            }
                            let prev = prior_attempts.get(&fail_path).copied().unwrap_or(0);
                            if let Some((attempt, backoff_secs)) = queue.schedule_transient_retry(
                                fail_path.clone(),
                                prev,
                                err_msg.clone(),
                                finish_now,
                            ) {
                                status(json!({
                                    "event": "content_retry_scheduled",
                                    "path": fail_path,
                                    "attempt": attempt,
                                    "max_attempts": MAX_TRANSIENT_RETRY_ATTEMPTS,
                                    "backoff_secs": backoff_secs,
                                    "message": err_msg
                                }));
                            } else {
                                status(json!({
                                    "event": "content_sync_error",
                                    "classification": "transient_exhausted",
                                    "path": fail_path,
                                    "message": err_msg
                                }));
                            }
                        }
                        ContentErrorKind::Permanent => {
                            queue.record_permanent_failure(fail_path.clone(), err_msg.clone());
                            status(json!({
                                "event": "content_sync_error",
                                "classification": "permanent",
                                "path": fail_path,
                                "message": err_msg
                            }));
                        }
                    }
                }
                let scan_stats = WatchScanStats {
                    enumerated_files: report.enumerated_files,
                    reused_documents: report.reused_documents,
                    reextracted_documents: report.documents.saturating_sub(report.reused_documents),
                    skipped_unsupported: report.unsupported,
                    recorded_at_unix,
                };
                queue.last_scan_stats = Some(scan_stats.clone());
                queue.coverage_gap = !report.complete && report.failed == 0;
                if queue.is_fully_synced(
                    !ctx.offline_roots.is_empty(),
                    ctx.has_identity_changed_roots,
                ) {
                    queue.record_catchup(recorded_at_unix);
                }
                let has_offline = !ctx.offline_roots.is_empty();
                let state = queue.state_label(
                    ctx.power_policy,
                    has_offline,
                    ctx.all_roots_offline,
                    ctx.has_identity_changed_roots,
                );
                status(json!({
                    "event": "content_reconcile",
                    "reason": reason,
                    "state": state,
                    "generation": report.generation,
                    "enumerated_files": scan_stats.enumerated_files,
                    "documents": report.documents,
                    "reused_documents": scan_stats.reused_documents,
                    "reextracted_documents": scan_stats.reextracted_documents,
                    "skipped_unsupported": scan_stats.skipped_unsupported,
                    "failed": report.failed,
                    "pending_count": queue.pending_count(),
                    "retrying_count": queue.retrying_count(),
                    "failed_count": queue.failed_count(),
                    "meta_publish_pending": queue.meta_publish_pending,
                    "caught_up_at_unix": queue.last_catchup_unix,
                    "scan_stats": scan_stats
                }));
            }
            Ok(report) => {
                if !report.cancelled
                    && xs_content::content_meta_needs_sync(ctx.dir).unwrap_or(false)
                {
                    let (attempt, backoff) = queue.schedule_meta_retry(Instant::now());
                    status(json!({
                        "event": "content_meta_retry_scheduled",
                        "reason": reason,
                        "attempt": attempt,
                        "backoff_ms": backoff.as_millis() as u64,
                        "message": "content.meta.json 未发布完成，已安排独立自动补发"
                    }));
                } else {
                    queue.requeue_overflow(reason, Instant::now() + RETRY);
                    status(json!({
                        "event": "content_reconcile_incomplete",
                        "reason": reason,
                        "cancelled": report.cancelled,
                        "documents": report.documents,
                        "failed": report.failed
                    }));
                }
            }
            Err(error) => {
                let msg = format!("{error:#}");
                if feed::is_power_deferred_error(&error) {
                    queue.requeue_overflow(
                        "history_pending",
                        Instant::now() + Duration::from_secs(30),
                    );
                } else if xs_content::is_meta_publish_error(&msg) {
                    let (attempt, backoff) = queue.schedule_meta_retry(Instant::now());
                    status(json!({
                        "event": "content_meta_retry_scheduled",
                        "reason": reason,
                        "attempt": attempt,
                        "backoff_ms": backoff.as_millis() as u64,
                        "message": msg
                    }));
                } else {
                    queue.reconcile_error_streak = queue.reconcile_error_streak.saturating_add(1);
                    let backoff_secs = reconcile_error_backoff_secs(queue.reconcile_error_streak);
                    queue.requeue_overflow(
                        reason,
                        Instant::now() + Duration::from_secs(backoff_secs),
                    );
                    status(json!({
                        "event": "content_reconcile_error",
                        "reason": reason,
                        "backoff_secs": backoff_secs,
                        "message": msg
                    }));
                }
            }
        }
        return;
    }

    let mut synced_count = 0usize;
    for item in &light_items {
        if ctx.scope_cancel.load(Ordering::Acquire) || ctx.global_cancel.load(Ordering::Acquire) {
            break;
        }
        match sync_one_fn(&item.path, status) {
            SinglePathSyncResult::Synced { generation } => {
                if let Some(gen) = generation {
                    queue.last_content_generation = Some(gen);
                }
                queue.record_success(&item.path);
                synced_count += 1;
            }
            SinglePathSyncResult::Removed => {
                queue.record_success(&item.path);
                synced_count += 1;
            }
            SinglePathSyncResult::Skipped => {
                queue.record_success(&item.path);
            }
            SinglePathSyncResult::MetaPublishPending { error } => {
                // 单文件已提交到 SQLite，但 content.meta.json 补发失败：禁止伪报 synced，立即排期独立自愈。
                queue.record_success(&item.path);
                let (attempt, backoff) = queue.schedule_meta_retry(Instant::now());
                status(json!({
                    "event": "content_meta_retry_scheduled",
                    "path": item.path,
                    "attempt": attempt,
                    "backoff_ms": backoff.as_millis() as u64,
                    "message": error
                }));
            }
            SinglePathSyncResult::NeedsFullReconcile { reason } => {
                queue.mark_overflowed(reason, Instant::now());
            }
            SinglePathSyncResult::TransientFailure { error } => {
                let retry_now = Instant::now();
                if let Some((attempt, backoff_secs)) = queue.schedule_transient_retry(
                    item.path.clone(),
                    item.attempts,
                    error.clone(),
                    retry_now,
                ) {
                    status(json!({
                        "event": "content_retry_scheduled",
                        "path": item.path,
                        "attempt": attempt,
                        "max_attempts": MAX_TRANSIENT_RETRY_ATTEMPTS,
                        "backoff_secs": backoff_secs,
                        "message": error
                    }));
                } else {
                    status(json!({
                        "event": "content_sync_error",
                        "classification": "transient_exhausted",
                        "path": item.path,
                        "message": error
                    }));
                }
            }
            SinglePathSyncResult::PermanentFailure { error } => {
                queue.record_permanent_failure(item.path.clone(), error.clone());
                status(json!({
                    "event": "content_sync_error",
                    "classification": "permanent",
                    "path": item.path,
                    "message": error
                }));
            }
        }
    }

    if !light_items.is_empty()
        && !ctx.scope_cancel.load(Ordering::Acquire)
        && !ctx.global_cancel.load(Ordering::Acquire)
    {
        let pending_count = queue.pending_count();
        let retrying_count = queue.retrying_count();
        let failed_count = queue.failed_count();
        let has_offline = !ctx.offline_roots.is_empty();
        let state = queue.state_label(
            ctx.power_policy,
            has_offline,
            ctx.all_roots_offline,
            ctx.has_identity_changed_roots,
        );
        if queue.is_fully_synced(has_offline, ctx.has_identity_changed_roots) {
            let caught_up_at = unix_now_secs();
            queue.record_catchup(caught_up_at);
            status(json!({
                "event": "content_synced",
                "state": state,
                "count": synced_count,
                "pending_count": pending_count,
                "retrying_count": retrying_count,
                "failed_count": failed_count,
                "caught_up_at_unix": caught_up_at
            }));
        } else {
            status(json!({
                "event": "content_sync_status",
                "state": state,
                "synced_count": synced_count,
                "pending_count": pending_count,
                "retrying_count": retrying_count,
                "failed_count": failed_count,
                "meta_publish_pending": queue.meta_publish_pending
            }));
        }
    }
}

/// 同步授权正文范围内的单个变更文件（新增/修改调用 `upsert_file`，删除调用 `remove_file`），
/// 并将单文件失败精确区分为 `MetaPublishPending`、`TransientFailure`（如共享冲突/文件锁）或 `PermanentFailure`。
fn sync_single_content_path(
    dir: &Path,
    cached_worker: &mut Option<Result<PathBuf, String>>,
    path: &Path,
    respect_battery: bool,
    scope_cancel: &AtomicBool,
    status: &mut impl FnMut(Value),
) -> SinglePathSyncResult {
    let options = xs_content::BuildOptions {
        strict_fail_fast: false,
        respect_battery,
        ..Default::default()
    };

    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == ErrorKind::NotFound => {
            match xs_content::remove_file(dir, path) {
                Ok(true) => {
                    status(json!({"event": "content_removed", "path": path}));
                    SinglePathSyncResult::Removed
                }
                Ok(false) => SinglePathSyncResult::Skipped,
                Err(error) => {
                    let msg = format!("{error:#}");
                    if xs_content::is_meta_publish_error(&msg) {
                        SinglePathSyncResult::MetaPublishPending { error: msg }
                    } else if classify_content_error(&error) == ContentErrorKind::TransientLock {
                        SinglePathSyncResult::TransientFailure { error: msg }
                    } else {
                        SinglePathSyncResult::PermanentFailure { error: msg }
                    }
                }
            }
        }
        Err(error) => {
            let msg = error.to_string();
            if classify_io_error(&error) == ContentErrorKind::TransientLock {
                SinglePathSyncResult::TransientFailure { error: msg }
            } else {
                SinglePathSyncResult::PermanentFailure { error: msg }
            }
        }
        Ok(meta) if meta.file_type().is_symlink() => {
            // 若普通文件被替换为符号链接，则清理其旧正文条目，绝不跟随链接读取。
            match xs_content::remove_file(dir, path) {
                Ok(true) => {
                    status(json!({"event": "content_removed", "path": path}));
                    SinglePathSyncResult::Removed
                }
                Ok(false) => SinglePathSyncResult::Skipped,
                Err(error) => {
                    let msg = format!("{error:#}");
                    if xs_content::is_meta_publish_error(&msg) {
                        SinglePathSyncResult::MetaPublishPending { error: msg }
                    } else {
                        SinglePathSyncResult::Skipped
                    }
                }
            }
        }
        Ok(meta) if meta.is_dir() => SinglePathSyncResult::Skipped,
        Ok(_) => {
            let worker_ref = cached_worker
                .get_or_insert_with(|| content_worker_path().map_err(|e| e.to_string()));
            let worker = match worker_ref {
                Ok(worker) => worker.as_path(),
                Err(message) => {
                    return SinglePathSyncResult::PermanentFailure {
                        error: message.clone(),
                    };
                }
            };
            match xs_content::upsert_file(dir, worker, path, &options, scope_cancel) {
                Ok(report) if report.cancelled => SinglePathSyncResult::Skipped,
                Ok(report) if report.failed > 0 => {
                    let err_msg = report
                        .all_failed_paths
                        .first()
                        .map(|(_, err)| err.clone())
                        .or_else(|| report.failures.first().map(|f| f.error.clone()))
                        .unwrap_or_else(|| "正文抽取失败".into());
                    if xs_content::is_meta_publish_error(&err_msg) {
                        SinglePathSyncResult::MetaPublishPending { error: err_msg }
                    } else if classify_content_error_message(&err_msg)
                        == ContentErrorKind::TransientLock
                    {
                        SinglePathSyncResult::TransientFailure { error: err_msg }
                    } else {
                        SinglePathSyncResult::PermanentFailure { error: err_msg }
                    }
                }
                Ok(report) if report.published => {
                    if xs_content::content_meta_needs_sync(dir).unwrap_or(false) {
                        return SinglePathSyncResult::MetaPublishPending {
                            error: "content.meta.json 与最新正文代次未对齐，待补发".into(),
                        };
                    }
                    status(json!({
                        "event": "content_upserted",
                        "path": path,
                        "generation": report.generation,
                        "documents": report.documents,
                        "failed": report.failed
                    }));
                    SinglePathSyncResult::Synced {
                        generation: report.generation,
                    }
                }
                Ok(report) => {
                    if xs_content::content_meta_needs_sync(dir).unwrap_or(false) {
                        SinglePathSyncResult::MetaPublishPending {
                            error: "content.meta.json 尚未发布完成，待补发".into(),
                        }
                    } else {
                        SinglePathSyncResult::Synced {
                            generation: report.generation,
                        }
                    }
                }
                Err(error) => {
                    let msg = format!("{error:#}");
                    if xs_content::is_meta_publish_error(&msg) {
                        return SinglePathSyncResult::MetaPublishPending { error: msg };
                    }
                    if is_scope_mismatch_error(&error) {
                        return SinglePathSyncResult::NeedsFullReconcile {
                            reason: "scope_changed",
                        };
                    }
                    if classify_content_error(&error) == ContentErrorKind::TransientLock {
                        SinglePathSyncResult::TransientFailure { error: msg }
                    } else {
                        SinglePathSyncResult::PermanentFailure { error: msg }
                    }
                }
            }
        }
    }
}

fn incremental(
    dir: &Path,
    settings: &Settings,
    scope: &str,
    paths: &[std::path::PathBuf],
    continuations: &[operations::PendingDirExpansion],
    cancel: &AtomicBool,
) -> Result<operations::ReconcileBatchOutcome> {
    #[cfg(windows)]
    if settings.mode == xs_platform::SpeedMode::OnDemandElevated {
        let outcome = operations::reconcile_native_journal(dir, scope, cancel)?;
        return Ok(operations::ReconcileBatchOutcome {
            outcome,
            pending_expansions: Vec::new(),
            expanded_files: Vec::new(),
            reader_lease: None,
        });
    }
    #[cfg(not(windows))]
    let _ = settings;
    operations::reconcile_changed_paths_batched(dir, scope, paths, continuations, cancel)
}

#[cfg(test)]
mod tests {
    use super::*;
    use xs_platform::{
        atomic_write_local, load_watch_status_tolerant, remove_local_file, ContentScopeMode, Scope,
        WATCH_STATUS_FILE,
    };

    #[cfg(windows)]
    #[test]
    fn settings_sharing_conflict_is_bounded_and_never_returns_cached_authority() {
        use std::os::windows::fs::OpenOptionsExt;
        let fixture = tempfile::tempdir().unwrap();
        let path = operations::settings_path(fixture.path());
        Settings::default().save(&path).unwrap();
        let mut last = None;
        assert!(read_settings_revision(&path, &mut last).unwrap().is_ok());
        let held = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&path)
            .unwrap();
        assert!(read_settings_revision(&path, &mut last).unwrap().is_err());
        drop(held);
        assert!(read_settings_revision(&path, &mut last).unwrap().is_ok());
    }

    #[test]
    fn settings_revision_cache_detects_replacement_invalid_data_and_removal() {
        let fixture = tempfile::tempdir().unwrap();
        let path = operations::settings_path(fixture.path());
        let mut last = None;
        assert!(read_settings_revision(&path, &mut last).unwrap().is_err());
        assert!(read_settings_revision(&path, &mut last).is_none());

        Settings::default().save(&path).unwrap();
        assert!(read_settings_revision(&path, &mut last).unwrap().is_ok());
        assert!(read_settings_revision(&path, &mut last).is_none());

        atomic_write_local(&path, b"broken", true).unwrap();
        assert!(read_settings_revision(&path, &mut last).unwrap().is_err());
        assert!(read_settings_revision(&path, &mut last).is_none());

        remove_local_file(&path).unwrap();
        assert!(read_settings_revision(&path, &mut last).unwrap().is_err());
        assert!(read_settings_revision(&path, &mut last).is_none());
    }

    fn await_settings(pending: &Mutex<Option<SettingsUpdate>>) -> SettingsUpdate {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(update) = pending.lock().unwrap().take() {
                return update;
            }
            assert!(Instant::now() < deadline, "未及时收到设置通知");
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn scope_revocation_cancels_prior_work_even_when_the_same_settings_return() {
        let fixture = tempfile::tempdir().unwrap();
        let path = operations::settings_path(fixture.path());
        let settings = Settings {
            roots: vec![Scope::new(fixture.path().to_str().unwrap())],
            ..Settings::default()
        };
        settings.save(&path).unwrap();
        let stopped = AtomicBool::new(false);
        let pending = Mutex::new(None);
        thread::scope(|threads| {
            let _observer = StopObserver(&stopped);
            threads.spawn(|| observe_settings(&path, &stopped, &stopped, &pending));
            let SettingsUpdate::Authorized(old) = await_settings(&pending) else {
                panic!("初始设置应获得授权");
            };
            assert!(!old.cancel.load(Ordering::Acquire));

            atomic_write_local(&path, b"invalid", true).unwrap();
            assert!(matches!(
                await_settings(&pending),
                SettingsUpdate::Revoked(_)
            ));
            assert!(old.cancel.load(Ordering::Acquire));

            settings.save(&path).unwrap();
            let SettingsUpdate::Authorized(new) = await_settings(&pending) else {
                panic!("恢复设置后应获得新的授权");
            };
            assert_eq!(new.token, old.token);
            assert!(!new.cancel.load(Ordering::Acquire));
            assert!(old.cancel.load(Ordering::Acquire));
        });
    }

    #[test]
    fn content_sync_queue_filters_scope_and_debounces() {
        let fixture = tempfile::tempdir().unwrap();
        let data_dir = fixture.path().join("data");
        let content_root = fixture.path().join("docs");
        let outside = fixture.path().join("other");
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(&content_root).unwrap();
        fs::create_dir_all(&outside).unwrap();

        let doc_file = content_root.join("notice.txt");
        let inside_data = data_dir.join("settings.json");
        let outside_file = outside.join("ignored.txt");

        let mut settings = Settings {
            content_roots: vec![Scope::new(content_root.to_str().unwrap())],
            content_enabled: false,
            ..Default::default()
        };

        let mut queue = ContentSyncQueue::default();
        let t0 = Instant::now();
        assert_eq!(
            queue.enqueue(&data_dir, &settings, std::slice::from_ref(&doc_file), t0),
            (0, false)
        );
        assert!(queue
            .take_ready(t0 + FILE_QUIET_DEBOUNCE, FILE_QUIET_DEBOUNCE, FILE_MAX_WAIT)
            .is_none());

        settings.content_enabled = true;
        let (accepted, overflowed) = queue.enqueue(
            &data_dir,
            &settings,
            &[doc_file.clone(), inside_data, outside_file],
            t0,
        );
        assert_eq!(accepted, 1);
        assert!(!overflowed);
        assert!(queue
            .take_ready(
                t0 + Duration::from_millis(200),
                FILE_QUIET_DEBOUNCE,
                FILE_MAX_WAIT
            )
            .is_none());
        let ready = queue
            .take_ready(t0 + FILE_QUIET_DEBOUNCE, FILE_QUIET_DEBOUNCE, FILE_MAX_WAIT)
            .unwrap();
        assert_eq!(ready.paths(), vec![doc_file]);
        assert!(!ready.overflowed);
        assert!(queue
            .take_ready(
                t0 + FILE_QUIET_DEBOUNCE * 2,
                FILE_QUIET_DEBOUNCE,
                FILE_MAX_WAIT
            )
            .is_none());
    }

    #[test]
    fn direct_write_and_directory_rename_precede_backfill_without_starving_it() {
        let mut queue = ContentSyncQueue::default();
        let t = Instant::now();
        let live = [PathBuf::from("刚保存.txt"), PathBuf::from("改名后")];
        for path in (0..512)
            .map(|i| PathBuf::from(format!("历史{i}.txt")))
            .chain(live.iter().cloned())
        {
            let at = if live.contains(&path) {
                t + Duration::from_secs(1)
            } else {
                t
            };
            queue.pending.insert(
                path,
                PendingPath {
                    first_seen: at,
                    last_event: at,
                    attempts: 0,
                    next_retry_at: None,
                    direct: false,
                },
            );
        }
        queue.prioritize_notices(&live);
        let batch = queue
            .take_ready(
                t + Duration::from_secs(3),
                FILE_QUIET_DEBOUNCE,
                FILE_MAX_WAIT,
            )
            .unwrap()
            .paths();
        assert!(live.iter().all(|p| batch.contains(p)));
        assert_eq!(batch.len(), jobs::LIVE_CHUNK);
        assert_eq!(queue.pending.len(), 514 - jobs::LIVE_CHUNK);
    }

    #[test]
    fn per_file_debounce_never_starves_stable_file_during_continuous_log_writes() {
        let fixture = tempfile::tempdir().unwrap();
        let data_dir = fixture.path().join("data");
        let root = fixture.path().join("docs");
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(&root).unwrap();

        let stable = root.join("定稿.txt");
        let noisy_log = root.join("流水.txt");
        let settings = Settings {
            content_roots: vec![Scope::new(root.to_str().unwrap())],
            content_enabled: true,
            ..Default::default()
        };

        let mut queue = ContentSyncQueue::default();
        let t0 = Instant::now();
        queue.enqueue(
            &data_dir,
            &settings,
            &[stable.clone(), noisy_log.clone()],
            t0,
        );

        // 模拟流水.txt 每 350ms 持续高频写入：定稿.txt 在 400ms~700ms 内必须立即出队，绝不被饿死！
        let mut stable_flushed_at = None;
        let mut noisy_flushed_at = None;
        for step in 1..=10 {
            let now = t0 + Duration::from_millis(step * 350);
            queue.enqueue(&data_dir, &settings, std::slice::from_ref(&noisy_log), now);
            if let Some(batch) = queue.take_ready(now, FILE_QUIET_DEBOUNCE, FILE_MAX_WAIT) {
                let paths = batch.paths();
                if paths.contains(&stable) && stable_flushed_at.is_none() {
                    stable_flushed_at = Some(now.duration_since(t0));
                }
                if paths.contains(&noisy_log) && noisy_flushed_at.is_none() {
                    noisy_flushed_at = Some(now.duration_since(t0));
                }
            }
        }

        let stable_delay = stable_flushed_at.expect("持续写日志期间稳定文件必须及时出队");
        assert!(
            stable_delay < Duration::from_millis(1500),
            "稳定文件出队耗时 {stable_delay:?} 过长，不应被高频日志阻塞"
        );
        let noisy_delay =
            noisy_flushed_at.expect("持续写日志达到 FILE_MAX_WAIT(2.5s) 后也应限频刷出");
        assert!(
            noisy_delay >= FILE_MAX_WAIT && noisy_delay <= Duration::from_millis(3200),
            "高频日志应在达到最大等待时限附近限频刷出，实际为 {noisy_delay:?}"
        );
    }

    #[test]
    fn live_archives_yield_between_packages_and_keep_the_other_notifications() {
        let now = Instant::now();
        let mut queue = ContentSyncQueue::default();
        for name in ["a.tar.xz", "b.ZIP", "z.md"] {
            queue.pending.insert(
                name.into(),
                PendingPath {
                    first_seen: now,
                    last_event: now,
                    attempts: 0,
                    next_retry_at: None,
                    direct: false,
                },
            );
        }
        for name in ["z.md", "a.tar.xz", "b.ZIP"] {
            let batch = queue
                .take_ready(
                    now + FILE_QUIET_DEBOUNCE,
                    FILE_QUIET_DEBOUNCE,
                    FILE_MAX_WAIT,
                )
                .unwrap();
            assert_eq!(batch.paths(), [PathBuf::from(name)]);
        }
        assert!(queue.pending.is_empty());
    }

    #[test]
    fn live_burst_keeps_excess_paths_pending_and_serves_oldest_first() {
        let now = Instant::now();
        let older = now - Duration::from_secs(1);
        let mut q = ContentSyncQueue::default();
        let count = jobs::LIVE_CHUNK * 2 + 1;
        for i in 0..count {
            let at = if i == count - 1 { older } else { now };
            q.pending.insert(
                format!("{i:04}.json").into(),
                PendingPath {
                    first_seen: at,
                    last_event: at,
                    attempts: 0,
                    next_retry_at: None,
                    direct: false,
                },
            );
        }
        let mut seen = BTreeSet::new();
        let t = now + FILE_QUIET_DEBOUNCE;
        while let Some(batch) = q.take_ready(t, FILE_QUIET_DEBOUNCE, FILE_MAX_WAIT) {
            assert!(batch.items.len() <= jobs::LIVE_CHUNK);
            if seen.is_empty() {
                assert_eq!(
                    batch.items[0].path,
                    PathBuf::from(format!("{:04}.json", count - 1))
                );
                assert_eq!(q.pending.len(), count - jobs::LIVE_CHUNK);
                assert_eq!(q.recent_writes.len(), jobs::LIVE_CHUNK);
            }
            for item in batch.items {
                assert!(seen.insert(item.path));
            }
        }
        assert_eq!(seen.len(), count);
        assert!(q.pending.is_empty());
    }

    #[test]
    fn background_io_wait_keeps_new_documents_ready_and_preserves_the_tail() {
        let mut q = ContentSyncQueue::default();
        let start = Instant::now();
        let now = start + FILE_QUIET_DEBOUNCE;
        let until = now + Duration::from_secs(36);
        q.background_after = Some(until);
        for name in ["活动.jsonl", "组件.ts", "刚保存.txt", "材料.docx", "新目录"] {
            q.pending.insert(
                name.into(),
                PendingPath {
                    first_seen: start,
                    last_event: start,
                    attempts: 0,
                    next_retry_at: None,
                    direct: true,
                },
            );
        }
        let ready = q
            .take_ready(now, FILE_QUIET_DEBOUNCE, FILE_MAX_WAIT)
            .unwrap();
        assert_eq!(ready.items.len(), 3);
        assert!(ready.items.iter().all(|it| !background_content(&it.path)));
        assert_eq!(
            q.next_wake_in(now, FILE_QUIET_DEBOUNCE, FILE_MAX_WAIT, false),
            Some(until - now)
        );
        assert!(q
            .take_ready(now, FILE_QUIET_DEBOUNCE, FILE_MAX_WAIT)
            .is_none());
        assert_eq!(
            q.take_ready(until, FILE_QUIET_DEBOUNCE, FILE_MAX_WAIT)
                .unwrap()
                .items
                .len(),
            2
        );
        assert!(q.pending.is_empty());
    }

    #[test]
    fn repeated_log_updates_do_not_delay_new_documents_or_spin() {
        let mut queue = ContentSyncQueue::default();
        let log = PathBuf::from("运行.LOG");
        let now = Instant::now();
        let ready = |t| PendingPath {
            first_seen: t,
            last_event: t,
            attempts: 0,
            next_retry_at: None,
            direct: false,
        };
        queue.pending.insert(log.clone(), ready(now));
        let t = now + FILE_QUIET_DEBOUNCE;
        assert_eq!(
            queue
                .take_ready(t, FILE_QUIET_DEBOUNCE, FILE_MAX_WAIT)
                .unwrap()
                .paths(),
            std::slice::from_ref(&log)
        );
        queue.pending.insert(log.clone(), ready(t));
        let pdf = PathBuf::from("新材料.pdf");
        queue.pending.insert(pdf.clone(), ready(t));
        let t2 = t + FILE_QUIET_DEBOUNCE;
        assert_eq!(
            queue
                .take_ready(t2, FILE_QUIET_DEBOUNCE, FILE_MAX_WAIT)
                .unwrap()
                .paths(),
            [pdf]
        );
        assert!(
            queue
                .next_wake_in(t2, FILE_QUIET_DEBOUNCE, FILE_MAX_WAIT, true)
                .unwrap()
                > Duration::from_secs(10)
        );
        assert_eq!(
            queue
                .take_ready(
                    t + Duration::from_secs(20),
                    FILE_QUIET_DEBOUNCE,
                    FILE_MAX_WAIT
                )
                .unwrap()
                .paths(),
            [log]
        );
    }

    #[test]
    fn appending_logs_coalesce_without_stalling_documents_or_spinning() {
        let mut queue = ContentSyncQueue::default();
        let now = Instant::now();
        let log = PathBuf::from("持续更新.JSONL");
        let doc = PathBuf::from("新文件.docx");
        for path in [&log, &doc] {
            queue.pending.insert(
                path.clone(),
                PendingPath {
                    first_seen: now,
                    last_event: now + Duration::from_secs(2),
                    attempts: 0,
                    next_retry_at: None,
                    direct: false,
                },
            );
        }
        let at = now + Duration::from_secs(3);
        assert_eq!(
            queue
                .take_ready(at, FILE_QUIET_DEBOUNCE, FILE_MAX_WAIT)
                .unwrap()
                .paths(),
            [doc]
        );
        assert_eq!(
            queue.next_wake_in(at, FILE_QUIET_DEBOUNCE, FILE_MAX_WAIT, true),
            Some(Duration::from_secs(11))
        );
        queue.pending.get_mut(&log).unwrap().last_event = now + Duration::from_secs(119);
        assert_eq!(
            queue
                .take_ready(
                    now + Duration::from_secs(120),
                    FILE_QUIET_DEBOUNCE,
                    FILE_MAX_WAIT
                )
                .unwrap()
                .paths(),
            [log]
        );
    }

    #[test]
    fn concurrent_document_edits_are_retryable() {
        for message in [
            "读取正文期间文件已替换或更改",
            "抽取正文期间文件已替换或更改",
            "复用正文索引期间文件已变更，请重试",
        ] {
            assert!(matches!(
                classify_content_error_message(message),
                ContentErrorKind::TransientLock
            ));
        }
    }

    #[test]
    fn transient_lock_retries_with_backoff_and_recovers_automatically() {
        let fixture = tempfile::tempdir().unwrap();
        let data_dir = fixture.path().join("data");
        let root = fixture.path().join("docs");
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(&root).unwrap();

        let locked_file = root.join("busy.txt");
        let corrupt_file = root.join("broken.docx");
        let settings = Settings {
            content_roots: vec![Scope::new(root.to_str().unwrap())],
            content_enabled: true,
            ..Default::default()
        };

        // 验证 Windows 共享冲突错误码与中文/英文锁提示精确归类为 TransientLock，损坏归类为 Permanent。
        let os32_err: anyhow::Error = std::io::Error::from_raw_os_error(32).into();
        let os33_err: anyhow::Error = std::io::Error::from_raw_os_error(33).into();
        let perm_err = anyhow::anyhow!("文件已损坏，无法解析");
        assert_eq!(
            classify_content_error(&os32_err),
            ContentErrorKind::TransientLock
        );
        assert_eq!(
            classify_content_error(&os33_err),
            ContentErrorKind::TransientLock
        );
        assert_eq!(
            classify_content_error(&perm_err),
            ContentErrorKind::Permanent
        );
        assert_eq!(
            classify_content_error_message("另一个程序正在使用此文件，进程无法访问。"),
            ContentErrorKind::TransientLock
        );

        let mut queue = ContentSyncQueue::default();
        let t0 = Instant::now();
        queue.enqueue(&data_dir, &settings, std::slice::from_ref(&locked_file), t0);

        let cancel = AtomicBool::new(false);
        let online_roots = vec![root.clone()];
        let offline_roots: Vec<PathBuf> = Vec::new();
        let ctx = ContentBatchContext {
            dir: &data_dir,
            settings: &settings,
            power_policy: PowerPolicy::Full,
            online_roots: &online_roots,
            offline_roots: &offline_roots,
            all_roots_offline: false,
            has_identity_changed_roots: false,
            scope_cancel: &cancel,
            global_cancel: &cancel,
        };

        // 连续 4 次独占锁失败：退避间隔必须严格为 2, 5, 15, 30 秒，且绝不能上报 content_synced。
        let expected_backoffs = [2_u64, 5, 15, 30];
        let mut cursor = t0 + FILE_QUIET_DEBOUNCE;
        for (idx, expected_backoff) in expected_backoffs.iter().enumerate() {
            let batch = queue
                .take_ready(cursor, FILE_QUIET_DEBOUNCE, FILE_MAX_WAIT)
                .unwrap_or_else(|| panic!("第 {} 轮退避到期时必须取出待重试文件", idx + 1));
            assert_eq!(batch.paths(), vec![locked_file.clone()]);
            let mut events = Vec::new();
            process_ready_content_batch(
                &ctx,
                batch,
                &mut queue,
                &mut |ev| events.push(ev),
                |_path, _st| {
                    SinglePathSyncResult::TransientFailure {
                    error: "The process cannot access the file because it is being used by another process. (os error 32)".into(),
                }
                },
                |_d, _on, _off, _sc| unreachable!(),
            );
            assert!(
                !events.iter().any(|ev| ev["event"] == "content_synced"),
                "有待重试文件时严禁误报 content_synced"
            );
            assert!(events.iter().any(|ev| {
                ev["event"] == "content_retry_scheduled"
                    && ev["attempt"] == (idx as u64 + 1)
                    && ev["backoff_secs"] == *expected_backoff
            }));
            assert_eq!(queue.retrying_count(), 1);
            assert_eq!(
                queue.state_label(PowerPolicy::Full, false, false, false),
                "retrying"
            );

            // 未到退避时间前不会提前重复尝试
            let scheduled = queue
                .pending
                .get(&locked_file)
                .unwrap()
                .next_retry_at
                .unwrap();
            assert!(queue
                .take_ready(
                    scheduled.checked_sub(Duration::from_millis(100)).unwrap(),
                    FILE_QUIET_DEBOUNCE,
                    FILE_MAX_WAIT
                )
                .is_none());
            cursor = scheduled;
        }

        // 释放文件锁后，同一队列到期自动重试成功并转入 synced 状态。
        let recovery_batch = queue
            .take_ready(cursor, FILE_QUIET_DEBOUNCE, FILE_MAX_WAIT)
            .unwrap();
        let mut events = Vec::new();
        process_ready_content_batch(
            &ctx,
            recovery_batch,
            &mut queue,
            &mut |ev| events.push(ev),
            |_path, _st| SinglePathSyncResult::Synced {
                generation: Some(12),
            },
            |_d, _on, _off, _sc| unreachable!(),
        );
        assert_eq!(queue.retrying_count(), 0);
        assert_eq!(queue.failed_count(), 0);
        assert_eq!(
            queue.state_label(PowerPolicy::Full, false, false, false),
            "synced"
        );
        assert!(events
            .iter()
            .any(|ev| ev["event"] == "content_synced" && ev["state"] == "synced"));

        // 退避中的锁定文件若收到新变更事件，必须立即取消 30s 退避并在 400ms 后提前重试。
        let t_relock = Instant::now();
        queue.schedule_transient_retry(locked_file.clone(), 3, "os error 32".into(), t_relock);
        assert!(queue
            .pending
            .get(&locked_file)
            .unwrap()
            .next_retry_at
            .is_some());
        queue.enqueue(
            &data_dir,
            &settings,
            std::slice::from_ref(&locked_file),
            t_relock + Duration::from_millis(100),
        );
        assert!(queue
            .pending
            .get(&locked_file)
            .unwrap()
            .next_retry_at
            .is_none());
        assert!(queue
            .take_ready(
                t_relock + Duration::from_millis(100) + FILE_QUIET_DEBOUNCE,
                FILE_QUIET_DEBOUNCE,
                FILE_MAX_WAIT
            )
            .is_some());

        // 永久损坏文件不进入退避重试，状态为 partial 且不上报 content_synced。
        let t_perm = Instant::now();
        queue.enqueue(
            &data_dir,
            &settings,
            std::slice::from_ref(&corrupt_file),
            t_perm,
        );
        let perm_batch = queue
            .take_ready(
                t_perm + FILE_QUIET_DEBOUNCE,
                FILE_QUIET_DEBOUNCE,
                FILE_MAX_WAIT,
            )
            .unwrap();
        events.clear();
        process_ready_content_batch(
            &ctx,
            perm_batch,
            &mut queue,
            &mut |ev| events.push(ev),
            |_path, _st| SinglePathSyncResult::PermanentFailure {
                error: "ZIP 结构损坏".into(),
            },
            |_d, _on, _off, _sc| unreachable!(),
        );
        assert_eq!(queue.retrying_count(), 0);
        assert_eq!(queue.failed_count(), 1);
        assert_eq!(
            queue.state_label(PowerPolicy::Full, false, false, false),
            "partial"
        );
        assert!(!events.iter().any(|ev| ev["event"] == "content_synced"));
    }

    #[test]
    fn normal_batches_never_promote_to_a_full_scan_by_size() {
        let temp = tempfile::tempdir().unwrap();
        let settings = Settings::default();
        let cancel = AtomicBool::new(false);
        let roots = [temp.path().to_owned()];
        let ctx = ContentBatchContext {
            dir: temp.path(),
            settings: &settings,
            power_policy: PowerPolicy::Full,
            online_roots: &roots,
            offline_roots: &[],
            all_roots_offline: false,
            has_identity_changed_roots: false,
            scope_cancel: &cancel,
            global_cancel: &cancel,
        };
        for count in [31, 32, 33, 500] {
            let mut queue = ContentSyncQueue::default();
            let start = Instant::now();
            for i in 0..count {
                queue.pending.insert(
                    temp.path().join(format!("{i}.txt")),
                    PendingPath {
                        first_seen: start,
                        last_event: start,
                        attempts: 0,
                        next_retry_at: None,
                        direct: false,
                    },
                );
            }
            let mut seen = 0;
            let mut batches = 0;
            while let Some(batch) =
                queue.take_ready(start + FILE_MAX_WAIT, FILE_QUIET_DEBOUNCE, FILE_MAX_WAIT)
            {
                batches += 1;
                assert!(batch.items.len() <= jobs::LIVE_CHUNK);
                process_ready_content_batch(
                    &ctx,
                    batch,
                    &mut queue,
                    &mut |_| {},
                    |_, _| {
                        seen += 1;
                        SinglePathSyncResult::Synced {
                            generation: Some(1),
                        }
                    },
                    |_, _, _, _| panic!("正常批次触发了整库补扫"),
                );
            }
            assert_eq!(seen, count);
            assert_eq!(batches, (count as usize).div_ceil(jobs::LIVE_CHUNK));
            assert!(queue.pending.is_empty());
        }
    }

    #[test]
    fn forced_queue_overflow_emits_event_and_triggers_catchup() {
        assert_eq!(parse_max_pending_limit(None), MAX_PENDING_CONTENT_PATHS);
        assert_eq!(parse_max_pending_limit(Some("16")), 16);
        assert_eq!(parse_max_pending_limit(Some("8192")), 8192);
        assert_eq!(
            parse_max_pending_limit(Some("8")),
            MAX_PENDING_CONTENT_PATHS
        );
        assert_eq!(
            parse_max_pending_limit(Some("99999")),
            MAX_PENDING_CONTENT_PATHS
        );
        assert_eq!(
            parse_max_pending_limit(Some("invalid")),
            MAX_PENDING_CONTENT_PATHS
        );

        let fixture = tempfile::tempdir().unwrap();
        let data_dir = fixture.path().join("data");
        let content_root = fixture.path().join("burst_docs");
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(&content_root).unwrap();

        let settings = Settings {
            roots: vec![Scope::new(content_root.to_str().unwrap())],
            content_roots: vec![Scope::new(content_root.to_str().unwrap())],
            content_enabled: true,
            ..Default::default()
        };

        let mut files = Vec::new();
        for i in 0..40 {
            let p = content_root.join(format!("批件_{i:04}.txt"));
            fs::write(&p, format!("溢出追赶正文 编号 {i}")).unwrap();
            files.push(p);
        }

        // 使用最小合法上限 16 强制真实触发队列溢出。
        let mut queue = ContentSyncQueue::with_limit(MIN_MAX_PENDING_CONTENT_PATHS);
        let t0 = Instant::now();
        let (accepted, triggered) = queue.enqueue(&data_dir, &settings, &files, t0);
        assert_eq!(accepted, 16);
        assert!(triggered);
        assert!(queue.overflowed);
        assert_eq!(queue.overflow_reason, Some("queue_overflow"));

        let batch = queue
            .take_ready(t0 + FILE_QUIET_DEBOUNCE, FILE_QUIET_DEBOUNCE, FILE_MAX_WAIT)
            .unwrap();
        assert!(batch.overflowed);
        assert_eq!(batch.reason, Some("queue_overflow"));
        assert_eq!(batch.items.len(), 16);

        let cancel = AtomicBool::new(false);
        let online_roots = vec![content_root.clone()];
        let offline_roots: Vec<PathBuf> = Vec::new();
        let ctx = ContentBatchContext {
            dir: &data_dir,
            settings: &settings,
            power_policy: PowerPolicy::Full,
            online_roots: &online_roots,
            offline_roots: &offline_roots,
            all_roots_offline: false,
            has_identity_changed_roots: false,
            scope_cancel: &cancel,
            global_cancel: &cancel,
        };
        let mut events = Vec::new();
        let mut indexed = BTreeSet::new();
        process_ready_content_batch(
            &ctx,
            batch,
            &mut queue,
            &mut |ev| events.push(ev),
            |_path, _st| unreachable!("溢出批次应直接走在线根增量复用补扫"),
            |_dir, _on, _off, _sc| {
                for entry in fs::read_dir(&content_root)? {
                    indexed.insert(entry?.path());
                }
                Ok(xs_content::BuildReport {
                    published: true,
                    generation: Some(5),
                    durable: true,
                    complete: true,
                    documents: indexed.len(),
                    reused_documents: 0,
                    ..Default::default()
                })
            },
        );

        assert_eq!(indexed.len(), 40);
        assert!(!queue.overflowed);
        assert_eq!(queue.last_content_generation, Some(5));
        assert!(events.iter().any(|ev| {
            ev["event"] == "content_reconcile"
                && ev["reason"] == "queue_overflow"
                && ev["documents"] == 40
                && ev["state"] == "synced"
        }));

        // 验证 watch_status.json 原子落盘与字段格式完整性。
        let snap = build_watch_status_snapshot(&queue, &[], &[], PowerStatus::default(), None);
        write_watch_status_atomic(&data_dir, &snap).unwrap();
        let parsed = load_watch_status_tolerant(&data_dir).unwrap();
        assert_eq!(parsed.schema_version, WATCH_STATUS_SCHEMA_VERSION);
        assert_eq!(parsed.state, "synced");
        assert_eq!(parsed.pending_content, 0);
        assert_eq!(parsed.retrying_content, 0);
        assert_eq!(parsed.failed_content, 0);
        assert!(!parsed.meta_publish_pending);
        assert_eq!(parsed.power_policy, "full");
        assert_eq!(parsed.last_content_generation, Some(5));
        assert!(parsed.last_content_synced_at.is_some());
        assert!(data_dir.join(WATCH_STATUS_FILE).is_file());
    }

    #[test]
    fn two_roots_offline_isolation_keeps_online_root_updating_and_recovers_b() {
        let fixture = tempfile::tempdir().unwrap();
        let data_dir = fixture.path().join("data");
        let root_a = fixture.path().join("root_a");
        let root_b = fixture.path().join("root_b");
        let root_b_moved = fixture.path().join("root_b_offline");
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(&root_a).unwrap();
        fs::create_dir_all(&root_b).unwrap();

        let a_init = root_a.join("a_init.txt");
        let b_init = root_b.join("b_init.txt");
        fs::write(&a_init, "A 根初始文档").unwrap();
        fs::write(&b_init, "B 根初始文档").unwrap();

        let settings = Settings {
            roots: vec![
                Scope::new(root_a.to_str().unwrap()),
                Scope::new(root_b.to_str().unwrap()),
            ],
            content_roots: vec![
                Scope::new(root_a.to_str().unwrap()),
                Scope::new(root_b.to_str().unwrap()),
            ],
            content_enabled: true,
            content_mode: Some(ContentScopeMode::FollowName),
            ..Default::default()
        };
        operations::save_settings(&data_dir, &settings).unwrap();
        let token = settings.scope_token().unwrap();
        let cancel = AtomicBool::new(false);

        let initial =
            operations::rebuild_resilient_if_scope(&data_dir, Some(&token), &cancel, |_| ())
                .unwrap();
        assert!(initial.outcome.published);
        assert_eq!(initial.online_roots.len(), 2);

        let mut watcher =
            ScopeWatcher::new_with_content(&settings, std::slice::from_ref(&data_dir))
                .unwrap()
                .with_probe_interval(Duration::from_millis(80));

        // 模拟 B 根离线（重命名），验证监听器产生 RootOffline 且保持 A 根在线监听不中断。
        fs::rename(&root_b, &root_b_moved).unwrap();
        let mut saw_offline = false;
        let deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < deadline {
            match watcher.poll_notice(Duration::from_millis(80)).unwrap() {
                WatchNotice::RootOffline { root, .. }
                    if xs_platform::local_path_within(&root, &root_b).unwrap_or(false) =>
                {
                    saw_offline = true;
                    break;
                }
                _ => {}
            }
        }
        assert!(saw_offline, "B 根移走后应及时上报 RootOffline");
        assert_eq!(watcher.online_roots().len(), 1);
        assert_eq!(watcher.offline_roots().len(), 1);

        // B 离线期间，在 A 根新增文件，验证名称增量对账和正文入队在 3 秒内全部正常完成。
        let a_new = root_a.join("a_while_b_offline.txt");
        fs::write(&a_new, "B 离线期间在 A 根写入的新文档").unwrap();

        let mut observed_a_new = false;
        let mut queue = ContentSyncQueue::default();
        let deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < deadline {
            if let WatchNotice::Paths(paths) =
                watcher.poll_notice(Duration::from_millis(80)).unwrap()
            {
                queue.enqueue(&data_dir, &settings, &paths, Instant::now());
                let name_paths = filter_name_scope_paths(&data_dir, &settings, &paths);
                if name_paths.contains(&a_new) {
                    let rec = operations::reconcile_changed_paths(
                        &data_dir,
                        &token,
                        &name_paths,
                        &cancel,
                    )
                    .unwrap();
                    assert!(matches!(rec, ReconcileOutcome::Published(_)));
                    observed_a_new = true;
                    break;
                }
            }
        }
        assert!(
            observed_a_new,
            "B 离线期间 A 根新文件必须实时触发名称与正文更新"
        );

        let partial =
            operations::rebuild_resilient_if_scope(&data_dir, Some(&token), &cancel, |_| ())
                .unwrap();
        assert!(partial.outcome.published);
        assert_eq!(partial.offline_roots.len(), 1);
        let idx_partial = operations::load_index(&data_dir).unwrap();
        assert!(idx_partial
            .records()
            .any(|r| Path::new(&r.path) == a_new && r.source == "local"));
        assert!(idx_partial.records().any(|r| {
            Path::new(&r.path) == b_init
                && r.source.starts_with(operations::OFFLINE_ROOT_SOURCE_PREFIX)
        }));

        // 验证离线态 watch_status.json 正确标注 offline_partial 与离线根详情。
        let ready_a = queue
            .take_ready(
                Instant::now() + FILE_QUIET_DEBOUNCE,
                FILE_QUIET_DEBOUNCE,
                FILE_MAX_WAIT,
            )
            .unwrap();
        assert!(ready_a.paths().contains(&a_new));
        let offline_snap = build_watch_status_snapshot(
            &queue,
            &watcher.root_statuses(),
            &[],
            PowerStatus::default(),
            None,
        );
        assert_eq!(offline_snap.state, "offline_partial");
        assert_eq!(offline_snap.offline_roots.len(), 1);

        // 恢复 B 根上线并在 B 根新增文档，验证自动触发 RootOnline 且重建后零重复、零离线残留。
        fs::rename(&root_b_moved, &root_b).unwrap();
        let b_recovered = root_b.join("b_recovered.txt");
        fs::write(&b_recovered, "B 根恢复后新增").unwrap();

        let mut saw_online = false;
        let deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < deadline {
            if let WatchNotice::RootOnline { root, .. } =
                watcher.poll_notice(Duration::from_millis(80)).unwrap()
            {
                if xs_platform::local_path_within(&root, &root_b).unwrap_or(false) {
                    saw_online = true;
                    break;
                }
            }
        }
        assert!(saw_online, "B 根恢复后必须自动上报 RootOnline");

        let recovered =
            operations::rebuild_resilient_if_scope(&data_dir, Some(&token), &cancel, |_| ())
                .unwrap();
        assert!(recovered.outcome.published);
        assert!(recovered.offline_roots.is_empty());
        let idx_recovered = operations::load_index(&data_dir).unwrap();
        let recs: Vec<_> = idx_recovered.records().collect();
        assert!(!recs
            .iter()
            .any(|r| r.source.starts_with(operations::OFFLINE_ROOT_SOURCE_PREFIX)));
        assert!(recs
            .iter()
            .any(|r| Path::new(&r.path) == b_recovered && r.source == "local"));
        let mut unique = BTreeSet::new();
        for rec in &recs {
            let key = rec.path.replace('\\', "/").to_lowercase();
            assert!(unique.insert(key), "恢复后不得出现重复路径：{}", rec.path);
        }
    }

    #[test]
    fn content_only_watch_and_battery_light_policy_behave_correctly() {
        let fixture = tempfile::tempdir().unwrap();
        let data_dir = fixture.path().join("data");
        let content_root = fixture.path().join("content_only");
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(&content_root).unwrap();

        // 1. 纯正文根（roots 为空，仅配置 content_roots）：ScopeWatcher 正常监听且不污染名称范围。
        let settings = Settings {
            roots: Vec::new(),
            content_roots: vec![Scope::new(content_root.to_str().unwrap())],
            content_enabled: true,
            content_mode: Some(ContentScopeMode::Independent),
            ocr_enabled: true,
            ..Default::default()
        };
        let mut watcher =
            ScopeWatcher::new_with_content(&settings, std::slice::from_ref(&data_dir)).unwrap();

        let small_txt = content_root.join("small_note.txt");
        let heavy_zip = content_root.join("archive_bundle.zip");
        let ocr_png = content_root.join("scan_page.png");
        fs::write(&small_txt, "电池轻负载下的小文档").unwrap();
        fs::write(
            &heavy_zip,
            b"PK\x05\x06\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00",
        )
        .unwrap();
        fs::write(&ocr_png, b"fake-png").unwrap();

        let deadline = Instant::now() + Duration::from_secs(3);
        let mut observed = Vec::new();
        while Instant::now() < deadline {
            if let WatchNotice::Paths(paths) =
                watcher.poll_notice(Duration::from_millis(60)).unwrap()
            {
                observed.extend(paths);
                if observed.contains(&small_txt) {
                    break;
                }
            }
        }
        assert!(
            observed.contains(&small_txt),
            "无文件名根的纯正文根必须能被 ScopeWatcher 正常实时捕获"
        );
        assert!(filter_name_scope_paths(&data_dir, &settings, &observed).is_empty());

        // 2. 常规电池低并发模式（BatteryLight）：小文本继续立即同步，归档与 OCR 图片延后至交流电恢复。
        assert!(!is_heavy_content_path(&small_txt, true));
        assert!(is_heavy_content_path(&heavy_zip, true));
        assert!(is_heavy_content_path(&ocr_png, true));
        assert!(!is_heavy_content_path(&ocr_png, false));

        let mut queue = ContentSyncQueue::default();
        let t0 = Instant::now();
        queue.enqueue(
            &data_dir,
            &settings,
            &[small_txt.clone(), heavy_zip.clone(), ocr_png.clone()],
            t0,
        );
        let cancel = AtomicBool::new(false);
        let online_roots = vec![content_root.clone()];
        let offline_roots: Vec<PathBuf> = Vec::new();
        let battery_ctx = ContentBatchContext {
            dir: &data_dir,
            settings: &settings,
            power_policy: PowerPolicy::BatteryLight,
            online_roots: &online_roots,
            offline_roots: &offline_roots,
            all_roots_offline: false,
            has_identity_changed_roots: false,
            scope_cancel: &cancel,
            global_cancel: &cancel,
        };
        let mut synced_on_battery = Vec::new();
        let mut events = Vec::new();
        while let Some(batch) =
            queue.take_ready(t0 + FILE_QUIET_DEBOUNCE, FILE_QUIET_DEBOUNCE, FILE_MAX_WAIT)
        {
            process_ready_content_batch(
                &battery_ctx,
                batch,
                &mut queue,
                &mut |ev| events.push(ev),
                |path, _st| {
                    synced_on_battery.push(path.to_path_buf());
                    SinglePathSyncResult::Synced {
                        generation: Some(2),
                    }
                },
                |_d, _on, _off, _sc| unreachable!(),
            );
        }
        assert_eq!(synced_on_battery, vec![small_txt]);
        assert_eq!(queue.deferred_heavy.len(), 2);
        assert_eq!(
            queue.state_label(PowerPolicy::BatteryLight, false, false, false),
            "deferred"
        );
        assert!(events
            .iter()
            .any(|ev| ev["event"] == "content_heavy_deferred"));

        // 3. 交流供电恢复（Full）：此前延后的重型文件立即释放并完成同步。
        let t_ac = Instant::now();
        assert_eq!(queue.release_deferred_heavy(t_ac), 2);
        let ac_ctx = ContentBatchContext {
            power_policy: PowerPolicy::Full,
            ..battery_ctx
        };
        let mut synced_on_ac = Vec::new();
        while let Some(ac_batch) = queue.take_ready(t_ac, FILE_QUIET_DEBOUNCE, FILE_MAX_WAIT) {
            process_ready_content_batch(
                &ac_ctx,
                ac_batch,
                &mut queue,
                &mut |ev| events.push(ev),
                |path, _st| {
                    synced_on_ac.push(path.to_path_buf());
                    SinglePathSyncResult::Synced {
                        generation: Some(3),
                    }
                },
                |_d, _on, _off, _sc| unreachable!(),
            );
        }
        assert_eq!(synced_on_ac.len(), 2);
        assert!(synced_on_ac.contains(&heavy_zip));
        assert!(synced_on_ac.contains(&ocr_png));
        assert_eq!(
            queue.state_label(PowerPolicy::Full, false, false, false),
            "synced"
        );

        // 4. 节电/低电量（Deferred）模式下队列不被消费且保持 deferred 状态。
        let t_def = Instant::now();
        queue.enqueue(
            &data_dir,
            &settings,
            std::slice::from_ref(&heavy_zip),
            t_def,
        );
        assert_eq!(
            queue.state_label(PowerPolicy::Deferred, false, false, false),
            "deferred"
        );
    }

    #[test]
    fn independent_content_root_is_watched_and_synced_without_polluting_name_scope() {
        let fixture = tempfile::tempdir().unwrap();
        let data_dir = fixture.path().join("data");
        let name_root = fixture.path().join("name_only");
        let content_root = fixture.path().join("independent_content");
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(&name_root).unwrap();
        fs::create_dir_all(&content_root).unwrap();

        let settings = Settings {
            roots: vec![Scope::new(name_root.to_str().unwrap())],
            content_roots: vec![Scope::new(content_root.to_str().unwrap())],
            content_enabled: true,
            ..Default::default()
        };

        let mut watcher =
            ScopeWatcher::new_with_content(&settings, std::slice::from_ref(&data_dir)).unwrap();

        let independent_doc = content_root.join("独立正文公文.txt");
        fs::write(&independent_doc, "独立正文根实时监听测试正文").unwrap();

        let deadline = Instant::now() + Duration::from_secs(3);
        let mut observed_paths = Vec::new();
        while Instant::now() < deadline {
            match watcher.poll_notice(Duration::from_millis(50)).unwrap() {
                WatchNotice::Paths(paths) if paths.contains(&independent_doc) => {
                    observed_paths = paths;
                    break;
                }
                WatchNotice::RescanRequired => {
                    panic!("独立正文根单文件写入不应触发监听失效");
                }
                _ => {}
            }
        }
        assert!(observed_paths.contains(&independent_doc));
        assert!(filter_name_scope_paths(&data_dir, &settings, &observed_paths).is_empty());

        let mut queue = ContentSyncQueue::default();
        let t0 = Instant::now();
        assert_eq!(
            queue.enqueue(&data_dir, &settings, &observed_paths, t0),
            (1, false)
        );
        let ready = queue
            .take_ready(t0 + FILE_QUIET_DEBOUNCE, FILE_QUIET_DEBOUNCE, FILE_MAX_WAIT)
            .unwrap();
        assert_eq!(ready.paths(), vec![independent_doc.clone()]);
        assert!(!ready.overflowed);

        let cancel = AtomicBool::new(false);
        let online_roots = vec![content_root];
        let offline_roots: Vec<PathBuf> = Vec::new();
        let ctx = ContentBatchContext {
            dir: &data_dir,
            settings: &settings,
            power_policy: PowerPolicy::Full,
            online_roots: &online_roots,
            offline_roots: &offline_roots,
            all_roots_offline: false,
            has_identity_changed_roots: false,
            scope_cancel: &cancel,
            global_cancel: &cancel,
        };
        let mut synced = Vec::new();
        let mut events = Vec::new();
        process_ready_content_batch(
            &ctx,
            ready,
            &mut queue,
            &mut |ev| events.push(ev),
            |path, _st| {
                synced.push(path.to_path_buf());
                SinglePathSyncResult::Synced {
                    generation: Some(1),
                }
            },
            |_d, _on, _off, _sc| unreachable!("未溢出不应触发全量补扫"),
        );
        assert_eq!(synced, vec![independent_doc]);
        assert!(events.iter().any(|ev| ev["event"] == "content_synced"));
    }

    #[test]
    fn sync_single_content_path_isolates_failures_without_panicking() {
        let fixture = tempfile::tempdir().unwrap();
        let missing = fixture.path().join("deleted.txt");
        let existing = fixture.path().join("broken.txt");
        fs::write(&existing, "sample").unwrap();

        let cancel = AtomicBool::new(false);
        let mut worker_cache = None;
        let mut events = Vec::new();
        // 即使 settings.json 不存在导致 remove/upsert 报错，也仅返回结构化失败结果而不中断主循环。
        let r1 = sync_single_content_path(
            fixture.path(),
            &mut worker_cache,
            &missing,
            false,
            &cancel,
            &mut |ev| events.push(ev),
        );
        let r2 = sync_single_content_path(
            fixture.path(),
            &mut worker_cache,
            &existing,
            false,
            &cancel,
            &mut |ev| events.push(ev),
        );
        assert!(matches!(r1, SinglePathSyncResult::PermanentFailure { .. }));
        assert!(matches!(r2, SinglePathSyncResult::PermanentFailure { .. }));
    }

    #[test]
    fn meta_publish_pending_recovers_autonomously_without_new_files_and_never_fakes_synced() {
        let fixture = tempfile::tempdir().unwrap();
        let data_dir = fixture.path().join("data");
        let root = fixture.path().join("docs");
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(&root).unwrap();

        let doc = root.join("notice.txt");
        fs::write(&doc, "正文内容").unwrap();
        let settings = Settings {
            content_roots: vec![Scope::new(root.to_str().unwrap())],
            content_enabled: true,
            ..Default::default()
        };
        let cancel = AtomicBool::new(false);
        let online_roots = vec![root.clone()];
        let offline_roots: Vec<PathBuf> = Vec::new();
        let ctx = ContentBatchContext {
            dir: &data_dir,
            settings: &settings,
            power_policy: PowerPolicy::Full,
            online_roots: &online_roots,
            offline_roots: &offline_roots,
            all_roots_offline: false,
            has_identity_changed_roots: false,
            scope_cancel: &cancel,
            global_cancel: &cancel,
        };

        // 1. 模拟 content.meta.json 被只读句柄占住导致 upsert 返回 META_PUBLISH_PENDING：
        //    绝对禁止发射 content_synced 或把 watch_status.state 设为 synced！
        let mut queue = ContentSyncQueue::default();
        let t0 = Instant::now();
        queue.enqueue(&data_dir, &settings, std::slice::from_ref(&doc), t0);
        let batch = queue
            .take_ready(t0 + FILE_QUIET_DEBOUNCE, FILE_QUIET_DEBOUNCE, FILE_MAX_WAIT)
            .unwrap();
        let mut events = Vec::new();
        process_ready_content_batch(
            &ctx,
            batch,
            &mut queue,
            &mut |ev| events.push(ev),
            |_path, _st| SinglePathSyncResult::MetaPublishPending {
                error: format!(
                    "{}: content.meta.json 正在被其他进程占用 (os error 32)",
                    xs_content::META_PUBLISH_PENDING_MARKER
                ),
            },
            |_d, _on, _off, _sc| unreachable!(),
        );

        assert!(queue.meta_publish_pending);
        assert_eq!(queue.meta_retry_attempt, 1);
        assert!(
            queue.pending.is_empty(),
            "SQLite 已提交，不再重复抽取源文件"
        );
        assert!(
            !events.iter().any(|ev| ev["event"] == "content_synced"),
            "meta_publish_pending 期间严禁误报 content_synced"
        );
        assert!(events
            .iter()
            .any(|ev| ev["event"] == "content_meta_retry_scheduled" && ev["attempt"] == 1));

        let recovering_snap =
            build_watch_status_snapshot(&queue, &[], &[], PowerStatus::default(), None);
        assert_eq!(recovering_snap.state, "recovering_meta");
        assert!(recovering_snap.meta_publish_pending);
        write_watch_status_atomic(&data_dir, &recovering_snap).unwrap();
        let loaded = load_watch_status_tolerant(&data_dir).unwrap();
        assert_eq!(loaded.state, "recovering_meta");
        assert!(loaded.meta_publish_pending);

        // 2. 即使外部不再写入任何新文件（pending 为空），next_wake_in 仍纳入 next_meta_retry_at，
        //    且在持续占用期间按有界快速退避 [500, 1000, 1500, 2000, 2000]ms 永不放弃。
        let wake = queue
            .next_wake_in(Instant::now(), FILE_QUIET_DEBOUNCE, FILE_MAX_WAIT, true)
            .expect("meta_publish_pending 必须驱动主循环准时唤醒");
        assert!(wake <= Duration::from_millis(2_000));

        let expected_ms = [1_000_u64, 1_500, 2_000, 2_000];
        for (idx, expected) in expected_ms.iter().enumerate() {
            queue.next_meta_retry_at = Some(Instant::now());
            events.clear();
            let recovered = try_recover_meta_publish(
                &data_dir,
                &mut queue,
                PowerPolicy::Full,
                false,
                false,
                false,
                &cancel,
                &cancel,
                &mut |ev| events.push(ev),
                |_dir, _c| {
                    Err(anyhow::anyhow!(
                        "{}: 仍被占用",
                        xs_content::META_PUBLISH_PENDING_MARKER
                    ))
                },
            );
            assert!(!recovered);
            assert!(queue.meta_publish_pending);
            assert_eq!(queue.meta_retry_attempt, (idx as u32) + 2);
            assert!(events.iter().any(|ev| {
                ev["event"] == "content_meta_retry_scheduled" && ev["backoff_ms"] == *expected
            }));
            assert!(!events.iter().any(|ev| ev["event"] == "content_synced"));
        }

        // 3. 释放 content.meta.json 占用后，无需新增文件即自动通过 ensure_meta_published 恢复为 synced！
        queue.next_meta_retry_at = Some(Instant::now());
        events.clear();
        let recovered = try_recover_meta_publish(
            &data_dir,
            &mut queue,
            PowerPolicy::Full,
            false,
            false,
            false,
            &cancel,
            &cancel,
            &mut |ev| events.push(ev),
            |_dir, _c| Ok(Some(9)),
        );
        assert!(recovered);
        assert!(!queue.meta_publish_pending);
        assert_eq!(queue.meta_retry_attempt, 0);
        assert_eq!(queue.next_meta_retry_at, None);
        assert_eq!(queue.last_content_generation, Some(9));
        assert!(events
            .iter()
            .any(|ev| ev["event"] == "content_meta_recovered" && ev["generation"] == 9));
        assert!(events
            .iter()
            .any(|ev| ev["event"] == "content_synced" && ev["state"] == "synced"));

        let synced_snap =
            build_watch_status_snapshot(&queue, &[], &[], PowerStatus::default(), None);
        assert_eq!(synced_snap.state, "synced");
        assert!(!synced_snap.meta_publish_pending);
        assert_eq!(synced_snap.last_content_generation, Some(9));

        // 4. 即使 meta 恢复成功，只要仍有离线根或身份变更根，严禁误发射 content_synced！
        queue.mark_meta_publish_immediate(Instant::now());
        events.clear();
        assert!(try_recover_meta_publish(
            &data_dir,
            &mut queue,
            PowerPolicy::Full,
            true,
            false,
            false,
            &cancel,
            &cancel,
            &mut |ev| events.push(ev),
            |_dir, _c| Ok(Some(10)),
        ));
        assert!(events
            .iter()
            .any(|ev| ev["event"] == "content_meta_recovered" && ev["generation"] == 10));
        assert!(
            !events.iter().any(|ev| ev["event"] == "content_synced"),
            "存在离线根时 meta 恢复后不得误报 content_synced"
        );

        // 5. 批量 reconcile 返回 META_PUBLISH_PENDING 错误时，进入 meta 自愈而非盲目全量重扫。
        let t_batch = Instant::now();
        queue.mark_overflowed("queue_overflow", t_batch);
        let overflow_batch = queue
            .take_ready(
                t_batch + FILE_QUIET_DEBOUNCE,
                FILE_QUIET_DEBOUNCE,
                FILE_MAX_WAIT,
            )
            .unwrap();
        events.clear();
        process_ready_content_batch(
            &ctx,
            overflow_batch,
            &mut queue,
            &mut |ev| events.push(ev),
            |_p, _st| unreachable!(),
            |_d, _on, _off, _sc| {
                Err(anyhow::anyhow!(
                    "{}: content.meta.json 原子替换失败",
                    xs_content::META_PUBLISH_PENDING_MARKER
                ))
            },
        );
        assert!(queue.meta_publish_pending);
        assert!(!queue.overflowed, "仅元数据待补发时不应重新触发整盘重扫");
        assert!(events
            .iter()
            .any(|ev| ev["event"] == "content_meta_retry_scheduled"));
    }

    #[test]
    fn reconcile_enqueues_all_120_locked_files_and_records_scan_stats() {
        let fixture = tempfile::tempdir().unwrap();
        let data_dir = fixture.path().join("data");
        let root = fixture.path().join("docs");
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(&root).unwrap();

        let settings = Settings {
            content_roots: vec![Scope::new(root.to_str().unwrap())],
            content_enabled: true,
            ..Default::default()
        };
        let cancel = AtomicBool::new(false);
        let online_roots = vec![root.clone()];
        let offline_roots: Vec<PathBuf> = Vec::new();
        let ctx = ContentBatchContext {
            dir: &data_dir,
            settings: &settings,
            power_policy: PowerPolicy::Full,
            online_roots: &online_roots,
            offline_roots: &offline_roots,
            all_roots_offline: false,
            has_identity_changed_roots: false,
            scope_cancel: &cancel,
            global_cancel: &cancel,
        };

        let mut queue = ContentSyncQueue::default();
        let t0 = Instant::now();
        queue.mark_overflowed("queue_overflow", t0);
        let batch = queue
            .take_ready(t0 + FILE_QUIET_DEBOUNCE, FILE_QUIET_DEBOUNCE, FILE_MAX_WAIT)
            .unwrap();

        // 构造 120 份临时锁文件：report.failures 按展示上限截断为 100，report.all_failed_paths 保留全量 120 条。
        let mut failures = Vec::new();
        let mut all_failed_paths = Vec::new();
        for i in 0..120 {
            let p = root
                .join(format!("locked_{i:03}.docx"))
                .to_string_lossy()
                .into_owned();
            let err =
                "The process cannot access the file because it is being used by another process. (os error 32)"
                    .to_owned();
            all_failed_paths.push((p.clone(), err.clone()));
            if failures.len() < 100 {
                failures.push(xs_content::BuildFailure {
                    path: p,
                    error: err,
                });
            }
        }

        let mut events = Vec::new();
        process_ready_content_batch(
            &ctx,
            batch,
            &mut queue,
            &mut |ev| events.push(ev),
            |_p, _st| unreachable!(),
            |_d, _on, _off, _sc| {
                Ok(xs_content::BuildReport {
                    published: true,
                    generation: Some(7),
                    durable: true,
                    complete: false,
                    enumerated_files: 150,
                    documents: 25,
                    reused_documents: 10,
                    unsupported: 5,
                    failed: 120,
                    failures,
                    all_failed_paths,
                    ..Default::default()
                })
            },
        );

        assert_eq!(
            queue.retrying_count(),
            120,
            "120 份临时锁定文件必须全部入重试队列，不得在 100 条处截断"
        );
        assert_eq!(queue.failed_count(), 0);
        let stats = queue
            .last_scan_stats
            .as_ref()
            .expect("必须记录 WatchScanStats");
        assert_eq!(stats.enumerated_files, 150);
        assert_eq!(stats.reused_documents, 10);
        assert_eq!(stats.reextracted_documents, 15);
        assert_eq!(stats.skipped_unsupported, 5);

        let rec_ev = events
            .iter()
            .find(|ev| ev["event"] == "content_reconcile")
            .expect("必须发射 content_reconcile 事件");
        assert_eq!(rec_ev["state"], "retrying");
        assert_eq!(rec_ev["retrying_count"], 120);
        assert_eq!(rec_ev["scan_stats"]["enumerated_files"], 150);
        assert_eq!(rec_ev["scan_stats"]["reused_documents"], 10);
        assert_eq!(rec_ev["scan_stats"]["reextracted_documents"], 15);
        assert_eq!(rec_ev["scan_stats"]["skipped_unsupported"], 5);

        let snap = build_watch_status_snapshot(&queue, &[], &[], PowerStatus::default(), None);
        assert_eq!(snap.state, "retrying");
        assert_eq!(snap.retrying_content, 120);
        assert_eq!(snap.last_scan_stats.as_ref(), Some(stats));
    }

    #[test]
    fn root_identity_change_intercepts_replacement_and_all_offline_reports_offline() {
        let fixture = tempfile::tempdir().unwrap();
        let data_dir = fixture.path().join("data");
        let root_a = fixture.path().join("root_a");
        let root_b = fixture.path().join("root_b");
        let root_b_orig = fixture.path().join("root_b_orig");
        let root_b_rogue = fixture.path().join("root_b_rogue");
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(&root_a).unwrap();
        fs::create_dir_all(&root_b).unwrap();
        fs::write(root_a.join("a.txt"), "A 根").unwrap();
        fs::write(root_b.join("b.txt"), "B 原盘").unwrap();

        let settings = Settings {
            roots: vec![
                Scope::new(root_a.to_str().unwrap()),
                Scope::new(root_b.to_str().unwrap()),
            ],
            content_roots: vec![
                Scope::new(root_a.to_str().unwrap()),
                Scope::new(root_b.to_str().unwrap()),
            ],
            content_enabled: true,
            ..Default::default()
        };
        operations::save_settings(&data_dir, &settings).unwrap();

        let mut watcher =
            ScopeWatcher::new_with_content(&settings, std::slice::from_ref(&data_dir))
                .unwrap()
                .with_probe_interval(Duration::from_millis(60));

        // 1. 首次建基线时自动回写 Settings.root_identities，且绝不覆盖已有身份基线。
        let orig_b_id = FileRevision::at_path(&root_b).unwrap().identity;
        persist_initial_root_identities(&data_dir, &watcher).unwrap();
        let persisted = operations::load_settings(&data_dir).unwrap();
        assert_eq!(persisted.root_identity(&root_b), Some(orig_b_id));
        assert!(persisted.root_identity(&root_a).is_some());

        // 2. 同路径替换为全新目录（含 rogue.txt），验证 ScopeWatcher 上报 identity_changed=true，
        //    且严格拦截不入 online_roots、不触发自动名称全量重建、watch_status 暴露 identity_confirm_required。
        fs::rename(&root_b, &root_b_orig).unwrap();
        fs::create_dir_all(&root_b).unwrap();
        let rogue_file = root_b.join("rogue_replacement.txt");
        fs::write(&rogue_file, "未经确认的替换目录文件").unwrap();

        let mut saw_identity_changed = false;
        let deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < deadline {
            if let WatchNotice::RootOnline {
                root,
                identity_changed: true,
            } = watcher.poll_notice(Duration::from_millis(60)).unwrap()
            {
                if same_local_path(&root, &root_b) {
                    saw_identity_changed = true;
                    break;
                }
            }
        }
        assert!(
            saw_identity_changed,
            "同路径替换目录必须上报 identity_changed=true"
        );

        let statuses = watcher.root_statuses();
        let mut tracker = BTreeMap::new();
        let id_changed = sync_identity_changed_roots(&mut tracker, &statuses);
        assert_eq!(id_changed.len(), 1);
        assert!(same_local_path(Path::new(&id_changed[0].path), &root_b));
        assert!(has_identity_changed_name_root(&settings, &id_changed));

        // 验证再次调用 persist_initial_root_identities 绝不会覆写旧基线！
        persist_initial_root_identities(&data_dir, &watcher).unwrap();
        assert_eq!(
            operations::load_settings(&data_dir)
                .unwrap()
                .root_identity(&root_b),
            Some(orig_b_id)
        );

        let pending_id_paths = watcher.pending_identity_roots();
        let (online, offline) = live_root_partition(
            &watcher.online_roots(),
            &watcher.offline_roots(),
            &pending_id_paths,
        );
        assert!(
            !online.iter().any(|p| same_local_path(p, &root_b)),
            "身份变更根绝不允许进入 online_roots"
        );
        assert!(
            offline.iter().any(|p| same_local_path(p, &root_b)),
            "身份变更根必须进入 offline_roots 以保留旧正文索引"
        );
        assert!(
            filter_excluded_roots(std::slice::from_ref(&rogue_file), &pending_id_paths).is_empty(),
            "替代目录内文件路径必须被过滤拦截"
        );

        let queue = ContentSyncQueue::default();
        let snap = build_watch_status_snapshot(
            &queue,
            &statuses,
            &id_changed,
            PowerStatus::default(),
            None,
        );
        assert_eq!(snap.state, "identity_confirm_required");
        assert_eq!(snap.identity_changed_roots.len(), 1);
        assert!(snap.offline_roots.is_empty());

        // 3. 原目录换回后，自动移出 identity_changed_roots 并恢复为 synced。
        fs::rename(&root_b, &root_b_rogue).unwrap();
        fs::rename(&root_b_orig, &root_b).unwrap();
        let mut saw_restored = false;
        let deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < deadline {
            if let WatchNotice::RootOnline {
                root,
                identity_changed: false,
            } = watcher.poll_notice(Duration::from_millis(60)).unwrap()
            {
                if same_local_path(&root, &root_b) {
                    saw_restored = true;
                    break;
                }
            }
        }
        assert!(
            saw_restored,
            "原目录换回后必须自动上报 identity_changed=false"
        );
        let restored_statuses = watcher.root_statuses();
        let restored_changed = sync_identity_changed_roots(&mut tracker, &restored_statuses);
        assert!(restored_changed.is_empty());
        let restored_snap = build_watch_status_snapshot(
            &queue,
            &restored_statuses,
            &restored_changed,
            PowerStatus::default(),
            None,
        );
        assert_eq!(restored_snap.state, "synced");

        // 4. 当全部根均离线时，watch_status.json 必须明确上报 state: "offline"（而非 synced）。
        let all_offline_statuses = vec![
            WatchedRootStatus {
                path: root_a.clone(),
                online: false,
                identity_changed: false,
                last_online_unix: Some(1_760_000_000),
                last_error: Some("目录不存在".into()),
            },
            WatchedRootStatus {
                path: root_b.clone(),
                online: false,
                identity_changed: false,
                last_online_unix: Some(1_760_000_000),
                last_error: Some("目录不存在".into()),
            },
        ];
        let all_offline_snap = build_watch_status_snapshot(
            &queue,
            &all_offline_statuses,
            &[],
            PowerStatus::default(),
            None,
        );
        assert_eq!(all_offline_snap.state, "offline");
        assert_eq!(all_offline_snap.offline_roots.len(), 2);
    }

    #[test]
    fn storage_reserve_has_hysteresis_and_scales_for_small_volumes() {
        let gib = 1u64 << 30;
        assert!(storage_paused(4 * gib - 1, 100 * gib, false));
        assert!(!storage_paused(4 * gib, 100 * gib, false));
        assert!(storage_paused(4 * gib, 100 * gib, true));
        assert!(!storage_paused(5 * gib, 100 * gib, true));
        assert!(storage_paused(gib / 2, 10 * gib, false));
        assert!(!storage_paused(2 * gib, 10 * gib, true));
    }

    #[test]
    fn first_sweep_and_partial_scans_cannot_report_fully_synced() {
        let mut queue = ContentSyncQueue::default();
        queue.schedule_periodic_content(Instant::now());
        assert!(queue.overflowed);
        queue.overflowed = false;
        queue.sweep_running = true;
        assert!(!queue.is_fully_synced(false, false));
        queue.sweep_running = false;
        queue.coverage_gap = true;
        assert!(!queue.is_fully_synced(false, false));
        assert_eq!(
            queue.state_label(PowerPolicy::Full, false, false, false),
            "partial"
        );
    }

    #[test]
    fn periodic_content_does_not_miss_a_later_deadline_or_reset_backoff() {
        let start = Instant::now();
        let mut queue = ContentSyncQueue::default();
        let lag = Duration::from_millis(800);
        queue.last_content_reconcile_at = Some(start + lag);
        queue.schedule_periodic_content(start + RECONCILE);
        assert!(!queue.overflowed);
        let due = start + RECONCILE + lag;
        queue.schedule_periodic_content(due);
        assert_eq!(queue.overflow_reason, Some("periodic_reconcile"));
        queue.schedule_periodic_content(due + FILE_QUIET_DEBOUNCE);
        assert!(
            queue
                .take_ready(
                    due + FILE_QUIET_DEBOUNCE,
                    FILE_QUIET_DEBOUNCE,
                    FILE_MAX_WAIT
                )
                .unwrap()
                .overflowed
        );
        queue.requeue_overflow("watch_error", due + RETRY);
        queue.schedule_periodic_content(due);
        assert_eq!(queue.overflow_reason, Some("watch_error"));
        assert_eq!(queue.overflow_retry_at, Some(due + RETRY));
    }

    #[test]
    fn non_urgent_full_reconcile_respects_cooldown_while_rescan_required_remains_immediate() {
        let t0 = Instant::now();
        let far_future = t0 + RECONCILE;

        // 首次 reconcile 刚完成 2 秒内遇到抖动：必须推迟到 15s 冷却窗口结束，避免 15s 内反复全盘重扫。
        let t_jitter = t0 + Duration::from_secs(2);
        let scheduled = compute_non_urgent_reconcile_at(t_jitter, Some(t0), None, far_future);
        assert_eq!(scheduled, t0 + FULL_RECONCILE_COOLDOWN);

        // 超过 15s 冷却窗口且刚完成增量更新（1s 前）：合并 3s 抖动窗口。
        let t_after_cd = t0 + FULL_RECONCILE_COOLDOWN + Duration::from_secs(5);
        let t_inc = t_after_cd - Duration::from_secs(1);
        let coalesced =
            compute_non_urgent_reconcile_at(t_after_cd, Some(t0), Some(t_inc), far_future);
        assert_eq!(coalesced, t_after_cd + INCREMENTAL_BURST_COALESCE);

        // 超过冷却窗口且无近期增量更新：立即执行。
        let t_idle = t0 + FULL_RECONCILE_COOLDOWN + Duration::from_secs(10);
        let immediate = compute_non_urgent_reconcile_at(t_idle, Some(t0), None, far_future);
        assert_eq!(immediate, t_idle);
    }

    #[test]
    fn observe_settings_emits_root_identities_update_without_cancelling_active_scope() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("docs");
        fs::create_dir_all(&root).unwrap();
        let path = operations::settings_path(fixture.path());
        let mut settings = Settings {
            roots: vec![Scope::new(root.to_str().unwrap())],
            ..Settings::default()
        };
        settings.save(&path).unwrap();

        let stopped = AtomicBool::new(false);
        let pending = Mutex::new(None);
        thread::scope(|threads| {
            let _observer = StopObserver(&stopped);
            threads.spawn(|| observe_settings(&path, &stopped, &stopped, &pending));
            let SettingsUpdate::Authorized(active) = await_settings(&pending) else {
                panic!("初始设置应获得授权");
            };
            assert!(!active.cancel.load(Ordering::Acquire));

            // 仅更新 root_identities（模拟 accept-root-identity 或启动基线回写）：
            // 必须发射 RootIdentitiesUpdated 且绝不取消当前活跃 Authorization！
            let id = FileRevision::at_path(&root).unwrap().identity;
            settings.set_root_identity(&root, id).unwrap();
            settings.save(&path).unwrap();
            let updated = match await_settings(&pending) {
                SettingsUpdate::RootIdentitiesUpdated(updated) => updated,
                SettingsUpdate::Revoked(reason) => panic!("身份更新意外撤权，原因 {reason}"),
                SettingsUpdate::Authorized(_) => panic!("身份更新意外触发了整轮重新授权"),
            };
            assert!(!active.cancel.load(Ordering::Acquire));
            assert_eq!(lookup_identity_in_map(&updated, &root), Some(id));
        });
    }

    #[test]
    fn real_content_meta_lock_triggers_pending_and_auto_recovers_via_ensure_meta_published() {
        let fixture = tempfile::tempdir().unwrap();
        let data_dir = fixture.path().join("data");
        let empty_root = fixture.path().join("empty_content_root");
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(&empty_root).unwrap();

        let settings = Settings {
            content_roots: vec![Scope::new(empty_root.to_str().unwrap())],
            content_enabled: true,
            content_mode: Some(ContentScopeMode::Independent),
            ..Default::default()
        };
        operations::save_settings(&data_dir, &settings).unwrap();

        // 空正文根重建不依赖外部 worker 子进程，直接落盘真实的 content_v2.db 与 content.meta.json。
        let current_exe = std::env::current_exe().unwrap();
        let cancel = AtomicBool::new(false);
        let report = xs_content::rebuild_resilient(
            &data_dir,
            &current_exe,
            &xs_content::BuildOptions::default(),
            &cancel,
        )
        .unwrap();
        assert!(report.published);
        assert_eq!(report.generation, Some(1));
        assert!(!xs_content::content_meta_needs_sync(&data_dir).unwrap());

        // 破坏 content.meta.json 使其落后于 SQLite 权威代次，验证 content_meta_needs_sync 检测为 true。
        let meta_path = data_dir.join("content.meta.json");
        fs::write(&meta_path, b"{\"version\":2,\"generation\":0,\"scope_token\":\"stale\",\"model\":null,\"db_file\":\"content_v2.db\",\"updated_at\":0}").unwrap();
        assert!(xs_content::content_meta_needs_sync(&data_dir).unwrap());

        let mut queue = ContentSyncQueue::default();
        queue.mark_meta_publish_immediate(Instant::now());

        // 在 Windows 上持有无删除/无写共享的只读句柄模拟杀软或外部进程占住 content.meta.json。
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            let lock_handle = fs::OpenOptions::new()
                .read(true)
                .share_mode(1) // FILE_SHARE_READ only: 阻止原子替换
                .open(&meta_path)
                .unwrap();

            let mut events = Vec::new();
            let ok_while_locked = try_recover_meta_publish(
                &data_dir,
                &mut queue,
                PowerPolicy::Full,
                false,
                false,
                false,
                &cancel,
                &cancel,
                &mut |ev| events.push(ev),
                xs_content::ensure_meta_published,
            );
            assert!(
                !ok_while_locked,
                "content.meta.json 被占住期间不得误判恢复成功"
            );
            assert!(queue.meta_publish_pending);
            assert!(!events.iter().any(|ev| ev["event"] == "content_synced"));
            assert!(events
                .iter()
                .any(|ev| ev["event"] == "content_meta_retry_scheduled"));

            drop(lock_handle);
        }

        // 释放占用后无需任何新文件写入，下一次唤醒自动调用真实 ensure_meta_published 恢复为 synced！
        queue.next_meta_retry_at = Some(Instant::now());
        let mut events = Vec::new();
        let recovered = try_recover_meta_publish(
            &data_dir,
            &mut queue,
            PowerPolicy::Full,
            false,
            false,
            false,
            &cancel,
            &cancel,
            &mut |ev| events.push(ev),
            xs_content::ensure_meta_published,
        );
        assert!(
            recovered,
            "释放句柄后应通过真实 ensure_meta_published 自动恢复"
        );
        assert!(!queue.meta_publish_pending);
        assert!(!xs_content::content_meta_needs_sync(&data_dir).unwrap());
        assert_eq!(queue.last_content_generation, Some(1));
        assert!(events
            .iter()
            .any(|ev| ev["event"] == "content_meta_recovered" && ev["generation"] == 1));
        assert!(events
            .iter()
            .any(|ev| ev["event"] == "content_synced" && ev["state"] == "synced"));
    }

    #[test]
    fn r21_transient_error_classification_fresher_event_preservation_and_temp_delete_filter() {
        // 1. 提交前文件变化与拒绝访问必须归类为 TransientLock（自动重试），绝不落入 Permanent
        assert_eq!(
            classify_content_error_message("正文提交前文件已更改或无法读取，请重试"),
            ContentErrorKind::TransientLock
        );
        assert_eq!(
            classify_content_error_message("Access is denied (os error 5)"),
            ContentErrorKind::TransientLock
        );
        assert_eq!(
            classify_content_error_message("Permission denied (os error 13)"),
            ContentErrorKind::TransientLock
        );

        // 2. schedule_transient_retry 不覆盖飞行期间刚到达的更新事件
        let mut queue = ContentSyncQueue::default();
        let target = PathBuf::from(r"C:\docs\live_doc.txt");
        let now = Instant::now();
        queue.pending.insert(
            target.clone(),
            PendingPath {
                first_seen: now,
                last_event: now,
                attempts: 0,
                next_retry_at: None,
                direct: false,
            },
        );
        let res = queue.schedule_transient_retry(
            target.clone(),
            0,
            "正文提交前文件已更改或无法读取，请重试".into(),
            now,
        );
        assert_eq!(res, Some((1, 0)));
        assert!(
            queue.pending[&target].next_retry_at.is_none(),
            "飞行期间新写入的事件不得被旧失败的退避计时覆盖"
        );

        // 3. 删除风暴过滤：临时/构建产物返回 false，常规无扩展名及带点目录（如 dir.v2）保留 true
        let tmp = tempfile::tempdir().unwrap();
        assert!(!content_notice_candidate(
            &tmp.path().join("build.tmp"),
            false
        ));
        assert!(!content_notice_candidate(&tmp.path().join("obj.o"), false));
        assert!(!content_notice_candidate(
            &tmp.path().join("~$report.docx"),
            false
        ));
        assert!(!content_notice_candidate(
            &tmp.path().join("index.lock"),
            false
        ));
        assert!(content_notice_candidate(
            &tmp.path().join("renamed_dir"),
            false
        ));
        assert!(content_notice_candidate(
            &tmp.path().join("archive_dir.v2"),
            false
        ));
    }

    #[test]
    fn r21_partial_sweep_preserves_followup_and_reconcile_errors_backoff_exponentially() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        let root = tmp.path().join("docs");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&root).unwrap();
        let settings = Settings {
            content_roots: vec![Scope::new(root.to_str().unwrap())],
            content_enabled: true,
            ..Default::default()
        };
        let cancel = AtomicBool::new(false);
        let online = vec![root.clone()];
        let offline = Vec::new();
        let ctx = ContentBatchContext {
            dir: &data,
            settings: &settings,
            power_policy: PowerPolicy::Full,
            online_roots: &online,
            offline_roots: &offline,
            all_roots_offline: false,
            has_identity_changed_roots: false,
            scope_cancel: &cancel,
            global_cancel: &cancel,
        };
        let mut queue = ContentSyncQueue::default();
        let mut events = Vec::new();

        // 1. 非完整补扫（complete=false）不得写入 last_content_reconcile_at，防止阻断 15s 名称复核协同补扫
        let batch = ReadyContentBatch {
            items: Vec::new(),
            overflowed: true,
            reason: Some("startup_backfill"),
        };
        process_ready_content_batch(
            &ctx,
            batch,
            &mut queue,
            &mut |v| events.push(v),
            |_, _| unreachable!(),
            |_, _, _, _| {
                Ok(xs_content::BuildReport {
                    published: true,
                    complete: false,
                    generation: Some(1),
                    ..Default::default()
                })
            },
        );
        assert!(queue.last_content_reconcile_at.is_none());

        // 2. PowerDeferred 属于正常延后，不得触发 content_reconcile_error
        events.clear();
        let batch_pd = ReadyContentBatch {
            items: Vec::new(),
            overflowed: true,
            reason: Some("periodic_reconcile"),
        };
        process_ready_content_batch(
            &ctx,
            batch_pd,
            &mut queue,
            &mut |v| events.push(v),
            |_, _| unreachable!(),
            |_, _, _, _| Err(anyhow::Error::new(feed::PowerDeferred)),
        );
        assert!(!events
            .iter()
            .any(|ev| ev["event"] == "content_reconcile_error"));
        assert_eq!(queue.overflow_reason, Some("history_pending"));

        // 3. 连续真实异常走 5 -> 15 -> 45s 指数退避
        let mut backoffs = Vec::new();
        for _ in 0..3 {
            events.clear();
            let batch_err = ReadyContentBatch {
                items: Vec::new(),
                overflowed: true,
                reason: Some("periodic_reconcile"),
            };
            process_ready_content_batch(
                &ctx,
                batch_err,
                &mut queue,
                &mut |v| events.push(v),
                |_, _| unreachable!(),
                |_, _, _, _| Err(anyhow::anyhow!("模拟磁盘读写异常")),
            );
            let err_ev = events
                .iter()
                .find(|ev| ev["event"] == "content_reconcile_error")
                .unwrap();
            backoffs.push(err_ev["backoff_secs"].as_u64().unwrap());
        }
        assert_eq!(backoffs, vec![5, 15, 45]);
    }
}
