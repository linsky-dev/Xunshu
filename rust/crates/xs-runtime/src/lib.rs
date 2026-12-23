//! 应用进程的本地运行约束与离线合规策略摘要。
//!
//! - Linux（`x86_64`、`aarch64`、`loongarch64`）：通过 `seccomp-BPF` 内核沙箱在线程启动或加载推理库前封禁出站网络套接字与 `io_uring`，仅放行本地 `AF_UNIX` 通信。
//! - Windows：由系统防火墙出站拦截规则（`Xunshu Offline`）与应用层零网络依赖共同保障纯本地运行。

use std::sync::atomic::{AtomicBool, Ordering};

/// 兼容渲染进程单独放在子目录，只有它加载随包提供的 OpenGL。
/// 模型、字体、工作进程、右键菜单仍从安装根目录取用。
pub fn application_exe() -> std::io::Result<std::path::PathBuf> {
    let exe = std::env::current_exe()?;
    #[cfg(windows)]
    if exe.file_name() == Some(std::ffi::OsStr::new("xs-software.exe")) {
        if let Some(dir) = exe.parent() {
            if dir.file_name() == Some(std::ffi::OsStr::new("software-gl")) {
                return Ok(dir.with_file_name("xs-ui.exe"));
            }
        }
    }
    Ok(exe)
}

/// Linux x86_64（含兆芯/海光）内核审计架构标识。
pub const AUDIT_ARCH_X86_64: u32 = 0xc000_003e;
/// Linux aarch64（飞腾/鲲鹏 ARM64）内核审计架构标识。
pub const AUDIT_ARCH_AARCH64: u32 = 0xc000_00b7;
/// Linux loongarch64（龙芯 3A5000/3A6000）内核审计架构标识。
pub const AUDIT_ARCH_LOONGARCH64: u32 = 0xc000_0102;
/// x86_64 下用于区分 x32 ABI 的系统调用高位掩码。
pub const X32_SYSCALL_BIT: u32 = 0x4000_0000;

#[cfg(all(
    target_os = "linux",
    any(
        target_arch = "x86_64",
        target_arch = "aarch64",
        target_arch = "loongarch64"
    )
))]
mod linux;

static KERNEL_SANDBOX_ACTIVE: AtomicBool = AtomicBool::new(false);

/// 当前进程离线运行策略状态摘要，供合规自检报告与运行诊断界面使用。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OfflinePolicySummary {
    /// 目标操作系统标识（例如 `"windows"`、`"linux"`）。
    pub platform: &'static str,
    /// 目标 CPU 架构标识（例如 `"x86_64"`、`"aarch64"`、`"loongarch64"`）。
    pub arch: &'static str,
    /// 当前平台与架构是否支持进程级内核沙箱（Linux `seccomp-BPF`）。
    pub kernel_sandbox_supported: bool,
    /// 当前进程是否已激活内核级离线沙箱。
    pub kernel_sandbox_active: bool,
    /// 面向网安/信创合规核验的策略说明。
    pub policy_description: String,
}

/// 对当前进程及后续子进程应用平台支持的出站离线策略。
///
/// 返回 `Ok(true)` 表示已在内核中激活 `seccomp-BPF` 进程沙箱；
/// 返回 `Ok(false)` 表示当前平台（如 Windows）由安装器与系统防火墙出站规则管理离线策略。
pub fn enforce_offline() -> std::io::Result<bool> {
    #[cfg(all(
        target_os = "linux",
        any(
            target_arch = "x86_64",
            target_arch = "aarch64",
            target_arch = "loongarch64"
        )
    ))]
    {
        linux::enforce()?;
        KERNEL_SANDBOX_ACTIVE.store(true, Ordering::Release);
        Ok(true)
    }
    #[cfg(windows)]
    {
        Ok(false)
    }
    #[cfg(not(any(
        windows,
        all(
            target_os = "linux",
            any(
                target_arch = "x86_64",
                target_arch = "aarch64",
                target_arch = "loongarch64"
            )
        )
    )))]
    {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "此平台尚无应用离线策略",
        ))
    }
}

