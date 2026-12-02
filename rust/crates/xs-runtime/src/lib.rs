//! 应用进程的本地运行约束。Linux 策略在启动线程或加载推理库前生效。

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod linux;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::{system_powershell, verify_windows_firewall};

/// 应用唯一支持的网络策略。MCP 使用标准输入输出，本地桌面 IPC 不使用 IP。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum OfflinePolicy {
    #[default]
    StrictAirGapped,
}

/// 对当前进程及后续子进程应用平台支持的出站策略。
/// Windows 使用安装器写入的系统防火墙规则，规则状态必须另行检查。
pub fn enforce_offline() -> std::io::Result<OfflinePolicy> {
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    {
        linux::enforce()?;
        Ok(OfflinePolicy::default())
    }
    #[cfg(windows)]
    {
        Ok(OfflinePolicy::default())
    }
    #[cfg(not(any(
        windows,
        all(
            target_os = "linux",
            any(target_arch = "x86_64", target_arch = "aarch64")
        )
    )))]
    {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "此平台尚无应用离线策略",
        ))
    }
}

/// 当前进程是否已成功调用 Linux 过滤器安装例程。
pub fn process_filter_active() -> bool {
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    {
        linux::installed()
    }
    #[cfg(not(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    )))]
    {
        false
    }
}
