//! 低功耗 EcoQoS、后台 I/O 降权与电池供电自适应退让策略。
//!
//! 面向笔记本与移动终端的纯本地后台索引场景：
//! - 插电（AC）且未开启省电模式时全速运行；
//! - 电池供电、系统省电模式或电量低于 30% 时自动触发批次退让并收缩并发上限；
//! - Windows 下启用进程级 `ProcessPowerThrottling`（EcoQoS 效能核）与线程级
//!   `THREAD_MODE_BACKGROUND_BEGIN`（低磁盘 I/O 与 CPU 调度优先级）；
//! - Linux 下通过 `nice(10)` 降低后台进程调度优先级。

use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};

/// 当前进程累计的逻辑读写字节数，包含缓存和管道，不代表物理磁盘吞吐。
pub fn process_io_bytes() -> Option<(u64, u64)> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::{
            GetCurrentProcess, GetProcessIoCounters, IO_COUNTERS,
        };
        let mut io = IO_COUNTERS::default();
        // 只读取本进程伪句柄，输出结构完整初始化，失败则退回按时长节流。
        let ok = unsafe { GetProcessIoCounters(GetCurrentProcess(), &mut io) };
        (ok != 0).then_some((io.ReadTransferCount, io.WriteTransferCount))
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// 名称复核和历史正文共用进程 CPU 时间，避免两个线程分别按墙钟限速仍同时跑满。
/// 只在后台无写锁的批次边界调用。返回 false 表示平台不支持计时，调用者沿用原策略。
pub fn pace_background_scan(stop: &std::sync::atomic::AtomicBool) -> bool {
    #[cfg(not(windows))]
    {
        let _ = stop;
        false
    }
    #[cfg(windows)]
    {
        use std::sync::{atomic::Ordering, LazyLock, Mutex};
        use windows_sys::Win32::{
            Foundation::FILETIME,
            System::Threading::{GetCurrentProcess, GetProcessTimes},
        };
        static BUDGET: LazyLock<Mutex<ScanCpu>> = LazyLock::new(|| {
            let processors = std::thread::available_parallelism().map_or(4, usize::from);
            Mutex::new(ScanCpu {
                previous: None,
                debt: Duration::ZERO,
                // 为搜索窗口、服务与文档提取子进程保留余量，低核机器仍可前进。
                permille: (processors as u64 * 30).clamp(110, 780),
            })
        });
        if stop.load(Ordering::Relaxed) {
            return true;
        }
        let pause = {
            let mut state = BUDGET.lock().unwrap_or_else(|p| p.into_inner());
            let now = Instant::now();
            if state
                .previous
                .is_some_and(|(at, _)| now.duration_since(at) < Duration::from_millis(10))
            {
                state.debt.saturating_sub(Duration::from_millis(24))
            } else {
                let mut created = FILETIME::default();
                let mut exited = FILETIME::default();
                let mut kernel = FILETIME::default();
                let mut user = FILETIME::default();
                // 只读当前进程，所有输出指针在调用期间独占且有效。
                if unsafe {
                    GetProcessTimes(
                        GetCurrentProcess(),
                        &mut created,
                        &mut exited,
                        &mut kernel,
                        &mut user,
                    )
                } == 0
                {
                    return false;
                }
                let ticks =
                    |t: FILETIME| ((t.dwHighDateTime as u64) << 32) | u64::from(t.dwLowDateTime);
                let cpu = ticks(kernel).saturating_add(ticks(user));
                state.observe(now, cpu)
            }
        };
        // 等待期间不持锁，实时更新、停止和前台查询均不参与此预算。
        let until = Instant::now() + pause.min(Duration::from_millis(320));
        while !stop.load(Ordering::Acquire) && Instant::now() < until {
            std::thread::sleep(
                until
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(25)),
            );
        }
        true
    }
}

#[cfg(any(windows, test))]
struct ScanCpu {
    previous: Option<(Instant, u64)>,
    debt: Duration,
    permille: u64,
}

