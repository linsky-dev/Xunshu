//! Linux 全信创三架构（x86_64 / aarch64 / loongarch64）进程级 `seccomp-BPF` 离线策略。
//!
//! 面向统信 UOS、银河麒麟等国产 Linux 发行版，覆盖：
//! - `x86_64`（含兆芯/海光）：`AUDIT_ARCH_X86_64` 并拦截 `X32_SYSCALL_BIT`；
//! - `aarch64`（飞腾/鲲鹏 ARM64）：`AUDIT_ARCH_AARCH64`；
//! - `loongarch64`（龙芯 3A5000/3A6000）：`AUDIT_ARCH_LOONGARCH64`。
//!
//! 策略在进程内所有线程通过 `SECCOMP_FILTER_FLAG_TSYNC` 同步生效：
//! 1. 核验启动时未继承任何非 `AF_UNIX` 套接字描述符；
//! 2. 拒绝 `SYS_io_uring_setup`，防止借由 io_uring 间接创建网络套接字绕过过滤；
//! 3. 对 `SYS_socket` 与 `SYS_socketpair` 仅放行本地 `AF_UNIX`，其余地址族统一返回 `EPERM`。

use std::{io, mem::size_of, os::fd::RawFd, sync::OnceLock};

#[cfg(target_arch = "aarch64")]
use crate::AUDIT_ARCH_AARCH64 as CURRENT_AUDIT_ARCH;
#[cfg(target_arch = "loongarch64")]
use crate::AUDIT_ARCH_LOONGARCH64 as CURRENT_AUDIT_ARCH;
#[cfg(target_arch = "x86_64")]
use crate::{AUDIT_ARCH_X86_64 as CURRENT_AUDIT_ARCH, X32_SYSCALL_BIT};

const LOAD_WORD: u16 = 0x20;
const EQUAL: u16 = 0x15;
#[cfg(target_arch = "x86_64")]
const BIT_SET: u16 = 0x45;
const RETURN: u16 = 0x06;
const DENY: u32 = libc::SECCOMP_RET_ERRNO | libc::EPERM as u32;
const ALLOW: u32 = libc::SECCOMP_RET_ALLOW;

const fn op(code: u16, k: u32) -> libc::sock_filter {
    libc::sock_filter {
        code,
        jt: 0,
        jf: 0,
        k,
    }
}

const fn jump(code: u16, k: u32, jt: u8, jf: u8) -> libc::sock_filter {
    libc::sock_filter { code, jt, jf, k }
}

/// 构造当前架构对应的 `seccomp-BPF` 指令序列。
///
/// `seccomp_data` 在 x86_64 / aarch64 / loongarch64（均为小端 64 位架构）中的布局：
/// - `nr` 位于偏移 `0`（u32）
/// - `arch` 位于偏移 `4`（u32）
/// - `args[0]` 低 32 位位于偏移 `16`（对应 `socket`/`socketpair` 的 `domain: c_int`）
pub(crate) fn build_filter_program() -> Vec<libc::sock_filter> {
    let mut filters = Vec::with_capacity(15);
    // 1. 严格校验内核审计架构，拒绝跨 ABI（如 compat 32 位）绕过。
    filters.push(op(LOAD_WORD, 4));
    filters.push(jump(EQUAL, CURRENT_AUDIT_ARCH, 1, 0));
    filters.push(op(RETURN, DENY));

    // 2. 加载系统调用号。
    filters.push(op(LOAD_WORD, 0));

    // 3. x86_64 额外拦截 x32 ABI 系统调用位。
    #[cfg(target_arch = "x86_64")]
    {
        filters.push(jump(BIT_SET, X32_SYSCALL_BIT, 0, 1));
        filters.push(op(RETURN, DENY));
    }

    // 4. 拒绝 io_uring_setup，防止通过异步提交队列间接发起网络操作。
    filters.push(jump(EQUAL, libc::SYS_io_uring_setup as u32, 0, 1));
    filters.push(op(RETURN, DENY));

    // 5. 拦截 socket 与 socketpair，仅允许 AF_UNIX 本地通信。
    filters.push(jump(EQUAL, libc::SYS_socket as u32, 2, 0));
    filters.push(jump(EQUAL, libc::SYS_socketpair as u32, 1, 0));
    filters.push(op(RETURN, ALLOW));
    filters.push(op(LOAD_WORD, 16));
    filters.push(jump(EQUAL, libc::AF_UNIX as u32, 1, 0));
    filters.push(op(RETURN, DENY));
    filters.push(op(RETURN, ALLOW));
    filters
}

