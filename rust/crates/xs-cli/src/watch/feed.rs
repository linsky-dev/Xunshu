//! 只持久化应用数据目录内的待提取清单，不复制正文。名称发布不等待文档解析。
//! 对应范围发生变更时废弃旧清单，恢复时重新检查授权、卷身份和当前文件修订。
use super::*;
use std::collections::{HashMap, VecDeque};
use std::io::Read;
use std::sync::atomic::AtomicU64;
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};

/// 溢写队列单调序号，避免 Windows 时间戳粒度较粗时同纳秒覆盖已有 `pending-body-*.json`。
static SPILL_SEQ: AtomicU64 = AtomicU64::new(1);

const PREFIX: &str = "pending-body-";
const MAX_BYTES: u64 = 16 * 1024 * 1024;
/// 内存队列溢出时持久化到 `pending-body-*.json` 的总磁盘空间预算。
const MAX_SPILL_DIR_BYTES: u64 = 32 * 1024 * 1024;
const TRACKED_PATHS: usize = 32_768;
const TRACKED_BYTES: usize = 8 * 1024 * 1024;
const BATCH_SIZE: usize = 32;
/// 生产者跨回调单泳道聚合刷盘阈值，避免按回调产出大量碎文件。
const PRODUCER_CHUNK_SIZE: usize = 512;
/// 共享 I/O 预算稳态读/写速率与退让上限：维持稳态读 ≤ 12 MiB/s、写 ≤ 3 MiB/s，避免自锁饿死历史进度。
const IO_BUDGET_READ_MIB_PER_SEC: u64 = 10;
// 整套程序的 3 MiB/s 包含元数据、状态文件和子进程。补扫写入预留 0.5 MiB/s。
const IO_BUDGET_WRITE_KIB_PER_SEC: u64 = 2560;
const IO_BUDGET_MAX_PAUSE: Duration = Duration::from_secs(4);
// 大文件的一次事务可能写入数十 MiB。单次退让仍保持短时，未抵消的写入留给后续后台批次。
const WRITE_DEBT_LIMIT: Duration = Duration::from_secs(90);
const IO_PAUSE_READ_MIB_PER_SEC: u64 = 10;
const IO_PAUSE_WRITE_MIB_PER_SEC: u64 = 3;
const IO_PAUSE_MAX: Duration = Duration::from_secs(6);
/// 路径去重覆盖表上限（扩至 400 万，消除 130 万截断漏洞）。
const MAX_COVERAGE_OWNERS: usize = 4_000_000;
const MAX_COVERAGE_EXTRA_OWNERS: usize = 1_000_000;
/// 精确路径核对 LRU 容量（由 24 扩至 256，降低大库相邻枚举反复解析 JSON）。
const EXACT_RECENT_CAPACITY: usize = 256;
/// 停机新增/改写急件独立通道刷发阈值与最大攒批间隔（不受 512 攒批与 24 条截断约束）。
const URGENT_CHUNK_SIZE: usize = 32;
const URGENT_FLUSH_INTERVAL: Duration = Duration::from_millis(400);
/// 停机急件与历史持久队列交替推进比例（3 批急件 : 1 批最老持久批，避免饿死老队列）。
const URGENT_TO_DURABLE_RATIO: usize = 3;
/// 单次领取持久批次后最多推进的微事务数与最长时间片，再统一落盘 `.resume` 并让出。
const READER_MAX_TX_PER_CLAIM: usize = 16;
const READER_MAX_TIME_PER_CLAIM: Duration = Duration::from_secs(2);
/// `live_waiting` 置位且未加载重型/OCR 模型时，先让行等待写锁而不立即销毁重开 SQLite。
const READER_LIVE_WAIT_RELEASE_AFTER: Duration = Duration::from_millis(1_500);
/// 历史补扫期间周期消费检索失效正文线索与小步剪枝缺失正文的间隔。
const STALE_HINT_POLL_INTERVAL: Duration = Duration::from_secs(3);
const PRUNE_STEP_INTERVAL: Duration = Duration::from_secs(10);
const PRUNE_STEP_ACTIVE_INTERVAL: Duration = Duration::from_secs(5);
const PRUNE_STEP_MAX_CHECK: usize = 512;

/// 异步 `prepare_recovery` 就绪门闩：将数千份旧清单的读取索引从主监听线程移入后台 `jobs.sweep`，
/// 同时确保 `Producer` 写盘去重前已建立完整 `PathCoverage`（急件通道 `Notice::Urgent` 无需等待门闩）。
pub(super) struct RecoveryGate {
    state: Mutex<Option<bool>>,
    cv: std::sync::Condvar,
}

impl RecoveryGate {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(None),
            cv: std::sync::Condvar::new(),
        })
    }

    pub(super) fn notify(&self, has_pending_batches: bool) {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if guard.is_none() {
            *guard = Some(has_pending_batches);
            self.cv.notify_all();
        }
    }

    /// 阻塞等待 `prepare_recovery` 完成；若期间 `stop` 置位立即返回 `None`。
    pub(super) fn wait(&self, stop: Option<&AtomicBool>) -> Option<bool> {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        loop {
            if let Some(has_pending) = *guard {
                return Some(has_pending);
            }
            if stop.is_some_and(|flag| flag.load(Ordering::Acquire)) {
                return None;
            }
            let (next_guard, _) = self
                .cv
                .wait_timeout(guard, Duration::from_millis(50))
                .unwrap_or_else(|p| p.into_inner());
            guard = next_guard;
        }
    }
}

/// 保证即使异步 `jobs.sweep` 提前退出或异常返回，也必然唤醒门闩避免 `Producer` 死等。
pub(super) struct RecoveryGateGuard(Arc<RecoveryGate>);

impl RecoveryGateGuard {
    pub(super) fn new(gate: Arc<RecoveryGate>) -> Self {
        Self(gate)
    }

    pub(super) fn notify(&self, has_pending_batches: bool) {
        self.0.notify(has_pending_batches);
    }
}

impl Drop for RecoveryGateGuard {
    fn drop(&mut self) {
        self.0.notify(false);
    }
}

/// 切电池/电源策略调整导致的正常延后信号（非异常错误，保留未完成批次待交流电恢复继续）。
#[derive(Debug)]
pub(super) struct PowerDeferred;

impl std::fmt::Display for PowerDeferred {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("电源策略调整，保留未完成批次")
    }
}

impl std::error::Error for PowerDeferred {}

/// 判断错误是否属于切电池/省电导致的正常延后，而非需要报错退避的异常。
pub(super) fn is_power_deferred_error(error: &anyhow::Error) -> bool {
    if error.downcast_ref::<PowerDeferred>().is_some() {
        return true;
    }
    let text = format!("{error:#}");
    text.contains("电源策略调整，保留未完成批次")
}

/// 根据当前电源策略与模型健康状态计算自适应 OCR / 工作簿增量补录计划。
/// 返回 `(ocr_limit, workbook_limit, active_interval, (model_health, model_degraded_reason))`。
pub(super) fn adaptive_upgrade_plan(
    policy: PowerPolicy,
    ocr_enabled: bool,
    semantic_enabled: bool,
) -> (usize, usize, Duration, (String, Option<String>)) {
    let (health, reason) = xs_content::probe_model_health(ocr_enabled, semantic_enabled);
    let ocr_healthy = ocr_enabled
        && health != "unavailable"
        && !reason
            .as_deref()
            .is_some_and(|msg| msg.contains("OCR 模型不可用"));
    match policy {
        PowerPolicy::Full => {
            let ocr_limit = if ocr_healthy { 20 } else { 0 };
            let workbook_limit = 8;
            let interval = if ocr_enabled && !ocr_healthy {
                Duration::from_secs(120)
            } else {
                Duration::from_secs(18)
            };
            (ocr_limit, workbook_limit, interval, (health, reason))
        }
        PowerPolicy::BatteryLight => {
            // 电池模式降频，避免高频 OCR 耗电，仅低频检查工作簿轻升级。
            (0, 8, Duration::from_secs(90), (health, reason))
        }
        PowerPolicy::Deferred => (0, 0, Duration::from_secs(120), (health, reason)),
    }
}

/// 同一监听进程的补扫和实时写入共用一份增量计数，不能各自花完一整份预算。
/// 只在任务边界记账，绝不在持有锁时休眠。最长退让有界，持续前台活动下仍有后台进度。
#[derive(Default)]
pub(super) struct IoBudget {
    previous: Option<(Instant, u64, u64)>,
    read: Duration,
    write: Duration,
}

impl IoBudget {
    /// 共享写入额度只限制后台吞吐，前台保存、退出和暂停无需等待余额恢复。
    pub(super) fn write_wait(&self, now: Instant) -> Duration {
        self.previous.map_or(Duration::ZERO, |(at, _, _)| {
            self.write.saturating_sub(now.saturating_duration_since(at))
        })
    }

    /// 仅对实际产生提取或写库工作的批次执行记账，单次共享退让收敛至 `<= 4s`。
    pub(super) fn sample(&mut self) -> Duration {
        self.observe(Instant::now(), xs_platform::process_io_bytes())
    }

    /// 无变化复用批次或纯页缓存读取时仅推进基线并自然衰减既有债务，
    /// 严禁把 `jobs.name` 的页缓存读取或无变化复用记作写库债务而冻结 `Reader` / `background_after`。
    pub(super) fn advance_baseline(&mut self) {
        self.observe_baseline(Instant::now(), xs_platform::process_io_bytes());
    }

    fn observe_baseline(&mut self, now: Instant, io: Option<(u64, u64)>) {
        let Some((read, write)) = io else {
            *self = Self::default();
            return;
        };
        if let Some((at, r0, w0)) = self.previous.replace((now, read, write)) {
            if read < r0 || write < w0 {
                self.read = Duration::ZERO;
                self.write = Duration::ZERO;
            } else {
                let elapsed = now.saturating_duration_since(at);
                self.read = self.read.saturating_sub(elapsed);
                // 无变化的读批次也可能与实时写事务交错，不能清掉另一线程已经消耗的写额度。
                self.write = Self::charge_writes(self.write, write - w0, elapsed);
            }
        }
    }

    fn charge_writes(previous: Duration, bytes: u64, elapsed: Duration) -> Duration {
        let cost = Duration::from_micros(
            bytes.saturating_mul(1_000_000) / (IO_BUDGET_WRITE_KIB_PER_SEC * 1024),
        );
        previous
            .saturating_add(cost)
            .saturating_sub(elapsed)
            .min(WRITE_DEBT_LIMIT)
    }

    fn observe(&mut self, now: Instant, io: Option<(u64, u64)>) -> Duration {
        let Some((read, write)) = io else {
            *self = Self::default();
            return Duration::ZERO;
        };
        let Some((at, r0, w0)) = self.previous.replace((now, read, write)) else {
            return Duration::ZERO;
        };
        if read < r0 || write < w0 {
            self.read = Duration::ZERO;
            self.write = Duration::ZERO;
            return Duration::ZERO;
        }
        let elapsed = now.saturating_duration_since(at);
        let charge = |old: Duration, bytes: u64, kib: u64| {
            let cost = Duration::from_micros(bytes.saturating_mul(1_000_000) / (kib * 1024));
            old.saturating_add(cost)
                .saturating_sub(elapsed)
                .min(IO_BUDGET_MAX_PAUSE)
        };
        self.read = charge(self.read, read - r0, IO_BUDGET_READ_MIB_PER_SEC * 1024);
        self.write = Self::charge_writes(self.write, write - w0, elapsed);
        self.read.max(self.write).min(IO_BUDGET_MAX_PAUSE)
    }
}

#[test]
fn large_writes_keep_unpaid_cost_between_short_waits() {
    let mut budget = IoBudget::default();
    let t = Instant::now();
    budget.observe(t, Some((0, 0)));
    let mib = 1024 * 1024;
    assert_eq!(budget.observe(t, Some((0, 50 * mib))), IO_BUDGET_MAX_PAUSE);
    assert_eq!(
        budget.write_wait(t + Duration::from_secs(4)),
        Duration::from_secs(16)
    );
    budget.observe_baseline(t + Duration::from_secs(5), Some((200 * mib, 55 * mib)));
    assert_eq!(
        budget.write_wait(t + Duration::from_secs(6)),
        Duration::from_secs(16)
    );
    assert_eq!(
        budget.write_wait(t + Duration::from_secs(22)),
        Duration::ZERO
    );
}

#[test]
fn io_budget_accounts_for_interleaved_work_once_and_recovers_after_idle() {
    let mut budget = IoBudget::default();
    let start = Instant::now();
    let mib = 1024 * 1024;
    assert_eq!(budget.observe(start, Some((0, 0))), Duration::ZERO);
    let t = start + Duration::from_secs(1);
    assert_eq!(
        budget.observe(t, Some((20 * mib, 9 * mib))),
        Duration::from_millis(2600)
    );
    assert_eq!(
        budget.observe(t, Some((20 * mib, 9 * mib))),
        Duration::from_millis(2600)
    );
    assert_eq!(
        budget.observe(t, Some((40 * mib, 9 * mib))),
        Duration::from_secs(3)
    );
    // 无变化复用/页缓存读取调用 observe_baseline 仅推进基线并衰减债务，不新增冻结。
    budget.observe_baseline(t + Duration::from_secs(2), Some((120 * mib, 9 * mib)));
    assert_eq!(
        budget.observe(t + Duration::from_secs(4), Some((120 * mib, 9 * mib))),
        Duration::ZERO
    );
    assert_eq!(
        budget.observe(t + Duration::from_secs(5), Some((u64::MAX, u64::MAX))),
        IO_BUDGET_MAX_PAUSE
    );
    assert_eq!(
        budget.observe(t + Duration::from_secs(6), Some((0, 0))),
        Duration::ZERO
    );
    assert_eq!(
        budget.observe(t + Duration::from_secs(7), None),
        Duration::ZERO
    );
}

// 将实际产生提取或写库的后台批次按传输量温和摊开，单次上限收敛至 6 秒避免进程级自锁。
pub(super) fn io_pause(
    before: Option<(u64, u64)>,
    after: Option<(u64, u64)>,
    elapsed: Duration,
) -> Duration {
    let (Some((r0, w0)), Some((r1, w1))) = (before, after) else {
        return Duration::ZERO;
    };
    let read_ms =
        r1.saturating_sub(r0).saturating_mul(1000) / (IO_PAUSE_READ_MIB_PER_SEC * 1024 * 1024);
    let write_ms =
        w1.saturating_sub(w0).saturating_mul(1000) / (IO_PAUSE_WRITE_MIB_PER_SEC * 1024 * 1024);
    Duration::from_millis(read_ms.max(write_ms))
        .saturating_sub(elapsed)
        .min(IO_PAUSE_MAX)
}

#[cfg(test)]
#[test]
fn large_writes_yield_more_and_bad_counters_do_not_block() {
    let zero = Some((0, 0));
    let burst = Some((0, 15 * 1024 * 1024));
    assert_eq!(
        io_pause(zero, burst, Duration::from_secs(1)),
        Duration::from_secs(4)
    );
    assert_eq!(io_pause(burst, zero, Duration::ZERO), Duration::ZERO);
    assert_eq!(io_pause(None, burst, Duration::ZERO), Duration::ZERO);
    assert_eq!(
        io_pause(zero, Some((u64::MAX, u64::MAX)), Duration::ZERO),
        IO_PAUSE_MAX
    );
}

#[derive(Clone, Default)]
pub(super) struct Pending(Arc<Mutex<PathCoverage>>, Arc<Mutex<HistoryState>>);

/// 60 秒滚动窗口的单秒统计桶（最多 60 个桶，常数级内存）。
#[derive(Clone, Debug, Default)]
struct MinuteBucket {
    sec: u64,
    processed: u64,
    updated: u64,
    unchanged: u64,
    failed: u64,
}

/// 近 60 秒正文处理滚动统计窗口（汇总历史补扫与实时通道）。
#[derive(Clone, Debug, Default)]
struct MinuteWindow {
    buckets: VecDeque<MinuteBucket>,
}

impl MinuteWindow {
    fn prune(&mut self, now_sec: u64) {
        if self.buckets.back().is_some_and(|b| b.sec > now_sec) {
            self.buckets.clear();
            return;
        }
        let cutoff = now_sec.saturating_sub(59);
        while self.buckets.front().is_some_and(|b| b.sec < cutoff) {
            self.buckets.pop_front();
        }
    }

    fn record(&mut self, now_sec: u64, processed: u64, updated: u64, unchanged: u64, failed: u64) {
        if processed == 0 && updated == 0 && unchanged == 0 && failed == 0 {
            return;
        }
        self.prune(now_sec);
        if let Some(last) = self.buckets.back_mut().filter(|b| b.sec == now_sec) {
            last.processed = last.processed.saturating_add(processed);
            last.updated = last.updated.saturating_add(updated);
            last.unchanged = last.unchanged.saturating_add(unchanged);
            last.failed = last.failed.saturating_add(failed);
        } else {
            self.buckets.push_back(MinuteBucket {
                sec: now_sec,
                processed,
                updated,
                unchanged,
                failed,
            });
        }
    }

    fn totals(&mut self, now_sec: u64) -> (u64, u64, u64, u64) {
        self.prune(now_sec);
        let mut processed = 0u64;
        let mut updated = 0u64;
        let mut unchanged = 0u64;
        let mut failed = 0u64;
        for b in &self.buckets {
            processed = processed.saturating_add(b.processed);
            updated = updated.saturating_add(b.updated);
            unchanged = unchanged.saturating_add(b.unchanged);
            failed = failed.saturating_add(b.failed);
        }
        (processed, updated, unchanged, failed)
    }
}

/// 从 `pending-body-{run_nanos:032x}-{seq:016x}.json` 文件名解析批次创建时的 Unix 秒级时间戳。
fn batch_created_unix_secs(path: &Path) -> Option<u64> {
    let name = path
        .file_name()?
        .to_str()?
        .strip_prefix(PREFIX)?
        .strip_suffix(".json")?;
    let (run_hex, seq_hex) = name.split_once('-')?;
    if run_hex.len() == 32
        && seq_hex.len() == 16
        && run_hex
            .bytes()
            .chain(seq_hex.bytes())
            .all(|c| c.is_ascii_hexdigit())
    {
        let nanos = u128::from_str_radix(run_hex, 16).ok()?;
        let secs = (nanos / 1_000_000_000) as u64;
        if secs > 0 {
            return Some(secs);
        }
    }
    None
}