#[cfg(any(windows, test))]
impl ScanCpu {
    fn observe(&mut self, now: Instant, cpu: u64) -> Duration {
        let Some((at, old)) = self.previous.replace((now, cpu)) else {
            return Duration::ZERO;
        };
        // FILETIME 每单位为 100 ns。等待、读取和空闲的墙钟时间仅抵扣一次。
        let cost =
            Duration::from_micros(cpu.saturating_sub(old).saturating_mul(100) / self.permille);
        self.debt = self
            .debt
            .saturating_add(cost)
            .saturating_sub(now.saturating_duration_since(at))
            .min(Duration::from_millis(650));
        self.debt.saturating_sub(Duration::from_millis(24))
    }
}

#[cfg(test)]
#[test]
fn cpu_budget_accounts_for_parallel_work_and_credits_idle_once() {
    let t = Instant::now();
    let mut budget = ScanCpu {
        previous: None,
        debt: Duration::ZERO,
        permille: 500,
    };
    assert!(budget.observe(t, 0).is_zero());
    assert_eq!(
        budget.observe(t + Duration::from_millis(100), 1_000_000),
        Duration::from_millis(76)
    );
    assert_eq!(
        budget.observe(t + Duration::from_millis(140), 1_000_000),
        Duration::from_millis(36)
    );
    assert!(budget
        .observe(t + Duration::from_millis(210), 1_000_000)
        .is_zero());
    assert!(
        budget.observe(t + Duration::from_millis(220), 500_000_000) <= Duration::from_millis(650)
    );
    assert!(budget
        .observe(t + Duration::from_secs(3), 500_000_000)
        .is_zero());
}

/// 低电量退让阈值（百分比）。低于该值即使状态变化也强制退让。
pub const LOW_BATTERY_THRESHOLD_PERCENT: u8 = 30;
/// 延后重负载后台任务的电量阈值（百分比）。电量 `<= 20%` 时进入 `PowerPolicy::Deferred`。
pub const DEFERRED_BATTERY_THRESHOLD_PERCENT: u8 = 20;
/// 极低电量保护阈值（百分比）。非交流电且低于该值时建议暂停重型后台任务。
pub const CRITICAL_BATTERY_THRESHOLD_PERCENT: u8 = 15;
/// 常规电池低并发模式（`PowerPolicy::BatteryLight`）下允许继续增量同步的常规文件大小上限（8 MiB）。
pub const LIGHT_SYNC_MAX_BYTES: u64 = 8 * 1024 * 1024;
/// 交流供电全速策略推荐的默认并发上限（4 路）。
pub const FULL_POLICY_MAX_CONCURRENCY: usize = 4;

/// 后台索引与正文增量同步电源策略档位。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PowerPolicy {
    /// 交流供电且未处于省电/低电量状态：全速并发（最高 4 路），允许小文件、大文件、归档与 OCR。
    Full,
    /// 常规电池供电（非节电模式且电量 > 20%）：低并发（1 路）持续处理常规小/中文件（≤ 8 MiB 非 OCR）增量同步，
    /// 仅延后大文件、大型归档与 OCR 等重负载任务。
    BatteryLight,
    /// 节电模式开启或电量 ≤ 20%：延后重负载后台任务，插电或解除限制后自动恢复。
    Deferred,
}

impl PowerPolicy {
    /// 是否允许常规小/中文件（如 ≤ 8 MiB 非 OCR）持续增量同步。
    pub fn allows_light_content_sync(self) -> bool {
        matches!(self, Self::Full | Self::BatteryLight)
    }

    /// 是否允许大文件、大型归档与 OCR 等重负载后台索引任务。
    pub fn allows_heavy_indexing(self) -> bool {
        matches!(self, Self::Full)
    }

    /// 返回当前电源档位建议的并发上限（`Full` 4 路，`BatteryLight` 1 路，`Deferred` 0 路）。
    pub fn recommended_concurrency(self) -> usize {
        match self {
            Self::Full => FULL_POLICY_MAX_CONCURRENCY,
            Self::BatteryLight => 1,
            Self::Deferred => 0,
        }
    }
}

/// 系统电源与省电模式实时快照。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PowerStatus {
    /// 当前是否接入交流电源（台式机/无电池设备默认视为 `true`）。
    pub on_ac_power: bool,
    /// 当前电池剩余电量百分比（`0..=100`）；无电池或无法获取时为 `None`。
    pub battery_percent: Option<u8>,
    /// 系统是否处于省电模式（Windows Battery Saver / Linux low-power profile）。
    pub power_saver: bool,
}