/// 扫描 `/proc/self/fd`，确认进程启动前未从父进程继承任何非 `AF_UNIX` 套接字。
fn ensure_local_descriptors() -> io::Result<()> {
    for item in std::fs::read_dir("/proc/self/fd")? {
        let item = item?;
        let Some(fd) = item
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<RawFd>().ok())
        else {
            continue;
        };
        let mut address: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
        let mut len = size_of::<libc::sockaddr_storage>() as libc::socklen_t;
        // getsockname 只读取本进程描述符的套接字族。
        if unsafe {
            libc::getsockname(
                fd,
                (&mut address as *mut libc::sockaddr_storage).cast(),
                &mut len,
            )
        } == 0
            && i32::from(address.ss_family) != libc::AF_UNIX
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "启动时继承了非本地套接字",
            ));
        }
    }
    Ok(())
}

/// 幂等安装当前进程的 `seccomp-BPF` 离线沙箱。
pub(crate) fn enforce() -> io::Result<()> {
    static INSTALLED: OnceLock<Result<(), String>> = OnceLock::new();
    INSTALLED
        .get_or_init(|| install().map_err(|error| error.to_string()))
        .clone()
        .map_err(io::Error::other)
}

fn install() -> io::Result<()> {
    ensure_local_descriptors()?;
    let mut filters = build_filter_program();
    let program = libc::sock_fprog {
        len: u16::try_from(filters.len())
            .map_err(|_| io::Error::other("seccomp 过滤器指令数超出上限"))?,
        filter: filters.as_mut_ptr(),
    };
    // 内核同步复制过滤器并让现有线程及后续子进程继承策略。
    if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let result = unsafe {
        libc::syscall(
            libc::SYS_seccomp,
            libc::SECCOMP_SET_MODE_FILTER,
            libc::SECCOMP_FILTER_FLAG_TSYNC,
            &program,
        )
    };
    match result {
        0 => Ok(()),
        -1 => Err(io::Error::last_os_error()),
        _ => Err(io::Error::other("无法同步进程线程的离线策略")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 轻量 BPF 解释器，用于在安装进内核前验证各架构的过滤程序跳转逻辑。
    fn eval_bpf(program: &[libc::sock_filter], arch: u32, nr: u32, arg0: u32) -> u32 {
        let mut acc: u32 = 0;
        let mut pc: usize = 0;
        while pc < program.len() {
            let ins = program[pc];
            pc += 1;
            match ins.code {
                LOAD_WORD => {
                    acc = match ins.k {
                        0 => nr,
                        4 => arch,
                        16 => arg0,
                        other => panic!("unexpected seccomp_data offset: {other}"),
                    };
                }
                EQUAL => {
                    pc += if acc == ins.k {
                        usize::from(ins.jt)
                    } else {
                        usize::from(ins.jf)
                    };
                }
                #[cfg(target_arch = "x86_64")]
                BIT_SET => {
                    pc += if (acc & ins.k) != 0 {
                        usize::from(ins.jt)
                    } else {
                        usize::from(ins.jf)
                    };
                }
                RETURN => return ins.k,
                other => panic!("unexpected BPF opcode: {other:#x}"),
            }
        }
        panic!("BPF program terminated without RETURN");
    }

    #[test]
    fn bpf_filter_enforces_arch_io_uring_and_unix_only_sockets() {
        let program = build_filter_program();
        // 错配架构必须拒绝。
        assert_eq!(
            eval_bpf(&program, CURRENT_AUDIT_ARCH ^ 1, libc::SYS_read as u32, 0),
            DENY
        );
        // x86_64 下置位 x32 位必须拒绝。
        #[cfg(target_arch = "x86_64")]
        assert_eq!(
            eval_bpf(
                &program,
                CURRENT_AUDIT_ARCH,
                (libc::SYS_read as u32) | X32_SYSCALL_BIT,
                0
            ),
            DENY
        );
        // io_uring_setup 必须拒绝。
        assert_eq!(
            eval_bpf(
                &program,
                CURRENT_AUDIT_ARCH,
                libc::SYS_io_uring_setup as u32,
                0
            ),
            DENY
        );
        // socket / socketpair 仅放行 AF_UNIX。
        assert_eq!(
            eval_bpf(
                &program,
                CURRENT_AUDIT_ARCH,
                libc::SYS_socket as u32,
                libc::AF_UNIX as u32
            ),
            ALLOW
        );
        assert_eq!(
            eval_bpf(
                &program,
                CURRENT_AUDIT_ARCH,
                libc::SYS_socketpair as u32,
                libc::AF_UNIX as u32
            ),
            ALLOW
        );
        for forbidden in [libc::AF_INET, libc::AF_INET6, libc::AF_NETLINK] {
            assert_eq!(
                eval_bpf(
                    &program,
                    CURRENT_AUDIT_ARCH,
                    libc::SYS_socket as u32,
                    forbidden as u32
                ),
                DENY
            );
            assert_eq!(
                eval_bpf(
                    &program,
                    CURRENT_AUDIT_ARCH,
                    libc::SYS_socketpair as u32,
                    forbidden as u32
                ),
                DENY
            );
        }
        // 普通本地文件读写系统调用放行。
        assert_eq!(
            eval_bpf(&program, CURRENT_AUDIT_ARCH, libc::SYS_read as u32, 0),
            ALLOW
        );
    }
}