#[derive(Default)]
struct HistoryState {
    ready: bool,
    remaining: usize,
    /// 换轮/重新索引旧清单期间保留上次已知的待处理数，防止 UI 观测到数字与 null 之间跳变。
    last_known_pending: Option<usize>,
    /// 规范化路径去重后的唯一待处理数估计。
    unique_pending: Option<usize>,
    /// 本轮历史补扫已处理的文件条目数。
    round_processed: u64,
    /// 跨轮累计已处理的文件条目数（换轮不归零，仅在切换授权范围时重置）。
    cumulative_processed: u64,
    /// 本进程内新发现并落盘待处理的非重叠历史路径累计数。
    discovered_new: u64,
    /// 历史补扫中确认未变更直接复用的文档累计数。
    confirmed_unchanged: u64,
    /// 历史补扫中实际重新抽取/更新的文档累计数。
    actually_updated: u64,
    /// 当前各历史清单 `.resume` 中 deferred 重试条目总数。
    deferred_total: usize,
    /// 换轮期间保留上次已知 deferred 重试数，避免界面闪跳归零。
    last_known_deferred: usize,
    batch_deferred: BTreeMap<PathBuf, usize>,
    /// 活跃历史批次的 `(created_unix_secs, path)` 有序索引，O(1) 获取最老待处理批次创建时间。
    batch_timestamps: BTreeSet<(u64, PathBuf)>,
    path_timestamps: HashMap<PathBuf, u64>,
    last_known_oldest_batch_unix: Option<u64>,
    /// 近 60 秒滚动统计窗口（汇总历史补扫与实时写入）。
    minute_window: MinuteWindow,
    /// 后台补扫小批提交后实时记录的最新正文索引代次，供 `watch_status.json` 即时刷新。
    last_generation: Option<u64>,
    unreadable: BTreeSet<PathBuf>,
    batches: BTreeMap<PathBuf, usize>,
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub(super) struct HistorySnapshot {
    pub(super) pending: Option<usize>,
    pub(super) unique_pending: Option<usize>,
    pub(super) processed: u64,
    pub(super) round_processed: u64,
    pub(super) cumulative_processed: u64,
    pub(super) discovered_new: u64,
    pub(super) confirmed_unchanged: u64,
    pub(super) actually_updated: u64,
    pub(super) deferred_retrying: usize,
    pub(super) oldest_pending_age_secs: Option<u64>,
    pub(super) minute_processed: u64,
    pub(super) minute_updated: u64,
    pub(super) minute_unchanged: u64,
    pub(super) minute_failed: u64,
    pub(super) last_generation: Option<u64>,
    pub(super) unreadable: usize,
}

#[derive(Default)]
struct PathCoverage {
    // 哈希仅用于缩小候选范围，真正跳过前重开原清单并逐条核对完整路径。
    owners: HashMap<u64, u32>,
    // 同一路径同时出现在多个旧批次时记录其余活跃 owner，防止主 owner 领取后漏去重。
    extra_owners: HashMap<u64, Vec<u32>>,
    sources: Vec<(PathBuf, FileRevision, Progress)>,
    priorities: BTreeMap<PathBuf, Priority>,
    // 复用已有清单的一次遍历。每类独立限量，避免一批模板挤掉其他文种。
    office_candidates: [Vec<PathBuf>; OFFICE_HINT_LANES],
    redundant: BTreeMap<PathBuf, FileRevision>,
    /// 已在 `index_previous` 阶段清理的过期范围或空清单路径，恢复调度时直接跳过，避免误报 unreadable。
    cleaned: BTreeSet<PathBuf>,
    batches: BTreeMap<PathBuf, usize>,
    active: Vec<bool>,
    by_number: BTreeMap<usize, Vec<PathBuf>>,
    // 只缓存最近核对过的有限批次，避免相邻枚举反复解析同一 JSON。
    exact_recent: VecDeque<(usize, std::collections::HashSet<String>)>,
}

fn canonical_path_key(p: &Path) -> String {
    let raw = p.to_string_lossy();
    if cfg!(windows) {
        let mut out = String::with_capacity(raw.len());
        for ch in raw.chars() {
            if ch == '\\' {
                out.push('/');
            } else if ch.is_ascii() {
                out.push(ch.to_ascii_lowercase());
            } else {
                for lc in ch.to_lowercase() {
                    out.push(lc);
                }
            }
        }
        out
    } else {
        raw.into_owned()
    }
}

/// 零堆分配计算规范化路径哈希提示，避免百万级路径去重时反复分配临时 `String`。
fn path_hint(p: &Path) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    let raw = p.to_string_lossy();
    if cfg!(windows) {
        for ch in raw.chars() {
            if ch == '\\' {
                '/'.hash(&mut h);
            } else if ch.is_ascii() {
                ch.to_ascii_lowercase().hash(&mut h);
            } else {
                for lc in ch.to_lowercase() {
                    lc.hash(&mut h);
                }
            }
        }
    } else {
        raw.hash(&mut h);
    }
    h.finish()
}

pub(super) fn office(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            !ext.eq_ignore_ascii_case("txt") && xs_content::supports_extension(ext, false)
        })
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(super) enum Priority {
    Common,
    Office,
    Other,
}

// 重定向之后旧目录可能仍有文件。只用于已授权清单的排序，不据此枚举目录或放宽授权。
fn history_roots() -> Vec<xs_platform::Scope> {
    let roots = xs_platform::suggested_roots();
    #[cfg(windows)]
    if let Some(profile) = std::env::var_os("USERPROFILE") {
        return with_profile_folders(roots, Path::new(&profile));
    }
    roots
}

#[cfg(any(windows, test))]
fn with_profile_folders(
    mut roots: Vec<xs_platform::Scope>,
    profile: &Path,
) -> Vec<xs_platform::Scope> {
    if profile.is_absolute() {
        for name in ["Desktop", "Documents", "Downloads"] {
            let path = profile.join(name);
            if let Some(s) = path.to_str() {
                if !roots
                    .iter()
                    .any(|r| same_local_path(&path, Path::new(&r.path)))
                {
                    roots.push(xs_platform::Scope::new(s));
                }
            }
        }
    }
    roots
}

// 待办中已保存本地绝对路径。对百万条记录分类时避免为每个根反复规范化和分配路径。
fn common_bucket(path: &Path, common: &[xs_platform::Scope]) -> Option<usize> {
    #[cfg(windows)]
    {
        let text = path.to_str()?;
        common.iter().position(|root| {
            let base = root.path.trim_end_matches(['\\', '/']);
            text.get(..base.len())
                .is_some_and(|start| start.eq_ignore_ascii_case(base))
                && matches!(text.as_bytes().get(base.len()), None | Some(b'\\' | b'/'))
        })
    }
    #[cfg(not(windows))]
    common.iter().position(|root| path.starts_with(&root.path))
}

// 常用文件、办公模板和纯文本各有固定名额。大批 TXT 不会挤掉 CSV、TSV 或其余格式，
// 总候选量也不会超过原先恢复窗口的 12,288 条。
const OFFICE_HINT_LANES: usize = 7;
const OFFICE_HINTS_PER_LANE: [usize; OFFICE_HINT_LANES] = [2048, 2048, 2048, 2048, 1024, 512, 512];
// 每轮优先给四类核心办公材料两次机会，三类文本各有一次固定机会。
const OFFICE_HINT_ORDER: [usize; 11] = [0, 1, 2, 3, 0, 1, 2, 3, 4, 5, 6];

#[test]
fn redirected_documents_keep_legacy_priority_without_matching_neighbors() {
    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path().join("用户");
    let new_path = dir.path().join("已迁移");
    let roots = with_profile_folders(
        vec![xs_platform::Scope::new(new_path.to_str().unwrap())],
        &profile,
    );
    let roots = with_profile_folders(roots, &profile);
    assert_eq!(roots.len(), 4);
    assert_eq!(priority(&new_path.join("新.txt"), &roots), Priority::Common);
    assert_eq!(
        priority(&profile.join("Documents").join("旧.md"), &roots),
        Priority::Common
    );
    assert_eq!(
        priority(&profile.join("Documents2").join("邻居.md"), &roots),
        Priority::Other
    );
}

fn priority(path: &Path, common: &[xs_platform::Scope]) -> Priority {
    if common_bucket(path, common).is_some() {
        Priority::Common
    } else if office(path) {
        Priority::Office
    } else {
        Priority::Other
    }
}

#[derive(Default)]
struct Schedule {
    missing_office: VecDeque<PathBuf>,
    queues: [VecDeque<PathBuf>; 3],
    selections: usize,
    end: Option<bool>,
    // 在旧清单中按常用目录各取少量轻型文档。原清单和断点仍是唯一完成凭证。
    common_hints: VecDeque<PathBuf>,
    hint_turn: usize,
    /// 停机期间新增或原地改写的高优急件队列（独立于旧批，不受 24 条截断与旧批去重阻挡）。
    urgent_queue: VecDeque<Vec<PathBuf>>,
    heavy_urgent: VecDeque<PathBuf>,
    light_streak: usize,
    /// 连续消费急件的计数：与最老持久批次按 3:1 交替推进，既快速追赶停机编辑又不饿死老队列。
    urgent_streak: usize,
}

impl Schedule {
    fn push(&mut self, p: Priority, path: PathBuf) {
        self.queues[p as usize].push_back(path);
    }

    fn push_urgent(&mut self, paths: Vec<PathBuf>) {
        // 大量新归档不能挡住后面的普通停机改写。重文档每次只领一个，保留轮转机会。
        let (heavy, light): (Vec<_>, Vec<_>) = paths.into_iter().partition(|p| single_document(p));
        self.heavy_urgent.extend(heavy);
        if !light.is_empty() {
            self.urgent_queue.push_back(light);
        }
    }

    fn has_urgent(&self) -> bool {
        !self.urgent_queue.is_empty() || !self.heavy_urgent.is_empty()
    }

    /// 当存在急件时按 `3:1` 交替弹出急件与最老持久批次；无急件时返回 `None` 走常规调度。
    fn pop_urgent_or_durable(&mut self) -> Option<Notice> {
        if !self.has_urgent() {
            self.urgent_streak = 0;
            return None;
        }
        if self.any() && self.urgent_streak >= URGENT_TO_DURABLE_RATIO {
            self.urgent_streak = 0;
            if let Some((path, lane)) = self.pop_oldest() {
                return Some(Notice::Batch(path, lane));
            }
        }
        self.urgent_streak += 1;
        if self.urgent_queue.is_empty() || self.light_streak >= URGENT_TO_DURABLE_RATIO {
            if let Some(path) = self.heavy_urgent.pop_front() {
                self.light_streak = 0;
                // 只合并相邻的 ZIP 候选，实际大小在根身份验证后判断。
                if is_zip(&path) && self.heavy_urgent.front().is_some_and(|p| is_zip(p)) {
                    return Some(Notice::Urgent(vec![
                        path,
                        self.heavy_urgent.pop_front().unwrap(),
                    ]));
                }
                return Some(Notice::Urgent(vec![path]));
            }
        }
        self.light_streak = self.light_streak.saturating_add(1);
        self.urgent_queue.pop_front().map(Notice::Urgent)
    }

    /// 弹出三个优先级泳道队头中文件名（即时间戳序号）最老的一份持久批次，确保老队列不被饿死。
    fn pop_oldest(&mut self) -> Option<(PathBuf, Priority)> {
        let lanes = [Priority::Common, Priority::Office, Priority::Other];
        let oldest_idx = (0..3)
            .filter_map(|i| self.queues[i].front().map(|p| (i, p)))
            .min_by(|(_, a), (_, b)| a.file_name().cmp(&b.file_name()))
            .map(|(i, _)| i)?;
        self.queues[oldest_idx]
            .pop_front()
            .map(|p| (p, lanes[oldest_idx]))
    }

    fn pop(&mut self) -> Option<(PathBuf, Priority)> {
        // 优先处理常用目录和办公文件，每四次至少尝试一份普通批次。
        let order = match self.selections % 4 {
            1 => [1, 0, 2],
            3 => [2, 0, 1],
            _ => [0, 1, 2],
        };
        self.selections = self.selections.wrapping_add(1);
        let lanes = [Priority::Common, Priority::Office, Priority::Other];
        order
            .into_iter()
            .find_map(|i| self.queues[i].pop_front().map(|p| (p, lanes[i])))
    }

    fn any(&self) -> bool {
        self.queues.iter().any(|q| !q.is_empty())
    }

    /// 每两轮插入一批轻型常用文档，其余轮仍读取持久队列。每组全部候选
    /// 都会留在队列中，首轮或某次事务的大小不能成为回填上限。
    fn take_common_hints(&mut self) -> Option<Vec<PathBuf>> {
        self.hint_turn = self.hint_turn.wrapping_add(1);
        if self.common_hints.is_empty() || (self.hint_turn % 2 == 0 && self.any()) {
            return None;
        }
        let n = self.common_hints.len().min(16);
        Some(self.common_hints.drain(..n).collect())
    }
}

#[test]
fn urgent_changes_yield_to_history_without_blocking_small_files_on_archives() {
    let mut schedule = Schedule::default();
    schedule.push(Priority::Other, "old.json".into());
    schedule.push_urgent(
        (0..1500)
            .map(|n| PathBuf::from(format!("{n}.zip")))
            .collect(),
    );
    for n in 0..5 {
        schedule.push_urgent(vec![PathBuf::from(format!("{n}.txt"))]);
    }
    for n in 0..3 {
        assert!(
            matches!(schedule.pop_urgent_or_durable(), Some(Notice::Urgent(p))
            if p == vec![PathBuf::from(format!("{n}.txt"))])
        );
    }
    assert!(matches!(
        schedule.pop_urgent_or_durable(),
        Some(Notice::Batch(..))
    ));
    assert!(
        matches!(schedule.pop_urgent_or_durable(), Some(Notice::Urgent(p))
        if p == vec![PathBuf::from("0.zip"), PathBuf::from("1.zip")])
    );
}

#[test]
fn common_hints_keep_all_129_and_share_time_with_durable_batches() {
    let mut schedule = Schedule::default();
    schedule.push(Priority::Other, PathBuf::from("durable.json"));
    schedule.common_hints = (0..129)
        .map(|i| PathBuf::from(format!("{i}.txt")))
        .collect();
    let mut rest = Vec::new();
    rest.extend(schedule.take_common_hints().unwrap());
    assert_eq!(rest.len(), 16);
    assert!(schedule.take_common_hints().is_none());
    assert!(schedule.pop().is_some());
    while let Some(paths) = schedule.take_common_hints() {
        assert!(paths.len() <= 16);
        rest.extend(paths);
    }
    assert_eq!(rest.len(), 129);
    assert!(schedule.common_hints.is_empty());
}

impl PathCoverage {
    fn add(
        &mut self,
        batch: &Path,
        paths: &[PathBuf],
        revision: FileRevision,
        progress: Progress,
        common: &[xs_platform::Scope],
    ) {
        let index = self.active.len();
        self.batches.insert(batch.to_owned(), index);
        self.active.push(true);
        let mut best = Priority::Other;
        for (i, path) in paths.iter().enumerate() {
            if !progress.is_pending(i) {
                continue;
            }
            if best != Priority::Common {
                best = best.min(priority(path, common));
            }
            let hint = path_hint(path);
            if let Some(&first_owner) = self.owners.get(&hint) {
                if first_owner != index as u32
                    && self.extra_owners.len() < MAX_COVERAGE_EXTRA_OWNERS
                {
                    let extras = self.extra_owners.entry(hint).or_default();
                    if extras.len() < 4 && !extras.contains(&(index as u32)) {
                        extras.push(index as u32);
                    }
                }
            } else if self.owners.len() < MAX_COVERAGE_OWNERS {
                self.owners.insert(hint, index as u32);
            }
        }
        self.priorities.insert(batch.to_owned(), best);
        self.sources.push((batch.to_owned(), revision, progress));
    }

    fn covered(&mut self, paths: &[PathBuf]) -> Vec<bool> {
        let mut hits = vec![false; paths.len()];
        let mut groups = BTreeMap::<usize, Vec<usize>>::new();
        for (i, p) in paths.iter().enumerate() {
            let hint = path_hint(p);
            if let Some(&owner) = self.owners.get(&hint) {
                if self.active[owner as usize] {
                    groups.entry(owner as usize).or_default().push(i);
                }
            }
            if let Some(extras) = self.extra_owners.get(&hint) {
                for &owner in extras {
                    if self.active[owner as usize] {
                        groups.entry(owner as usize).or_default().push(i);
                    }
                }
            }
        }
        for (owner, ids) in groups {
            let (file, rev, progress) = &self.sources[owner];
            // 缓存命中仍须确认原清单修订，修改、移除或读取失败不能成为覆盖证明。
            let cached = self.exact_recent.iter().position(|(idx, _)| *idx == owner);
            let exact = if let Some(pos) = cached {
                let (_, exact) = self.exact_recent.remove(pos).expect("缓存位置有效");
                if FileRevision::at_path(file).ok().as_ref() != Some(rev) {
                    continue;
                }
                exact
            } else {
                let Ok((chunk, actual)) = read_batch(file) else {
                    continue;
                };
                if *rev != actual {
                    continue;
                }
                chunk
                    .paths
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| progress.is_pending(*i))
                    .map(|(_, p)| canonical_path_key(p))
                    .collect()
            };
            for i in ids {
                if !hits[i] && exact.contains(&canonical_path_key(&paths[i])) {
                    hits[i] = true;
                }
            }
            self.exact_recent.push_back((owner, exact));
            if self.exact_recent.len() > EXACT_RECENT_CAPACITY {
                self.exact_recent.pop_front();
            }
        }
        hits
    }
}

impl Pending {
    pub(super) fn history(&self) -> HistorySnapshot {
        let mut h = self.1.lock().unwrap_or_else(|p| p.into_inner());
        let now_sec = unix_now_secs();
        let (minute_processed, minute_updated, minute_unchanged, minute_failed) =
            h.minute_window.totals(now_sec);
        let pending = if h.ready {
            Some(h.remaining)
        } else {
            h.last_known_pending
        };
        let unique_pending = if h.ready {
            h.unique_pending.or(Some(h.remaining))
        } else {
            h.unique_pending.or(h.last_known_pending)
        };
        let deferred_retrying = if h.ready {
            h.deferred_total
        } else {
            h.last_known_deferred
        };
        let oldest_unix = if h.ready {
            h.batch_timestamps.first().map(|(ts, _)| *ts)
        } else {
            h.batch_timestamps
                .first()
                .map(|(ts, _)| *ts)
                .or(h.last_known_oldest_batch_unix)
        };
        let oldest_pending_age_secs = if pending.is_some_and(|n| n > 0) {
            oldest_unix.map(|ts| now_sec.saturating_sub(ts))
        } else {
            None
        };
        HistorySnapshot {
            pending,
            unique_pending,
            processed: h.cumulative_processed,
            round_processed: h.round_processed,
            cumulative_processed: h.cumulative_processed,
            discovered_new: h.discovered_new,
            confirmed_unchanged: h.confirmed_unchanged,
            actually_updated: h.actually_updated,
            deferred_retrying,
            oldest_pending_age_secs,
            minute_processed,
            minute_updated,
            minute_unchanged,
            minute_failed,
            last_generation: h.last_generation,
            unreadable: h.unreadable.len(),
        }
    }

    /// 记录后台补扫刚提交的最新正文索引代次，避免长补扫结束前 `last_content_generation` 长期滞后。
    pub(super) fn record_generation(&self, gen: u64) {
        let mut h = self.1.lock().unwrap_or_else(|p| p.into_inner());
        if h.last_generation.is_none_or(|cur| gen > cur) {
            h.last_generation = Some(gen);
        }
    }

    /// 记录新发现并实际写入的新历史待办路径数量（已排除旧批覆盖）。
    pub(super) fn record_discovered(&self, count: u64) {
        if count == 0 {
            return;
        }
        let mut h = self.1.lock().unwrap_or_else(|p| p.into_inner());
        h.discovered_new = h.discovered_new.saturating_add(count);
    }

    /// 记录某份历史清单当前 `.resume` 中的 `deferred` 重试条目数。
    fn record_deferred(&self, path: &Path, deferred_count: usize) {
        let mut h = self.1.lock().unwrap_or_else(|p| p.into_inner());
        let prev = if deferred_count == 0 {
            h.batch_deferred.remove(path)
        } else {
            h.batch_deferred.insert(path.to_owned(), deferred_count)
        }
        .unwrap_or_default();
        h.deferred_total = h
            .deferred_total
            .saturating_sub(prev)
            .saturating_add(deferred_count);
        if h.ready {
            h.last_known_deferred = h.deferred_total;
        }
    }

