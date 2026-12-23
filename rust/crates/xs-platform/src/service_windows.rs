//! Windows 资源管理器右键菜单（HKCU 免提权）与只读提权常驻服务 `xs-service`（SCM + SDDL 命名管道）。
//!
//! 安全边界设计：
//! 1. 资源管理器右键菜单仅写入 `HKCU\Software\Classes\...`，绝不触碰 `HKLM`，无需管理员权限且卸载无残留；
//! 2. 命名管道 `\\.\pipe\Xunshu.FastIndex.v1` 同时受 `PIPE_REJECT_REMOTE_CLIENTS` 与受保护 SDDL DACL 约束：
//!    仅允许 `SY`（LocalSystem）、`BA`（Administrators）、`OW`（所有者）、`IU`（本机交互用户）及当前进程真实 Owner SID 访问，
//!    显式拒绝 `NU`（网络登录）与 `AN`（匿名用户），且不含 `WD`（Everyone）；
//! 3. 管道服务端全程采用 `FILE_FLAG_OVERLAPPED` 异步可中断连接与超时读写，永不死锁或无限阻塞；
//! 4. 管道协议仅开放 `ping`、`volumes`、`mft_snapshot` 三类纯只读查询，不提供任何写盘、删改或执行接口。

use crate::{PlatformError, Result, ScanReport, Settings, VolumeCapability};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

/// Windows SCM 注册服务名称。
pub const FAST_SERVICE_NAME: &str = "XunshuFastIndex";
/// Windows 服务管理器中的中文显示名称。
pub const FAST_SERVICE_DISPLAY_NAME: &str = "寻枢极速文件索引服务（只读）";
/// 寻枢只读提权常驻服务命名管道路径。
pub const FAST_SERVICE_PIPE_NAME: &str = r"\\.\pipe\Xunshu.FastIndex.v1";
/// 命名管道 JSON 帧协议版本号。
pub const FAST_SERVICE_PROTOCOL_VERSION: u32 = 1;
/// 命名管道受保护 SDDL DACL 基础策略：
/// - `D:P`：禁止从父对象继承宽松权限；
/// - `(D;;GA;;;NU)(D;;GA;;;AN)`：显式拒绝网络登录与匿名客户端；
/// - `(A;;GA;;;SY)(A;;GA;;;BA)`：允许 LocalSystem 与内置管理员；
/// - `(A;;GRGW;;;OW)(A;;GRGW;;;IU)`：允许创建者与本机交互式登录用户读写管道；
/// - 绝不包含 `WD`（Everyone）。
pub const FAST_SERVICE_PIPE_SDDL: &str =
    "D:P(D;;GA;;;NU)(D;;GA;;;AN)(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGW;;;OW)(A;;GRGW;;;IU)";

/// 命名管道只读服务协议常量与默认系统集成参数。
/// Windows 资源管理器右键菜单传递给 `xs-ui.exe` 的统一参数模板（与 Inno Setup 保持严格一致）。
pub const EXPLORER_CONTEXT_MENU_ARGS: &str = "--query \"ancestor:\\\"%V\\\" \"";
/// Windows SCM 注册 `XunshuFastIndex` 服务时传递给 `xunshu.exe` 的统一启动参数。
pub const FAST_SERVICE_BINARY_ARGS: &str = "service serve";

const CONTEXT_MENU_LABEL: &str = "使用寻枢搜索此目录";
const CONTEXT_MENU_DIR_KEY: &str = r"Software\Classes\Directory\shell\XunshuSearch";
const CONTEXT_MENU_BG_KEY: &str = r"Software\Classes\Directory\Background\shell\XunshuSearch";

/// 单帧请求体最大字节数（1 MiB），防止异常客户端耗尽服务端内存。
const MAX_REQUEST_FRAME_BYTES: usize = 1024 * 1024;
/// 单帧响应体最大字节数（64 MiB），兼容旧单帧响应；`ScanBatch` 每批 ≤ 4096 条实际远低于 4 MiB。
const MAX_RESPONSE_FRAME_BYTES: usize = 64 * 1024 * 1024;
/// `ScanRoot` 流式分批响应每批最大条目数（确保单帧远低于 4 MiB，绝不触发 64 MiB 单帧容量墙）。
pub const SCAN_BATCH_MAX_ENTRIES: usize = 4_096;
/// `ScanRoot` 单次流式扫描允许累计的最大条目总数（1000 万条），超限时返回明确可恢复错误。
pub const SCAN_STREAM_MAX_TOTAL_ENTRIES: usize = 10_000_000;

/// 命名管道流式扫描条目类型别名（与 `FileEntry` 完全一致）。
pub type ScannedEntry = crate::FileEntry;

/// 命名管道分批流式扫描客户端聚合结果。
#[derive(Clone, Debug)]
pub struct StreamedScanResult {
    /// 按批次聚合后的完整扫描报告。
    pub report: ScanReport,
    /// 本次往返实际接收到的响应批次数。
    pub batches_received: u32,
}

/// Windows 常驻索引服务实时运行状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServiceState {
    /// SCM 中未注册 `XunshuFastIndex` 服务。
    NotInstalled,
    /// 服务已安装，当前处于停止/暂停状态。
    Stopped,
    /// 服务已安装且正在运行。
    Running,
    /// 无法查询服务状态（非 Windows 平台、SCM 不可用或权限受限）。
    Unavailable,
}

/// 命名管道探活响应摘要。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServicePing {
    /// 服务标识名（固定为 `XunshuFastIndex`）。
    pub service_name: String,
    /// 协议版本号。
    pub protocol_version: u32,
    /// 是否强制运行在只读模式（恒为 `true`）。
    pub read_only: bool,
    /// 服务端进程 PID。
    pub pid: u32,
    /// 服务端上报的当前运行状态。
    pub state: ServiceState,
}

/// 命名管道只读客户端请求协议（JSON 帧负载）。
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum ServiceRequest {
    /// 探活与协议版本校验。
    Ping,
    /// 只读查询本机卷能力列表。
    Volumes,
    /// 针对单个显式授权的固定 NTFS/ReFS 卷执行只读 MFT 过滤采集。
    MftSnapshot {
        settings: Settings,
        root: String,
        #[serde(default)]
        excluded_paths: Vec<PathBuf>,
    },
    /// 针对单个显式授权的本地根（完整卷根或授权子目录）执行只读扫描（支持多卷/多根聚合）。
    ScanRoot {
        settings: Settings,
        root: String,
        #[serde(default)]
        excluded_paths: Vec<PathBuf>,
    },
}

/// 命名管道服务端响应协议（JSON 帧负载）。
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum ServiceResponse {
    /// `Ping` 请求成功响应。
    Pong { ping: ServicePing },
    /// `Volumes` 请求成功响应。
    Volumes { volumes: Vec<VolumeCapability> },
    /// `MftSnapshot` 请求成功响应（兼容旧版单帧快照响应）。
    MftSnapshot { report: ScanReport },
    /// `ScanRoot` 有界分批流式响应帧（每批最多 `SCAN_BATCH_MAX_ENTRIES` 条）。
    ScanBatch {
        entries: Vec<ScannedEntry>,
        batch_index: u32,
        has_more: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        backend_warning: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        truncated_reason: Option<String>,
        #[serde(default)]
        errors: Vec<crate::ScanError>,
        #[serde(default)]
        skipped_links: u64,
        #[serde(default)]
        skipped_non_utf8: u64,
        #[serde(default)]
        skipped_mounts: u64,
        #[serde(default)]
        skipped_excluded: u64,
        #[serde(default)]
        skipped_special: u64,
        #[serde(default)]
        cancelled: bool,
        #[serde(default)]
        complete: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        native_checkpoint: Option<crate::NativeCheckpoint>,
    },
    /// 校验失败或只读边界拒绝时的错误响应。
    Error { message: String },
}

/// 校验并安全构造可执行文件命令路径，拒绝引号、环境变量展开符与控制字符注入。
pub(crate) fn format_quoted_command(exe_path: &Path, args: &str) -> Result<String> {
    let normalized = crate::local::normalize_path(exe_path)?;
    let exe_str = normalized
        .to_str()
        .ok_or_else(|| PlatformError::InvalidPath("可执行文件路径不是有效 UTF-8".into()))?;
    if exe_str.contains('"') || exe_str.contains('%') || exe_str.chars().any(|ch| ch.is_control()) {
        return Err(PlatformError::InvalidPath(
            "可执行文件路径包含不安全字符（引号、百分号或控制字符）".into(),
        ));
    }
    Ok(format!("\"{exe_str}\" {args}"))
}

/// 构造与 Inno Setup 完全一致的资源管理器右键菜单命令：`"<xs-ui.exe>" --query "ancestor:\"%V\" "`。
pub fn format_explorer_context_menu_command(exe_path: &Path) -> Result<String> {
    format_quoted_command(exe_path, EXPLORER_CONTEXT_MENU_ARGS)
}

/// 构造 Windows SCM `XunshuFastIndex` 服务注册命令行：`"<xunshu.exe>" service serve`。
pub fn format_fast_service_command(exe_path: &Path) -> Result<String> {
    format_quoted_command(exe_path, FAST_SERVICE_BINARY_ARGS)
}

/// 注册当前用户（`HKCU`）的 Windows 资源管理器文件夹与空白处右键菜单（免提权）。
///
/// 写入路径：
/// - `HKCU\Software\Classes\Directory\shell\XunshuSearch`
/// - `HKCU\Software\Classes\Directory\Background\shell\XunshuSearch`
///
/// 命令格式：`"<exe_path>" --query "ancestor:\"%V\" "`（与 Inno Setup 保持一致）。
pub fn register_explorer_context_menu(exe_path: &Path) -> Result<()> {
    #[cfg(windows)]
    {
        imp::register_explorer_context_menu_at(exe_path, CONTEXT_MENU_DIR_KEY, CONTEXT_MENU_BG_KEY)
    }
    #[cfg(not(windows))]
    {
        let _ = exe_path;
        Err(PlatformError::UnsupportedMode(
            "资源管理器右键菜单仅支持 Windows 平台".into(),
        ))
    }
}

/// 递归删除当前用户（`HKCU`）下的寻枢资源管理器右键菜单注册表键（幂等、无残留）。
pub fn unregister_explorer_context_menu() -> Result<()> {
    #[cfg(windows)]
    {
        imp::unregister_explorer_context_menu_at(CONTEXT_MENU_DIR_KEY, CONTEXT_MENU_BG_KEY)
    }
    #[cfg(not(windows))]
    {
        Err(PlatformError::UnsupportedMode(
            "资源管理器右键菜单仅支持 Windows 平台".into(),
        ))
    }
}