impl Default for PowerStatus {
    fn default() -> Self {
        Self {
            on_ac_power: true,
            battery_percent: None,
            power_saver: false,
        }
    }
}

impl PowerStatus {
    /// 按统一策略判断后台任务是否应当退让：
    /// 非交流电、系统开启省电模式，或电池电量低于 30% 时均返回 `true`。
    pub fn should_throttle(&self) -> bool {
        !self.on_ac_power
            || self.power_saver
            || self
                .battery_percent
                .is_some_and(|percent| percent < LOW_BATTERY_THRESHOLD_PERCENT)
    }

    /// 极低电量判定：非交流电且剩余电量低于 15%，建议主动暂停重型后台扫描或推理任务。
    pub fn is_critical_battery(&self) -> bool {
        !self.on_ac_power
            && self
                .battery_percent
                .is_some_and(|percent| percent < CRITICAL_BATTERY_THRESHOLD_PERCENT)
    }

    /// 按分层电源策略判定当前档位：
    /// - 节电模式开启或电量 ≤ 20% -> `PowerPolicy::Deferred`；
    /// - 常规电池供电（非节电模式且电量 > 20% 或电量未知）-> `PowerPolicy::BatteryLight`；
    /// - 交流供电（非节电模式且无电池或电量 > 20%）-> `PowerPolicy::Full`。
    pub fn policy(&self) -> PowerPolicy {
        if self.power_saver
            || self
                .battery_percent
                .is_some_and(|percent| percent <= DEFERRED_BATTERY_THRESHOLD_PERCENT)
        {
            PowerPolicy::Deferred
        } else if !self.on_ac_power {
            PowerPolicy::BatteryLight
        } else {
            PowerPolicy::Full
        }
    }

    /// 是否允许常规小/中文件（≤ 8 MiB 非 OCR）低并发增量同步。
    /// 常规电池供电（如 80% 非节电）下返回 `true`，避免拔电办公时小文件更新停滞。
    pub fn allows_light_content_sync(&self) -> bool {
        self.policy().allows_light_content_sync()
    }

    /// 是否允许重负载后台任务（大文件、大型归档与 OCR）。
    pub fn allows_heavy_indexing(&self) -> bool {
        self.policy().allows_heavy_indexing()
    }

    /// 是否应当暂缓重负载后台任务（等同于 `!self.allows_heavy_indexing()`）。
    pub fn should_pause_heavy_indexing(&self) -> bool {
        !self.allows_heavy_indexing()
    }

    /// 返回当前电源档位建议的并发路数（`Full` 最高 4 路，`BatteryLight` 1 路，`Deferred` 0 路）。
    pub fn recommended_concurrency(&self) -> usize {
        self.policy().recommended_concurrency()
    }

    /// 当存在电源退让或延后策略时返回明确的用户可读原因；全速交流供电时返回 `None`。
    pub fn defer_reason(&self) -> Option<String> {
        match self.policy() {
            PowerPolicy::Full => None,
            PowerPolicy::BatteryLight => {
                Some("电池供电：小文件低并发同步中，大文件与 OCR 已延后".into())
            }
            PowerPolicy::Deferred => {
                let pct = self
                    .battery_percent
                    .map_or_else(|| "--".to_owned(), |value| value.to_string());
                Some(format!(
                    "节电模式/低电量（{pct}%），重负载索引已暂缓，插电后自动恢复"
                ))
            }
        }
    }
}

/// 实时查询系统电源状态。
///
/// - Windows：调用 `GetSystemPowerStatus` 读取交流电状态、电池电量百分比与省电模式标志；
/// - Linux：只读解析 `/sys/class/power_supply/*/` 与 `/sys/firmware/acpi/platform_profile`，
///   遇到权限受限或无电池硬件时安全回退为 `on_ac_power: true`。
pub fn query_power_status() -> PowerStatus {
    #[cfg(windows)]
    {
        imp::query_power_status()
    }
    #[cfg(target_os = "linux")]
    {
        imp::query_power_status()
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        PowerStatus::default()
    }
}

