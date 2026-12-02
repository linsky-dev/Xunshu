//! 正文后台收录使用的系统状态采样。只保留数值，不读取前台窗口标题。

use std::time::{Duration, Instant};

#[derive(Clone, Copy, Default)]
struct Signals {
    cpu: Option<f64>,
    on_battery: Option<bool>,
    user_idle: bool,
    presenting: bool,
}

impl Signals {
    fn delay(self) -> Duration {
        let millis = if self.presenting || self.cpu.is_some_and(|load| load > 0.60) {
            650
        } else if self.on_battery == Some(true) {
            300
        } else if self.on_battery == Some(false) || self.user_idle {
            0
        } else {
            80
        };
        Duration::from_millis(millis)
    }
}

#[derive(Default)]
pub struct Sampler {
    previous: Option<(u64, u64)>,
    sampled_at: Option<Instant>,
    signals: Signals,
}

impl Sampler {
    /// 避免每个文件都查询操作系统，CPU 使用率取相邻采样的增量。
    pub fn delay(&mut self) -> Duration {
        let now = Instant::now();
        if self
            .sampled_at
            .is_none_or(|at| now.duration_since(at) >= Duration::from_secs(1))
        {
            let current = platform::cpu_times();
            self.signals = platform::signals();
            self.signals.cpu = self.previous.zip(current).and_then(|(previous, current)| {
                let total = current.0.checked_sub(previous.0)?;
                let idle = current.1.checked_sub(previous.1)?;
                (total > 0 && idle <= total).then(|| (total - idle) as f64 / total as f64)
            });
            self.previous = current;
            self.sampled_at = Some(now);
        }
        self.signals.delay()
    }
}

#[cfg(windows)]
mod platform {
    use super::Signals;
    use windows_sys::Win32::{
        Foundation::FILETIME,
        System::{
            Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS},
            SystemInformation::GetTickCount64,
            Threading::GetSystemTimes,
        },
        UI::{
            Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO},
            Shell::{
                SHQueryUserNotificationState, QUNS_BUSY, QUNS_PRESENTATION_MODE,
                QUNS_RUNNING_D3D_FULL_SCREEN,
            },
        },
    };

    pub(super) fn cpu_times() -> Option<(u64, u64)> {
        let (mut idle, mut kernel, mut user) = (
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
        );
        let ticks =
            |time: FILETIME| u64::from(time.dwHighDateTime) << 32 | u64::from(time.dwLowDateTime);
        if unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) } == 0 {
            return None;
        }
        // Windows 的内核时间包含空闲时间。
        Some((ticks(kernel).saturating_add(ticks(user)), ticks(idle)))
    }

    pub(super) fn signals() -> Signals {
        let mut power = SYSTEM_POWER_STATUS::default();
        let mut input = LASTINPUTINFO {
            cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32,
            dwTime: 0,
        };
        let mut state = 0;
        let on_battery = if unsafe { GetSystemPowerStatus(&mut power) } == 0 {
            None
        } else {
            match power.ACLineStatus {
                0 => Some(true),
                1 => Some(false),
                _ => None,
            }
        };
        Signals {
            cpu: None,
            on_battery,
            user_idle: unsafe {
                GetLastInputInfo(&mut input) != 0
                    && (GetTickCount64() as u32).wrapping_sub(input.dwTime) >= 30_000
            },
            presenting: unsafe { SHQueryUserNotificationState(&mut state) >= 0 }
                && matches!(
                    state,
                    QUNS_BUSY | QUNS_PRESENTATION_MODE | QUNS_RUNNING_D3D_FULL_SCREEN
                ),
        }
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use super::Signals;

    pub(super) fn cpu_times() -> Option<(u64, u64)> {
        let stats = std::fs::read_to_string("/proc/stat").ok()?;
        let mut fields = stats.lines().next()?.split_whitespace();
        if fields.next()? != "cpu" {
            return None;
        }
        // Linux 最后两列分别已计入 user 和 nice，从总和排除。
        let mut values = [0_u64; 8];
        for column in &mut values {
            *column = fields.next()?.parse().ok()?;
        }
        let idle = values[3].saturating_add(values[4]);
        Some((values.into_iter().fold(0_u64, u64::saturating_add), idle))
    }

    pub(super) fn signals() -> Signals {
        let mut on_battery = Some(false);
        if let Ok(supplies) = std::fs::read_dir("/sys/class/power_supply") {
            for supply in supplies.flatten() {
                let path = supply.path();
                if let Ok(kind) = std::fs::read_to_string(path.join("type")) {
                    if kind.trim() != "Battery" {
                        continue;
                    }
                    match std::fs::read_to_string(path.join("status"))
                        .as_deref()
                        .map(str::trim)
                    {
                        Ok("Discharging") => {
                            on_battery = Some(true);
                            break;
                        }
                        Ok("Charging" | "Full" | "Not charging") => {}
                        _ => on_battery = None,
                    }
                }
            }
        }
        Signals {
            on_battery,
            ..Signals::default()
        }
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
mod platform {
    use super::Signals;

    pub(super) fn cpu_times() -> Option<(u64, u64)> {
        None
    }
    pub(super) fn signals() -> Signals {
        Signals::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn busy_or_presentation_defers_even_on_ac() {
        let mut signals = Signals {
            on_battery: Some(false),
            ..Signals::default()
        };
        assert!(signals.delay().is_zero());
        signals.cpu = Some(0.61);
        assert_eq!(signals.delay(), Duration::from_millis(650));
        signals.cpu = Some(0.35);
        signals.presenting = true;
        assert_eq!(signals.delay(), Duration::from_millis(650));
        signals.presenting = false;
        signals.on_battery = Some(true);
        assert_eq!(signals.delay(), Duration::from_millis(300));
    }
}