    /// 记录历史补扫单次微事务的真实产出：区分复用未变更、实际更新与失败，并写入 60 秒滚动窗口。
    fn record_history_outcome(&self, processed: u64, updated: u64, unchanged: u64, failed: u64) {
        let mut h = self.1.lock().unwrap_or_else(|p| p.into_inner());
        h.confirmed_unchanged = h.confirmed_unchanged.saturating_add(unchanged);
        h.actually_updated = h.actually_updated.saturating_add(updated);
        h.minute_window
            .record(unix_now_secs(), processed, updated, unchanged, failed);
    }

    /// 记录实时正文通道的产出至 60 秒滚动窗口（不混入历史补扫累计字段）。
    pub(super) fn record_live_outcome(
        &self,
        processed: u64,
        updated: u64,
        unchanged: u64,
        failed: u64,
    ) {
        let mut h = self.1.lock().unwrap_or_else(|p| p.into_inner());
        h.minute_window
            .record(unix_now_secs(), processed, updated, unchanged, failed);
    }

    /// 开启新一轮历史补扫：保留跨轮累计处理数、发现/更新/复用计数、60s 窗口与上次已知待处理数，
    /// 防止 UI 计数归零或跳变 null。
    pub(super) fn begin_round(&self) {
        {
            let mut h = self.1.lock().unwrap_or_else(|p| p.into_inner());
            if h.ready {
                h.last_known_pending = Some(h.remaining);
                h.last_known_deferred = h.deferred_total;
                h.last_known_oldest_batch_unix = h.batch_timestamps.first().map(|(ts, _)| *ts);
            }
            h.ready = false;
            h.remaining = 0;
            h.round_processed = 0;
            h.deferred_total = 0;
            h.batch_deferred.clear();
            h.batch_timestamps.clear();
            h.path_timestamps.clear();
            h.unreadable.clear();
            h.batches.clear();
        }
        *self.0.lock().unwrap_or_else(|p| p.into_inner()) = PathCoverage::default();
    }

    /// 原子提交本轮旧清单索引结果，一次性切换 `ready` 与 `unique_pending`，消除中间态跳变。
    fn finish_index(&self, unique_count: usize) {
        let mut h = self.1.lock().unwrap_or_else(|p| p.into_inner());
        h.ready = true;
        h.last_known_pending = Some(h.remaining);
        h.last_known_deferred = h.deferred_total;
        h.last_known_oldest_batch_unix = h.batch_timestamps.first().map(|(ts, _)| *ts);
        h.unique_pending = Some(unique_count.min(h.remaining));
    }

    fn unreadable(&self, path: &Path) {
        self.1
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .unreadable
            .insert(path.to_owned());
    }

    pub(super) fn discovery_failed(&self) {
        // 目录本身无法枚举时仍报告未知，区别于持久队列已经清空。
        self.unreadable(Path::new(""));
    }

    fn record(&self, path: &Path, count: usize, committed: bool) {
        let mut h = self.1.lock().unwrap_or_else(|p| p.into_inner());
        let previous = if count == 0 {
            if let Some(ts) = h.path_timestamps.remove(path) {
                h.batch_timestamps.remove(&(ts, path.to_owned()));
            }
            if let Some(prev_def) = h.batch_deferred.remove(path) {
                h.deferred_total = h.deferred_total.saturating_sub(prev_def);
            }
            h.batches.remove(path)
        } else {
            if !h.path_timestamps.contains_key(path) {
                if let Some(ts) = batch_created_unix_secs(path) {
                    h.path_timestamps.insert(path.to_owned(), ts);
                    h.batch_timestamps.insert((ts, path.to_owned()));
                }
            }
            h.batches.insert(path.to_owned(), count)
        }
        .unwrap_or_default();
        h.remaining = h.remaining.saturating_sub(previous).saturating_add(count);
        let remaining = h.remaining;
        let ready = h.ready;
        if ready {
            h.last_known_pending = Some(remaining);
            h.last_known_deferred = h.deferred_total;
            h.last_known_oldest_batch_unix = h.batch_timestamps.first().map(|(ts, _)| *ts);
        }
        if committed {
            let done = previous.saturating_sub(count);
            h.round_processed = h.round_processed.saturating_add(done as u64);
            h.cumulative_processed = h.cumulative_processed.saturating_add(done as u64);
            if ready {
                if let Some(unique) = h.unique_pending.as_mut() {
                    *unique = unique.saturating_sub(done).min(remaining);
                }
            }
        } else if count > previous && ready {
            let added = count - previous;
            if let Some(unique) = h.unique_pending.as_mut() {
                *unique = unique.saturating_add(added).min(remaining);
            }
        }
        if ready && remaining == 0 {
            h.unique_pending = Some(0);
        }
        h.unreadable.remove(path);
    }

    /// 新写出的 `pending-body-*.json` 立即登记入覆盖图，避免同轮后续回调重复写入相同路径。
    fn register_written_batch(
        &self,
        batch: &Path,
        paths: &[PathBuf],
        common: &[xs_platform::Scope],
    ) {
        let Ok(revision) = FileRevision::at_path(batch) else {
            return;
        };
        let progress = Progress {
            queue: revision,
            db: None,
            next: 0,
            deferred: Vec::new(),
            done_ahead: Vec::new(),
        };
        let mut coverage = self.0.lock().unwrap_or_else(|p| p.into_inner());
        coverage.add(batch, paths, revision, progress, common);
    }

    fn claim(&self, path: &Path) {
        let mut coverage = self.0.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(&index) = coverage.batches.get(path) {
            coverage.active[index] = false;
            coverage.exact_recent.retain(|(owner, _)| *owner != index);
        }
        if let Some(number) = batch_number(path) {
            if let Some(files) = coverage.by_number.get_mut(&number) {
                files.retain(|file| file != path);
            }
        }
    }

    #[cfg(test)]
    fn requeue(&self, path: &Path, progress: Progress) {
        self.requeue_with_done(path, progress, &[]);
    }

    /// 让出未消费完的批次时更新其进度并保持覆盖有效；
    /// 绝不清空其他 255 份批次的 `exact_recent` LRU，且若已知刚完成路径则原地剔除避免重读 JSON。
    fn requeue_with_done(&self, path: &Path, progress: Progress, completed_keys: &[String]) {
        let mut coverage = self.0.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(&index) = coverage.batches.get(path) {
            coverage.sources[index].2 = progress;
            coverage.active[index] = true;
            if !completed_keys.is_empty() {
                if let Some((_, cached)) = coverage
                    .exact_recent
                    .iter_mut()
                    .find(|(owner, _)| *owner == index)
                {
                    for key in completed_keys {
                        cached.remove(key);
                    }
                    return;
                }
            }
            coverage.exact_recent.retain(|(owner, _)| *owner != index);
        }
    }

    fn index_previous(
        &self,
        previous: &[PathBuf],
        scope: &str,
        db: Option<FileIdentity>,
        ocr: bool,
        stop: &AtomicBool,
    ) {
        let mut paths = PathCoverage::default();
        let mut unique_hints = std::collections::HashSet::new();
        let common = history_roots();
        for batch in previous {
            if let Some(number) = batch_number(batch) {
                paths
                    .by_number
                    .entry(number)
                    .or_default()
                    .push(batch.clone());
            }
        }
        // 恢复列表按出栈次序建表。只以尚未领取的旧批次作为新批次的覆盖证明。
        for batch in previous {
            if stop.load(Ordering::Acquire) {
                return;
            }
            let Ok((chunk, revision)) = read_batch(batch) else {
                self.unreadable(batch);
                continue;
            };
            if chunk.scope != scope {
                // 范围已变更的过期旧清单立即清理，避免持续残留占用磁盘或干扰调度。
                let _ = clear_batch(batch);
                paths.cleaned.insert(batch.clone());
                if let Some(files) = batch_number(batch).and_then(|n| paths.by_number.get_mut(&n)) {
                    files.retain(|file| file != batch);
                }
                continue;
            }
            let mut progress = Progress::load(batch, revision, db, chunk.paths.len());
            progress.skip_non_office(&chunk.paths, ocr);
            let pending_paths: Vec<PathBuf> = chunk
                .paths
                .iter()
                .enumerate()
                .filter(|(i, _)| progress.is_pending(*i))
                .map(|(_, p)| p.clone())
                .collect();
            if pending_paths.is_empty() {
                // 空批或已全部消费完毕的旧批直接清理。
                let _ = clear_batch(batch);
                paths.cleaned.insert(batch.clone());
                if let Some(files) = batch_number(batch).and_then(|n| paths.by_number.get_mut(&n)) {
                    files.retain(|file| file != batch);
                }
                continue;
            }
            // 即便旧批已被部分消费，只要其全部未完成路径均已被其他活跃旧批覆盖，也标记为冗余清理。
            if pending_paths
                .iter()
                .all(|p| paths.owners.contains_key(&path_hint(p)))
                && paths.covered(&pending_paths).into_iter().all(|b| b)
            {
                paths.redundant.insert(batch.clone(), revision);
                if let Some(files) = batch_number(batch).and_then(|n| paths.by_number.get_mut(&n)) {
                    files.retain(|file| file != batch);
                }
                continue;
            }
            self.record(batch, pending_paths.len(), false);
            self.record_deferred(batch, progress.deferred.len());
            for p in &pending_paths {
                if unique_hints.insert(path_hint(p)) {
                    if let Some(lane) = primary_office_lane(p) {
                        if paths.office_candidates[lane].len() < OFFICE_HINTS_PER_LANE[lane] {
                            paths.office_candidates[lane].push(p.clone());
                        }
                    }
                }
            }
            paths.add(batch, &chunk.paths, revision, progress, &common);
        }
        *self.0.lock().unwrap_or_else(|p| p.into_inner()) = paths;
        self.finish_index(unique_hints.len());
    }

    // 领取与查重共用一把锁。只跳过仍未领取的路径，读取端之后会重新核对当前修订。
    // 已有覆盖图时按完整路径比较，枚举顺序或批号变化后仍可去重。
    fn exclude_pending(&self, paths: &mut Vec<PathBuf>) {
        let mut coverage = self.0.lock().unwrap_or_else(|p| p.into_inner());
        let mut covered = coverage.covered(paths).into_iter();
        paths.retain(|_| !covered.next().unwrap_or(false));
    }

    // 大于路径内存窗口的清单，仍可按稳定的批号与完整内容合并。
    // 读文件时不持锁，命中后重新确认未领取，避免消费旧版本时遗漏新修订。
    fn has_identical_batch(&self, number: usize, bytes: &[u8]) -> bool {
        let files = self
            .0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .by_number
            .get(&number)
            .cloned()
            .unwrap_or_default();
        files.iter().any(|path| {
            if !matches!(FileRevision::at_path(&progress_path(path)), Err(xs_platform::PlatformError::Io { source, .. }) if source.kind() == ErrorKind::NotFound) {
                return false;
            }
            let Ok(file) = xs_platform::open_local_read(path) else { return false };
            let mut old = Vec::new();
            file.take(bytes.len() as u64 + 1).read_to_end(&mut old).is_ok()
                && old == bytes
                && self.0.lock().unwrap_or_else(|p| p.into_inner()).by_number
                    .get(&number).is_some_and(|pending| pending.contains(path))
        })
    }
}

fn batch_number(path: &Path) -> Option<usize> {
    usize::from_str_radix(path.file_stem()?.to_str()?.rsplit_once('-')?.1, 16).ok()
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Chunk {
    scope: String,
    paths: Vec<PathBuf>,
}

const LIVE_FILE: &str = "live-resume-v1.json";

// 正常退出时，尚未交给写入器或正在处理的实时通知需要单独保存。
// 启动后重新经过实时队列的授权与电源检查，重复处理依靠文件修订去重。
pub(super) fn save_live(dir: &Path, scope: &str, paths: Vec<PathBuf>) -> Result<()> {
    let file = dir.join(LIVE_FILE);
    if paths.is_empty() {
        if file.exists() {
            xs_platform::remove_local_file(&file)?;
        }
        return Ok(());
    }
    let bytes = serde_json::to_vec(&Chunk {
        scope: scope.to_owned(),
        paths,
    })?;
    anyhow::ensure!(bytes.len() as u64 <= MAX_BYTES, "实时通知断点超出预算");
    xs_platform::atomic_write_local(&file, &bytes, true)?;
    Ok(())
}

pub(super) fn restore_live(dir: &Path, scope: &str) -> Vec<PathBuf> {
    match read_batch(&dir.join(LIVE_FILE)) {
        Ok((chunk, _)) if chunk.scope == scope => chunk.paths,
        _ => Vec::new(),
    }
}

#[cfg(test)]
#[test]
fn live_resume_replays_only_matching_scope_until_drained() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = vec![tmp.path().join("新建材料.md")];
    save_live(tmp.path(), "a", paths.clone()).unwrap();
    assert!(restore_live(tmp.path(), "b").is_empty());
    assert_eq!(restore_live(tmp.path(), "a"), paths);
    save_live(tmp.path(), "a", Vec::new()).unwrap();
    assert!(restore_live(tmp.path(), "a").is_empty());
}

fn read_batch(path: &Path) -> Result<(Chunk, FileRevision)> {
    let file = xs_platform::open_local_read(path)?;
    let revision = FileRevision::from_file(&file)?;
    anyhow::ensure!(revision.size <= MAX_BYTES, "正文待办超过大小限制");
    let mut data = Vec::new();
    file.take(MAX_BYTES + 1).read_to_end(&mut data)?;
    anyhow::ensure!(data.len() as u64 <= MAX_BYTES, "正文待办超过大小限制");
    Ok((serde_json::from_slice(&data)?, revision))
}