/// 判断当前系统电源状态是否要求对后台索引与分析任务进行低功耗退让。
pub fn should_throttle_background() -> bool {
    query_power_status().should_throttle()
}

/// 查询当前系统的分层电源策略档位。
pub fn current_power_policy() -> PowerPolicy {
    query_power_status().policy()
}

/// 为当前进程与当前工作线程应用低功耗后台调度策略。
///
/// - Windows：调用 `SetProcessInformation(ProcessPowerThrottling)` 启用 EcoQoS 效能核模式
///   （`PROCESS_POWER_THROTTLING_EXECUTION_SPEED`），并对当前线程启用
///   `THREAD_MODE_BACKGROUND_BEGIN` 降低磁盘 I/O 与调度优先级；
/// - Linux：调用 `libc::nice(10)` 降低后台优先级。
///
/// 返回 `true` 表示平台后台降权策略已成功生效。
pub fn apply_background_eco_qos() -> bool {
    #[cfg(windows)]
    {
        imp::apply_background_eco_qos()
    }
    #[cfg(target_os = "linux")]
    {
        imp::apply_background_eco_qos()
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        false
    }
}

/// 退出当前线程的 Windows 后台优先级模式（`THREAD_MODE_BACKGROUND_END`）。
/// 非 Windows 平台为空操作并返回 `true`。
pub fn restore_background_thread_priority() -> bool {
    #[cfg(windows)]
    {
        imp::restore_background_thread_priority()
    }
    #[cfg(not(windows))]
    {
        true
    }
}

/// 单次自适应节流决策快照。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ThrottleDecision {
    /// 建议的批次间休眠退让时长（插电正常跑时为 `Duration::ZERO`）。
    pub batch_delay: Duration,
    /// 建议的最大后台并发度（至少为 `1`）。
    pub max_concurrency: usize,
    /// 是否处于退让节流状态。
    pub throttled: bool,
    /// 极低电量时是否建议暂停重型后台任务。
    pub should_pause: bool,
}

/// 根据交流电/电池电量/省电模式自适应计算批次延迟与并发上限的控制器。
#[derive(Clone, Debug)]
pub struct AdaptiveThrottle {
    base_max_concurrency: usize,
    battery_batch_delay: Duration,
    low_battery_batch_delay: Duration,
    critical_batch_delay: Duration,
    refresh_interval: Duration,
    last_status: PowerStatus,
    last_checked: Instant,
}

impl AdaptiveThrottle {
    /// 使用实时系统电源状态构造自适应节流控制器。
    ///
    /// `base_max_concurrency` 为交流电满载时允许的最大并发数（自动下限钳位为 `1`）。
    pub fn new(base_max_concurrency: usize) -> Self {
        Self::with_status(base_max_concurrency, query_power_status())
    }

    /// 使用指定的初始 `PowerStatus` 构造控制器（适用于确定性测试与策略仿真）。
    pub fn with_status(base_max_concurrency: usize, status: PowerStatus) -> Self {
        Self {
            base_max_concurrency: base_max_concurrency.max(1),
            battery_batch_delay: Duration::from_millis(25),
            low_battery_batch_delay: Duration::from_millis(120),
            critical_batch_delay: Duration::from_millis(500),
            refresh_interval: Duration::from_secs(5),
            last_status: status,
            last_checked: Instant::now(),
        }
    }

    /// 自定义电池供电、低电量与极低电量各档位的批次休眠退让时长。
    pub fn with_delays(
        mut self,
        battery_batch_delay: Duration,
        low_battery_batch_delay: Duration,
        critical_batch_delay: Duration,
    ) -> Self {
        self.battery_batch_delay = battery_batch_delay;
        self.low_battery_batch_delay = low_battery_batch_delay;
        self.critical_batch_delay = critical_batch_delay;
        self
    }

    /// 自定义电源状态轮询刷新间隔（避免高频系统调用）。
    pub fn with_refresh_interval(mut self, interval: Duration) -> Self {
        self.refresh_interval = interval;
        self
    }

    /// 强制刷新一次实时系统电源状态并返回最新快照。
    pub fn refresh(&mut self) -> PowerStatus {
        self.last_status = query_power_status();
        self.last_checked = Instant::now();
        self.last_status
    }