/// 查询当前进程所处平台、架构、内核沙箱状态与离线合规策略说明。
pub fn offline_policy_summary() -> OfflinePolicySummary {
    let platform = std::env::consts::OS;
    let arch = std::env::consts::ARCH;
    let kernel_sandbox_supported = cfg!(all(
        target_os = "linux",
        any(
            target_arch = "x86_64",
            target_arch = "aarch64",
            target_arch = "loongarch64"
        )
    ));
    let kernel_sandbox_active = KERNEL_SANDBOX_ACTIVE.load(Ordering::Acquire);

    let policy_description = if kernel_sandbox_supported {
        let arch_label = match arch {
            "x86_64" => "x86_64（AUDIT_ARCH_X86_64，含 X32 位拦截）",
            "aarch64" => "aarch64（飞腾/鲲鹏 ARM64，AUDIT_ARCH_AARCH64）",
            "loongarch64" => "loongarch64（龙芯 3A5000/3A6000，AUDIT_ARCH_LOONGARCH64）",
            _ => arch,
        };
        if kernel_sandbox_active {
            format!(
                "Linux {arch_label} 已激活内核级 seccomp-BPF 离线沙箱：拒绝 io_uring_setup，socket/socketpair 仅放行 AF_UNIX 本地通信。"
            )
        } else {
            format!(
                "Linux {arch_label} 支持内核级 seccomp-BPF 离线沙箱（尚未调用 enforce_offline 激活）；激活后将拒绝 io_uring_setup 并限制套接字仅允许 AF_UNIX。"
            )
        }
    } else if cfg!(windows) {
        format!(
            "Windows {arch} 采用纯本地零网络依赖构建，配合 Windows Defender 防火墙出站阻断规则（Xunshu Offline）实现系统级断网约束。"
        )
    } else {
        format!("当前平台 {platform}/{arch} 尚未启用内核级离线沙箱策略。")
    };

    OfflinePolicySummary {
        platform,
        arch,
        kernel_sandbox_supported,
        kernel_sandbox_active,
        policy_description,
    }
}

/// 返回受支持信创 Linux 架构对应的 `AUDIT_ARCH_*` 常量，供诊断与跨平台测试核验。
pub const fn linux_audit_arch_for(arch: &str) -> Option<u32> {
    match arch.as_bytes() {
        b"x86_64" => Some(AUDIT_ARCH_X86_64),
        b"aarch64" => Some(AUDIT_ARCH_AARCH64),
        b"loongarch64" => Some(AUDIT_ARCH_LOONGARCH64),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audit_arch_constants_match_linux_uapi_definitions() {
        assert_eq!(AUDIT_ARCH_X86_64, 0xc000_003e);
        assert_eq!(AUDIT_ARCH_AARCH64, 0xc000_00b7);
        assert_eq!(AUDIT_ARCH_LOONGARCH64, 0xc000_0102);
        assert_eq!(X32_SYSCALL_BIT, 0x4000_0000);
        assert_eq!(linux_audit_arch_for("x86_64"), Some(AUDIT_ARCH_X86_64));
        assert_eq!(linux_audit_arch_for("aarch64"), Some(AUDIT_ARCH_AARCH64));
        assert_eq!(
            linux_audit_arch_for("loongarch64"),
            Some(AUDIT_ARCH_LOONGARCH64)
        );
        assert_eq!(linux_audit_arch_for("riscv32"), None);
    }

    #[test]
    fn offline_policy_summary_reports_platform_and_policy_details() {
        let summary = offline_policy_summary();
        assert_eq!(summary.platform, std::env::consts::OS);
        assert_eq!(summary.arch, std::env::consts::ARCH);
        assert!(!summary.policy_description.is_empty());

        #[cfg(windows)]
        {
            assert!(!summary.kernel_sandbox_supported);
            assert!(!summary.kernel_sandbox_active);
            assert!(summary.policy_description.contains("Xunshu Offline"));
            assert!(!enforce_offline().unwrap());
        }
    }
}