fn progress_path(path: &Path) -> PathBuf {
    path.with_extension("resume")
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Progress {
    queue: FileRevision,
    db: Option<FileIdentity>,
    next: usize,
    deferred: Vec<usize>,
    /// 优先处理的工作已提交，但中间仍有普通路径未检查。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    done_ahead: Vec<usize>,
}

impl Progress {
    fn load(path: &Path, queue: FileRevision, db: Option<FileIdentity>, len: usize) -> Self {
        let stored = (|| {
            let mut data = Vec::new();
            xs_platform::open_local_read(&progress_path(path))
                .ok()?
                .take(32_769)
                .read_to_end(&mut data)
                .ok()?;
            if data.len() > 32_768 {
                return None;
            }
            serde_json::from_slice::<Self>(&data).ok()
        })();
        stored
            .filter(|p| {
                p.queue == queue
                    && p.db.is_some()
                    && p.db == db
                    && p.next <= len
                    && p.deferred.len() <= p.next
                    && p.deferred.iter().all(|i| *i < p.next)
                    && p.deferred.windows(2).all(|w| w[0] < w[1])
                    && p.done_ahead.iter().all(|i| *i > p.next && *i < len)
                    && p.done_ahead.windows(2).all(|w| w[0] < w[1])
            })
            .unwrap_or(Self {
                queue,
                db,
                next: 0,
                deferred: Vec::new(),
                done_ahead: Vec::new(),
            })
    }

    fn persist(&self, path: &Path) -> Result<()> {
        xs_platform::atomic_write_local(&progress_path(path), &serde_json::to_vec(self)?, true)?;
        Ok(())
    }

    /// 只推进已明确排除的路径。保留混合清单中的办公文件、停机时尚未完成的项及离线重试项。
    fn skip_non_office(&mut self, paths: &[PathBuf], ocr: bool) {
        let ignored: Vec<_> = paths
            .iter()
            .enumerate()
            .filter_map(|(i, p)| {
                (self.is_pending(i)
                    && !xs_content::supports_extension(
                        p.extension().and_then(|e| e.to_str()).unwrap_or_default(),
                        ocr,
                    ))
                .then_some(i)
            })
            .collect();
        if !ignored.is_empty() {
            self.advance(&ignored, Vec::new());
        }
    }

    fn is_pending(&self, i: usize) -> bool {
        if i < self.next {
            self.deferred.binary_search(&i).is_ok()
        } else {
            self.done_ahead.binary_search(&i).is_err()
        }
    }

    fn pending_count(&self, len: usize) -> usize {
        len - self.next - self.done_ahead.len() + self.deferred.len()
    }

    fn advance(&mut self, checked: &[usize], mut deferred: Vec<usize>) {
        // 单批索引始终升序。未成功的超前条目仍保持待办，避免越过空洞。
        deferred.sort_unstable();
        let mut advanced = self.next;
        while self.done_ahead.binary_search(&advanced).is_ok()
            || checked.binary_search(&advanced).is_ok()
        {
            advanced += 1;
        }
        self.deferred.retain(|i| checked.binary_search(i).is_err());
        self.deferred
            .extend(deferred.iter().copied().filter(|i| *i < advanced));
        self.deferred.sort_unstable();
        self.deferred.dedup();
        self.done_ahead.retain(|i| *i >= advanced);
        self.done_ahead.extend(
            checked
                .iter()
                .copied()
                .filter(|i| *i >= advanced && deferred.binary_search(i).is_err()),
        );
        self.done_ahead.sort_unstable();
        self.done_ahead.dedup();
        self.next = advanced;
    }
}

fn clear_batch(path: &Path) -> Result<()> {
    xs_platform::remove_local_file(path)?;
    // 只在移除原清单后清理游标。异常退出留下的孤立游标不会影响后续清单。
    let resume = progress_path(path);
    if FileRevision::at_path(&resume).is_ok() {
        xs_platform::remove_local_file(&resume)?;
    }
    Ok(())
}
pub(super) enum Notice {
    /// 停机期间新增或原地改写的高优急件（不受 512 攒批、24 条截断与旧批覆盖去重阻挡）。
    Urgent(Vec<PathBuf>),
    Priority(Vec<PathBuf>),
    History(Vec<PathBuf>),
    Window(Vec<PathBuf>),
    Batch(PathBuf, Priority),
    End(bool),
}

// 历史线索没有删除语义。位置只改变本轮处理顺序，损坏、增删或换库都不会跳过文件。
#[derive(Default)]
struct Rotation {
    paths: std::collections::VecDeque<PathBuf>,
    turn: bool,
    offset: usize,
    len: usize,
}

impl Rotation {
    fn begin(&mut self, dir: &Path, mut paths: Vec<PathBuf>) {
        self.len = paths.len();
        if self.len == 0 {
            return;
        }
        let mut bytes = [0u8; 8];
        self.offset = xs_platform::open_local_read(&dir.join("history-offset-v1.bin"))
            .map(|mut file| file.read_exact(&mut bytes).is_ok())
            .ok()
            .filter(|v| *v)
            .map_or(0, |_| {
                (u64::from_le_bytes(bytes) % self.len as u64) as usize
            });
        paths.rotate_left(self.offset);
        self.paths = paths.into();
    }

    fn next(&mut self, has_old: bool) -> Option<Notice> {
        if self.paths.is_empty() || (has_old && !self.turn) {
            return None;
        }
        self.turn = false;
        let count = self.paths.len().min(if has_old { 4 } else { 32 });
        Some(Notice::Window(self.paths.drain(..count).collect()))
    }

    fn committed(&mut self, dir: &Path, count: usize) {
        self.offset = (self.offset + count) % self.len;
        // 只记顺序，不作为持久待办的提交凭据。写入失败时下轮从头复核。
        let _ = xs_platform::atomic_write_local(
            &dir.join("history-offset-v1.bin"),
            &(self.offset as u64).to_le_bytes(),
            true,
        );
    }
}

pub(super) struct Producer {
    pub(super) pending: Pending,
    pub(super) tx: Sender<Notice>,
    scope: String,
    dir: PathBuf,
    run: u128,
    number: usize,
    ocr: bool,
    common: Vec<xs_platform::Scope>,
    /// 上次正文同步基准时间（秒），用于识别停机期间真实新增或同长改写的文件。
    last_synced_at: Option<u64>,
    /// 停机急件独立小批缓冲，凑满 32 条或每 400ms 立即刷发至 `Notice::Urgent`。
    urgent_buffer: Vec<PathBuf>,
    urgent_first_pushed: Option<Instant>,
    urgent_seen: std::collections::HashSet<u64>,
    /// 异步 `prepare_recovery` 就绪门闩：仅在写盘去重前等待，绝不阻挡 `Notice::Urgent`。
    recovery_gate: Option<Arc<RecoveryGate>>,
    stop: Option<Arc<AtomicBool>>,
    /// 按优先级泳道跨回调聚合待写路径，凑满 512 条或 `finish` 时统一刷盘，消除碎文件泛滥。
    buffers: [Vec<PathBuf>; 3],
    failed: bool,
}

impl Producer {
    pub(super) fn start(dir: &Path, token: &str, ocr: bool) -> (Self, Receiver<Notice>) {
        let (tx, rx) = channel();
        let run = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        (
            Self {
                pending: Pending::default(),
                tx,
                scope: token.to_owned(),
                dir: dir.to_owned(),
                run,
                ocr,
                common: history_roots(),
                last_synced_at: None,
                urgent_buffer: Vec::new(),
                urgent_first_pushed: None,
                urgent_seen: std::collections::HashSet::new(),
                recovery_gate: None,
                stop: None,
                number: 0,
                buffers: Default::default(),
                failed: false,
            },
            rx,
        )
    }

    /// 配置上次正文同步基准时间，启用停机期间新增与原地改写（含定时间戳改写）的急件通道。
    pub(super) fn with_last_synced_at(mut self, last_synced_at: Option<u64>) -> Self {
        self.last_synced_at = last_synced_at.filter(|&ts| ts > 0);
        self
    }

    /// 绑定异步 `prepare_recovery` 门闩，使 `flush_lane_chunk` 在旧清单索引完成后再执行覆盖去重。
    pub(super) fn with_recovery_gate(mut self, gate: Arc<RecoveryGate>) -> Self {
        self.recovery_gate = Some(gate);
        self
    }

    /// 更新当前生产者所属线程的取消标志（供后台任务启动后注入其 `Task::stop`）。
    pub(super) fn set_stop(&mut self, stop: Arc<AtomicBool>) {
        self.stop = Some(stop);
    }

    fn flush_urgent(&mut self) {
        if self.urgent_buffer.is_empty() {
            return;
        }
        let batch = std::mem::take(&mut self.urgent_buffer);
        self.urgent_first_pushed = None;
        let _ = self.tx.send(Notice::Urgent(batch));
    }

    /// 判断扫描条目是否属于停机期间新增或改写（含同长度+恢复旧 mtime 的原地覆写）。
    fn is_downtime_urgent(
        entry: &xs_platform::FileEntry,
        path: &Path,
        ext: &str,
        cutoff_secs: i64,
        cutoff_ticks: i64,
    ) -> bool {
        if !xs_content::supports_extension(ext, true) {
            return false;
        }
        if entry.modified >= cutoff_secs {
            return true;
        }
        // 优先复用扫描已获取的 `FileRevision.changed`（零额外系统调用），缺失时调用 `file_change_time_ticks`。
        let change_ticks = entry
            .revision
            .map(|rev| {
                rev.changed
                    .seconds
                    .saturating_mul(10_000_000)
                    .saturating_add((rev.changed.nanoseconds / 100) as i64)
            })
            .or_else(|| xs_platform::file_change_time_ticks(path));
        change_ticks.is_some_and(|ticks| ticks >= cutoff_ticks)
    }

    fn wait_recovery_ready(&self) -> bool {
        let Some(gate) = &self.recovery_gate else {
            return true;
        };
        gate.wait(self.stop.as_deref()).is_some()
    }

    // 每次启动仅发送一次。优先批来自本轮枚举，重启时重新生成，避免反复写入旧待办。
    pub(super) fn start_priority(&mut self, mut paths: Vec<PathBuf>) {
        paths.retain(|p| {
            xs_content::supports_extension(
                p.extension().and_then(|v| v.to_str()).unwrap_or_default(),
                self.ocr,
            )
        });
        // 常用目录已收录的大文件不应长期占据首批名额。优先处理尚无记录的轻型文档。
        let _ = xs_content::retain_unaccounted_hints(&self.dir, &mut paths);
        paths.sort_by_key(|p| single_document(p));
        let _ = self.tx.send(Notice::Priority(paths));
    }

    fn flush_lane_chunk(&mut self, lane: Priority, part: Vec<PathBuf>) -> xs_platform::Result<()> {
        if part.is_empty() {
            return Ok(());
        }
        if !self.wait_recovery_ready() {
            self.failed = true;
            return Err(xs_platform::PlatformError::InvalidSettings(
                "历史待办恢复已取消，停止写入新批次".into(),
            ));
        }
        self.number += 1;
        let orig_len = part.len();
        let mut paths = part;
        self.pending.exclude_pending(&mut paths);
        // 批内按规范化路径去重，防止跨回调同一文件重复写入同一清单。
        let mut seen = std::collections::HashSet::with_capacity(paths.len());
        paths.retain(|p| seen.insert(canonical_path_key(p)));
        if paths.is_empty() {
            return Ok(());
        }
        let unchanged = paths.len() == orig_len;
        let path = self.dir.join(format!(
            "{PREFIX}{:032x}-{:016x}.json",
            self.run, self.number
        ));
        let payload = Chunk {
            scope: self.scope.clone(),
            paths,
        };
        let bytes = serde_json::to_vec(&payload).map_err(|_| {
            self.failed = true;
            xs_platform::PlatformError::InvalidSettings("正文待办序列化失败".into())
        })?;
        if unchanged && self.pending.has_identical_batch(self.number, &bytes) {
            return Ok(());
        }
        if bytes.len() as u64 > MAX_BYTES {
            self.failed = true;
            return Err(xs_platform::PlatformError::InvalidSettings(
                "正文待办超出大小上限".into(),
            ));
        }
        // 使用 durable=true 落盘清单再推进名称断点，防止掉电时名称游标领先于未落盘的正文待办。
        if let Err(err) = xs_platform::atomic_write_local(&path, &bytes, true) {
            self.failed = true;
            return Err(err);
        }
        self.pending.record(&path, payload.paths.len(), false);
        self.pending.record_discovered(payload.paths.len() as u64);
        self.pending
            .register_written_batch(&path, &payload.paths, &self.common);
        let _ = self.tx.send(Notice::Batch(path, lane));
        Ok(())
    }

    pub(super) fn push(&mut self, entries: &[xs_platform::FileEntry]) -> xs_platform::Result<()> {
        if self.failed {
            return Err(xs_platform::PlatformError::InvalidSettings(
                "正文待办未保存，停止推进名称断点".into(),
            ));
        }
        if !self.dir.is_dir() {
            self.failed = true;
            return Err(xs_platform::PlatformError::InvalidSettings(
                "正文待办目录不可用，停止推进名称断点".into(),
            ));
        }
        let urgent_cutoff = self.last_synced_at.map(|ts| {
            let secs = ts.saturating_sub(120) as i64;
            (secs, secs.saturating_mul(10_000_000))
        });
        for entry in entries.iter().filter(|e| !e.is_dir) {
            let path = PathBuf::from(&entry.path);
            let ext = path
                .extension()
                .and_then(|v| v.to_str())
                .unwrap_or_default();
            // 名称仍全量收录，正文只排入当前启用的办公类型。
            if !xs_content::supports_extension(ext, self.ocr) || is_ephemeral_temp_path(&path) {
                continue;
            }
            // 停机新增或改写（含同长定时间戳覆写）直接进入独立高优通道，不受 512 攒批与旧批覆盖去重阻挡。
            if let Some((cutoff_secs, cutoff_ticks)) = urgent_cutoff {
                if Self::is_downtime_urgent(entry, &path, ext, cutoff_secs, cutoff_ticks) {
                    let hint = path_hint(&path);
                    if self.urgent_seen.len() < 100_000 && self.urgent_seen.insert(hint) {
                        self.urgent_buffer.push(path.clone());
                        self.urgent_first_pushed.get_or_insert_with(Instant::now);
                        if self.urgent_buffer.len() >= URGENT_CHUNK_SIZE {
                            self.flush_urgent();
                        }
                    }
                }
            }
            let lane = priority(&path, &self.common);
            self.buffers[lane as usize].push(path);
        }
        if !self.urgent_buffer.is_empty()
            && self
                .urgent_first_pushed
                .is_some_and(|at| at.elapsed() >= URGENT_FLUSH_INTERVAL)
        {
            self.flush_urgent();
        }
        for lane in [Priority::Common, Priority::Office, Priority::Other] {
            while self.buffers[lane as usize].len() >= PRODUCER_CHUNK_SIZE {
                let tail = self.buffers[lane as usize].split_off(PRODUCER_CHUNK_SIZE);
                let chunk = std::mem::replace(&mut self.buffers[lane as usize], tail);
                self.flush_lane_chunk(lane, chunk)?;
            }
        }
        Ok(())
    }

    /// 刷出所有急件缓冲与泳道缓冲区内剩余未满 512 条的正文待办。
    pub(super) fn flush(&mut self) -> xs_platform::Result<()> {
        self.flush_urgent();
        if self.failed {
            return Err(xs_platform::PlatformError::InvalidSettings(
                "正文待办未保存，停止推进名称断点".into(),
            ));
        }
        for lane in [Priority::Common, Priority::Office, Priority::Other] {
            let buffered = std::mem::take(&mut self.buffers[lane as usize]);
            for part in buffered.chunks(PRODUCER_CHUNK_SIZE) {
                self.flush_lane_chunk(lane, part.to_vec())?;
            }
        }
        Ok(())
    }

    pub(super) fn finish(mut self, complete: bool) {
        self.flush_urgent();
        if !self.failed && self.flush().is_err() {
            self.failed = true;
        }
        let _ = self.tx.send(Notice::End(complete && !self.failed));
    }
}

/// 内存实时队列溢出落盘结果：统计成功溢写与受磁盘预算/非支持路径影响未落盘的条目数。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct SpillOutcome {
    pub(super) spilled: usize,
    pub(super) dropped: usize,
}

/// 内存实时队列超限时，在总磁盘预算内将超限路径按批溢写至 `pending-body-*.json`，避免直接丢弃。
pub(super) fn spill_live_overflow(
    dir: &Path,
    scope: &str,
    paths: &[PathBuf],
    ocr: bool,
    pending: &Pending,
) -> Result<SpillOutcome> {
    if paths.is_empty() || !dir.is_dir() {
        return Ok(SpillOutcome::default());
    }
    let existing = previous(dir).unwrap_or_default();
    let mut used_bytes: u64 = existing
        .iter()
        .filter_map(|p| fs::metadata(p).ok().map(|m| m.len()))
        .sum();
    let mut filtered = Vec::with_capacity(paths.len());
    let mut seen = std::collections::HashSet::with_capacity(paths.len());
    let mut dropped = 0usize;
    for p in paths {
        let supported = xs_content::supports_extension(
            p.extension().and_then(|e| e.to_str()).unwrap_or_default(),
            ocr,
        );
        if !supported {
            // 目录或未知缺失路径无法以单文件清单表达，标记为未溢写以保留后续补扫兜底。
            dropped += 1;
            continue;
        }
        if seen.insert(canonical_path_key(p)) {
            filtered.push(p.clone());
        }
    }
    pending.exclude_pending(&mut filtered);
    if filtered.is_empty() {
        return Ok(SpillOutcome {
            spilled: 0,
            dropped,
        });
    }
    if used_bytes >= MAX_SPILL_DIR_BYTES {
        return Ok(SpillOutcome {
            spilled: 0,
            dropped: dropped + filtered.len(),
        });
    }
    let common = history_roots();
    let run = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let seq_base = SPILL_SEQ.fetch_add(
        (filtered.len().div_ceil(PRODUCER_CHUNK_SIZE) as u64).max(1),
        Ordering::Relaxed,
    );
    let mut spilled = 0usize;
    let total_candidates = filtered.len();
    for (idx, part) in filtered.chunks(PRODUCER_CHUNK_SIZE).enumerate() {
        let payload = Chunk {
            scope: scope.to_owned(),
            paths: part.to_vec(),
        };
        let bytes = serde_json::to_vec(&payload)?;
        let size = bytes.len() as u64;
        if size > MAX_BYTES || used_bytes.saturating_add(size) > MAX_SPILL_DIR_BYTES {
            break;
        }
        let batch_no = seq_base.saturating_add(idx as u64);
        let file = dir.join(format!("{PREFIX}{run:032x}-{batch_no:016x}.json"));
        xs_platform::atomic_write_local(&file, &bytes, true)?;
        used_bytes = used_bytes.saturating_add(size);
        pending.record(&file, payload.paths.len(), false);
        pending.record_discovered(payload.paths.len() as u64);
        pending.register_written_batch(&file, &payload.paths, &common);
        spilled += payload.paths.len();
    }
    dropped += total_candidates.saturating_sub(spilled);
    Ok(SpillOutcome { spilled, dropped })
}

pub(super) fn previous(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for entry in fs::read_dir(dir)? {
        let item = entry?;
        let name = item.file_name();
        let Some(n) = name
            .to_str()
            .and_then(|s| s.strip_prefix(PREFIX))
            .and_then(|s| s.strip_suffix(".json"))
        else {
            continue;
        };
        let Some((a, b)) = n.split_once('-') else {
            continue;
        };
        if a.len() == 32
            && b.len() == 16
            && a.bytes().chain(b.bytes()).all(|c| c.is_ascii_hexdigit())
            && item.file_type()?.is_file()
        {
            paths.push(item.path());
        }
    }
    paths.sort();
    Ok(paths)
}

fn merge(a: &mut xs_content::BuildReport, b: xs_content::BuildReport) {
    a.generation = b.generation.or(a.generation);
    a.published |= b.published;
    a.cancelled |= b.cancelled;
    a.enumerated_files += b.enumerated_files;
    a.documents += b.documents;
    a.segments += b.segments;
    a.reused_documents += b.reused_documents;
    a.unsupported += b.unsupported;
    a.failed += b.failed;
    // 存量失败详情已经提交到正文库，临时占用则仍保存在原清单。限制汇总的内存，
    // 避免几十万份异常文件让常驻监听器缓存整份失败日志。
    a.all_failed_paths.extend(
        b.all_failed_paths
            .into_iter()
            .take(MAX_MAX_PENDING_CONTENT_PATHS.saturating_sub(a.all_failed_paths.len())),
    );
    a.failures.extend(
        b.failures
            .into_iter()
            .take(100usize.saturating_sub(a.failures.len())),
    );
}

/// 后台正文持久化补扫执行结果：将电源策略延后与异常错误明确分离。
#[derive(Debug, Default)]
pub(super) struct SweepReport {
    pub(super) report: xs_content::BuildReport,
    /// 切电池/节能策略导致的正常延后，已保留未完成批次，不得计为 `content_reconcile_error`。
    pub(super) power_deferred: bool,
    /// 补扫期间自适应检查顺带获取的最新模型健康状态。
    pub(super) model_health: Option<(String, Option<String>)>,
}

/// 在启动 `Producer` 前先行索引旧清单、清理过期范围与冗余批后得到的恢复调度计划。
pub(super) struct PreparedRecovery {
    schedule: Schedule,
    has_pending_same_scope: bool,
}

impl PreparedRecovery {
    /// 是否存在尚未消费完毕的同范围历史待办清单（供调度器优先走 `recovery_only` 避免重复全盘枚举）。
    pub(super) fn has_pending_batches(&self) -> bool {
        self.has_pending_same_scope
    }
}

/// 仅改变首批提示顺序。没有进入快队列的文件仍在原持久清单中。
fn primary_office_lane(p: &Path) -> Option<usize> {
    match p.extension()?.to_str()?.to_ascii_lowercase().as_str() {
        "pptx" | "ppt" | "pptm" | "ppsx" | "pps" | "ppsm" | "dps" | "odp" => Some(0),
        "xlsx" | "xls" | "xlsm" | "xlsb" | "et" | "ods" => Some(1),
        "docx" | "doc" | "docm" | "wps" | "odt" | "rtf" | "ofd" | "pdf" | "eml" => Some(2),
        "dot" | "dotx" | "dotm" | "wpt" | "ott" | "xlt" | "xltx" | "xltm" | "ett" | "ots"
        | "pot" | "potx" | "potm" | "dpt" | "otp" => Some(3),
        "txt" => Some(4),
        "csv" => Some(5),
        "tsv" => Some(6),
        _ => None,
    }
}

/// 旧名称快照的优先线索也须按类别轮转，避免此前排在尾部的纯文本持续迟到。
/// 常用目录仍优先，重型归档和图片也保留有限机会。此顺序只影响优先补录。
fn order_history_hints(paths: Vec<PathBuf>, common: &[xs_platform::Scope]) -> Vec<PathBuf> {
    const COMMON: usize = OFFICE_HINT_LANES;
    const OTHER: usize = OFFICE_HINT_LANES + 1;
    let mut groups: [VecDeque<PathBuf>; OFFICE_HINT_LANES + 2] = Default::default();
    let count = paths.len();
    for path in paths {
        let lane = if common_bucket(&path, common).is_some() {
            COMMON
        } else {
            primary_office_lane(&path).unwrap_or(OTHER)
        };
        groups[lane].push_back(path);
    }
    let mut ordered = Vec::with_capacity(count);
    while ordered.len() < count {
        for lane in [COMMON, COMMON]
            .into_iter()
            .chain(OFFICE_HINT_ORDER)
            .chain([OTHER])
        {
            if let Some(path) = groups[lane].pop_front() {
                ordered.push(path);
            }
        }
    }
    ordered
}

#[cfg(test)]
#[test]
fn first_office_pass_includes_deep_slides_without_source_noise() {
    assert_eq!(
        primary_office_lane(Path::new("资料/归档/过去年度/大会.PPTX")),
        Some(0)
    );
    assert_eq!(primary_office_lane(Path::new("表格.et")), Some(1));
    assert_eq!(primary_office_lane(Path::new("文件.ofd")), Some(2));
    for ext in [
        "DOT", "dotx", "dotm", "wpt", "ott", "xlt", "xltx", "xltm", "ett", "ots", "pot", "potx",
        "potm", "dpt", "otp",
    ] {
        assert_eq!(
            primary_office_lane(&PathBuf::from(format!("历史模板.{ext}"))),
            Some(3)
        );
    }
    for (ext, lane) in [("TXT", 4), ("csv", 5), ("tsv", 6)] {
        assert_eq!(
            primary_office_lane(&PathBuf::from(format!("历史附件.{ext}"))),
            Some(lane)
        );
    }
    assert_eq!(primary_office_lane(Path::new("脚本.py")), None);
}

#[cfg(test)]
#[test]
fn history_hint_order_bounds_txt_and_includes_each_office_category() {
    let mut paths: Vec<_> = (0..500)
        .map(|i| PathBuf::from(format!("附件{i}.txt")))
        .collect();
    let samples = [
        "汇报.pptx",
        "统计.xlsx",
        "通知.docx",
        "母版.potx",
        "清单.csv",
        "台账.tsv",
        "档案.zip",
    ];
    paths.extend(samples.into_iter().map(PathBuf::from));
    let ordered = order_history_hints(paths, &[]);
    assert_eq!(ordered.len(), 507);
    for name in samples {
        assert!(ordered[..8].contains(&PathBuf::from(name)), "{name}");
    }
    assert_eq!(ordered[8], PathBuf::from("附件1.txt"));
}