    /// 若距离上次采样已超过刷新间隔，则惰性刷新系统电源状态。
    pub fn refresh_if_due(&mut self) -> PowerStatus {
        if self.last_checked.elapsed() >= self.refresh_interval {
            return self.refresh();
        }
        self.last_status
    }

    /// 手动注入电源状态快照（便于上层统一事件驱动或单元测试）。
    pub fn update_status(&mut self, status: PowerStatus) {
        self.last_status = status;
        self.last_checked = Instant::now();
    }

    /// 返回当前缓存的电源状态快照。
    pub fn current_status(&self) -> PowerStatus {
        self.last_status
    }

    /// 计算当前状态对应的单批延迟时间。
    ///
    /// - 交流电且未开启省电模式且电量充足：`Duration::ZERO`（全速）；
    /// - 极低电量（非交流电且 `< 15%`）：`critical_batch_delay`；
    /// - 省电模式或电量 `< 30%`：`low_battery_batch_delay`；
    /// - 普通电池供电：`battery_batch_delay`。
    pub fn batch_delay(&self) -> Duration {
        let status = self.last_status;
        if !status.should_throttle() {
            return Duration::ZERO;
        }
        if status.is_critical_battery() {
            self.critical_batch_delay
        } else if status.power_saver
            || status
                .battery_percent
                .is_some_and(|pct| pct < LOW_BATTERY_THRESHOLD_PERCENT)
        {
            self.low_battery_batch_delay
        } else {
            self.battery_batch_delay
        }
    }

    /// 计算当前状态允许的最大后台并发线程数（保证至少为 `1`）。
    ///
    /// - 插电正常模式：`base_max_concurrency`；
    /// - 极低电量或电量 `< 20%` 或省电模式：降为 `1`；
    /// - 普通电池供电：减半（向上保底至少为 `1`）。
    pub fn max_concurrency(&self) -> usize {
        let status = self.last_status;
        if !status.should_throttle() {
            return self.base_max_concurrency;
        }
        if status.is_critical_battery()
            || status.power_saver
            || status.battery_percent.is_some_and(|pct| pct < 20)
        {
            1
        } else {
            (self.base_max_concurrency / 2).max(1)
        }
    }

    /// 判断当前是否处于极低电量，建议暂停重型后台索引/提取任务。
    pub fn should_pause(&self) -> bool {
        self.last_status.is_critical_battery()
    }

    /// 返回当前缓存电源状态对应的分层电源策略档位。
    pub fn policy(&self) -> PowerPolicy {
        self.last_status.policy()
    }

    /// 是否允许常规小/中文件低并发增量同步。
    pub fn allows_light_content_sync(&self) -> bool {
        self.last_status.allows_light_content_sync()
    }

    /// 是否允许重负载后台任务（大文件、大型归档与 OCR）。
    pub fn allows_heavy_indexing(&self) -> bool {
        self.last_status.allows_heavy_indexing()
    }

    /// 返回当前电源退让/延后原因文案；全速交流供电时返回 `None`。
    pub fn defer_reason(&self) -> Option<String> {
        self.last_status.defer_reason()
    }

    /// 汇总返回当前完整的自适应节流决策。
    pub fn decision(&self) -> ThrottleDecision {
        ThrottleDecision {
            batch_delay: self.batch_delay(),
            max_concurrency: self.max_concurrency(),
            throttled: self.last_status.should_throttle(),
            should_pause: self.should_pause(),
        }
    }

    /// 按当前决策在批次间执行必要的退让休眠。
    pub fn wait_if_needed(&self) {
        let delay = self.batch_delay();
        if !delay.is_zero() {
            std::thread::sleep(delay);
        }
    }
}