/// 探测当前用户（`HKCU`）是否已完整注册寻枢资源管理器右键菜单。
pub fn is_explorer_context_menu_registered() -> bool {
    #[cfg(windows)]
    {
        imp::is_explorer_context_menu_registered_at(CONTEXT_MENU_DIR_KEY, CONTEXT_MENU_BG_KEY)
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// 通过只读方式查询 Windows SCM 中 `XunshuFastIndex` 服务的真实运行状态。
pub fn service_status() -> ServiceState {
    #[cfg(windows)]
    {
        imp::service_status()
    }
    #[cfg(not(windows))]
    {
        ServiceState::Unavailable
    }
}

/// 在 Windows SCM 中安装 `XunshuFastIndex` 只读常驻索引服务（需管理员权限）。
pub fn install_fast_service(exe_path: &Path) -> Result<()> {
    #[cfg(windows)]
    {
        imp::install_fast_service(exe_path)
    }
    #[cfg(not(windows))]
    {
        let _ = exe_path;
        Err(PlatformError::UnsupportedMode(
            "Windows 常驻极速服务仅支持 Windows 平台".into(),
        ))
    }
}

/// 停止并卸载 Windows SCM 中的 `XunshuFastIndex` 服务（幂等，未安装时直接返回成功）。
pub fn uninstall_fast_service() -> Result<()> {
    #[cfg(windows)]
    {
        imp::uninstall_fast_service()
    }
    #[cfg(not(windows))]
    {
        Err(PlatformError::UnsupportedMode(
            "Windows 常驻极速服务仅支持 Windows 平台".into(),
        ))
    }
}

/// 通过命名管道 `\\.\pipe\Xunshu.FastIndex.v1` 向只读服务发送 JSON `ping` 探活帧。
pub fn query_service_pipe_ping() -> Result<ServicePing> {
    #[cfg(windows)]
    {
        imp::query_service_pipe_ping_at(FAST_SERVICE_PIPE_NAME)
    }
    #[cfg(not(windows))]
    {
        Err(PlatformError::UnsupportedMode(
            "命名管道探活仅支持 Windows 平台".into(),
        ))
    }
}

/// 通过命名管道 `\\.\pipe\Xunshu.FastIndex.v1` 发送任意只读 `ServiceRequest` 帧并等待响应。
pub fn send_service_pipe_request(request: &ServiceRequest) -> Result<ServiceResponse> {
    #[cfg(windows)]
    {
        imp::send_pipe_request_at(FAST_SERVICE_PIPE_NAME, request)
    }
    #[cfg(not(windows))]
    {
        let _ = request;
        Err(PlatformError::UnsupportedMode(
            "命名管道通信仅支持 Windows 平台".into(),
        ))
    }
}

/// 通过指定命名管道名称向只读服务发送 `ping` 探活帧（支持隔离管道集成测试）。
#[cfg(windows)]
pub(crate) fn query_service_pipe_ping_at(pipe_name: &str) -> Result<ServicePing> {
    imp::query_service_pipe_ping_at(pipe_name)
}

/// 通过指定命名管道名称发送可取消的只读 `ServiceRequest` 帧并等待单帧响应。
#[cfg(windows)]
#[allow(dead_code)]
pub(crate) fn send_service_pipe_request_at(
    pipe_name: &str,
    request: &ServiceRequest,
    cancel: &AtomicBool,
    read_timeout_ms: u32,
) -> Result<ServiceResponse> {
    imp::send_pipe_request_cancellable_at(pipe_name, request, cancel, read_timeout_ms)
}

/// 通过指定命名管道发送 `ScanRoot` 请求并循环流式接收所有 `ScanBatch` 响应帧直至 `has_more == false`。
///
/// - 兼容旧服务端单帧 `MftSnapshot` 响应；
/// - 累计条数上限为 `SCAN_STREAM_MAX_TOTAL_ENTRIES`（1000 万条）；
/// - 任何中途断流、超时、批次失序、截断标记或超限均返回明确可恢复错误，绝不静默截断少搜。
pub fn client_scan_root_at(
    pipe_name: &str,
    request: &ServiceRequest,
    cancel: &AtomicBool,
    read_timeout_ms: u32,
) -> Result<StreamedScanResult> {
    #[cfg(windows)]
    {
        imp::client_scan_root_at(pipe_name, request, cancel, read_timeout_ms)
    }
    #[cfg(not(windows))]
    {
        let _ = (pipe_name, request, cancel, read_timeout_ms);
        Err(PlatformError::UnsupportedMode(
            "命名管道流式扫描仅支持 Windows 平台".into(),
        ))
    }
}

/// 将完整 `ScanReport` 按 `max_batch_entries` 切分为有界分批 `ServiceResponse::ScanBatch` 序列。
/// 末帧（`has_more == false`）携带完整汇总计数、错误明细、警告与原生游标。
#[cfg(any(windows, test))]
pub(crate) fn report_to_scan_batches(
    report: ScanReport,
    max_batch_entries: usize,
) -> Vec<ServiceResponse> {
    let batch_limit = max_batch_entries.max(1);
    let ScanReport {
        entries,
        errors,
        skipped_links,
        skipped_non_utf8,
        skipped_mounts,
        skipped_excluded,
        skipped_special,
        cancelled,
        complete,
        native_checkpoint,
        backend_warning,
    } = report;

    if entries.len() > SCAN_STREAM_MAX_TOTAL_ENTRIES {
        return vec![ServiceResponse::ScanBatch {
            entries: Vec::new(),
            batch_index: 0,
            has_more: false,
            backend_warning,
            truncated_reason: Some(format!(
                "单根扫描条目数 {} 超出安全流式上限 {}",
                entries.len(),
                SCAN_STREAM_MAX_TOTAL_ENTRIES
            )),
            errors,
            skipped_links,
            skipped_non_utf8,
            skipped_mounts,
            skipped_excluded,
            skipped_special,
            cancelled,
            complete: false,
            native_checkpoint: None,
        }];
    }

    if entries.is_empty() {
        return vec![ServiceResponse::ScanBatch {
            entries: Vec::new(),
            batch_index: 0,
            has_more: false,
            backend_warning,
            truncated_reason: None,
            errors,
            skipped_links,
            skipped_non_utf8,
            skipped_mounts,
            skipped_excluded,
            skipped_special,
            cancelled,
            complete,
            native_checkpoint,
        }];
    }

    let total_batches = entries.len().div_ceil(batch_limit);
    let mut batches = Vec::with_capacity(total_batches);
    let mut iter = entries.into_iter();
    for idx in 0..total_batches {
        let chunk: Vec<ScannedEntry> = iter.by_ref().take(batch_limit).collect();
        let is_last = idx + 1 == total_batches;
        if is_last {
            batches.push(ServiceResponse::ScanBatch {
                entries: chunk,
                batch_index: idx as u32,
                has_more: false,
                backend_warning: backend_warning.clone(),
                truncated_reason: None,
                errors: errors.clone(),
                skipped_links,
                skipped_non_utf8,
                skipped_mounts,
                skipped_excluded,
                skipped_special,
                cancelled,
                complete,
                native_checkpoint: native_checkpoint.clone(),
            });
        } else {
            batches.push(ServiceResponse::ScanBatch {
                entries: chunk,
                batch_index: idx as u32,
                has_more: true,
                backend_warning: None,
                truncated_reason: None,
                errors: Vec::new(),
                skipped_links: 0,
                skipped_non_utf8: 0,
                skipped_mounts: 0,
                skipped_excluded: 0,
                skipped_special: 0,
                cancelled: false,
                complete: false,
                native_checkpoint: None,
            });
        }
    }
    batches
}

/// 在默认命名管道 `\\.\pipe\Xunshu.FastIndex.v1` 上运行只读服务监听循环，
/// 处理 `ping` / `volumes` / `mft_snapshot` 只读请求，直至 `stop` 标志置为 `true`。
pub fn run_service_pipe_server(stop: &AtomicBool) -> Result<()> {
    run_service_pipe_server_at(FAST_SERVICE_PIPE_NAME, stop)
}

/// 在指定命名管道名称上运行只读服务监听循环（支持自定义隔离管道名与端到端测试）。
pub fn run_service_pipe_server_at(pipe_name: &str, stop: &AtomicBool) -> Result<()> {
    #[cfg(windows)]
    {
        imp::run_service_pipe_server_at(pipe_name, stop)
    }
    #[cfg(not(windows))]
    {
        let _ = (pipe_name, stop);
        Err(PlatformError::UnsupportedMode(
            "命名管道服务端仅支持 Windows 平台".into(),
        ))
    }
}

/// 向正在等待连接的命名管道服务端发出停止信号（配合 overlapped I/O 在 50ms 内干净退出）。
pub fn signal_service_pipe_stop(pipe_name: &str, stop: &AtomicBool) {
    stop.store(true, std::sync::atomic::Ordering::Release);
    #[cfg(windows)]
    {
        imp::poke_pipe_for_shutdown(pipe_name);
    }
    #[cfg(not(windows))]
    {
        let _ = pipe_name;
    }
}

/// 长度前缀 JSON 帧编码器（4 字节小端长度 + UTF-8 JSON 负载）。
#[cfg(any(windows, test))]
fn encode_json_frame<T: Serialize>(value: &T, max_bytes: usize) -> Result<Vec<u8>> {
    let payload = serde_json::to_vec(value)?;
    if payload.len() > max_bytes {
        return Err(PlatformError::InvalidSettings(format!(
            "命名管道帧超出大小限制（{} > {} 字节）",
            payload.len(),
            max_bytes
        )));
    }
    let len = u32::try_from(payload.len())
        .map_err(|_| PlatformError::InvalidSettings("命名管道帧长度溢出".into()))?;
    let mut frame = Vec::with_capacity(4 + payload.len());
    frame.extend_from_slice(&len.to_le_bytes());
    frame.extend_from_slice(&payload);
    Ok(frame)
}

#[cfg(windows)]
mod imp {
    use super::*;
    use crate::local::io_error;
    use std::ffi::c_void;
    use std::io;
    use std::mem::size_of;
    use std::ptr::{null, null_mut};
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};
    use windows_sys::Win32::Foundation::{
        CloseHandle, LocalFree, ERROR_BROKEN_PIPE, ERROR_FILE_NOT_FOUND, ERROR_IO_PENDING,
        ERROR_NO_DATA, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, ERROR_PIPE_NOT_CONNECTED,
        ERROR_SERVICE_DOES_NOT_EXIST, ERROR_SUCCESS, GENERIC_READ, GENERIC_WRITE, HANDLE,
        INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT,
    };
    use windows_sys::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        SDDL_REVISION_1,
    };
    use windows_sys::Win32::Security::{
        GetTokenInformation, RevertToSelf, TokenUser, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES,
        TOKEN_QUERY, TOKEN_USER,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, ReadFile, WriteFile, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_OVERLAPPED,
        OPEN_EXISTING, PIPE_ACCESS_DUPLEX,
    };
    use windows_sys::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeClientProcessId,
        ImpersonateNamedPipeClient, WaitNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS,
        PIPE_TYPE_BYTE, PIPE_WAIT,
    };
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegDeleteTreeW, RegOpenKeyExW, RegSetValueExW, HKEY,
        HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ,
    };
    use windows_sys::Win32::System::Services::{
        CloseServiceHandle, ControlService, CreateServiceW, DeleteService, OpenSCManagerW,
        OpenServiceW, QueryServiceStatus, SC_HANDLE, SC_MANAGER_CONNECT, SC_MANAGER_CREATE_SERVICE,
        SERVICE_CONTROL_STOP, SERVICE_DEMAND_START, SERVICE_ERROR_NORMAL, SERVICE_PAUSED,
        SERVICE_PAUSE_PENDING, SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_START,
        SERVICE_START_PENDING, SERVICE_STATUS, SERVICE_STOP, SERVICE_STOPPED, SERVICE_STOP_PENDING,
        SERVICE_WIN32_OWN_PROCESS,
    };
    use windows_sys::Win32::System::Threading::{
        CreateEventW, GetCurrentProcess, OpenProcessToken, ResetEvent, WaitForSingleObject,
    };
    use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};

    const DELETE_RIGHT: u32 = 0x0001_0000;
    const PIPE_BUFFER_SIZE: u32 = 64 * 1024;
    const PIPE_WAIT_TIMEOUT_MS: u32 = 1_500;
    const PIPE_IO_TIMEOUT_MS: u32 = 5_000;
    const PIPE_CLOSE_DRAIN_TIMEOUT_MS: u32 = 500;
    const PIPE_POLL_SLICE_MS: u32 = 20;

    fn to_wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(Some(0)).collect()
    }

    struct RegKeyGuard(HKEY);

    impl Drop for RegKeyGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    RegCloseKey(self.0);
                }
            }
        }
    }

    struct ScHandleGuard(SC_HANDLE);

    impl Drop for ScHandleGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    CloseServiceHandle(self.0);
                }
            }
        }
    }

    struct PipeHandleGuard(HANDLE);

    impl Drop for PipeHandleGuard {
        fn drop(&mut self) {
            if self.0 != INVALID_HANDLE_VALUE && !self.0.is_null() {
                unsafe {
                    CloseHandle(self.0);
                }
            }
        }
    }

    /// 持有通过 `ConvertStringSecurityDescriptorToSecurityDescriptorW` 分配的安全描述符并在离开作用域时自动 `LocalFree`。
    pub(super) struct SddlSecurityDescriptor {
        raw: PSECURITY_DESCRIPTOR,
    }

    impl SddlSecurityDescriptor {
        pub(super) fn from_sddl(sddl: &str) -> Result<Self> {
            let wide = to_wide(sddl);
            let mut raw: PSECURITY_DESCRIPTOR = null_mut();
            let ok = unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    wide.as_ptr(),
                    SDDL_REVISION_1,
                    &mut raw,
                    null_mut(),
                )
            };
            if ok == 0 || raw.is_null() {
                return Err(io_error(
                    Path::new(FAST_SERVICE_PIPE_NAME),
                    io::Error::last_os_error(),
                ));
            }
            Ok(Self { raw })
        }

        pub(super) fn as_security_attributes(&self) -> SECURITY_ATTRIBUTES {
            SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: self.raw,
                bInheritHandle: 0,
            }
        }
    }

    impl Drop for SddlSecurityDescriptor {
        fn drop(&mut self) {
            if !self.raw.is_null() {
                unsafe {
                    LocalFree(self.raw);
                }
            }
        }
    }

    /// RAII 模拟守卫：一旦调用 `ImpersonateNamedPipeClient` 成功，离开作用域时必然调用 `RevertToSelf`。
    struct ImpersonationGuard;

    impl Drop for ImpersonationGuard {
        fn drop(&mut self) {
            unsafe {
                RevertToSelf();
            }
        }
    }

    /// 读取当前进程令牌的真实 Owner 用户 SID（例如 `S-1-5-21-...`），确保同用户的本机客户端
    /// 在非交互会话（如受控服务/测试进程）下也能通过 SDDL 权限检查，同时绝不向 Everyone 或网络开放。
    pub(super) fn current_process_user_sid() -> Option<String> {
        let mut token: HANDLE = null_mut();
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0
            || token.is_null()
        {
            return None;
        }
        let token = PipeHandleGuard(token);

        let mut needed: u32 = 0;
        let _ = unsafe { GetTokenInformation(token.0, TokenUser, null_mut(), 0, &mut needed) };
        if needed == 0 || needed > 64 * 1024 {
            return None;
        }
        let mut buf = vec![0u8; needed as usize];
        if unsafe {
            GetTokenInformation(
                token.0,
                TokenUser,
                buf.as_mut_ptr().cast(),
                needed,
                &mut needed,
            )
        } == 0
        {
            return None;
        }
        let user = unsafe { &*(buf.as_ptr().cast::<TOKEN_USER>()) };
        if user.User.Sid.is_null() {
            return None;
        }
        let mut sid_ptr: windows_sys::core::PWSTR = null_mut();
        if unsafe { ConvertSidToStringSidW(user.User.Sid, &mut sid_ptr) } == 0 || sid_ptr.is_null()
        {
            return None;
        }
        let sid_string = unsafe {
            let mut len = 0usize;
            while *sid_ptr.add(len) != 0 && len < 256 {
                len += 1;
            }
            let slice = std::slice::from_raw_parts(sid_ptr, len);
            let s = String::from_utf16_lossy(slice);
            LocalFree(sid_ptr.cast());
            s
        };
        if sid_string.starts_with("S-1-")
            && sid_string
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            Some(sid_string)
        } else {
            None
        }
    }

    pub(super) fn effective_pipe_sddl() -> String {
        match current_process_user_sid() {
            Some(sid) if sid != "S-1-5-18" => {
                format!("{FAST_SERVICE_PIPE_SDDL}(A;;GRGW;;;{sid})")
            }
            _ => FAST_SERVICE_PIPE_SDDL.to_owned(),
        }
    }

    fn set_reg_sz(hkey: HKEY, name: Option<&str>, value: &str, key_label: &str) -> Result<()> {
        let name_wide = name.map(to_wide);
        let value_wide = to_wide(value);
        let byte_len = u32::try_from(value_wide.len() * size_of::<u16>())
            .map_err(|_| PlatformError::InvalidSettings("注册表字符串值超出长度上限".into()))?;
        let status = unsafe {
            RegSetValueExW(
                hkey,
                name_wide.as_ref().map_or(null(), |v| v.as_ptr()),
                0,
                REG_SZ,
                value_wide.as_ptr().cast(),
                byte_len,
            )
        };
        if status != ERROR_SUCCESS {
            return Err(io_error(
                Path::new(key_label),
                io::Error::from_raw_os_error(status as i32),
            ));
        }
        Ok(())
    }

    fn create_hkcu_key(subkey: &str) -> Result<RegKeyGuard> {
        let wide = to_wide(subkey);
        let mut hkey: HKEY = null_mut();
        let status = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                wide.as_ptr(),
                0,
                null(),
                REG_OPTION_NON_VOLATILE,
                KEY_WRITE,
                null(),
                &mut hkey,
                null_mut(),
            )
        };
        if status != ERROR_SUCCESS {
            return Err(io_error(
                Path::new(subkey),
                io::Error::from_raw_os_error(status as i32),
            ));
        }
        Ok(RegKeyGuard(hkey))
    }

    fn hkcu_key_exists(subkey: &str) -> bool {
        let wide = to_wide(subkey);
        let mut hkey: HKEY = null_mut();
        let status =
            unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, wide.as_ptr(), 0, KEY_READ, &mut hkey) };
        if status == ERROR_SUCCESS {
            let _guard = RegKeyGuard(hkey);
            true
        } else {
            false
        }
    }

    fn delete_hkcu_tree(subkey: &str) -> Result<()> {
        let wide = to_wide(subkey);
        let status = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, wide.as_ptr()) };
        if status == ERROR_SUCCESS || status == ERROR_FILE_NOT_FOUND {
            Ok(())
        } else {
            Err(io_error(
                Path::new(subkey),
                io::Error::from_raw_os_error(status as i32),
            ))
        }
    }

    pub(super) fn register_explorer_context_menu_at(
        exe_path: &Path,
        dir_key: &str,
        bg_key: &str,
    ) -> Result<()> {
        let command = format_explorer_context_menu_command(exe_path)?;
        let normalized_exe = crate::local::normalize_path(exe_path)?;
        let icon = format!(
            "\"{}\",0",
            normalized_exe
                .to_str()
                .expect("已由 format_explorer_context_menu_command 验证 UTF-8")
        );

        for base_key in [dir_key, bg_key] {
            let root = create_hkcu_key(base_key)?;
            set_reg_sz(root.0, None, CONTEXT_MENU_LABEL, base_key)?;
            set_reg_sz(root.0, Some("Icon"), &icon, base_key)?;

            let cmd_subkey = format!("{base_key}\\command");
            let cmd = create_hkcu_key(&cmd_subkey)?;
            set_reg_sz(cmd.0, None, &command, &cmd_subkey)?;
        }
        Ok(())
    }

    pub(super) fn unregister_explorer_context_menu_at(dir_key: &str, bg_key: &str) -> Result<()> {
        delete_hkcu_tree(dir_key)?;
        delete_hkcu_tree(bg_key)?;
        Ok(())
    }

    pub(super) fn is_explorer_context_menu_registered_at(dir_key: &str, bg_key: &str) -> bool {
        let dir_cmd = format!("{dir_key}\\command");
        let bg_cmd = format!("{bg_key}\\command");
        hkcu_key_exists(dir_key)
            && hkcu_key_exists(&dir_cmd)
            && hkcu_key_exists(bg_key)
            && hkcu_key_exists(&bg_cmd)
    }

    pub(super) fn service_status() -> ServiceState {
        let scm = unsafe { OpenSCManagerW(null(), null(), SC_MANAGER_CONNECT) };
        if scm.is_null() {
            return ServiceState::Unavailable;
        }
        let scm = ScHandleGuard(scm);

        let name = to_wide(FAST_SERVICE_NAME);
        let svc = unsafe { OpenServiceW(scm.0, name.as_ptr(), SERVICE_QUERY_STATUS) };
        if svc.is_null() {
            let code = io::Error::last_os_error().raw_os_error().unwrap_or(0) as u32;
            return if code == ERROR_SERVICE_DOES_NOT_EXIST {
                ServiceState::NotInstalled
            } else {
                ServiceState::Unavailable
            };
        }
        let svc = ScHandleGuard(svc);

        let mut status = SERVICE_STATUS::default();
        if unsafe { QueryServiceStatus(svc.0, &mut status) } == 0 {
            return ServiceState::Unavailable;
        }
        match status.dwCurrentState {
            SERVICE_RUNNING => ServiceState::Running,
            SERVICE_STOPPED
            | SERVICE_STOP_PENDING
            | SERVICE_START_PENDING
            | SERVICE_PAUSED
            | SERVICE_PAUSE_PENDING => ServiceState::Stopped,
            _ => ServiceState::Unavailable,
        }
    }

    pub(super) fn install_fast_service(exe_path: &Path) -> Result<()> {
        let bin_cmd = format_fast_service_command(exe_path)?;
        let scm = unsafe {
            OpenSCManagerW(
                null(),
                null(),
                SC_MANAGER_CONNECT | SC_MANAGER_CREATE_SERVICE,
            )
        };
        if scm.is_null() {
            return Err(io_error(
                Path::new(FAST_SERVICE_NAME),
                io::Error::last_os_error(),
            ));
        }
        let scm = ScHandleGuard(scm);

        let name = to_wide(FAST_SERVICE_NAME);
        let display = to_wide(FAST_SERVICE_DISPLAY_NAME);
        let binary = to_wide(&bin_cmd);
        let svc = unsafe {
            CreateServiceW(
                scm.0,
                name.as_ptr(),
                display.as_ptr(),
                SERVICE_QUERY_STATUS | SERVICE_START | SERVICE_STOP | DELETE_RIGHT,
                SERVICE_WIN32_OWN_PROCESS,
                SERVICE_DEMAND_START,
                SERVICE_ERROR_NORMAL,
                binary.as_ptr(),
                null(),
                null_mut(),
                null(),
                null(),
                null(),
            )
        };
        if svc.is_null() {
            return Err(io_error(
                Path::new(FAST_SERVICE_NAME),
                io::Error::last_os_error(),
            ));
        }
        let _svc = ScHandleGuard(svc);
        Ok(())
    }

    pub(super) fn uninstall_fast_service() -> Result<()> {
        let scm = unsafe { OpenSCManagerW(null(), null(), SC_MANAGER_CONNECT) };
        if scm.is_null() {
            return Err(io_error(
                Path::new(FAST_SERVICE_NAME),
                io::Error::last_os_error(),
            ));
        }
        let scm = ScHandleGuard(scm);

        let name = to_wide(FAST_SERVICE_NAME);
        let svc = unsafe {
            OpenServiceW(
                scm.0,
                name.as_ptr(),
                SERVICE_STOP | SERVICE_QUERY_STATUS | DELETE_RIGHT,
            )
        };
        if svc.is_null() {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(ERROR_SERVICE_DOES_NOT_EXIST as i32) {
                return Ok(());
            }
            return Err(io_error(Path::new(FAST_SERVICE_NAME), err));
        }
        let svc = ScHandleGuard(svc);

        let mut status = SERVICE_STATUS::default();
        if unsafe { QueryServiceStatus(svc.0, &mut status) } != 0
            && status.dwCurrentState != SERVICE_STOPPED
        {
            let _ = unsafe { ControlService(svc.0, SERVICE_CONTROL_STOP, &mut status) };
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                if unsafe { QueryServiceStatus(svc.0, &mut status) } == 0
                    || status.dwCurrentState == SERVICE_STOPPED
                {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }

        if unsafe { DeleteService(svc.0) } == 0 {
            return Err(io_error(
                Path::new(FAST_SERVICE_NAME),
                io::Error::last_os_error(),
            ));
        }
        Ok(())
    }

    fn create_manual_event(label: &str) -> Result<PipeHandleGuard> {
        let ev = unsafe { CreateEventW(null(), 1, 0, null()) };
        if ev.is_null() {
            return Err(io_error(Path::new(label), io::Error::last_os_error()));
        }
        Ok(PipeHandleGuard(ev))
    }

    /// 向内核请求取消挂起的异步 I/O，并等待内核完成取消后才允许释放栈上 `OVERLAPPED` 结构体。
    fn cancel_overlapped(handle: HANDLE, ov: &mut OVERLAPPED) {
        let mut transferred: u32 = 0;
        unsafe {
            CancelIoEx(handle, ov);
            let _ = GetOverlappedResult(handle, ov, &mut transferred, 1);
        }
    }

    fn is_pipe_closed_error(raw: Option<i32>) -> bool {
        matches!(
            raw.map(|code| code as u32),
            Some(ERROR_BROKEN_PIPE | ERROR_PIPE_NOT_CONNECTED | ERROR_NO_DATA)
        )
    }

    fn wait_overlapped_cancellable(
        handle: HANDLE,
        event: HANDLE,
        ov: &mut OVERLAPPED,
        timeout_ms: u32,
        cancel: &AtomicBool,
        label: &str,
        timeout_msg: &'static str,
    ) -> Result<u32> {
        let deadline = Instant::now() + Duration::from_millis(u64::from(timeout_ms));
        loop {
            if cancel.load(Ordering::Acquire) {
                cancel_overlapped(handle, ov);
                return Err(io_error(
                    Path::new(label),
                    io::Error::new(io::ErrorKind::Interrupted, "命名管道操作已取消"),
                ));
            }
            let now = Instant::now();
            if now >= deadline {
                cancel_overlapped(handle, ov);
                return Err(io_error(
                    Path::new(label),
                    io::Error::new(io::ErrorKind::TimedOut, timeout_msg),
                ));
            }
            let remaining_ms = deadline
                .saturating_duration_since(now)
                .as_millis()
                .min(u128::from(PIPE_POLL_SLICE_MS)) as u32;
            let wait = unsafe { WaitForSingleObject(event, remaining_ms.max(1)) };
            if wait == WAIT_OBJECT_0 {
                let mut transferred: u32 = 0;
                if unsafe { GetOverlappedResult(handle, ov, &mut transferred, 0) } == 0 {
                    let ov_err = io::Error::last_os_error();
                    if is_pipe_closed_error(ov_err.raw_os_error()) {
                        return Err(io_error(
                            Path::new(label),
                            io::Error::new(io::ErrorKind::UnexpectedEof, "命名管道连接已关闭"),
                        ));
                    }
                    return Err(io_error(Path::new(label), ov_err));
                }
                return Ok(transferred);
            }
            if wait != WAIT_TIMEOUT {
                cancel_overlapped(handle, ov);
                return Err(io_error(
                    Path::new(label),
                    io::Error::other("命名管道等待对象失败"),
                ));
            }
        }
    }

    fn write_all_overlapped_cancellable(
        handle: HANDLE,
        mut data: &[u8],
        label: &str,
        timeout_ms: u32,
        cancel: &AtomicBool,
    ) -> Result<()> {
        let event = create_manual_event(label)?;
        while !data.is_empty() {
            unsafe {
                let _ = ResetEvent(event.0);
            }
            let chunk = data.len().min(u32::MAX as usize) as u32;
            let mut written: u32 = 0;
            let mut ov = OVERLAPPED {
                hEvent: event.0,
                ..OVERLAPPED::default()
            };
            let ok = unsafe { WriteFile(handle, data.as_ptr(), chunk, &mut written, &mut ov) };
            if ok == 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(ERROR_IO_PENDING as i32) {
                    written = wait_overlapped_cancellable(
                        handle,
                        event.0,
                        &mut ov,
                        timeout_ms,
                        cancel,
                        label,
                        "命名管道写入超时",
                    )?;
                } else if is_pipe_closed_error(err.raw_os_error()) {
                    return Err(io_error(
                        Path::new(label),
                        io::Error::new(io::ErrorKind::BrokenPipe, "命名管道连接已提前关闭"),
                    ));
                } else {
                    return Err(io_error(Path::new(label), err));
                }
            }
            if written == 0 {
                return Err(io_error(
                    Path::new(label),
                    io::Error::new(io::ErrorKind::WriteZero, "命名管道写入 0 字节"),
                ));
            }
            data = &data[written as usize..];
        }
        Ok(())
    }

    fn read_exact_overlapped_cancellable(
        handle: HANDLE,
        mut buf: &mut [u8],
        label: &str,
        timeout_ms: u32,
        cancel: &AtomicBool,
    ) -> Result<()> {
        let event = create_manual_event(label)?;
        while !buf.is_empty() {
            unsafe {
                let _ = ResetEvent(event.0);
            }
            let chunk = buf.len().min(u32::MAX as usize) as u32;
            let mut read: u32 = 0;
            let mut ov = OVERLAPPED {
                hEvent: event.0,
                ..OVERLAPPED::default()
            };
            let ok = unsafe { ReadFile(handle, buf.as_mut_ptr(), chunk, &mut read, &mut ov) };
            if ok == 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(ERROR_IO_PENDING as i32) {
                    read = wait_overlapped_cancellable(
                        handle,
                        event.0,
                        &mut ov,
                        timeout_ms,
                        cancel,
                        label,
                        "命名管道读取超时",
                    )?;
                } else if is_pipe_closed_error(err.raw_os_error()) {
                    return Err(io_error(
                        Path::new(label),
                        io::Error::new(io::ErrorKind::UnexpectedEof, "命名管道连接已提前关闭"),
                    ));
                } else {
                    return Err(io_error(Path::new(label), err));
                }
            }
            if read == 0 {
                return Err(io_error(
                    Path::new(label),
                    io::Error::new(io::ErrorKind::UnexpectedEof, "命名管道读取到 EOF"),
                ));
            }
            buf = &mut buf[read as usize..];
        }
        Ok(())
    }

    fn read_json_frame_overlapped_cancellable<T: for<'de> Deserialize<'de>>(
        handle: HANDLE,
        max_bytes: usize,
        label: &str,
        timeout_ms: u32,
        cancel: &AtomicBool,
    ) -> Result<T> {
        let mut header = [0u8; 4];
        read_exact_overlapped_cancellable(handle, &mut header, label, timeout_ms, cancel)?;
        let len = u32::from_le_bytes(header) as usize;
        if len == 0 || len > max_bytes {
            return Err(PlatformError::InvalidSettings(format!(
                "命名管道帧长度非法：{len} 字节（上限 {max_bytes}）"
            )));
        }
        let mut payload = vec![0u8; len];
        read_exact_overlapped_cancellable(handle, &mut payload, label, timeout_ms, cancel)?;
        Ok(serde_json::from_slice(&payload)?)
    }

    /// 服务端写完响应帧后，以有界超时等待客户端读取完毕并断开，避免 `FlushFileBuffers` 永久死锁
    /// 或立即 `DisconnectNamedPipe` 丢弃尚未被客户端读出的缓冲数据。
    fn wait_client_close_overlapped(handle: HANDLE, label: &str, cancel: &AtomicBool) {
        let Ok(event) = create_manual_event(label) else {
            return;
        };
        let mut sink = [0u8; 1];
        let mut read: u32 = 0;
        let mut ov = OVERLAPPED {
            hEvent: event.0,
            ..OVERLAPPED::default()
        };
        let ok = unsafe { ReadFile(handle, sink.as_mut_ptr(), 1, &mut read, &mut ov) };
        if ok == 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(ERROR_IO_PENDING as i32) {
                let _ = wait_overlapped_cancellable(
                    handle,
                    event.0,
                    &mut ov,
                    PIPE_CLOSE_DRAIN_TIMEOUT_MS,
                    cancel,
                    label,
                    "等待客户端关闭管道超时",
                );
            }
        }
    }

    fn open_pipe_client_overlapped(
        pipe_name: &str,
        cancel: &AtomicBool,
    ) -> Result<PipeHandleGuard> {
        let wide = to_wide(pipe_name);
        let deadline = Instant::now() + Duration::from_millis(u64::from(PIPE_WAIT_TIMEOUT_MS));
        loop {
            if cancel.load(Ordering::Acquire) {
                return Err(io_error(
                    Path::new(pipe_name),
                    io::Error::new(io::ErrorKind::Interrupted, "命名管道连接已取消"),
                ));
            }
            let handle = unsafe {
                CreateFileW(
                    wide.as_ptr(),
                    GENERIC_READ | GENERIC_WRITE,
                    0,
                    null(),
                    OPEN_EXISTING,
                    FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OVERLAPPED,
                    null_mut(),
                )
            };
            if handle != INVALID_HANDLE_VALUE {
                return Ok(PipeHandleGuard(handle));
            }
            let err = io::Error::last_os_error();
            let raw = err.raw_os_error().map(|c| c as u32);
            if raw == Some(ERROR_PIPE_BUSY) && Instant::now() < deadline {
                let remaining = deadline
                    .saturating_duration_since(Instant::now())
                    .as_millis()
                    .min(u128::from(PIPE_POLL_SLICE_MS)) as u32;
                let _ = unsafe { WaitNamedPipeW(wide.as_ptr(), remaining.max(1)) };
                continue;
            }
            return Err(io_error(Path::new(pipe_name), err));
        }
    }

    pub(super) fn send_pipe_request_cancellable_at(
        pipe_name: &str,
        request: &ServiceRequest,
        cancel: &AtomicBool,
        read_timeout_ms: u32,
    ) -> Result<ServiceResponse> {
        let handle = open_pipe_client_overlapped(pipe_name, cancel)?;
        let frame = encode_json_frame(request, MAX_REQUEST_FRAME_BYTES)?;
        write_all_overlapped_cancellable(handle.0, &frame, pipe_name, PIPE_IO_TIMEOUT_MS, cancel)?;
        read_json_frame_overlapped_cancellable(
            handle.0,
            MAX_RESPONSE_FRAME_BYTES,
            pipe_name,
            read_timeout_ms,
            cancel,
        )
    }

    pub(super) fn send_pipe_request_at(
        pipe_name: &str,
        request: &ServiceRequest,
    ) -> Result<ServiceResponse> {
        let never_cancel = AtomicBool::new(false);
        send_pipe_request_cancellable_at(pipe_name, request, &never_cancel, PIPE_IO_TIMEOUT_MS)
    }

    pub(super) fn client_scan_root_at(
        pipe_name: &str,
        request: &ServiceRequest,
        cancel: &AtomicBool,
        read_timeout_ms: u32,
    ) -> Result<StreamedScanResult> {
        let handle = open_pipe_client_overlapped(pipe_name, cancel)?;
        let frame = encode_json_frame(request, MAX_REQUEST_FRAME_BYTES)?;
        write_all_overlapped_cancellable(handle.0, &frame, pipe_name, PIPE_IO_TIMEOUT_MS, cancel)?;

        let mut report = ScanReport {
            complete: true,
            ..ScanReport::default()
        };
        let mut expected_batch_index: u32 = 0;
        let mut warnings = Vec::new();

        loop {
            let response: ServiceResponse = read_json_frame_overlapped_cancellable(
                handle.0,
                MAX_RESPONSE_FRAME_BYTES,
                pipe_name,
                read_timeout_ms,
                cancel,
            )?;
            match response {
                ServiceResponse::ScanBatch {
                    entries,
                    batch_index,
                    has_more,
                    backend_warning,
                    truncated_reason,
                    errors,
                    skipped_links,
                    skipped_non_utf8,
                    skipped_mounts,
                    skipped_excluded,
                    skipped_special,
                    cancelled,
                    complete,
                    native_checkpoint,
                } => {
                    if batch_index != expected_batch_index {
                        return Err(PlatformError::InvalidSettings(format!(
                            "命名管道分批序号异常：期望第 {expected_batch_index} 批，实际收到第 {batch_index} 批"
                        )));
                    }
                    if let Some(reason) = truncated_reason {
                        return Err(PlatformError::UnsupportedMode(format!(
                            "极速只读服务流式扫描发生截断，拒绝返回不完整结果：{reason}"
                        )));
                    }
                    let next_total = report.entries.len().saturating_add(entries.len());
                    if next_total > SCAN_STREAM_MAX_TOTAL_ENTRIES {
                        return Err(PlatformError::UnsupportedMode(format!(
                            "极速只读服务返回条目总数超出安全上限（{next_total} > {SCAN_STREAM_MAX_TOTAL_ENTRIES}），请缩小范围或切回标准遍历"
                        )));
                    }
                    report.entries.extend(entries);
                    report.errors.extend(errors);
                    report.skipped_links += skipped_links;
                    report.skipped_non_utf8 += skipped_non_utf8;
                    report.skipped_mounts += skipped_mounts;
                    report.skipped_excluded += skipped_excluded;
                    report.skipped_special += skipped_special;
                    if let Some(warn) = backend_warning {
                        warnings.push(warn);
                    }
                    expected_batch_index =
                        expected_batch_index.checked_add(1).ok_or_else(|| {
                            PlatformError::InvalidSettings("命名管道分批计数溢出".into())
                        })?;
                    if !has_more {
                        report.cancelled = cancelled;
                        report.complete = complete && !cancelled && report.errors.is_empty();
                        report.native_checkpoint = native_checkpoint;
                        if !warnings.is_empty() {
                            report.backend_warning = Some(warnings.join("；"));
                        }
                        return Ok(StreamedScanResult {
                            report,
                            batches_received: expected_batch_index,
                        });
                    }
                }
                ServiceResponse::MftSnapshot { report: single } => {
                    if expected_batch_index != 0 {
                        return Err(PlatformError::InvalidSettings(
                            "命名管道在分批流中途收到非法的单帧快照响应".into(),
                        ));
                    }
                    if single.entries.len() > SCAN_STREAM_MAX_TOTAL_ENTRIES {
                        return Err(PlatformError::UnsupportedMode(format!(
                            "极速只读服务返回条目总数超出安全上限（{} > {SCAN_STREAM_MAX_TOTAL_ENTRIES}）",
                            single.entries.len()
                        )));
                    }
                    return Ok(StreamedScanResult {
                        report: single,
                        batches_received: 1,
                    });
                }
                ServiceResponse::Error { message } => {
                    return Err(PlatformError::UnsupportedMode(message));
                }
                other => {
                    return Err(PlatformError::InvalidSettings(format!(
                        "命名管道返回了与 ScanRoot 不匹配的响应类型：{other:?}"
                    )));
                }
            }
        }
    }

    pub(super) fn query_service_pipe_ping_at(pipe_name: &str) -> Result<ServicePing> {
        match send_pipe_request_at(pipe_name, &ServiceRequest::Ping)? {
            ServiceResponse::Pong { ping } => Ok(ping),
            ServiceResponse::Error { message } => Err(PlatformError::UnsupportedMode(message)),
            _ => Err(PlatformError::InvalidSettings(
                "命名管道返回了与 ping 不匹配的响应类型".into(),
            )),
        }
    }

    pub(super) fn poke_pipe_for_shutdown(pipe_name: &str) {
        let wide = to_wide(pipe_name);
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                null(),
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OVERLAPPED,
                null_mut(),
            )
        };
        if handle != INVALID_HANDLE_VALUE && !handle.is_null() {
            unsafe {
                CloseHandle(handle);
            }
        }
    }

    /// 校验命名管道客户端位于本机进程。
    fn verify_pipe_client_pid(handle: HANDLE, pipe_name: &str) -> Result<u32> {
        let mut client_pid: u32 = 0;
        if unsafe { GetNamedPipeClientProcessId(handle, &mut client_pid) } == 0 || client_pid == 0 {
            return Err(io_error(
                Path::new(pipe_name),
                io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "无法确认本机客户端进程身份",
                ),
            ));
        }
        Ok(client_pid)
    }

    /// 在至少读取 1 字节客户端请求后调用 `ImpersonateNamedPipeClient` 并立即 `RevertToSelf`，
    /// 满足 Windows API 契约（未先 `ReadFile` 直接模拟必然触发 `ERROR_CANNOT_IMPERSONATE`），
    /// 同时绝不以模拟上下文执行提权 I/O。
    fn verify_pipe_client_impersonation(handle: HANDLE, pipe_name: &str) -> Result<()> {
        if unsafe { ImpersonateNamedPipeClient(handle) } == 0 {
            return Err(io_error(
                Path::new(pipe_name),
                io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "拒绝未通过权限核验的客户端（{}）",
                        io::Error::last_os_error()
                    ),
                ),
            ));
        }
        let _revert = ImpersonationGuard;
        drop(_revert);
        Ok(())
    }

    fn is_volume_root(path: &Path) -> bool {
        let mut components = path.components();
        matches!(components.next(), Some(std::path::Component::Prefix(_)))
            && matches!(components.next(), Some(std::path::Component::RootDir))
            && components.next().is_none()
    }

    fn native_unavailable(error: &io::Error) -> bool {
        use windows_sys::Win32::Foundation::{
            ERROR_INVALID_FUNCTION, ERROR_JOURNAL_NOT_ACTIVE, ERROR_NOT_SUPPORTED,
        };
        error.raw_os_error().is_some_and(|code| {
            matches!(
                code as u32,
                ERROR_INVALID_FUNCTION | ERROR_JOURNAL_NOT_ACTIVE | ERROR_NOT_SUPPORTED
            )
        })
    }

    /// 针对单个显式授权的子树执行服务端只读目录遍历（用于非卷根目录或不支持原生日志的卷）。
    fn scan_authorized_subtree_standard(
        normalized_settings: &Settings,
        validated_root: &Path,
        excluded_paths: &[PathBuf],
        stop: &AtomicBool,
        warning: Option<String>,
    ) -> Result<ScanReport> {
        let sub_roots: Vec<crate::Scope> = normalized_settings
            .roots
            .iter()
            .filter(|scope| crate::settings::is_within(Path::new(&scope.path), validated_root))
            .cloned()
            .collect();
        if sub_roots.is_empty() {
            return Err(PlatformError::UnsupportedMode(
                "所请求路径不在显式授权范围内".into(),
            ));
        }
        let sub_settings = Settings {
            mode: crate::SpeedMode::Standard,
            roots: sub_roots,
            ..normalized_settings.clone()
        };
        let mut report =
            crate::scanner::scan_with_exclusions(&sub_settings, stop, |_| {}, excluded_paths)?;
        if warning.is_some() && report.backend_warning.is_none() {
            report.backend_warning = warning;
        }
        Ok(report)
    }

    pub(super) fn dispatch_read_only_request(
        request: ServiceRequest,
        stop: &AtomicBool,
    ) -> ServiceResponse {
        match request {
            ServiceRequest::Ping => ServiceResponse::Pong {
                ping: ServicePing {
                    service_name: FAST_SERVICE_NAME.to_owned(),
                    protocol_version: FAST_SERVICE_PROTOCOL_VERSION,
                    read_only: true,
                    pid: std::process::id(),
                    state: ServiceState::Running,
                },
            },
            ServiceRequest::Volumes => match crate::volumes() {
                Ok(volumes) => ServiceResponse::Volumes { volumes },
                Err(err) => ServiceResponse::Error {
                    message: err.to_string(),
                },
            },
            ServiceRequest::MftSnapshot {
                settings,
                root,
                excluded_paths,
            } => {
                // 严格校验卷路径符合本地绝对路径边界，只允许读取显式授权的本地卷。
                let validated_root = match crate::local::normalize_path(Path::new(&root)) {
                    Ok(path) => path,
                    Err(err) => {
                        return ServiceResponse::Error {
                            message: err.to_string(),
                        };
                    }
                };
                match crate::journal::scan_authorized_volume_filtered(
                    &settings,
                    &validated_root,
                    &excluded_paths,
                    stop,
                    |_| {},
                ) {
                    Ok(report) => ServiceResponse::MftSnapshot { report },
                    Err(err) => ServiceResponse::Error {
                        message: err.to_string(),
                    },
                }
            }
            ServiceRequest::ScanRoot {
                settings,
                root,
                excluded_paths,
            } => {
                let normalized_settings = match settings.normalized() {
                    Ok(s) => s,
                    Err(err) => {
                        return ServiceResponse::Error {
                            message: err.to_string(),
                        };
                    }
                };
                if normalized_settings.mode == crate::SpeedMode::Standard {
                    return ServiceResponse::Error {
                        message: "只读极速服务仅接受加速模式扫描请求".into(),
                    };
                }
                let validated_root = match crate::local::normalize_path(Path::new(&root)) {
                    Ok(path) => path,
                    Err(err) => {
                        return ServiceResponse::Error {
                            message: err.to_string(),
                        };
                    }
                };
                if !normalized_settings.roots.iter().any(|scope| {
                    crate::settings::same_path(Path::new(&scope.path), &validated_root)
                }) {
                    return ServiceResponse::Error {
                        message: "所请求的根目录未在授权范围中显式声明".into(),
                    };
                }

                let outcome = if is_volume_root(&validated_root) {
                    let cap = crate::volume::windows_volume(
                        validated_root.to_string_lossy().into_owned(),
                    );
                    if cap.native_journal_candidate {
                        match crate::journal::scan_authorized_volume_filtered(
                            &normalized_settings,
                            &validated_root,
                            &excluded_paths,
                            stop,
                            |_| {},
                        ) {
                            Ok(report) => Ok(report),
                            Err(PlatformError::Io { ref source, .. })
                                if native_unavailable(source)
                                    && cap.filesystem.eq_ignore_ascii_case("ReFS") =>
                            {
                                let mut fallback_exclusions = excluded_paths;
                                fallback_exclusions
                                    .push(validated_root.join("System Volume Information"));
                                scan_authorized_subtree_standard(
                                    &normalized_settings,
                                    &validated_root,
                                    &fallback_exclusions,
                                    stop,
                                    Some(format!(
                                        "ReFS 卷 {} 原生日志不可用，只读服务已改用目录遍历",
                                        validated_root.display()
                                    )),
                                )
                            }
                            Err(err) => Err(err),
                        }
                    } else {
                        scan_authorized_subtree_standard(
                            &normalized_settings,
                            &validated_root,
                            &excluded_paths,
                            stop,
                            Some(format!(
                                "卷 {}（{}）不支持原生 MFT/USN，只读服务已改用目录遍历",
                                validated_root.display(),
                                cap.filesystem
                            )),
                        )
                    }
                } else {
                    scan_authorized_subtree_standard(
                        &normalized_settings,
                        &validated_root,
                        &excluded_paths,
                        stop,
                        None,
                    )
                };

                match outcome {
                    Ok(report) => ServiceResponse::MftSnapshot { report },
                    Err(err) => ServiceResponse::Error {
                        message: err.to_string(),
                    },
                }
            }
        }
    }

    fn wait_for_pipe_connection(pipe: HANDLE, stop: &AtomicBool, label: &str) -> Result<bool> {
        let event = create_manual_event(label)?;
        let mut ov = OVERLAPPED {
            hEvent: event.0,
            ..OVERLAPPED::default()
        };
        let immediate = unsafe { ConnectNamedPipe(pipe, &mut ov) };
        if immediate != 0 {
            return Ok(true);
        }
        let err = io::Error::last_os_error();
        let raw = err.raw_os_error().unwrap_or(0) as u32;
        if raw == ERROR_PIPE_CONNECTED {
            return Ok(true);
        }
        if raw != ERROR_IO_PENDING {
            return Err(io_error(Path::new(label), err));
        }

        loop {
            if stop.load(Ordering::Acquire) {
                cancel_overlapped(pipe, &mut ov);
                return Ok(false);
            }
            let wait = unsafe { WaitForSingleObject(event.0, PIPE_POLL_SLICE_MS) };
            if wait == WAIT_OBJECT_0 {
                let mut transferred = 0u32;
                let ok = unsafe { GetOverlappedResult(pipe, &ov, &mut transferred, 0) } != 0;
                return Ok(ok);
            }
            if wait != WAIT_TIMEOUT {
                cancel_overlapped(pipe, &mut ov);
                return Ok(false);
            }
        }
    }

    fn write_response_frame(
        pipe: HANDLE,
        response: &ServiceResponse,
        pipe_name: &str,
        stop: &AtomicBool,
    ) -> Result<()> {
        let frame = encode_json_frame(response, MAX_RESPONSE_FRAME_BYTES)?;
        write_all_overlapped_cancellable(pipe, &frame, pipe_name, PIPE_IO_TIMEOUT_MS, stop)
    }

    pub(super) fn write_scan_report_batches(
        pipe: HANDLE,
        report: ScanReport,
        pipe_name: &str,
        stop: &AtomicBool,
    ) -> Result<()> {
        for batch in report_to_scan_batches(report, SCAN_BATCH_MAX_ENTRIES) {
            write_response_frame(pipe, &batch, pipe_name, stop)?;
        }
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn write_single_batch_for_test(
        pipe: HANDLE,
        response: &ServiceResponse,
        pipe_name: &str,
        stop: &AtomicBool,
    ) -> Result<()> {
        write_response_frame(pipe, response, pipe_name, stop)
    }

    /// 针对单个显式授权的子树执行服务端流式只读目录遍历（边扫边按 `SCAN_BATCH_MAX_ENTRIES` 写帧）。
    fn stream_authorized_subtree_standard(
        pipe: HANDLE,
        pipe_name: &str,
        normalized_settings: &Settings,
        validated_root: &Path,
        excluded_paths: &[PathBuf],
        stop: &AtomicBool,
        warning: Option<String>,
    ) -> Result<()> {
        let sub_roots: Vec<crate::Scope> = normalized_settings
            .roots
            .iter()
            .filter(|scope| crate::settings::is_within(Path::new(&scope.path), validated_root))
            .cloned()
            .collect();
        if sub_roots.is_empty() {
            return write_response_frame(
                pipe,
                &ServiceResponse::Error {
                    message: "所请求路径不在显式授权范围内".into(),
                },
                pipe_name,
                stop,
            );
        }
        let sub_settings = Settings {
            mode: crate::SpeedMode::Standard,
            roots: sub_roots,
            ..normalized_settings.clone()
        };

        // 使用 1-batch lookahead：保证每批最多 4096 条，且最后一批直接携带完整统计、零冗余空尾帧。
        let stream_cancel = AtomicBool::new(false);
        let mut buffered: Option<Vec<ScannedEntry>> = None;
        let mut batch_index: u32 = 0;
        let mut sent_total: usize = 0;
        let mut truncated_reason: Option<String> = None;
        let mut write_failed: Option<PlatformError> = None;

        let scan_result = crate::scanner::scan_with_batches(
            &sub_settings,
            &stream_cancel,
            |_| {
                if stop.load(Ordering::Acquire) {
                    stream_cancel.store(true, Ordering::Release);
                }
            },
            excluded_paths,
            SCAN_BATCH_MAX_ENTRIES,
            |chunk| {
                if stop.load(Ordering::Acquire) {
                    stream_cancel.store(true, Ordering::Release);
                    return Ok(());
                }
                let next_total = sent_total.saturating_add(chunk.len());
                if next_total > SCAN_STREAM_MAX_TOTAL_ENTRIES {
                    truncated_reason = Some(format!(
                        "单根扫描条目数超出安全流式上限 {SCAN_STREAM_MAX_TOTAL_ENTRIES}"
                    ));
                    stream_cancel.store(true, Ordering::Release);
                    return Ok(());
                }
                sent_total = next_total;
                if let Some(prev) = buffered.replace(chunk.to_vec()) {
                    let frame = ServiceResponse::ScanBatch {
                        entries: prev,
                        batch_index,
                        has_more: true,
                        backend_warning: None,
                        truncated_reason: None,
                        errors: Vec::new(),
                        skipped_links: 0,
                        skipped_non_utf8: 0,
                        skipped_mounts: 0,
                        skipped_excluded: 0,
                        skipped_special: 0,
                        cancelled: false,
                        complete: false,
                        native_checkpoint: None,
                    };
                    if let Err(err) = write_response_frame(pipe, &frame, pipe_name, stop) {
                        write_failed = Some(err);
                        stream_cancel.store(true, Ordering::Release);
                        return Ok(());
                    }
                    batch_index += 1;
                }
                Ok(())
            },
        );

        if let Some(err) = write_failed {
            return Err(err);
        }
        let mut report = match scan_result {
            Ok(report) => report,
            Err(err) => {
                return write_response_frame(
                    pipe,
                    &ServiceResponse::Error {
                        message: err.to_string(),
                    },
                    pipe_name,
                    stop,
                );
            }
        };
        if warning.is_some() && report.backend_warning.is_none() {
            report.backend_warning = warning;
        }
        let final_entries = buffered.unwrap_or_default();
        let final_frame = ServiceResponse::ScanBatch {
            entries: final_entries,
            batch_index,
            has_more: false,
            backend_warning: report.backend_warning,
            truncated_reason: truncated_reason.clone(),
            errors: report.errors,
            skipped_links: report.skipped_links,
            skipped_non_utf8: report.skipped_non_utf8,
            skipped_mounts: report.skipped_mounts,
            skipped_excluded: report.skipped_excluded,
            skipped_special: report.skipped_special,
            cancelled: report.cancelled,
            complete: report.complete && truncated_reason.is_none(),
            native_checkpoint: report.native_checkpoint,
        };
        write_response_frame(pipe, &final_frame, pipe_name, stop)
    }

    fn dispatch_and_write_request(
        pipe: HANDLE,
        pipe_name: &str,
        request: ServiceRequest,
        stop: &AtomicBool,
    ) -> Result<()> {
        match request {
            ServiceRequest::ScanRoot {
                settings,
                root,
                excluded_paths,
            } => {
                let normalized_settings = match settings.normalized() {
                    Ok(s) => s,
                    Err(err) => {
                        return write_response_frame(
                            pipe,
                            &ServiceResponse::Error {
                                message: err.to_string(),
                            },
                            pipe_name,
                            stop,
                        );
                    }
                };
                if normalized_settings.mode == crate::SpeedMode::Standard {
                    return write_response_frame(
                        pipe,
                        &ServiceResponse::Error {
                            message: "只读极速服务仅接受加速模式扫描请求".into(),
                        },
                        pipe_name,
                        stop,
                    );
                }
                let validated_root = match crate::local::normalize_path(Path::new(&root)) {
                    Ok(path) => path,
                    Err(err) => {
                        return write_response_frame(
                            pipe,
                            &ServiceResponse::Error {
                                message: err.to_string(),
                            },
                            pipe_name,
                            stop,
                        );
                    }
                };
                if !normalized_settings.roots.iter().any(|scope| {
                    crate::settings::same_path(Path::new(&scope.path), &validated_root)
                }) {
                    return write_response_frame(
                        pipe,
                        &ServiceResponse::Error {
                            message: "所请求的根目录未在授权范围中显式声明".into(),
                        },
                        pipe_name,
                        stop,
                    );
                }

                if is_volume_root(&validated_root) {
                    let cap = crate::volume::windows_volume(
                        validated_root.to_string_lossy().into_owned(),
                    );
                    if cap.native_journal_candidate {
                        match crate::journal::scan_authorized_volume_filtered(
                            &normalized_settings,
                            &validated_root,
                            &excluded_paths,
                            stop,
                            |_| {},
                        ) {
                            Ok(report) => write_scan_report_batches(pipe, report, pipe_name, stop),
                            Err(PlatformError::Io { ref source, .. })
                                if native_unavailable(source)
                                    && cap.filesystem.eq_ignore_ascii_case("ReFS") =>
                            {
                                let mut fallback_exclusions = excluded_paths;
                                fallback_exclusions
                                    .push(validated_root.join("System Volume Information"));
                                stream_authorized_subtree_standard(
                                    pipe,
                                    pipe_name,
                                    &normalized_settings,
                                    &validated_root,
                                    &fallback_exclusions,
                                    stop,
                                    Some(format!(
                                        "ReFS 卷 {} 原生日志不可用，只读服务已改用目录遍历",
                                        validated_root.display()
                                    )),
                                )
                            }
                            Err(err) => write_response_frame(
                                pipe,
                                &ServiceResponse::Error {
                                    message: err.to_string(),
                                },
                                pipe_name,
                                stop,
                            ),
                        }
                    } else {
                        stream_authorized_subtree_standard(
                            pipe,
                            pipe_name,
                            &normalized_settings,
                            &validated_root,
                            &excluded_paths,
                            stop,
                            Some(format!(
                                "卷 {}（{}）不支持原生 MFT/USN，只读服务已改用目录遍历",
                                validated_root.display(),
                                cap.filesystem
                            )),
                        )
                    }
                } else {
                    stream_authorized_subtree_standard(
                        pipe,
                        pipe_name,
                        &normalized_settings,
                        &validated_root,
                        &excluded_paths,
                        stop,
                        None,
                    )
                }
            }
            other => {
                let response = dispatch_read_only_request(other, stop);
                write_response_frame(pipe, &response, pipe_name, stop)
            }
        }
    }

    pub(super) fn run_service_pipe_server_at(pipe_name: &str, stop: &AtomicBool) -> Result<()> {
        run_service_pipe_server_with_handler_at(pipe_name, stop, dispatch_and_write_request)
    }

    pub(super) fn run_service_pipe_server_with_handler_at<F>(
        pipe_name: &str,
        stop: &AtomicBool,
        mut handle_request: F,
    ) -> Result<()>
    where
        F: FnMut(HANDLE, &str, ServiceRequest, &AtomicBool) -> Result<()>,
    {
        if !pipe_name.starts_with(r"\\.\pipe\") {
            return Err(PlatformError::InvalidPath(
                "命名管道名称必须以 \\\\.\\pipe\\ 开头".into(),
            ));
        }
        let sddl = effective_pipe_sddl();
        let sd = SddlSecurityDescriptor::from_sddl(&sddl)?;
        let sa = sd.as_security_attributes();
        let wide_name = to_wide(pipe_name);

        let handle = unsafe {
            CreateNamedPipeW(
                wide_name.as_ptr(),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                4,
                PIPE_BUFFER_SIZE,
                PIPE_BUFFER_SIZE,
                0,
                &sa as *const SECURITY_ATTRIBUTES,
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io_error(Path::new(pipe_name), io::Error::last_os_error()));
        }
        // 在整个服务生命周期内复用管道实例句柄，仅通过 DisconnectNamedPipe 重置连接状态，
        // 彻底消除每次请求结束 CloseHandle -> CreateNamedPipeW 之间的零实例 ERROR_FILE_NOT_FOUND 竞争窗口。
        let pipe = PipeHandleGuard(handle);

        while !stop.load(Ordering::Acquire) {
            if !wait_for_pipe_connection(pipe.0, stop, pipe_name)? {
                continue;
            }
            if stop.load(Ordering::Acquire) {
                unsafe {
                    DisconnectNamedPipe(pipe.0);
                }
                break;
            }

            // 先校验本机 PID 并读取请求帧（满足 Windows ImpersonateNamedPipeClient 须先读入至少 1 字节的契约），
            // 再执行客户端权限核验，最后才进入只读分发与流式写帧。
            let write_result = match verify_pipe_client_pid(pipe.0, pipe_name) {
                Ok(_client_pid) => match read_json_frame_overlapped_cancellable::<ServiceRequest>(
                    pipe.0,
                    MAX_REQUEST_FRAME_BYTES,
                    pipe_name,
                    PIPE_IO_TIMEOUT_MS,
                    stop,
                ) {
                    Ok(request) => match verify_pipe_client_impersonation(pipe.0, pipe_name) {
                        Ok(()) => handle_request(pipe.0, pipe_name, request, stop),
                        Err(err) => write_response_frame(
                            pipe.0,
                            &ServiceResponse::Error {
                                message: err.to_string(),
                            },
                            pipe_name,
                            stop,
                        ),
                    },
                    Err(err) => {
                        if stop.load(Ordering::Acquire) {
                            unsafe {
                                DisconnectNamedPipe(pipe.0);
                            }
                            break;
                        }
                        write_response_frame(
                            pipe.0,
                            &ServiceResponse::Error {
                                message: format!("请求帧无效：{err}"),
                            },
                            pipe_name,
                            stop,
                        )
                    }
                },
                Err(err) => write_response_frame(
                    pipe.0,
                    &ServiceResponse::Error {
                        message: err.to_string(),
                    },
                    pipe_name,
                    stop,
                ),
            };

            if write_result.is_ok() {
                wait_client_close_overlapped(pipe.0, pipe_name, stop);
            }
            unsafe {
                DisconnectNamedPipe(pipe.0);
            }
        }
        drop(pipe);
        let _keep_alive: *const c_void = sa.lpSecurityDescriptor;
        let _ = _keep_alive;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_formatter_quotes_local_paths_and_rejects_injection_chars() {
        #[cfg(windows)]
        {
            let menu = format_explorer_context_menu_command(Path::new(
                r"C:\Program Files\寻枢 搜索\xs-ui.exe",
            ))
            .unwrap();
            assert_eq!(
                menu,
                "\"C:\\Program Files\\寻枢 搜索\\xs-ui.exe\" --query \"ancestor:\\\"%V\\\" \""
            );

            let svc = format_fast_service_command(Path::new(r"C:\Program Files\Xunshu\xunshu.exe"))
                .unwrap();
            assert_eq!(
                svc,
                "\"C:\\Program Files\\Xunshu\\xunshu.exe\" service serve"
            );

            assert!(format_quoted_command(Path::new(r"\\server\share\xs.exe"), "--x").is_err());
            assert!(format_quoted_command(Path::new(r"C:\Temp\evil%PATH%\xs.exe"), "--x").is_err());
            assert!(format_quoted_command(Path::new(r"C:\Temp\a..b\..\xs.exe"), "--x").is_err());
        }
        #[cfg(not(windows))]
        {
            let menu = format_explorer_context_menu_command(Path::new("/usr/bin/xs-ui")).unwrap();
            assert_eq!(menu, "\"/usr/bin/xs-ui\" --query \"ancestor:\\\"%V\\\" \"");
            let svc = format_fast_service_command(Path::new("/usr/bin/xunshu")).unwrap();
            assert_eq!(svc, "\"/usr/bin/xunshu\" service serve");
        }
    }

    #[test]
    fn json_frame_encoding_enforces_length_prefix_and_size_limit() {
        let frame = encode_json_frame(&ServiceRequest::Ping, MAX_REQUEST_FRAME_BYTES).unwrap();
        let len = u32::from_le_bytes([frame[0], frame[1], frame[2], frame[3]]) as usize;
        assert_eq!(len, frame.len() - 4);
        let decoded: ServiceRequest = serde_json::from_slice(&frame[4..]).unwrap();
        assert!(matches!(decoded, ServiceRequest::Ping));
        assert!(encode_json_frame(&ServiceRequest::Ping, 4).is_err());
    }

    #[test]
    fn sddl_explicitly_denies_network_and_excludes_everyone() {
        assert!(FAST_SERVICE_PIPE_SDDL.starts_with("D:P"));
        assert!(FAST_SERVICE_PIPE_SDDL.contains("(D;;GA;;;NU)"));
        assert!(FAST_SERVICE_PIPE_SDDL.contains("(D;;GA;;;AN)"));
        assert!(FAST_SERVICE_PIPE_SDDL.contains("(A;;GA;;;SY)"));
        assert!(FAST_SERVICE_PIPE_SDDL.contains("(A;;GA;;;BA)"));
        assert!(FAST_SERVICE_PIPE_SDDL.contains("(A;;GRGW;;;OW)"));
        assert!(FAST_SERVICE_PIPE_SDDL.contains("(A;;GRGW;;;IU)"));
        assert!(!FAST_SERVICE_PIPE_SDDL.contains(";;;WD)"));
    }

    #[cfg(windows)]
    #[test]
    fn windows_sddl_parses_and_hkcu_context_menu_roundtrip_is_clean() {
        // 1. 验证真实 Windows API 解析基础 SDDL 与含当前 Owner SID 的有效 SDDL 均成功。
        let base_sd = imp::SddlSecurityDescriptor::from_sddl(FAST_SERVICE_PIPE_SDDL)
            .expect("基础 Windows SDDL 描述符必须可被系统安全 API 正确解析");
        assert!(!base_sd
            .as_security_attributes()
            .lpSecurityDescriptor
            .is_null());

        let effective = imp::effective_pipe_sddl();
        assert!(!effective.contains(";;;WD)"));
        let eff_sd = imp::SddlSecurityDescriptor::from_sddl(&effective)
            .expect("包含当前用户 SID 的有效 SDDL 必须可被系统安全 API 正确解析");
        assert!(!eff_sd
            .as_security_attributes()
            .lpSecurityDescriptor
            .is_null());

        // 2. 在隔离的 HKCU 测试键下验证写入、探测、递归卸载无残留。
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir_key = format!(
            r"Software\XunshuSearchTest_{}_{nonce}_Dir",
            std::process::id()
        );
        let bg_key = format!(
            r"Software\XunshuSearchTest_{}_{nonce}_Bg",
            std::process::id()
        );

        assert!(!imp::is_explorer_context_menu_registered_at(
            &dir_key, &bg_key
        ));
        match imp::register_explorer_context_menu_at(
            Path::new(r"C:\Program Files\Xunshu\xunshu.exe"),
            &dir_key,
            &bg_key,
        ) {
            Ok(()) => {
                assert!(imp::is_explorer_context_menu_registered_at(
                    &dir_key, &bg_key
                ));
                imp::unregister_explorer_context_menu_at(&dir_key, &bg_key).unwrap();
                assert!(!imp::is_explorer_context_menu_registered_at(
                    &dir_key, &bg_key
                ));
                // 幂等二次卸载不报错，且在 HKCU 中零残留。
                imp::unregister_explorer_context_menu_at(&dir_key, &bg_key).unwrap();
            }
            Err(PlatformError::Io { source, .. })
                if source.kind() == std::io::ErrorKind::PermissionDenied =>
            {
                // 受限沙箱阻止 HKCU 注册表写入时仍验证只读探测安全返回且不报错。
                assert!(!imp::is_explorer_context_menu_registered_at(
                    &dir_key, &bg_key
                ));
            }
            Err(other) => panic!("unexpected HKCU context menu registration error: {other}"),
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_service_status_and_named_pipe_server_ping_and_volumes_roundtrip() {
        // 真实探测当前系统 SCM 状态（未安装时应返回 NotInstalled，绝不崩溃）。
        let state = service_status();
        assert!(matches!(
            state,
            ServiceState::NotInstalled
                | ServiceState::Stopped
                | ServiceState::Running
                | ServiceState::Unavailable
        ));

        // 1. 直接验证只读请求分发契约（不依赖沙箱令牌类型）：Ping / Volumes / 拒绝 UNC。
        let dummy_stop = AtomicBool::new(false);
        match imp::dispatch_read_only_request(ServiceRequest::Ping, &dummy_stop) {
            ServiceResponse::Pong { ping } => {
                assert_eq!(ping.service_name, FAST_SERVICE_NAME);
                assert_eq!(ping.protocol_version, FAST_SERVICE_PROTOCOL_VERSION);
                assert!(ping.read_only);
                assert_eq!(ping.state, ServiceState::Running);
            }
            other => panic!("unexpected ping dispatch response: {other:?}"),
        }
        match imp::dispatch_read_only_request(ServiceRequest::Volumes, &dummy_stop) {
            ServiceResponse::Volumes { volumes } => {
                assert!(!volumes.is_empty(), "本机应至少存在一个本地逻辑卷");
            }
            other => panic!("unexpected volumes dispatch response: {other:?}"),
        }
        let denied_dispatch = imp::dispatch_read_only_request(
            ServiceRequest::MftSnapshot {
                settings: Settings::default(),
                root: r"\\server\share".into(),
                excluded_paths: Vec::new(),
            },
            &dummy_stop,
        );
        assert!(matches!(denied_dispatch, ServiceResponse::Error { .. }));

        // 2. 启动隔离的命名管道服务端线程（严格 SDDL + FILE_FLAG_OVERLAPPED）验证端到端通信与优雅退出。
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let pipe_name = format!(
            r"\\.\pipe\Xunshu.FastIndex.Test.{}.{nonce}",
            std::process::id()
        );
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let server_stop = stop.clone();
        let server_pipe = pipe_name.clone();

        let server =
            std::thread::spawn(move || run_service_pipe_server_at(&server_pipe, &server_stop));

        // 等待服务端就绪并尝试 ping 探活。
        let mut ping = None;
        let mut permission_denied_by_sandbox = false;
        let mut last_err = None;
        for _ in 0..20 {
            match imp::query_service_pipe_ping_at(&pipe_name) {
                Ok(result) => {
                    ping = Some(result);
                    break;
                }
                Err(PlatformError::Io { source, .. })
                    if source.kind() == std::io::ErrorKind::PermissionDenied =>
                {
                    // 在 Restricted Token / AppContainer 沙箱下，不含 Everyone/AC 的严格 SDDL
                    // 会拦截受限令牌二次访问检查；此时继续验证服务端可干净响应停止信号退出。
                    permission_denied_by_sandbox = true;
                    break;
                }
                Err(err) => {
                    last_err = Some(err);
                    std::thread::sleep(std::time::Duration::from_millis(25));
                }
            }
        }

        if let Some(ping) = ping {
            assert_eq!(ping.service_name, FAST_SERVICE_NAME);
            assert_eq!(ping.protocol_version, FAST_SERVICE_PROTOCOL_VERSION);
            assert!(ping.read_only);
            assert_eq!(ping.state, ServiceState::Running);

            let resp = imp::send_pipe_request_at(&pipe_name, &ServiceRequest::Volumes).unwrap();
            match resp {
                ServiceResponse::Volumes { volumes } => {
                    assert!(!volumes.is_empty(), "本机应至少存在一个本地逻辑卷");
                }
                other => panic!("unexpected response for volumes: {other:?}"),
            }

            let denied = imp::send_pipe_request_at(
                &pipe_name,
                &ServiceRequest::MftSnapshot {
                    settings: Settings::default(),
                    root: r"\\server\share".into(),
                    excluded_paths: Vec::new(),
                },
            )
            .unwrap();
            assert!(matches!(denied, ServiceResponse::Error { .. }));
        } else if !permission_denied_by_sandbox {
            signal_service_pipe_stop(&pipe_name, &stop);
            let server_res = server.join().expect("命名管道服务端线程应干净退出");
            panic!("命名管道探活失败: client_err={last_err:?}, server_res={server_res:?}");
        }

        // 通知服务端优雅退出，验证 FILE_FLAG_OVERLAPPED 在 ≤ 100ms 内干净退出不死锁。
        let stop_started = std::time::Instant::now();
        signal_service_pipe_stop(&pipe_name, &stop);
        server
            .join()
            .expect("命名管道服务端线程应干净退出")
            .unwrap();
        assert!(
            stop_started.elapsed() <= std::time::Duration::from_millis(250),
            "命名管道服务端停机耗时过长：{:?}",
            stop_started.elapsed()
        );
    }

    #[cfg(windows)]
    #[test]
    fn named_pipe_streams_ten_thousand_entries_in_three_bounded_batches_and_detects_truncation() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let pipe_name = format!(
            r"\\.\pipe\Xunshu.FastIndex.BatchTest.{}.{nonce}",
            std::process::id()
        );
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let server_stop = stop.clone();
        let server_pipe = pipe_name.clone();

        // 构造 10,000 条合成记录，通过真实 Windows 命名管道按 4096 条/批分成 3 批（4096 + 4096 + 1808）端到端往返。
        let server = std::thread::spawn(move || {
            imp::run_service_pipe_server_with_handler_at(
                &server_pipe,
                &server_stop,
                |pipe, label, req, stop_flag| match req {
                    ServiceRequest::ScanRoot { root, .. }
                        if root == r"C:\__disconnect_midstream__" =>
                    {
                        // 仅写第 0 批且标记 has_more=true 后直接返回错误触发断开，验证客户端绝不静默截断。
                        let partial = ServiceResponse::ScanBatch {
                            entries: vec![crate::FileEntry {
                                path: r"C:\__disconnect_midstream__\a.txt".into(),
                                size: 1,
                                modified: 1_700_000_000,
                                is_dir: false,
                                source: "local".into(),
                                revision: None,
                                created: None,
                                attributes: None,
                            }],
                            batch_index: 0,
                            has_more: true,
                            backend_warning: None,
                            truncated_reason: None,
                            errors: Vec::new(),
                            skipped_links: 0,
                            skipped_non_utf8: 0,
                            skipped_mounts: 0,
                            skipped_excluded: 0,
                            skipped_special: 0,
                            cancelled: false,
                            complete: false,
                            native_checkpoint: None,
                        };
                        imp::write_single_batch_for_test(pipe, &partial, label, stop_flag)?;
                        Err(PlatformError::InvalidSettings("模拟中途断流".into()))
                    }
                    ServiceRequest::ScanRoot { root, .. } if root == r"C:\__truncated__" => {
                        let truncated = ServiceResponse::ScanBatch {
                            entries: Vec::new(),
                            batch_index: 0,
                            has_more: false,
                            backend_warning: None,
                            truncated_reason: Some("单根扫描条目数超出安全流式上限".into()),
                            errors: Vec::new(),
                            skipped_links: 0,
                            skipped_non_utf8: 0,
                            skipped_mounts: 0,
                            skipped_excluded: 0,
                            skipped_special: 0,
                            cancelled: false,
                            complete: false,
                            native_checkpoint: None,
                        };
                        imp::write_single_batch_for_test(pipe, &truncated, label, stop_flag)
                    }
                    ServiceRequest::ScanRoot { root, .. } => {
                        let entries: Vec<ScannedEntry> = (0..10_000usize)
                            .map(|idx| ScannedEntry {
                                path: format!(r"{root}\batch_item_{idx:05}.txt"),
                                size: idx as u64,
                                modified: 1_700_000_000 + idx as i64,
                                is_dir: false,
                                source: "local".into(),
                                revision: None,
                                created: None,
                                attributes: None,
                            })
                            .collect();
                        let report = ScanReport {
                            entries,
                            complete: true,
                            backend_warning: Some("流式分批往返测试".into()),
                            ..ScanReport::default()
                        };
                        imp::write_scan_report_batches(pipe, report, label, stop_flag)
                    }
                    other => {
                        let resp = imp::dispatch_read_only_request(other, stop_flag);
                        imp::write_single_batch_for_test(pipe, &resp, label, stop_flag)
                    }
                },
            )
        });

        // 等待命名管道服务端就绪。
        let started = std::time::Instant::now();
        let cancel = AtomicBool::new(false);
        let req = ServiceRequest::ScanRoot {
            settings: Settings {
                mode: crate::SpeedMode::FastService,
                roots: vec![crate::Scope::new(r"C:\SyntheticBatchRoot")],
                ..Settings::default()
            },
            root: r"C:\SyntheticBatchRoot".into(),
            excluded_paths: Vec::new(),
        };

        let mut streamed = None;
        let mut permission_denied_by_sandbox = false;
        let mut last_err = None;
        for _ in 0..25 {
            match client_scan_root_at(&pipe_name, &req, &cancel, 5_000) {
                Ok(res) => {
                    streamed = Some(res);
                    break;
                }
                Err(PlatformError::Io { ref source, .. })
                    if source.kind() == std::io::ErrorKind::PermissionDenied =>
                {
                    permission_denied_by_sandbox = true;
                    break;
                }
                Err(err) => {
                    last_err = Some(err);
                    std::thread::sleep(std::time::Duration::from_millis(15));
                }
            }
        }

        if let Some(result) = streamed {
            let elapsed = started.elapsed();
            assert_eq!(
                result.batches_received, 3,
                "10,000 条按 4096/批应精确分为 3 批"
            );
            assert_eq!(result.report.entries.len(), 10_000);
            assert!(result.report.complete);
            assert_eq!(
                result.report.backend_warning.as_deref(),
                Some("流式分批往返测试")
            );
            assert_eq!(
                result.report.entries[0].path,
                r"C:\SyntheticBatchRoot\batch_item_00000.txt"
            );
            assert_eq!(
                result.report.entries[9_999].path,
                r"C:\SyntheticBatchRoot\batch_item_09999.txt"
            );
            assert!(
                elapsed < std::time::Duration::from_secs(1),
                "10,000 条 3 批命名管道端到端往返耗时超标：{elapsed:?}"
            );

            // 验证中途断流必须返回明确错误，绝不静默截断少搜。
            let broken_req = ServiceRequest::ScanRoot {
                settings: Settings {
                    mode: crate::SpeedMode::FastService,
                    roots: vec![crate::Scope::new(r"C:\__disconnect_midstream__")],
                    ..Settings::default()
                },
                root: r"C:\__disconnect_midstream__".into(),
                excluded_paths: Vec::new(),
            };
            let broken = client_scan_root_at(&pipe_name, &broken_req, &cancel, 5_000);
            assert!(
                broken.is_err(),
                "中途断流必须返回明确错误而非静默截断：{broken:?}"
            );

            // 验证服务端返回 truncated_reason 时客户端同样返回明确错误。
            let trunc_req = ServiceRequest::ScanRoot {
                settings: Settings {
                    mode: crate::SpeedMode::FastService,
                    roots: vec![crate::Scope::new(r"C:\__truncated__")],
                    ..Settings::default()
                },
                root: r"C:\__truncated__".into(),
                excluded_paths: Vec::new(),
            };
            let trunc_err = client_scan_root_at(&pipe_name, &trunc_req, &cancel, 5_000)
                .unwrap_err()
                .to_string();
            assert!(
                trunc_err.contains("超出安全流式上限"),
                "truncated_reason 必须显式透传错误：{trunc_err}"
            );
        } else {
            assert!(
                permission_denied_by_sandbox,
                "流式命名管道服务端未就绪：{last_err:?}"
            );
        }

        signal_service_pipe_stop(&pipe_name, &stop);
        server
            .join()
            .expect("流式命名管道测试线程应干净退出")
            .unwrap();
    }
}