#[cfg(test)]
#[test]
fn recovery_candidates_reserve_separate_slots_without_losing_original_manifest() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp
        .path()
        .join(format!("{PREFIX}{:032x}-{:016x}.json", 1_u128, 1_u64));
    let mut paths: Vec<_> = (0..1100)
        .map(|i| temp.path().join(format!("说明{i}.txt")))
        .collect();
    for ext in ["csv", "tsv"] {
        paths.extend((0..520).map(|i| temp.path().join(format!("记录{i}.{ext}"))));
    }
    for name in ["演示.pptx", "统计.xlsx", "通知.docx", "模板.potx"] {
        paths.push(temp.path().join(name));
    }
    let count = paths.len();
    fs::write(
        &path,
        serde_json::to_vec(&Chunk {
            scope: "test".into(),
            paths,
        })
        .unwrap(),
    )
    .unwrap();
    let pending = Pending::default();
    pending.index_previous(
        &[path.clone()],
        "test",
        None,
        false,
        &AtomicBool::new(false),
    );
    let coverage = pending.0.lock().unwrap();
    for (lane, count) in [1, 1, 1, 1, 1024, 512, 512].into_iter().enumerate() {
        assert_eq!(coverage.office_candidates[lane].len(), count);
    }
    drop(coverage);
    assert_eq!(pending.history().unique_pending, Some(count));
    assert_eq!(read_batch(&path).unwrap().0.paths.len(), count);
}

/// 先于 `Producer` 运行 `index_previous`，清理过期 scope 与冗余清单并建好 `PathCoverage` 去重表。
pub(super) fn prepare_recovery(
    pending: &Pending,
    dir: &Path,
    previous: &[PathBuf],
    scope: &str,
    stop: &AtomicBool,
) -> PreparedRecovery {
    // 读取配置失败时保留图片待办。开启 OCR 会生成新范围并重新枚举扫描图片。
    let ocr = operations::load_settings(dir).map_or(true, |s| s.ocr_enabled);
    pending.index_previous(
        previous,
        scope,
        xs_content::content_db_identity(dir),
        ocr,
        stop,
    );
    let (priorities, redundant, cleaned, mut office_candidates) = {
        let mut coverage = pending.0.lock().unwrap_or_else(|p| p.into_inner());
        (
            std::mem::take(&mut coverage.priorities),
            std::mem::take(&mut coverage.redundant),
            std::mem::take(&mut coverage.cleaned),
            std::mem::take(&mut coverage.office_candidates),
        )
    };
    let mut schedule = Schedule::default();
    for paths in &mut office_candidates {
        if stop.load(Ordering::Acquire)
            || xs_content::retain_missing_office_paths(dir, paths).is_err()
        {
            paths.clear();
        }
        paths.reverse();
    }
    // 按固定次序取候选；即使某类在磁盘上有大量遗漏，也不会阻塞其余类别。
    while office_candidates.iter().any(|paths| !paths.is_empty()) {
        schedule.missing_office.extend(
            OFFICE_HINT_ORDER
                .into_iter()
                .filter_map(|lane| office_candidates[lane].pop()),
        );
    }
    let common = history_roots();
    let mut hints = vec![BTreeSet::new(); common.len()];
    let mut has_pending_same_scope = false;
    for path in previous {
        if cleaned.contains(path) {
            continue;
        }
        if redundant.get(path).is_some_and(|rev| {
            !stop.load(Ordering::Acquire)
                && FileRevision::at_path(path).ok().as_ref() == Some(rev)
                && clear_batch(path).is_ok()
        }) {
            pending.record(path, 0, false);
            continue;
        }
        if let Some(&lane) = priorities.get(path) {
            has_pending_same_scope = true;
            if lane == Priority::Common
                && !stop.load(Ordering::Acquire)
                && hints.iter().any(|group| group.len() < 1024)
            {
                if let Ok((chunk, rev)) = read_batch(path) {
                    if chunk.scope == scope {
                        let progress = Progress::load(
                            path,
                            rev,
                            xs_content::content_db_identity(dir),
                            chunk.paths.len(),
                        );
                        for (i, p) in chunk.paths.into_iter().enumerate() {
                            if !progress.is_pending(i)
                                || single_document(&p)
                                || !xs_content::supports_extension(
                                    p.extension().and_then(|s| s.to_str()).unwrap_or_default(),
                                    false,
                                )
                            {
                                continue;
                            }
                            if let Some(bucket) = common_bucket(&p, &common) {
                                if hints[bucket].len() < 1024 {
                                    hints[bucket].insert(p);
                                }
                            }
                        }
                    }
                }
            }
            schedule.push(lane, path.clone());
        } else {
            schedule.push(Priority::Other, path.clone());
        }
    }
    // 将有限的前置候选按目录轮转；未进入此内存窗口的文件仍由
    // 持久队列按 Common 优先级处理，不需要重新启动。
    let mut groups = Vec::with_capacity(common.len());
    for mut group in hints.into_iter().map(|g| g.into_iter().collect::<Vec<_>>()) {
        let _ = xs_content::retain_unaccounted_hints(dir, &mut group);
        groups.push(VecDeque::from(group));
    }
    while groups.iter().any(|g| !g.is_empty()) {
        for group in &mut groups {
            schedule
                .common_hints
                .extend(group.drain(..group.len().min(16)));
        }
    }
    PreparedRecovery {
        schedule,
        has_pending_same_scope,
    }
}

fn is_transient_worker_or_ocr_error(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    error.contains("受限进程超过时限")
        || error.contains("受限进程已退出")
        || error.contains("受限进程管道已退出")
        || error.contains("受限进程已关闭响应管道")
        || error.contains("超时")
        || error.contains("时限")
        || lower.contains("timeout")
        || lower.contains("timed out")
        || lower.contains("broken pipe")
}

pub(super) struct Reader {
    pub(super) io_budget: Arc<Mutex<IoBudget>>,
    pub(super) pending: Pending,
    pub(super) incoming: Receiver<Notice>,
    pub(super) previous: Vec<PathBuf>,
    pub(super) scope: String,
    pub(super) gate: Arc<Mutex<()>>,
    pub(super) live_waiting: Arc<AtomicBool>,
    /// 恢复已有清单时不能声称重新核对了整个扫描范围。
    pub(super) recovery_only: bool,
    /// 各授权根已确认的卷/目录身份基线，读取前用于拒绝身份已变根的自动入库。
    pub(super) root_identities: BTreeMap<String, FileIdentity>,
    /// 若调用方已在启动 `Producer` 前完成 `prepare_recovery`，直接复用其调度表避免二次扫描。
    pub(super) prepared: Option<PreparedRecovery>,
}

fn is_zip(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("zip"))
}

// 重型文档默认单独提交，仅允许相邻小 ZIP 在历史补扫中共用事务。
pub(super) fn single_document(path: &Path) -> bool {
    path.extension()
        .and_then(|s| s.to_str())
        .is_some_and(|ext| {
            [
                "zip", "rar", "7z", "gz", "tar", "tgz", "iso", "pdf", "ofd", "pptx", "xlsx", "xls",
                "doc", "wps", "xz", "bz2", "zst", "cab", "png", "jpg", "jpeg", "tif", "tiff",
                "bmp", "webp", "gif",
            ]
            .iter()
            .any(|s| ext.eq_ignore_ascii_case(s))
        })
}

fn history_batch(paths: &[PathBuf], indices: &[usize], limit: usize) -> usize {
    if limit >= 2 && indices.len() >= 2 && indices[..2].iter().all(|&i| is_zip(&paths[i])) {
        return 2;
    }
    next_batch(paths, indices, limit)
}

pub(super) fn next_batch(paths: &[PathBuf], indices: &[usize], limit: usize) -> usize {
    indices
        .iter()
        .take(limit)
        .position(|&i| single_document(&paths[i]))
        .map_or(indices.len().min(limit), |at| at.max(1))
}

impl Reader {
    fn accept_notice(schedule: &mut Schedule, notice: Notice) -> Option<Notice> {
        match notice {
            Notice::Urgent(paths) => {
                schedule.push_urgent(paths);
                None
            }
            Notice::Batch(path, lane) => {
                schedule.push(lane, path);
                None
            }
            Notice::End(done) => {
                schedule.end = Some(done);
                None
            }
            other => Some(other),
        }
    }