#[cfg(windows)]
mod imp {
    use super::PowerStatus;
    use std::mem::size_of;
    use windows_sys::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, GetCurrentThread, ProcessPowerThrottling, SetProcessInformation,
        SetThreadPriority, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_STATE,
        THREAD_MODE_BACKGROUND_BEGIN, THREAD_MODE_BACKGROUND_END,
    };

    const BATTERY_FLAG_NO_SYSTEM_BATTERY: u8 = 128;
    const ERROR_THREAD_MODE_ALREADY_BACKGROUND: i32 = 402;
    const ERROR_THREAD_MODE_NOT_BACKGROUND: i32 = 403;

    pub(super) fn query_power_status() -> PowerStatus {
        let mut raw = SYSTEM_POWER_STATUS::default();
        if unsafe { GetSystemPowerStatus(&mut raw) } == 0 {
            return PowerStatus::default();
        }
        let no_battery = (raw.BatteryFlag & BATTERY_FLAG_NO_SYSTEM_BATTERY) != 0;
        let on_ac_power = match raw.ACLineStatus {
            0 => no_battery,
            1 => true,
            _ => true,
        };
        let battery_percent = if !no_battery && raw.BatteryLifePercent <= 100 {
            Some(raw.BatteryLifePercent)
        } else {
            None
        };
        let power_saver = (raw.SystemStatusFlag & 1) != 0;
        PowerStatus {
            on_ac_power,
            battery_percent,
            power_saver,
        }
    }

    pub(super) fn apply_background_eco_qos() -> bool {
        #[cfg(not(target_vendor = "win7"))]
        let state = PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
            StateMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
        };
        #[cfg(not(target_vendor = "win7"))]
        let eco_ok = unsafe {
            SetProcessInformation(
                GetCurrentProcess(),
                ProcessPowerThrottling,
                (&state as *const PROCESS_POWER_THROTTLING_STATE).cast(),
                size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
            ) != 0
        };
        // Win7 仅支持后台线程优先级，禁止静态引用 Win8 才提供的接口。
        #[cfg(target_vendor = "win7")]
        let eco_ok = false;
        let bg_ok = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN) }
            != 0
            || std::io::Error::last_os_error().raw_os_error()
                == Some(ERROR_THREAD_MODE_ALREADY_BACKGROUND);
        eco_ok && bg_ok
    }

    pub(super) fn restore_background_thread_priority() -> bool {
        let restored =
            unsafe { SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_END) } != 0;
        restored
            || std::io::Error::last_os_error().raw_os_error()
                == Some(ERROR_THREAD_MODE_NOT_BACKGROUND)
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use super::PowerStatus;
    use std::fs;
    use std::path::Path;

    pub(super) fn query_power_status() -> PowerStatus {
        parse_linux_power_supply(
            Path::new("/sys/class/power_supply"),
            Path::new("/sys/firmware/acpi/platform_profile"),
        )
    }

    pub(super) fn parse_linux_power_supply(supply_root: &Path, profile_path: &Path) -> PowerStatus {
        let mut mains_online: Option<bool> = None;
        let mut battery_discharging = false;
        let mut min_battery_pct: Option<u8> = None;

        if let Ok(entries) = fs::read_dir(supply_root) {
            for entry in entries.flatten() {
                let dir = entry.path();
                let kind = fs::read_to_string(dir.join("type"))
                    .unwrap_or_default()
                    .trim()
                    .to_ascii_lowercase();
                if let Ok(online_raw) = fs::read_to_string(dir.join("online")) {
                    let online = online_raw.trim() == "1";
                    if kind == "mains" || kind == "usb" || kind.is_empty() {
                        mains_online = Some(mains_online.unwrap_or(false) || online);
                    }
                }
                if kind == "battery" {
                    let parsed_pct = fs::read_to_string(dir.join("capacity"))
                        .ok()
                        .and_then(|raw| raw.trim().parse::<u8>().ok())
                        .filter(|&pct| pct <= 100);
                    if let Some(pct) = parsed_pct {
                        min_battery_pct = Some(min_battery_pct.map_or(pct, |c| c.min(pct)));
                    }
                    let is_discharging = fs::read_to_string(dir.join("status"))
                        .map(|raw| raw.trim().eq_ignore_ascii_case("discharging"))
                        .unwrap_or(false);
                    if is_discharging {
                        battery_discharging = true;
                    }
                }
            }
        }

        let on_ac_power = match mains_online {
            Some(online) => online,
            None => !battery_discharging,
        };
        let power_saver = fs::read_to_string(profile_path)
            .map(|text| text.trim().eq_ignore_ascii_case("low-power"))
            .unwrap_or(false);

        PowerStatus {
            on_ac_power,
            battery_percent: min_battery_pct,
            power_saver,
        }
    }

    pub(super) fn apply_background_eco_qos() -> bool {
        // libc::nice 成功返回新的 nice 值（可为 -1，但递增 +10 时不会合法产生 -1；仍检查返回值）。
        unsafe { libc::nice(10) != -1 }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn power_status_throttle_rules_match_policy() {
        // 插电 + 高电量 + 非省电 -> 不退让。
        let ac_full = PowerStatus {
            on_ac_power: true,
            battery_percent: Some(85),
            power_saver: false,
        };
        assert!(!ac_full.should_throttle());
        assert!(!ac_full.is_critical_battery());

        // 台式机无电池插电 -> 不退让。
        assert!(!PowerStatus::default().should_throttle());

        // 电池供电 -> 退让。
        let battery_mid = PowerStatus {
            on_ac_power: false,
            battery_percent: Some(65),
            power_saver: false,
        };
        assert!(battery_mid.should_throttle());
        assert!(!battery_mid.is_critical_battery());

        // 省电模式 -> 即使插电也退让。
        let saver = PowerStatus {
            on_ac_power: true,
            battery_percent: Some(80),
            power_saver: true,
        };
        assert!(saver.should_throttle());

        // 电量 < 30% -> 即使刚插上电也退让。
        let low_ac = PowerStatus {
            on_ac_power: true,
            battery_percent: Some(29),
            power_saver: false,
        };
        assert!(low_ac.should_throttle());
        assert!(!low_ac.is_critical_battery());

        // 非交流电且电量 < 15% -> 触发极低电量保护。
        let critical = PowerStatus {
            on_ac_power: false,
            battery_percent: Some(12),
            power_saver: false,
        };
        assert!(critical.should_throttle());
        assert!(critical.is_critical_battery());
    }

    #[test]
    fn adaptive_throttle_scales_concurrency_and_delays_across_power_states() {
        let mut throttle = AdaptiveThrottle::with_status(
            8,
            PowerStatus {
                on_ac_power: true,
                battery_percent: Some(100),
                power_saver: false,
            },
        )
        .with_delays(
            Duration::from_millis(20),
            Duration::from_millis(100),
            Duration::from_millis(400),
        );

        // 交流电满载：0 延迟，满并发 8。
        let ac_dec = throttle.decision();
        assert_eq!(ac_dec.batch_delay, Duration::ZERO);
        assert_eq!(ac_dec.max_concurrency, 8);
        assert!(!ac_dec.throttled);
        assert!(!ac_dec.should_pause);

        // 切换到普通电池供电（60%）：并发减半至 4，轻度退让 20ms。
        throttle.update_status(PowerStatus {
            on_ac_power: false,
            battery_percent: Some(60),
            power_saver: false,
        });
        let bat_dec = throttle.decision();
        assert_eq!(bat_dec.batch_delay, Duration::from_millis(20));
        assert_eq!(bat_dec.max_concurrency, 4);
        assert!(bat_dec.throttled);
        assert!(!bat_dec.should_pause);

        // 电量降至 25%：中度退让 100ms，并发保持 4。
        throttle.update_status(PowerStatus {
            on_ac_power: false,
            battery_percent: Some(25),
            power_saver: false,
        });
        let low_dec = throttle.decision();
        assert_eq!(low_dec.batch_delay, Duration::from_millis(100));
        assert_eq!(low_dec.max_concurrency, 4);

        // 开启省电模式：并发收缩至 1，退让 100ms。
        throttle.update_status(PowerStatus {
            on_ac_power: false,
            battery_percent: Some(50),
            power_saver: true,
        });
        let saver_dec = throttle.decision();
        assert_eq!(saver_dec.batch_delay, Duration::from_millis(100));
        assert_eq!(saver_dec.max_concurrency, 1);

        // 极低电量（10% 非交流电）：并发收缩至 1，退让 400ms 且建议暂停。
        throttle.update_status(PowerStatus {
            on_ac_power: false,
            battery_percent: Some(10),
            power_saver: true,
        });
        let crit_dec = throttle.decision();
        assert_eq!(crit_dec.batch_delay, Duration::from_millis(400));
        assert_eq!(crit_dec.max_concurrency, 1);
        assert!(crit_dec.should_pause);
    }

    #[test]
    fn real_power_query_and_worker_thread_eco_qos_succeed() {
        let status = query_power_status();
        if let Some(pct) = status.battery_percent {
            assert!(pct <= 100);
        }
        // 在独立子线程中验证 EcoQoS 与线程后台优先级，避免影响测试主线程。
        let applied = std::thread::spawn(|| {
            let ok = apply_background_eco_qos();
            let restored = restore_background_thread_priority();
            (ok, restored)
        })
        .join()
        .expect("worker thread joined");

        #[cfg(windows)]
        {
            assert!(applied.0, "Windows EcoQoS 与后台线程优先级应启用成功");
            assert!(applied.1, "Windows 后台线程优先级应正常恢复");
        }
        #[cfg(target_os = "linux")]
        {
            assert!(applied.0);
            assert!(applied.1);
        }
    }

    #[test]
    fn power_policy_distinguishes_battery_light_low_battery_power_saver_and_ac_recovery() {
        // 1. 常规电池供电（80%、非节电模式）：允许低并发（1 路）小文件同步，仅延后重负载任务。
        let normal_battery = PowerStatus {
            on_ac_power: false,
            battery_percent: Some(80),
            power_saver: false,
        };
        assert_eq!(normal_battery.policy(), PowerPolicy::BatteryLight);
        assert!(normal_battery.allows_light_content_sync());
        assert!(!normal_battery.allows_heavy_indexing());
        assert!(normal_battery.should_pause_heavy_indexing());
        assert_eq!(normal_battery.recommended_concurrency(), 1);
        assert_eq!(
            normal_battery.defer_reason().as_deref(),
            Some("电池供电：小文件低并发同步中，大文件与 OCR 已延后")
        );

        // 2. 低电量（<= 20%，含临界 20% 与 15%）：进入 Deferred。
        for pct in [20u8, 15, 5] {
            let low = PowerStatus {
                on_ac_power: false,
                battery_percent: Some(pct),
                power_saver: false,
            };
            assert_eq!(low.policy(), PowerPolicy::Deferred);
            assert!(!low.allows_light_content_sync());
            assert!(!low.allows_heavy_indexing());
            assert_eq!(low.recommended_concurrency(), 0);
            let reason = low.defer_reason().expect("低电量必须提供延后原因");
            assert!(reason.contains(&format!("（{pct}%）")), "{reason}");
            assert!(reason.contains("插电后自动恢复"), "{reason}");
        }

        // 3. 节电模式开启（即使电量充足或已插电）：进入 Deferred。
        let saver = PowerStatus {
            on_ac_power: false,
            battery_percent: Some(75),
            power_saver: true,
        };
        assert_eq!(saver.policy(), PowerPolicy::Deferred);
        assert!(!saver.allows_light_content_sync());
        assert!(!saver.allows_heavy_indexing());
        assert!(saver
            .defer_reason()
            .unwrap()
            .contains("节电模式/低电量（75%）"));

        // 4. 恢复交流供电（AC、非节电、电量充足或台式机无电池）：自动恢复 Full 全速（4 路）。
        let mut throttle = AdaptiveThrottle::with_status(4, normal_battery);
        assert_eq!(throttle.policy(), PowerPolicy::BatteryLight);
        assert!(throttle.allows_light_content_sync());
        assert!(!throttle.allows_heavy_indexing());
        assert!(throttle.defer_reason().is_some());

        let ac_recovered = PowerStatus {
            on_ac_power: true,
            battery_percent: Some(60),
            power_saver: false,
        };
        throttle.update_status(ac_recovered);
        assert_eq!(throttle.policy(), PowerPolicy::Full);
        assert!(throttle.allows_light_content_sync());
        assert!(throttle.allows_heavy_indexing());
        assert_eq!(ac_recovered.recommended_concurrency(), 4);
        assert_eq!(throttle.defer_reason(), None);

        // 台式机无电池插电同样为 Full。
        let desktop = PowerStatus::default();
        assert_eq!(desktop.policy(), PowerPolicy::Full);
        assert!(desktop.allows_light_content_sync());
        assert!(desktop.allows_heavy_indexing());
        assert_eq!(desktop.defer_reason(), None);
    }
}