    /// 非阻塞吸收信道中已经到达的 `Urgent` / `Batch` / `End` 通知，避免 `Rotation` 在 `schedule`
    /// 尚未看到已落盘批次或急件时连续独占消费整轮历史窗口并饿死持久化进度与停机追赶。
    fn drain_incoming(&mut self, schedule: &mut Schedule) -> Option<Notice> {
        for _ in 0..256 {
            match self.incoming.try_recv() {
                Ok(notice) => {
                    if let Some(immediate) = Self::accept_notice(schedule, notice) {
                        return Some(immediate);
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    schedule.end.get_or_insert(false);
                    break;
                }
            }
        }
        None
    }

    /// 恢复中的旧普通批次、本轮新办公批次与停机急件拥有统一调度入口：
    /// - 存在停机急件时按 `3:1` 交替推进急件与最老持久批次；
    /// - 弹出持久批次后在消费完成前保留 `PathCoverage` 覆盖去重语义，防止 `Producer` 重复写出正在处理的批次。
    fn next_notice(&mut self, schedule: &mut Schedule) -> Result<Option<Notice>> {
        if let Some(immediate) = self.drain_incoming(schedule) {
            return Ok(Some(immediate));
        }
        if let Some(work) = schedule.pop_urgent_or_durable() {
            return Ok(Some(work));
        }
        if let Some((path, lane)) = schedule.pop() {
            return Ok(Some(Notice::Batch(path, lane)));
        }
        if let Some(end) = schedule.end {
            // End 可能刚被收到，队列和信道均已排空后才结束本轮。
            return Ok(Some(Notice::End(end)));
        }
        match self.incoming.recv_timeout(Duration::from_millis(150)) {
            Ok(notice) => Ok(Self::accept_notice(schedule, notice)),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => Ok(Some(Notice::End(false))),
        }
    }

    fn recover_schedule(&self, dir: &Path, stop: &AtomicBool) -> Schedule {
        prepare_recovery(&self.pending, dir, &self.previous, &self.scope, stop).schedule
    }

    fn verify_root_identity(
        &self,
        path: &Path,
        online: &[PathBuf],
        checked: &mut HashMap<PathBuf, bool>,
    ) -> bool {
        let Some(root) = online
            .iter()
            .filter(|r| xs_platform::local_path_within(path, r).unwrap_or(false))
            .max_by_key(|r| r.components().count())
        else {
            return false;
        };
        *checked.entry(root.clone()).or_insert_with(|| {
            let Ok(rev) = FileRevision::at_path(root) else {
                return false;
            };
            match lookup_identity_in_map(&self.root_identities, root) {
                Some(expected) => rev.identity == expected,
                None => true,
            }
        })
    }

    /// 核验每个在线根的 `root_identities` 基线，未通过核验的根降级划入 `effective_offline` 以防止误删历史正文。
    fn partition_verified_roots(
        &self,
        online: &[PathBuf],
        offline: &[PathBuf],
    ) -> (Vec<PathBuf>, Vec<PathBuf>) {
        let mut verified_online = Vec::with_capacity(online.len());
        let mut effective_offline = offline.to_vec();
        for root in online {
            let identity_ok = FileRevision::at_path(root).ok().is_some_and(|rev| {
                lookup_identity_in_map(&self.root_identities, root)
                    .is_none_or(|expected| rev.identity == expected)
            });
            if identity_ok {
                verified_online.push(root.clone());
            } else if !effective_offline
                .iter()
                .any(|existing| same_local_path(existing, root))
            {
                effective_offline.push(root.clone());
            }
        }
        (verified_online, effective_offline)
    }

    /// 立即消费检索命中并确认失效的正文提示路径，绕过 `recovery_only || incomplete` 限制快速清理。
    fn consume_stale_content_hints(
        &self,
        dir: &Path,
        online: &[PathBuf],
        offline: &[PathBuf],
        total: &mut xs_content::BuildReport,
        last_work: &mut Instant,
        stop: &AtomicBool,
    ) -> Result<()> {
        if stop.load(Ordering::Acquire) {
            return Ok(());
        }
        let stale = xs_content::take_content_stale_hints(dir);
        if stale.is_empty() {
            return Ok(());
        }
        let mut checked = HashMap::new();
        let to_remove: Vec<PathBuf> = stale
            .into_iter()
            .filter(|p| {
                !xs_platform::local_path_within(p, dir).unwrap_or(true)
                    && !offline
                        .iter()
                        .any(|r| xs_platform::local_path_within(p, r).unwrap_or(true))
                    && self.verify_root_identity(p, online, &mut checked)
            })
            .collect();
        if to_remove.is_empty() {
            return Ok(());
        }
        for chunk in to_remove.chunks(4096) {
            if stop.load(Ordering::Acquire) {
                break;
            }
            let _guard = self.gate.lock().unwrap_or_else(|p| p.into_inner());
            match xs_content::remove_missing_files(dir, chunk, stop) {
                Ok(Some(gen)) => {
                    total.generation = Some(gen);
                    total.published = true;
                    self.pending.record_generation(gen);
                    self.pending.record_history_outcome(
                        chunk.len() as u64,
                        chunk.len() as u64,
                        0,
                        0,
                    );
                    *last_work = Instant::now();
                }
                Ok(None) => {}
                Err(err) if is_scope_mismatch_error(&err) => return Err(err),
                Err(err) if xs_content::is_meta_publish_error(&format!("{err:#}")) => {
                    return Err(err);
                }
                Err(_) => {}
            }
        }
        Ok(())
    }

    /// 对已核验 `root_identities` 的在线根执行有界小步缺失正文剪枝（每步最多核验 512 条），
    /// 彻底解耦 `recovery_only || incomplete`，确保百万级长补扫期间已删除文件也能及时出库。
    fn run_prune_missing_step(
        &self,
        dir: &Path,
        online: &[PathBuf],
        offline: &[PathBuf],
        total: &mut xs_content::BuildReport,
        last_work: &mut Instant,
        stop: &AtomicBool,
    ) -> Result<bool> {
        if stop.load(Ordering::Acquire) || xs_platform::current_power_policy() != PowerPolicy::Full
        {
            return Ok(false);
        }
        let (verified_online, effective_offline) = self.partition_verified_roots(online, offline);
        if verified_online.is_empty() {
            return Ok(false);
        }
        let _guard = self.gate.lock().unwrap_or_else(|p| p.into_inner());
        match xs_content::prune_missing_content_step(
            dir,
            &verified_online,
            &effective_offline,
            PRUNE_STEP_MAX_CHECK,
            stop,
        ) {
            Ok(pruned) => {
                if let Some(gen) = pruned.generation {
                    total.generation = Some(gen);
                    self.pending.record_generation(gen);
                }
                total.published |= pruned.published;
                total.cancelled |= pruned.cancelled;
                total.failed += pruned.failed;
                total
                    .all_failed_paths
                    .extend(pruned.all_failed_paths.into_iter().take(
                        MAX_MAX_PENDING_CONTENT_PATHS.saturating_sub(total.all_failed_paths.len()),
                    ));
                if pruned.published {
                    *last_work = Instant::now();
                }
                Ok(pruned.published)
            }
            Err(err) if is_scope_mismatch_error(&err) => Err(err),
            Err(err) if xs_content::is_meta_publish_error(&format!("{err:#}")) => Err(err),
            Err(_) => Ok(false),
        }
    }

    /// 恢复时先兑现真实存在、库中没有记录的轻型办公材料。原始持久队列仍负责最终确认。
    /// 仅在启动时有限运行，不等待整轮归档迁移、名称枚举或其他队列的累计写入冷却。
    pub(super) fn warm_missing_office(
        &mut self,
        dir: &Path,
        online: &[PathBuf],
        offline: &[PathBuf],
        stop: &AtomicBool,
    ) -> Result<()> {
        let Some(prepared) = self.prepared.as_mut() else {
            return Ok(());
        };
        let mut todo = std::mem::take(&mut prepared.schedule.missing_office);
        if todo.is_empty() {
            return Ok(());
        }
        let settings = operations::load_settings(dir)?;
        let accepts = settings.content_filter()?;
        let worker = content_worker_path()?;
        let options = xs_content::BuildOptions {
            strict_fail_fast: false,
            respect_battery: true,
            ..Default::default()
        };
        let mut ingest = xs_content::DurableIngest::new(dir, &worker, &options, stop);
        let mut retry = VecDeque::new();
        let mut processed = 0;
        let start = Instant::now();
        let mut bytes = 0_u64;
        while !todo.is_empty() && processed < 128 && start.elapsed() < Duration::from_secs(90) {
            if stop.load(Ordering::Acquire)
                || xs_platform::current_power_policy() != PowerPolicy::Full
            {
                break;
            }
            let mut roots = HashMap::new();
            let mut batch = Vec::new();
            let mut batch_size = 0;
            for _ in 0..64 {
                let Some(path) = todo.pop_front() else { break };
                if stop.load(Ordering::Acquire)
                    || !accepts(&path, false).unwrap_or(false)
                    || xs_platform::local_path_within(&path, dir).unwrap_or(true)
                    || offline
                        .iter()
                        .any(|r| xs_platform::local_path_within(&path, r).unwrap_or(true))
                    || !online
                        .iter()
                        .any(|r| xs_platform::local_path_within(&path, r).unwrap_or(false))
                    || !self.verify_root_identity(&path, online, &mut roots)
                {
                    continue;
                }
                let Ok(rev) = FileRevision::at_path(&path) else {
                    continue;
                };
                if rev.size > 2 * 1024 * 1024 || bytes + rev.size > 32 * 1024 * 1024 {
                    retry.push_back(path);
                    continue;
                }
                if !batch.is_empty() && batch_size + rev.size > 512 * 1024 {
                    todo.push_front(path);
                    break;
                }
                bytes += rev.size;
                batch_size += rev.size;
                batch.push(path);
                if batch.len() == 4 {
                    break;
                }
            }
            if batch.is_empty() {
                continue;
            }
            // 让前台更新插队。长时间连续通知也要给历史小批一次提交机会。
            let waiting = Instant::now();
            while self.live_waiting.load(Ordering::Acquire)
                && waiting.elapsed() < Duration::from_millis(250)
                && !stop.load(Ordering::Acquire)
            {
                thread::sleep(Duration::from_millis(25));
            }
            if stop.load(Ordering::Acquire) {
                break;
            }
            let before = xs_platform::process_io_bytes();
            let started = Instant::now();
            let result = {
                let _guard = self.gate.lock().unwrap_or_else(|p| p.into_inner());
                ingest.upsert(&batch)
            };
            let report = match result {
                Ok(r) if !r.cancelled => r,
                _ => {
                    retry.extend(batch);
                    break;
                }
            };
            processed += batch.len();
            if let Some(gen) = report.generation {
                self.pending.record_generation(gen);
            }
            self.pending.record_history_outcome(
                (report.documents + report.failed + report.unsupported) as u64,
                report.documents.saturating_sub(report.reused_documents) as u64,
                report.reused_documents as u64,
                report.failed as u64,
            );
            let elapsed = started.elapsed();
            let shared_pause = self
                .io_budget
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .sample();
            let pause = io_pause(before, xs_platform::process_io_bytes(), elapsed)
                .max(elapsed.min(Duration::from_secs(1)))
                .max(shared_pause)
                .max(Duration::from_millis(100));
            let until = Instant::now() + pause;
            while !stop.load(Ordering::Acquire) && Instant::now() < until {
                thread::sleep(
                    until
                        .saturating_duration_since(Instant::now())
                        .min(Duration::from_millis(50)),
                );
            }
        }
        // 首轮跳过的大文件仍需补录，不过优先继续尚未核验的小型办公候选。
        todo.extend(retry);
        if let Some(prepared) = self.prepared.as_mut() {
            prepared.schedule.missing_office = todo;
        }
        Ok(())
    }

    pub(super) fn consume(
        mut self,
        dir: &Path,
        online: &[PathBuf],
        offline: &[PathBuf],
        stop: &AtomicBool,
    ) -> Result<SweepReport> {
        let worker = content_worker_path()?;
        let options = xs_content::BuildOptions {
            strict_fail_fast: false,
            respect_battery: true,
            ..Default::default()
        };
        let mut total = xs_content::BuildReport::default();
        let mut last_model_health: Option<(String, Option<String>)> = None;
        let mut ingest = xs_content::DurableIngest::new(dir, &worker, &options, stop);
        let mut heavy_ingest_loaded = false;
        let mut last_work = Instant::now();
        let mut active_db = xs_content::content_db_identity(dir);
        let mut schedule = match self.prepared.take() {
            Some(prepared) => prepared.schedule,
            None => self.recover_schedule(dir, stop),
        };
        self.previous.clear();
        let common = history_roots();
        let mut rotation = Rotation::default();
        let mut priority_tail = Vec::new();
        let mut incomplete = false;
        let mut revisions = HashMap::<PathBuf, FileRevision>::new();
        let mut revision_bytes = 0;
        let ocr_enabled_for_scope = operations::load_settings(dir)?.ocr_enabled;
        // 旧库中原生演示文稿需要重新补录备注。独立调度，不排在大量历史源码待办后面。
        let mut next_slides = Instant::now();
        // 旧格式拒绝按路径键分片。即使旧记录超过单页，或前一页因离线无法
        // 更新，后续记录也能依次被检查，且不在启动时装载整张失败表。
        let mut office_retry = VecDeque::new();
        let mut office_retry_after: Option<PathBuf> = None;
        let mut office_retry_exhausted = false;
        const OFFICE_RETRY_PAGE_SIZE: usize = 64;
        let mut office_due = VecDeque::new();
        let mut yield_after_upgrade = false;
        let mut next_upgrade = Instant::now();
        let mut next_stale_hint_check = Instant::now() + STALE_HINT_POLL_INTERVAL;
        let mut next_prune_step = Instant::now() + PRUNE_STEP_INTERVAL;

        // 启动后立即消费检索失效提示并执行一轮小步缺失正文剪枝（不再被 recovery_only / incomplete 阻断）。
        if !stop.load(Ordering::Acquire) {
            self.consume_stale_content_hints(
                dir,
                online,
                offline,
                &mut total,
                &mut last_work,
                stop,
            )?;
            let pruned_any = self.run_prune_missing_step(
                dir,
                online,
                offline,
                &mut total,
                &mut last_work,
                stop,
            )?;
            if pruned_any {
                next_prune_step = Instant::now() + PRUNE_STEP_ACTIVE_INTERVAL;
            }
        }

        loop {
            if stop.load(Ordering::Acquire) {
                total.cancelled = true;
                return Ok(SweepReport {
                    report: total,
                    power_deferred: false,
                    model_health: last_model_health,
                });
            }
            // 每轮周期优先吸收信道通知，并定期消费检索失效提示与推进小步剪枝。
            let incoming_immediate = self.drain_incoming(&mut schedule);
            if incoming_immediate.is_none() && !self.live_waiting.load(Ordering::Acquire) {
                xs_platform::pace_background_scan(stop);
            }
            if office_due.is_empty()
                && Instant::now() >= next_slides
                && xs_platform::current_power_policy() == PowerPolicy::Full
            {
                if office_retry.is_empty() && !office_retry_exhausted {
                    match xs_content::newly_supported_office_paths_after(
                        dir,
                        OFFICE_RETRY_PAGE_SIZE,
                        office_retry_after.as_deref(),
                    ) {
                        Ok(paths) => {
                            office_retry_exhausted = paths.len() < OFFICE_RETRY_PAGE_SIZE;
                            if let Some(path) = paths.last() {
                                office_retry_after = Some(path.clone());
                            }
                            office_retry.extend(paths);
                        }
                        // 竞争写锁等临时异常由下一轮扫描继续发现，避免空转阻塞整轮结束。
                        Err(_) => office_retry_exhausted = true,
                    }
                }
                let missing_count = schedule.missing_office.len().min(9);
                let mut missing: Vec<_> = schedule.missing_office.drain(..missing_count).collect();
                // 持久队列可能已先处理原清单中的同一路径；只为仍有真实缺口的候选提取。
                let _ = xs_content::retain_missing_office_paths(dir, &mut missing);
                office_due.extend(missing);
                office_due
                    .extend(xs_content::presentation_upgrade_paths(dir, 5).unwrap_or_default());
                office_due.extend(office_retry.drain(..office_retry.len().min(8)));
                next_slides = Instant::now()
                    + Duration::from_secs(
                        if missing_count > 0 || !office_retry.is_empty() || !office_retry_exhausted
                        {
                            8
                        } else if office_due.is_empty() {
                            180
                        } else {
                            20
                        },
                    );
            }
            if !self.live_waiting.load(Ordering::Acquire) {
                let now = Instant::now();
                if now >= next_stale_hint_check {
                    self.consume_stale_content_hints(
                        dir,
                        online,
                        offline,
                        &mut total,
                        &mut last_work,
                        stop,
                    )?;
                    next_stale_hint_check = Instant::now() + STALE_HINT_POLL_INTERVAL;
                }
                if now >= next_prune_step {
                    let pruned_any = self.run_prune_missing_step(
                        dir,
                        online,
                        offline,
                        &mut total,
                        &mut last_work,
                        stop,
                    )?;
                    next_prune_step = Instant::now()
                        + if pruned_any {
                            PRUNE_STEP_ACTIVE_INTERVAL
                        } else {
                            PRUNE_STEP_INTERVAL
                        };
                }
            }
            // 停机急件与最老持久批次按 3:1 交替优先执行；无急件时再考虑 OCR/工作簿升级与常用目录提示。
            // 旧格式升级不与常用目录的长提示队列混批，不重排信道刚收到的工作。
            let yield_to_history = std::mem::take(&mut yield_after_upgrade);
            let notice = if !yield_to_history
                && incoming_immediate.is_none()
                && !office_due.is_empty()
            {
                yield_after_upgrade = true;
                Some(Notice::Priority(office_due.drain(..).collect()))
            } else if let Some(work) = schedule.pop_urgent_or_durable() {
                // 若刚才从信道吸收了 Priority/History/Window，放回对应结构防止丢失。
                if let Some(extra) = incoming_immediate {
                    match extra {
                        Notice::Priority(paths) => priority_tail.extend(paths),
                        Notice::History(paths) => priority_tail.extend(paths),
                        Notice::Window(paths) => priority_tail.extend(paths),
                        Notice::Urgent(paths) => schedule.push_urgent(paths),
                        Notice::Batch(p, lane) => schedule.push(lane, p),
                        Notice::End(done) => schedule.end = Some(done),
                    }
                }
                Some(work)
            } else if let Some(immediate) = incoming_immediate {
                Some(immediate)
            } else {
                // 启动时先兑现已发现的常用目录缺口。长耗时 OCR 不应反复抢占轻量回填。
                let upgrade = if schedule.common_hints.is_empty() && Instant::now() >= next_upgrade
                {
                    // 已入库记录的升级候选由数据库提供，范围复核仍在 ingest 内执行。
                    // AC 供电按模型健康状态自适应提速（16–24 条 / ~18s，无待办拉长至 120s），电池时降频或延后。
                    let policy = xs_platform::current_power_policy();
                    let (ocr_enabled, semantic_enabled) = operations::load_settings(dir)
                        .map(|s| (s.ocr_enabled, s.semantic_enabled))
                        .unwrap_or((false, false));
                    let (ocr_limit, workbook_limit, active_interval, health) =
                        adaptive_upgrade_plan(policy, ocr_enabled, semantic_enabled);
                    last_model_health = Some(health);
                    let mut paths = if workbook_limit > 0 {
                        xs_content::workbook_upgrade_paths(dir, workbook_limit).unwrap_or_default()
                    } else {
                        Vec::new()
                    };
                    // 每轮至多重提一个旧版截断文件，避免多份大文件同时解码。
                    if workbook_limit > 0 {
                        paths.extend(
                            xs_content::long_text_upgrade_paths(dir, 1).unwrap_or_default(),
                        );
                    }
                    if ocr_limit > 0 {
                        paths.extend(
                            xs_content::ocr_upgrade_paths(dir, ocr_limit).unwrap_or_default(),
                        );
                    }
                    let next_delay = if paths.is_empty() {
                        Duration::from_secs(120)
                    } else {
                        active_interval
                    };
                    next_upgrade = Instant::now() + next_delay;
                    paths.sort_by_cached_key(|p| priority(p, &common));
                    (!paths.is_empty()).then_some(Notice::Priority(paths))
                } else {
                    None
                };
                if let Some(upgrade) = upgrade {
                    Some(upgrade)
                } else if let Some(hints) = schedule.take_common_hints() {
                    Some(Notice::Priority(hints))
                } else {
                    match rotation.next(schedule.any()) {
                        Some(window) => Some(window),
                        None => self.next_notice(&mut schedule)?,
                    }
                }
            };
            let (queued, chunk, rotate, force_verify_content) = match notice {
                None => {
                    if last_work.elapsed() >= Duration::from_secs(3) {
                        ingest.release();
                        heavy_ingest_loaded = false;
                    }
                    continue;
                }
                Some(Notice::Urgent(mut paths)) => {
                    // 停机时间窗与已同步内容会重叠。仅对修订已变化的文件做强制正文核验。
                    if paths.len() > 1 && !paths.iter().any(|p| single_document(p)) {
                        let _ = xs_content::retain_unaccounted_hints(dir, &mut paths);
                    }
                    if paths.is_empty() {
                        // 时间窗重叠发现的未变化文件没有产生实际工作，不占用急件轮转配额。
                        schedule.urgent_streak = schedule.urgent_streak.saturating_sub(1);
                        schedule.light_streak = schedule.light_streak.saturating_sub(1);
                        continue;
                    }
                    (
                        None,
                        Chunk {
                            scope: self.scope.clone(),
                            paths,
                        },
                        false,
                        true,
                    )
                }
                Some(Notice::Priority(mut paths)) => {
                    if paths.len() > 24 {
                        priority_tail.extend(paths.split_off(24));
                    }
                    (
                        None,
                        Chunk {
                            scope: self.scope.clone(),
                            paths,
                        },
                        false,
                        false,
                    )
                }
                Some(Notice::History(mut paths)) => {
                    // 断点之前的名称也可能没有正文。仅作线索，读取仍须通过当前策略。
                    let settings = operations::load_settings(dir)?;
                    paths.retain(|p| {
                        (office(p)
                            || primary_office_lane(p).is_some()
                            || common.iter().any(|r| {
                                xs_platform::local_path_within(p, Path::new(&r.path))
                                    .unwrap_or(false)
                            }))
                            && settings.allows_content(p, false).unwrap_or(false)
                    });
                    // 同组内优先公文 PDF。类别之间轮流给机会。
                    paths.sort_by_key(|p| {
                        !p.extension().is_some_and(|e| e.eq_ignore_ascii_case("pdf"))
                    });
                    priority_tail.extend(order_history_hints(paths, &common));
                    priority_tail.extend(rotation.paths.drain(..));
                    rotation.begin(dir, std::mem::take(&mut priority_tail));
                    continue;
                }
                Some(Notice::Window(paths)) => (
                    None,
                    Chunk {
                        scope: self.scope.clone(),
                        paths,
                    },
                    true,
                    false,
                ),
                Some(Notice::Batch(path, _lane)) => {
                    rotation.turn = true;
                    match read_batch(&path) {
                        Ok((chunk, revision)) => (Some((path, revision)), chunk, false, false),
                        Err(_) => {
                            // 清单读不到或损坏时保留原件并撤销其覆盖，禁止这轮宣称覆盖完毕。
                            self.pending.claim(&path);
                            self.pending.unreadable(&path);
                            incomplete = true;
                            continue;
                        }
                    }
                }
                Some(Notice::End(done)) => {
                    incomplete |= !done;
                    if !priority_tail.is_empty() {
                        rotation.begin(dir, std::mem::take(&mut priority_tail));
                        continue;
                    }
                    // 名称枚举和旧持久批已耗尽时，仍推进独立的旧拒绝分页。
                    // 等待下一批期间接受通知，并保持暂停和退出响应。
                    if xs_platform::current_power_policy() == PowerPolicy::Full
                        && (!office_due.is_empty()
                            || !office_retry.is_empty()
                            || !office_retry_exhausted)
                    {
                        if office_due.is_empty() {
                            thread::sleep(
                                next_slides
                                    .saturating_duration_since(Instant::now())
                                    .min(Duration::from_millis(100)),
                            );
                        }
                        continue;
                    }
                    break;
                }
            };
            if chunk.scope != self.scope {
                if let Some((path, _)) = queued {
                    clear_batch(&path)?;
                    self.pending.claim(&path);
                    self.pending.record(&path, 0, false);
                }
                continue;
            }
            let db = xs_content::content_db_identity(dir);
            anyhow::ensure!(
                active_db.is_none() || db == active_db,
                "补扫期间正文库已更换，保留待办"
            );
            let mut progress = queued
                .as_ref()
                .map(|(path, rev)| Progress::load(path, *rev, db, chunk.paths.len()));
            if let Some(p) = &mut progress {
                p.skip_non_office(&chunk.paths, ocr_enabled_for_scope);
            }
            let mut indices = progress.as_ref().map_or_else(
                || (0..chunk.paths.len()).collect::<Vec<_>>(),
                |p| {
                    (0..chunk.paths.len())
                        .filter(|i| p.is_pending(*i))
                        .collect()
                },
            );
            if let Some((path, _)) = &queued {
                self.pending.record(path, indices.len(), false);
                if let Some(p) = &progress {
                    self.pending.record_deferred(path, p.deferred.len());
                }
                // 旧版本的混合清单也支持先处理办公文件。done_ahead 记录跨越普通路径的
                // 成功条目，使下一轮从真实未完成位置继续，而不是跳过中间普通文件。
                indices.sort_by_cached_key(|&i| priority(&chunk.paths[i], &common));
            }
            // 单次领取允许推进最多 16 个微事务或 2s 再统一落盘 `.resume` 并让出，大幅减少重读与 fsync。
            let batch_size = BATCH_SIZE;
            let mut remaining = indices.as_slice();
            let mut transactions = 0usize;
            let claim_started = Instant::now();
            let mut last_persist = Instant::now();
            let mut dirty_progress = false;
            let mut completed_keys = Vec::new();
            while !remaining.is_empty() {
                let candidates = &remaining[..history_batch(&chunk.paths, remaining, batch_size)];
                // 追加大批量写入前偿还已发生的开销。这里没有持有写锁，实时队列仍可独立工作。
                // 不向同一批反复叠加实时事务的新债务，避免后台被持续的前台写入饿死。
                if !force_verify_content {
                    xs_platform::pace_background_scan(stop);
                    let wait = self
                        .io_budget
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .write_wait(Instant::now());
                    if wait > IO_BUDGET_MAX_PAUSE && heavy_ingest_loaded {
                        ingest.release();
                        heavy_ingest_loaded = false;
                    }
                    let until = Instant::now() + wait;
                    while Instant::now() < until && !stop.load(Ordering::Acquire) {
                        thread::sleep(
                            until
                                .saturating_duration_since(Instant::now())
                                .min(Duration::from_millis(100)),
                        );
                    }
                }
                if stop.load(Ordering::Acquire) {
                    if dirty_progress {
                        if let (Some(p), Some((path, _))) = (&progress, &queued) {
                            let _ = p.persist(path);
                        }
                    }
                    total.cancelled = true;
                    return Ok(SweepReport {
                        report: total,
                        power_deferred: false,
                        model_health: last_model_health,
                    });
                }
                if xs_platform::current_power_policy() != PowerPolicy::Full {
                    // 切电池/节能策略调整属于正常延后：保留未完成清单与游标，绝不按异常错误上报。
                    if dirty_progress {
                        if let (Some(p), Some((path, _))) = (&progress, &queued) {
                            let _ = p.persist(path);
                        }
                    }
                    total.complete = false;
                    return Ok(SweepReport {
                        report: total,
                        power_deferred: true,
                        model_health: last_model_health,
                    });
                }
                // 实时通知优先取得共享写入通道：先等待让行，仅在等待超过 1.5s 或当前已加载
                // OCR/重型解析模型时才调用 `ingest.release()`，避免频繁销毁重开 SQLite。
                if self.live_waiting.load(Ordering::Acquire) {
                    let wait_start = Instant::now();
                    let mut released = false;
                    if heavy_ingest_loaded {
                        ingest.release();
                        heavy_ingest_loaded = false;
                        released = true;
                    }
                    while self.live_waiting.load(Ordering::Acquire) && !stop.load(Ordering::Acquire)
                    {
                        if !released && wait_start.elapsed() >= READER_LIVE_WAIT_RELEASE_AFTER {
                            ingest.release();
                            heavy_ingest_loaded = false;
                            released = true;
                        }
                        thread::sleep(Duration::from_millis(25));
                    }
                    if stop.load(Ordering::Acquire) {
                        if dirty_progress {
                            if let (Some(p), Some((path, _))) = (&progress, &queued) {
                                let _ = p.persist(path);
                            }
                        }
                        total.cancelled = true;
                        return Ok(SweepReport {
                            report: total,
                            power_deferred: false,
                            model_health: last_model_health,
                        });
                    }
                }
                let started = Instant::now();
                let initial_io = xs_platform::process_io_bytes();
                let mut deferred = Vec::new();
                let mut selected = Vec::new();
                let mut missing_paths = Vec::new();
                let mut batch_root_ok = HashMap::new();
                let mut in_memory_unchanged = 0usize;
                // 不能只按文件数限流。多个大源码文件在同一次持锁调用中可能产生数百兆写入。
                // 只使用已验证路径的修订信息。超出预算的尾段仍留在原游标，单个大文件独立处理。
                let mut source_bytes = 0_u64;
                let mut take = candidates.len();
                for (position, &i) in candidates.iter().enumerate() {
                    let path = &chunk.paths[i];
                    // 旧队列含大量非办公材料，推进游标即可，无需打开原件。
                    if !xs_content::supports_extension(
                        path.extension()
                            .and_then(|s| s.to_str())
                            .unwrap_or_default(),
                        ocr_enabled_for_scope,
                    ) {
                        continue;
                    }
                    if xs_platform::local_path_within(path, dir).unwrap_or(true) {
                        continue;
                    }
                    if offline
                        .iter()
                        .any(|root| xs_platform::local_path_within(path, root).unwrap_or(true))
                        || !online
                            .iter()
                            .any(|root| xs_platform::local_path_within(path, root).unwrap_or(false))
                    {
                        deferred.push(i);
                        continue;
                    }
                    // 读取文件前核验所属根的 root_identities，拒绝身份已变根的自动入库。
                    if !self.verify_root_identity(path, online, &mut batch_root_ok) {
                        deferred.push(i);
                        continue;
                    }
                    match FileRevision::at_path(path) {
                        Ok(revision) => {
                            // 急件通道强制核验内容（防同长定时间戳中段盲区），不走内存 revisions 短路。
                            if !force_verify_content && revisions.get(path) == Some(&revision) {
                                in_memory_unchanged += 1;
                                continue;
                            }
                            let source_limit = if is_zip(path) { 64 * 1024 } else { 512 * 1024 };
                            if !selected.is_empty()
                                && (source_bytes.saturating_add(revision.size) > source_limit
                                    || self.live_waiting.load(Ordering::Acquire))
                            {
                                take = position;
                                break;
                            }
                            source_bytes = source_bytes.saturating_add(revision.size);
                            selected.push((i, Some(revision)));
                        }
                        Err(xs_platform::PlatformError::Io { source, .. })
                            if source.kind() == ErrorKind::NotFound =>
                        {
                            // 文件已被删除：直接走清理路径而不计入 failed 或将整轮标为 partial。
                            missing_paths.push((i, path.clone()));
                        }
                        Err(xs_platform::PlatformError::Io { source, .. })
                            if classify_io_error(&source) == ContentErrorKind::TransientLock =>
                        {
                            deferred.push(i);
                        }
                        Err(_) => {
                            selected.push((i, None));
                        }
                    }
                }
                let (batch, tail) = remaining.split_at(take);
                remaining = tail;
                let mut removed_published_count = 0usize;
                if !missing_paths.is_empty() {
                    let mut remove_root_ok = HashMap::new();
                    let mut to_remove = Vec::with_capacity(missing_paths.len());
                    for (i, p) in &missing_paths {
                        if self.verify_root_identity(p, online, &mut remove_root_ok) {
                            to_remove.push(p.clone());
                        } else {
                            deferred.push(*i);
                        }
                    }
                    if !to_remove.is_empty() {
                        let _guard = self.gate.lock().unwrap_or_else(|p| p.into_inner());
                        match xs_content::remove_missing_files(dir, &to_remove, stop) {
                            Ok(Some(gen)) => {
                                total.generation = Some(gen);
                                total.published = true;
                                removed_published_count = to_remove.len();
                                self.pending.record_generation(gen);
                                last_work = Instant::now();
                            }
                            Ok(None) => {}
                            Err(err) if is_scope_mismatch_error(&err) => {
                                if dirty_progress {
                                    if let (Some(p), Some((path, _))) = (&progress, &queued) {
                                        let _ = p.persist(path);
                                    }
                                }
                                return Err(err);
                            }
                            Err(err) if xs_content::is_meta_publish_error(&format!("{err:#}")) => {
                                if dirty_progress {
                                    if let (Some(p), Some((path, _))) = (&progress, &queued) {
                                        let _ = p.persist(path);
                                    }
                                }
                                return Err(err);
                            }
                            Err(_) => {
                                for (i, _) in &missing_paths {
                                    deferred.push(*i);
                                }
                            }
                        }
                    }
                }
                let paths: Vec<_> = selected
                    .iter()
                    .map(|(i, _)| chunk.paths[*i].clone())
                    .collect();
                let mut transient_batch_backoff = false;
                let mut report = if paths.is_empty() {
                    xs_content::BuildReport::default()
                } else {
                    let trace_id = if crate::trace::enabled() {
                        let id = crate::trace::next_event_id();
                        let mono_ms = xs_platform::monotonic_ms();
                        crate::trace::record(
                            id,
                            "extract_started",
                            if force_verify_content {
                                "content_urgent"
                            } else {
                                "content_sweep"
                            },
                            paths.len(),
                            mono_ms,
                            None,
                            None,
                        );
                        Some((id, mono_ms))
                    } else {
                        None
                    };
                    let _guard = self.gate.lock().unwrap_or_else(|p| p.into_inner());
                    // 停机急件开启内容核验（upsert_live(..., true)）以防同长原地覆写中段盲区；
                    // 常规历史持久批次走 upsert(&paths) 高效复用。
                    let upsert_res = if force_verify_content {
                        ingest.upsert_live(&paths, true)
                    } else {
                        ingest.upsert(&paths)
                    };
                    match upsert_res {
                        Ok(result) => {
                            last_work = Instant::now();
                            let extracted_now =
                                result.documents.saturating_sub(result.reused_documents);
                            if extracted_now > 0
                                && (result.semantic_vectors > 0
                                    || paths.iter().any(|p| single_document(p)))
                            {
                                heavy_ingest_loaded = true;
                            }
                            if let Some(gen) = result.generation {
                                self.pending.record_generation(gen);
                            }
                            if let Some((id, started_ms)) = trace_id.filter(|_| result.published) {
                                let now_ms = xs_platform::monotonic_ms();
                                crate::trace::record(
                                    id,
                                    "committed_published",
                                    if force_verify_content {
                                        "content_urgent"
                                    } else {
                                        "content_sweep"
                                    },
                                    paths.len(),
                                    now_ms,
                                    Some(now_ms.saturating_sub(started_ms)),
                                    result.generation,
                                );
                            }
                            result
                        }
                        Err(err) => {
                            let msg = format!("{err:#}");
                            if is_scope_mismatch_error(&err)
                                || xs_content::is_meta_publish_error(&msg)
                                || msg.contains("正文库已更换")
                            {
                                if dirty_progress {
                                    if let (Some(p), Some((path, _))) = (&progress, &queued) {
                                        let _ = p.persist(path);
                                    }
                                }
                                return Err(err);
                            }
                            if classify_content_error(&err) == ContentErrorKind::TransientLock
                                || is_transient_worker_or_ocr_error(&msg)
                            {
                                // 瞬态 Worker/OCR 超时或锁冲突：写入 `.resume` 的 deferred 退避重试，不静默丢弃。
                                ingest.release();
                                heavy_ingest_loaded = false;
                                for (i, _) in &selected {
                                    deferred.push(*i);
                                }
                                selected.clear();
                                incomplete = true;
                                transient_batch_backoff = true;
                                xs_content::BuildReport::default()
                            } else {
                                if dirty_progress {
                                    if let (Some(p), Some((path, _))) = (&progress, &queued) {
                                        let _ = p.persist(path);
                                    }
                                }
                                return Err(err);
                            }
                        }
                    }
                };
                if report.cancelled || stop.load(Ordering::Acquire) {
                    if dirty_progress {
                        if let (Some(p), Some((path, _))) = (&progress, &queued) {
                            let _ = p.persist(path);
                        }
                    }
                    total.cancelled = true;
                    return Ok(SweepReport {
                        report: total,
                        power_deferred: false,
                        model_health: last_model_health,
                    });
                }
                let mut vanished_during_ingest = Vec::new();
                {
                    let failures: BTreeMap<_, _> = report
                        .all_failed_paths
                        .iter()
                        .map(|(path, error)| (Path::new(path), error.as_str()))
                        .collect();
                    for (i, revision) in selected {
                        let path = &chunk.paths[i];
                        if let Some(error) = failures.get(path.as_path()) {
                            let vanished = matches!(
                                FileRevision::at_path(path),
                                Err(xs_platform::PlatformError::Io { source, .. })
                                    if source.kind() == ErrorKind::NotFound
                            );
                            if vanished {
                                vanished_during_ingest.push(path.clone());
                            } else if classify_content_error_message(error)
                                == ContentErrorKind::TransientLock
                                || is_transient_worker_or_ocr_error(error)
                                || error.contains("授权")
                                || error.contains("Invalid local path")
                            {
                                // 瞬态锁冲突、Worker/OCR 超时与未证实持久隔离的授权异常记入 deferred 退避重试。
                                deferred.push(i);
                            }
                        } else if let Some(revision) = revision {
                            if revisions.len() >= TRACKED_PATHS || revision_bytes >= TRACKED_BYTES {
                                revisions.clear();
                                revision_bytes = 0;
                            }
                            revision_bytes += path.as_os_str().len();
                            revisions.insert(path.clone(), revision);
                        }
                    }
                }
                if !vanished_during_ingest.is_empty() {
                    let mut clean_root_ok = HashMap::new();
                    let to_remove: Vec<PathBuf> = vanished_during_ingest
                        .iter()
                        .filter(|p| self.verify_root_identity(p, online, &mut clean_root_ok))
                        .cloned()
                        .collect();
                    if !to_remove.is_empty() {
                        let _guard = self.gate.lock().unwrap_or_else(|p| p.into_inner());
                        if let Ok(Some(gen)) =
                            xs_content::remove_missing_files(dir, &to_remove, stop)
                        {
                            report.generation = Some(gen);
                            report.published = true;
                            removed_published_count += to_remove.len();
                            self.pending.record_generation(gen);
                        }
                    }
                    let vanished_keys: std::collections::HashSet<String> = vanished_during_ingest
                        .iter()
                        .map(|p| canonical_path_key(p))
                        .collect();
                    let before = report.all_failed_paths.len();
                    report.all_failed_paths.retain(|(p, _)| {
                        !vanished_keys.contains(&canonical_path_key(Path::new(p)))
                    });
                    report.failures.retain(|f| {
                        !vanished_keys.contains(&canonical_path_key(Path::new(&f.path)))
                    });
                    let stripped = before.saturating_sub(report.all_failed_paths.len());
                    report.failed = report.failed.saturating_sub(stripped);
                }
                // 实时累计历史复用、实际更新与 60s 滚动窗口统计。
                let actually_updated = report.documents.saturating_sub(report.reused_documents);
                let unchanged_count =
                    (report.reused_documents as u64).saturating_add(in_memory_unchanged as u64);
                let updated_count =
                    (actually_updated as u64).saturating_add(removed_published_count as u64);
                let failed_count = report.failed as u64;
                let processed_count = unchanged_count
                    .saturating_add(updated_count)
                    .saturating_add(report.unsupported as u64)
                    .saturating_add(failed_count);
                self.pending.record_history_outcome(
                    processed_count,
                    updated_count,
                    unchanged_count,
                    failed_count,
                );
                // 仅在数据库提交返回后推进，取消、写库失败或电源暂停保留当前及后续小批。
                let committed_db = xs_content::content_db_identity(dir);
                anyhow::ensure!(
                    active_db.is_none() || committed_db == active_db,
                    "正文库已更换，不推进游标"
                );
                active_db = committed_db;
                if let (Some(progress), Some((path, _))) = (&mut progress, &queued) {
                    progress.db = committed_db;
                    let mut checked = batch.to_vec();
                    checked.sort_unstable();
                    for &idx in &checked {
                        if !deferred.contains(&idx) {
                            completed_keys.push(canonical_path_key(&chunk.paths[idx]));
                        }
                    }
                    progress.advance(&checked, deferred);
                    let count = progress.pending_count(chunk.paths.len());
                    self.pending.record_deferred(path, progress.deferred.len());
                    if count > 0 {
                        self.pending.record(path, count, true);
                        dirty_progress = true;
                    }
                } else {
                    incomplete |= !deferred.is_empty();
                    if rotate {
                        rotation.committed(dir, batch.len());
                    }
                }
                if transient_batch_backoff && !stop.load(Ordering::Acquire) {
                    thread::sleep(Duration::from_millis(200));
                }
                // 仅对实际产生提取或写库工作的批次执行温和让行；
                // 无变化复用批次绝不因进程级页缓存计数冻结 `Reader`，仅推进基线并轻量让片。
                let elapsed = started.elapsed();
                let did_work =
                    report.published || actually_updated > 0 || removed_published_count > 0;
                merge(&mut total, report);
                if !did_work {
                    self.io_budget
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .advance_baseline();
                    if schedule.any()
                        && elapsed >= Duration::from_millis(5)
                        && !stop.load(Ordering::Acquire)
                    {
                        thread::sleep(Duration::from_millis(2));
                    }
                } else if force_verify_content {
                    // 停机急件快速追赶：仅做轻微让行（<= 500ms），避免 17/33/129 份停机新增被长休眠拖慢。
                    let shared_pause = self
                        .io_budget
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .sample();
                    // 小文档保留快速追赶；长串压缩包不能逐次截掉已产生的写入退让。
                    let wait = if paths.iter().any(|p| is_zip(p)) {
                        shared_pause
                    } else {
                        shared_pause.min(Duration::from_millis(500))
                    };
                    if !wait.is_zero() && !stop.load(Ordering::Acquire) {
                        let until = Instant::now() + wait;
                        while !stop.load(Ordering::Acquire) && Instant::now() < until {
                            thread::sleep(
                                until
                                    .saturating_duration_since(Instant::now())
                                    .min(Duration::from_millis(100)),
                            );
                        }
                    }
                } else if schedule.any()
                    || total.enumerated_files >= 256
                    || elapsed > Duration::from_millis(300)
                {
                    let minimum = if schedule.any() || !rotation.paths.is_empty() {
                        20
                    } else {
                        150
                    };
                    let shared_pause = self
                        .io_budget
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .sample();
                    let pause = io_pause(initial_io, xs_platform::process_io_bytes(), elapsed)
                        .max(shared_pause);
                    let cpu_pause =
                        elapsed.clamp(Duration::from_millis(minimum), IO_BUDGET_MAX_PAUSE);
                    let wait = pause.max(cpu_pause).min(IO_PAUSE_MAX);
                    if wait > IO_BUDGET_MAX_PAUSE && heavy_ingest_loaded {
                        ingest.release();
                        heavy_ingest_loaded = false;
                    }
                    let until = Instant::now() + wait;
                    while !stop.load(Ordering::Acquire) && Instant::now() < until {
                        thread::sleep(
                            until
                                .saturating_duration_since(Instant::now())
                                .min(Duration::from_millis(100)),
                        );
                    }
                }
                // 单次领取允许推进最多 16 个微事务或 2s，再统一落盘一次 `.resume` 并让出调度机会。
                transactions += 1;
                let reached_slice = transactions >= READER_MAX_TX_PER_CLAIM
                    || claim_started.elapsed() >= READER_MAX_TIME_PER_CLAIM;
                if !remaining.is_empty() && reached_slice {
                    let can_yield = progress.as_ref().is_some_and(|p| {
                        p.db.is_some()
                            && p.deferred.is_empty()
                            && batch.iter().all(|&i| !p.is_pending(i))
                    });
                    if dirty_progress {
                        if let (Some(p), Some((path, _))) = (&progress, &queued) {
                            if can_yield || last_persist.elapsed() >= READER_MAX_TIME_PER_CLAIM {
                                p.persist(path)?;
                                dirty_progress = false;
                                last_persist = Instant::now();
                            }
                        }
                    }
                    if can_yield {
                        break;
                    }
                }
            }
            if let Some((path, _)) = queued {
                if !remaining.is_empty() {
                    if dirty_progress {
                        if let Some(p) = &progress {
                            p.persist(&path)?;
                        }
                    }
                    let lane = remaining
                        .iter()
                        .map(|&i| priority(&chunk.paths[i], &common))
                        .min()
                        .unwrap_or(Priority::Other);
                    if let Some(progress) = progress.take() {
                        self.pending
                            .requeue_with_done(&path, progress, &completed_keys);
                    }
                    schedule.push(lane, path);
                } else if progress
                    .as_ref()
                    .is_some_and(|p| p.pending_count(chunk.paths.len()) > 0)
                {
                    if dirty_progress {
                        if let Some(p) = &progress {
                            p.persist(&path)?;
                        }
                    }
                    if let Some(progress) = progress.take() {
                        self.pending
                            .requeue_with_done(&path, progress, &completed_keys);
                    }
                    incomplete = true;
                } else {
                    clear_batch(&path)?;
                    self.pending.claim(&path);
                    self.pending.record(&path, 0, true);
                }
            }
        }
        if stop.load(Ordering::Acquire) {
            total.cancelled = true;
            return Ok(SweepReport {
                report: total,
                power_deferred: false,
                model_health: last_model_health,
            });
        }
        // 收尾阶段无论是否 recovery_only / incomplete，均无条件消费检索失效提示与小步剪枝。
        self.consume_stale_content_hints(dir, online, offline, &mut total, &mut last_work, stop)?;
        if self.recovery_only || incomplete {
            let _ = self.run_prune_missing_step(
                dir,
                online,
                offline,
                &mut total,
                &mut last_work,
                stop,
            )?;
            // 恢复旧清单或不完整扫描不得声称全量覆盖，但已完成有界缺失正文清理。
            total.complete = false;
            return Ok(SweepReport {
                report: total,
                power_deferred: false,
                model_health: last_model_health,
            });
        }
        let (verified_online, effective_offline) = self.partition_verified_roots(online, offline);
        if !verified_online.is_empty() {
            let _guard = self.gate.lock().unwrap_or_else(|p| p.into_inner());
            let pruned =
                xs_content::prune_missing_content(dir, &verified_online, &effective_offline, stop)?;
            total.generation = pruned.generation.or(total.generation);
            total.published |= pruned.published;
            total.cancelled |= pruned.cancelled;
            total.failed += pruned.failed;
            total.all_failed_paths.extend(pruned.all_failed_paths);
        }
        total.complete = !total.cancelled && !incomplete && total.failed == 0;
        // 无修订变化的校准也是成功完成的一轮，不能因未产生新代次无限重扫。
        Ok(SweepReport {
            report: total,
            power_deferred: false,
            model_health: last_model_health,
        })
    }
}

#[cfg(test)]
#[test]
fn recovery_alternates_and_rotates_without_losing_a_path() {
    let tmp = tempfile::tempdir().unwrap();
    let paths: Vec<_> = (0..11)
        .map(|i| PathBuf::from(format!("材料{i}.pdf")))
        .collect();
    let mut first = Rotation::default();
    first.begin(tmp.path(), paths.clone());
    assert!(first.next(true).is_none());
    first.turn = true;
    assert!(matches!(first.next(true), Some(Notice::Window(p)) if p == paths[..4]));
    first.committed(tmp.path(), 3);
    assert!(first.next(true).is_none());
    let mut resumed = Rotation::default();
    resumed.begin(tmp.path(), paths.clone());
    assert!(resumed.next(true).is_none());
    resumed.turn = true;
    assert!(matches!(resumed.next(true), Some(Notice::Window(p)) if p == paths[3..7]));
    let mut tail = paths[7..].to_vec();
    tail.extend_from_slice(&paths[..3]);
    assert!(matches!(resumed.next(false), Some(Notice::Window(p)) if p == tail));
    assert!(resumed.next(false).is_none());
    fs::write(tmp.path().join("history-offset-v1.bin"), [0u8; 3]).unwrap();
    resumed.begin(tmp.path(), paths.clone());
    assert!(matches!(resumed.next(false), Some(Notice::Window(p)) if p == paths));
}

#[cfg(test)]
#[test]
fn heavy_paths_are_separate_without_skipping_neighbors() {
    let zips = ["a.ZIP", "b.zip", "c.zip"].map(PathBuf::from);
    assert_eq!(history_batch(&zips, &[0, 1, 2], 24), 2);
    assert_eq!(history_batch(&zips, &[0, 1, 2], 1), 1);
    assert_eq!(next_batch(&zips, &[0, 1, 2], 24), 1);
    let paths: Vec<PathBuf> = ["a.txt", "b.md", "包.ZIP", "c.pdf", "d.txt"]
        .map(PathBuf::from)
        .into();
    let ids = [0, 1, 2, 3, 4];
    assert_eq!(next_batch(&paths, &ids, 24), 2);
    assert_eq!(next_batch(&paths, &ids[2..], 24), 1);
    assert_eq!(next_batch(&paths, &ids[3..], 24), 1);
    assert_eq!(next_batch(&paths, &ids[4..], 24), 1);
    for ext in ["xz", "BZ2", "zst", "cab"] {
        let package: PathBuf = format!("归档.tar.{ext}").into();
        let paths = vec!["a.md".into(), package.clone(), package, "b.txt".into()];
        assert_eq!(next_batch(&paths, &[0, 1, 2, 3], 24), 1);
        assert_eq!(next_batch(&paths, &[1, 2, 3], 24), 1);
        assert_eq!(next_batch(&paths, &[2, 3], 24), 1);
    }
}

#[cfg(test)]
#[test]
fn old_batches_only_cover_unfinished_matching_paths_across_directories() {
    let tmp = tempfile::tempdir().unwrap();
    let make = |name: &str, scope: &str, paths: Vec<PathBuf>| {
        let path = tmp.path().join(name);
        fs::write(
            &path,
            serde_json::to_vec(&Chunk {
                scope: scope.to_string(),
                paths,
            })
            .unwrap(),
        )
        .unwrap();
        path
    };
    let ignored = make(
        "source.json",
        "scope",
        vec![
            tmp.path().join("code.py"),
            tmp.path().join("data.json"),
            tmp.path().join("scan.PNG"),
        ],
    );
    let a = tmp.path().join("资料A/test.docx");
    let b = tmp.path().join("资料B/test.docx");
    let old = make(
        "old.json",
        "scope",
        vec![a.clone(), tmp.path().join("code.rs"), b.clone()],
    );
    let duplicate = make("new.json", "scope", vec![b.clone(), a.clone()]);
    let partial = make(
        "mixed.json",
        "scope",
        vec![a.clone(), tmp.path().join("资料C/test.docx")],
    );
    let other = make("other.json", "other", vec![a]);
    let pending = Pending::default();
    pending.index_previous(
        &[other, partial, old, duplicate.clone(), ignored.clone()],
        "scope",
        None,
        false,
        &AtomicBool::new(false),
    );
    let guard = pending.0.lock().unwrap();
    assert!(!ignored.exists());
    assert_eq!(guard.redundant.len(), 1);
    assert!(guard.redundant.contains_key(&duplicate));
    assert_eq!(guard.owners.len(), 3);
}

#[cfg(test)]
#[test]
fn history_status_reports_confirmed_progress_and_unreadable_batches() {
    let tmp = tempfile::tempdir().unwrap();
    let good = tmp.path().join("good.json");
    let invalid = tmp.path().join("invalid.json");
    let db_path = tmp.path().join("index.db");
    fs::write(&db_path, b"fixture db").unwrap();
    let db = Some(FileRevision::at_path(&db_path).unwrap().identity);
    fs::write(&invalid, b"invalid").unwrap();
    fs::write(
        &good,
        serde_json::to_vec(&Chunk {
            scope: "scope".into(),
            paths: ["a.txt", "b.txt", "c.txt"].map(PathBuf::from).to_vec(),
        })
        .unwrap(),
    )
    .unwrap();
    let rev = FileRevision::at_path(&good).unwrap();
    let mut resume = Progress::load(&good, rev, db, 3);
    resume.advance(&[0], Vec::new());
    resume.persist(&good).unwrap();
    let pending = Pending::default();
    assert_eq!(pending.history().pending, None);
    pending.index_previous(
        &[good.clone(), invalid],
        "scope",
        db,
        false,
        &AtomicBool::new(false),
    );
    assert_eq!(pending.history().pending, Some(2));
    assert_eq!(pending.history().unreadable, 1);
    assert_eq!(pending.history().processed, 0);
    pending.record(&good, 0, true);
    assert_eq!(pending.history().pending, Some(0));
    assert_eq!(pending.history().processed, 2);
    assert_eq!(pending.history().unreadable, 1);
}

#[cfg(test)]
#[test]
fn compact_coverage_rechecks_collisions_and_replaced_queue() {
    let temp = tempfile::tempdir().unwrap();
    let a = temp.path().join("a.json");
    let original = temp.path().join("甲/材料.PDF");
    let other = temp.path().join("乙/材料.PDF");
    let bytes = serde_json::to_vec(&Chunk {
        scope: "scope".into(),
        paths: vec![original.clone()],
    })
    .unwrap();
    fs::write(&a, bytes).unwrap();
    let pending = Pending::default();
    pending.index_previous(
        std::slice::from_ref(&a),
        "scope",
        None,
        false,
        &AtomicBool::new(false),
    );
    {
        let mut guard = pending.0.lock().unwrap();
        assert_eq!(guard.priorities.get(&a), Some(&Priority::Office));
        guard.owners.insert(path_hint(&other), 0);
    }
    let mut paths = vec![original.clone(), other.clone()];
    pending.exclude_pending(&mut paths);
    assert_eq!(paths, [other]);
    fs::write(&a, b"replaced").unwrap();
    let mut paths = vec![original.clone()];
    pending.exclude_pending(&mut paths);
    assert_eq!(paths, [original]);
}

#[cfg(test)]
#[test]
fn priority_precedes_recovery_and_keeps_pending_batches() {
    let (mut writer, incoming) = Producer::start(Path::new("."), "scope", false);
    let mut schedule = Schedule::default();
    schedule.push(Priority::Office, PathBuf::from("old.json"));
    let mut reader = Reader {
        io_budget: Default::default(),
        pending: Pending::default(),
        incoming,
        previous: vec![PathBuf::from("old.json")],
        scope: "scope".into(),
        gate: Arc::new(Mutex::new(())),
        live_waiting: Arc::new(AtomicBool::new(false)),
        recovery_only: false,
        root_identities: BTreeMap::new(),
        prepared: None,
    };
    writer.start_priority(vec!["new.pdf".into(), "skip.dll".into()]);
    writer
        .tx
        .send(Notice::Batch("later.json".into(), Priority::Other))
        .unwrap();
    writer.finish(true);
    assert!(
        matches!(reader.next_notice(&mut schedule).unwrap(), Some(Notice::Priority(paths)) if paths == [PathBuf::from("new.pdf")])
    );
    for expected in ["old.json", "later.json"] {
        assert!(
            matches!(reader.next_notice(&mut schedule).unwrap(), Some(Notice::Batch(path, _)) if path == Path::new(expected))
        );
    }
    assert!(matches!(
        reader.next_notice(&mut schedule).unwrap(),
        Some(Notice::End(true))
    ));
}

#[cfg(test)]
#[test]
fn failed_queue_write_must_reach_name_scanner() {
    let tmp = tempfile::tempdir().unwrap();
    let blocked = tmp.path().join("not-a-directory");
    fs::write(&blocked, b"x").unwrap();
    let (mut writer, _rx) = Producer::start(&blocked, "scope", false);
    let entry = xs_platform::FileEntry {
        path: tmp.path().join("notice.pdf").to_string_lossy().into_owned(),
        size: 2,
        modified: 1,
        is_dir: false,
        source: "local".into(),
        revision: None,
        created: None,
        attributes: None,
    };
    assert!(writer.push(std::slice::from_ref(&entry)).is_err());
    let (mut writer, rx) = Producer::start(tmp.path(), "scope", false);
    drop(rx);
    writer.push(&[entry]).unwrap();
    writer.flush().unwrap();
    assert_eq!(previous(tmp.path()).unwrap().len(), 1);
}

#[cfg(test)]
#[test]
fn recovery_excludes_only_unclaimed_and_unprocessed_paths() {
    let tmp = tempfile::tempdir().unwrap();
    let first = tmp.path().join("old.json");
    let second = tmp.path().join("later.json");
    let db_file = tmp.path().join("db");
    fs::write(&db_file, b"db").unwrap();
    let db = Some(FileRevision::at_path(&db_file).unwrap().identity);
    let docs: Vec<_> = ["a.pdf", "b.xlsx", "c.txt", "d.docx"]
        .map(|f| tmp.path().join(f))
        .into();
    let encode = |scope: &str, paths: &[PathBuf]| {
        serde_json::to_vec(&Chunk {
            scope: scope.into(),
            paths: paths.to_vec(),
        })
        .unwrap()
    };
    fs::write(&first, encode("A", &docs[..2])).unwrap();
    fs::write(&second, encode("B", &docs[2..3])).unwrap();
    let rev = FileRevision::at_path(&first).unwrap();
    let mut progress = Progress::load(&first, rev, db, 2);
    assert_eq!(progress.next, 0);
    progress.advance(&[0], Vec::new());
    progress.persist(&first).unwrap();
    let pending = Pending::default();
    pending.index_previous(
        &[first.clone(), second],
        "A",
        db,
        false,
        &AtomicBool::new(false),
    );
    let mut fresh = docs.clone();
    pending.exclude_pending(&mut fresh);
    assert_eq!(fresh, [docs[0].clone(), docs[2].clone(), docs[3].clone()]);
    pending.claim(&first);
    let mut fresh = docs.clone();
    pending.exclude_pending(&mut fresh);
    assert_eq!(fresh, docs);
    pending.requeue(&first, progress);
    let mut fresh = docs.clone();
    pending.exclude_pending(&mut fresh);
    assert_eq!(fresh, [docs[0].clone(), docs[2].clone(), docs[3].clone()]);
}

#[cfg(test)]
#[test]
fn recovery_progress_preserves_exceptions_and_rejects_replaced_queue_or_database() {
    let tmp = tempfile::tempdir().unwrap();
    let queue_file = tmp.path().join("old.json");
    let db_file = tmp.path().join("db");
    fs::write(&queue_file, b"first queue").unwrap();
    fs::write(&db_file, b"db").unwrap();
    let queue = FileRevision::at_path(&queue_file).unwrap();
    let db = Some(FileRevision::at_path(&db_file).unwrap().identity);
    let mut p = Progress::load(&queue_file, queue, db, 7);
    p.advance(&[0, 1, 2, 3], vec![1]);
    p.persist(&queue_file).unwrap();
    let mut resumed = Progress::load(&queue_file, queue, db, 7);
    assert_eq!(resumed.next, 4);
    assert_eq!(resumed.deferred, vec![1]);
    resumed.advance(&[1, 4, 5], vec![5]);
    resumed.persist(&queue_file).unwrap();
    let resumed = Progress::load(&queue_file, queue, db, 7);
    assert_eq!(resumed.next, 6);
    assert_eq!(resumed.deferred, vec![5]);
    assert_eq!(Progress::load(&queue_file, queue, None, 7).next, 0);
    fs::write(&queue_file, b"new content").unwrap();
    let revised = FileRevision::at_path(&queue_file).unwrap();
    assert_eq!(Progress::load(&queue_file, revised, db, 7).next, 0);
    clear_batch(&queue_file).unwrap();
    assert!(!progress_path(&queue_file).exists());
}

#[cfg(test)]
#[test]
fn producer_512_buffering_and_prepare_recovery_deduplicate_without_duplicate_batches() {
    let tmp = tempfile::tempdir().unwrap();
    let make_entry = |p: &Path| xs_platform::FileEntry {
        path: p.to_string_lossy().into_owned(),
        size: 16,
        modified: 1,
        is_dir: false,
        source: "local".into(),
        revision: None,
        created: None,
        attributes: None,
    };
    // 1. 写入 600 个 PDF 路径：按 512 缓冲策略，push 期间仅落盘 1 份满 512 条的批文件，finish 再刷出剩余 88 条。
    let (mut first_writer, _rx1) = Producer::start(tmp.path(), "scope-v2", false);
    let entries: Vec<_> = (0..600)
        .map(|i| make_entry(&tmp.path().join(format!("公文_{i:04}.pdf"))))
        .collect();
    for chunk in entries.chunks(64) {
        first_writer.push(chunk).unwrap();
    }
    assert_eq!(
        previous(tmp.path()).unwrap().len(),
        1,
        "未满第二个 512 缓冲阈值前只应落盘 1 份满批文件，杜绝碎文件泛滥"
    );
    first_writer.finish(true);
    let existing = previous(tmp.path()).unwrap();
    assert_eq!(
        existing.len(),
        2,
        "finish 后共应落盘 2 份批文件（512 + 88）"
    );

    // 额外放一份过期 scope 的旧清单，验证 prepare_recovery 自动清理。
    let stale_batch = tmp
        .path()
        .join(format!("{PREFIX}{:032x}-{:016x}.json", 1u128, 1u64));
    fs::write(
        &stale_batch,
        serde_json::to_vec(&Chunk {
            scope: "scope-old".into(),
            paths: vec![tmp.path().join("过期.pdf")],
        })
        .unwrap(),
    )
    .unwrap();
    let all_before = previous(tmp.path()).unwrap();
    assert_eq!(all_before.len(), 3);

    // 2. 启动新一轮前先执行 prepare_recovery，再启动 Producer 推送相同 600 条 + 1 条新文件：
    //    过期清单应被删除，已有 600 条全部命中去重，仅新增 1 份含 1 条新文件的批文件！
    let pending = Pending::default();
    let prepared = prepare_recovery(
        &pending,
        tmp.path(),
        &all_before,
        "scope-v2",
        &AtomicBool::new(false),
    );
    assert!(prepared.has_pending_batches());
    assert!(!stale_batch.exists(), "过期 scope 清单必须被立即清理");
    assert_eq!(pending.history().pending, Some(600));
    assert_eq!(pending.history().unique_pending, Some(600));

    let (mut second_writer, _rx2) = Producer::start(tmp.path(), "scope-v2", false);
    second_writer.pending = pending.clone();
    second_writer.push(&entries).unwrap();
    let extra = make_entry(&tmp.path().join("新增材料.pdf"));
    second_writer.push(std::slice::from_ref(&extra)).unwrap();
    second_writer.finish(true);

    let after = previous(tmp.path()).unwrap();
    assert_eq!(
        after.len(),
        3,
        "已有 600 条路径全部去重，仅应新增 1 份包含新增材料的批文件"
    );
    assert_eq!(pending.history().pending, Some(601));
}

#[cfg(test)]
#[test]
fn pending_begin_round_preserves_cumulative_processed_and_never_jumps_to_none() {
    let tmp = tempfile::tempdir().unwrap();
    let b1 = tmp.path().join("batch1.json");
    let b2 = tmp.path().join("batch2.json");
    let write_chunk = |p: &Path, names: &[&str]| {
        fs::write(
            p,
            serde_json::to_vec(&Chunk {
                scope: "scope".into(),
                paths: names.iter().map(|n| tmp.path().join(n)).collect(),
            })
            .unwrap(),
        )
        .unwrap();
    };
    write_chunk(&b1, &["a.txt", "b.txt", "c.txt"]);
    write_chunk(&b2, &["b.txt", "d.txt"]);

    let pending = Pending::default();
    let _ = prepare_recovery(
        &pending,
        tmp.path(),
        &[b1.clone(), b2.clone()],
        "scope",
        &AtomicBool::new(false),
    );
    let h1 = pending.history();
    assert_eq!(h1.pending, Some(5));
    assert_eq!(h1.unique_pending, Some(4));
    assert_eq!(h1.round_processed, 0);
    assert_eq!(h1.cumulative_processed, 0);

    // 消费完第一批（3 条）
    pending.record(&b1, 0, true);
    let h2 = pending.history();
    assert_eq!(h2.pending, Some(2));
    assert_eq!(h2.round_processed, 3);
    assert_eq!(h2.cumulative_processed, 3);
    assert_eq!(h2.processed, 3);

    // 开启新一轮补扫：在重新索引完成前 pending / unique_pending 保留上次已知值不跳 None，
    // cumulative_processed 不归零，round_processed 归零。
    pending.begin_round();
    let mid = pending.history();
    assert_eq!(mid.pending, Some(2), "换轮期间待处理数不得跳变为 None");
    assert!(mid.unique_pending.is_some());
    assert_eq!(mid.round_processed, 0);
    assert_eq!(mid.cumulative_processed, 3, "跨轮累计已处理数不得归零");
    assert_eq!(mid.processed, 3);

    // 新一轮完成索引并再提交 2 条，累计应单调增长至 5。
    let _ = prepare_recovery(
        &pending,
        tmp.path(),
        std::slice::from_ref(&b2),
        "scope",
        &AtomicBool::new(false),
    );
    assert_eq!(pending.history().pending, Some(2));
    pending.record(&b2, 0, true);
    let final_snap = pending.history();
    assert_eq!(final_snap.pending, Some(0));
    assert_eq!(final_snap.unique_pending, Some(0));
    assert_eq!(final_snap.round_processed, 2);
    assert_eq!(final_snap.cumulative_processed, 5);
    assert_eq!(final_snap.processed, 5);
}

#[cfg(test)]
#[test]
fn spill_live_overflow_persists_supported_paths_and_respects_dedup() {
    let tmp = tempfile::tempdir().unwrap();
    let pending = Pending::default();
    let paths = vec![
        tmp.path().join("doc1.txt"),
        tmp.path().join("doc2.pdf"),
        tmp.path().join("doc1.txt"),
        tmp.path().join("folder_without_ext"),
    ];
    let first = spill_live_overflow(tmp.path(), "scope", &paths, false, &pending).unwrap();
    assert_eq!(first.spilled, 2);
    assert_eq!(first.dropped, 1);
    assert_eq!(previous(tmp.path()).unwrap().len(), 1);

    // 重复溢写相同支持路径应命中去重不再新增文件。
    let second = spill_live_overflow(tmp.path(), "scope", &paths[..2], false, &pending).unwrap();
    assert_eq!(second.spilled, 0);
    assert_eq!(second.dropped, 0);
    assert_eq!(previous(tmp.path()).unwrap().len(), 1);
}

#[cfg(test)]
#[test]
fn reader_verify_root_identity_rejects_replaced_directory() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("docs");
    let orig = tmp.path().join("docs_orig");
    fs::create_dir_all(&root).unwrap();
    let expected_id = FileRevision::at_path(&root).unwrap().identity;
    let file = root.join("secret.txt");
    fs::write(&file, "v1").unwrap();

    let mut root_identities = BTreeMap::new();
    root_identities.insert(root.to_string_lossy().into_owned(), expected_id);
    let (_tx, incoming) = channel();
    let reader = Reader {
        io_budget: Default::default(),
        pending: Pending::default(),
        incoming,
        previous: Vec::new(),
        scope: "scope".into(),
        gate: Arc::new(Mutex::new(())),
        live_waiting: Arc::new(AtomicBool::new(false)),
        recovery_only: false,
        root_identities,
        prepared: None,
    };
    let online = vec![root.clone()];
    let mut cache = HashMap::new();
    assert!(reader.verify_root_identity(&file, &online, &mut cache));

    // 同路径替换为全新目录：身份基线不匹配必须拒绝入库。
    fs::rename(&root, &orig).unwrap();
    fs::create_dir_all(&root).unwrap();
    let mut cache2 = HashMap::new();
    assert!(!reader.verify_root_identity(&file, &online, &mut cache2));
}

#[cfg(test)]
#[test]
fn rotation_does_not_starve_incoming_batches_and_records_live_generation() {
    let tmp = tempfile::tempdir().unwrap();
    let (tx, incoming) = channel();
    let batch_file = tmp.path().join("pending-body-0001-0001.json");
    tx.send(Notice::Batch(batch_file.clone(), Priority::Office))
        .unwrap();

    let mut reader = Reader {
        io_budget: Default::default(),
        pending: Pending::default(),
        incoming,
        previous: Vec::new(),
        scope: "scope".into(),
        gate: Arc::new(Mutex::new(())),
        live_waiting: Arc::new(AtomicBool::new(false)),
        recovery_only: false,
        root_identities: BTreeMap::new(),
        prepared: None,
    };
    let mut schedule = Schedule::default();
    let mut rotation = Rotation::default();
    let hist_paths: Vec<PathBuf> = (0..100)
        .map(|i| tmp.path().join(format!("doc_{i}.docx")))
        .collect();
    rotation.begin(tmp.path(), hist_paths);

    // 在进入 rotation.next 前先非阻塞吸收 incoming，确保已落盘批次立刻被 schedule 感知，不被整轮 Rotation 饿死。
    assert!(reader.drain_incoming(&mut schedule).is_none());
    assert!(schedule.any());
    assert!(rotation.next(schedule.any()).is_none());
    let next = reader.next_notice(&mut schedule).unwrap();
    assert!(matches!(next, Some(Notice::Batch(p, Priority::Office)) if p == batch_file));

    // 验证代次单调实时更新，不回退旧代次。
    assert_eq!(reader.pending.history().last_generation, None);
    reader.pending.record_generation(12);
    reader.pending.record_generation(7);
    reader.pending.record_generation(25);
    assert_eq!(reader.pending.history().last_generation, Some(25));
}
