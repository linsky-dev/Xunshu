//! Explicit local scopes, strict settings, and cancellable metadata-only scanning.
//!
//! Public contract: `Settings::{load,save}`, `Scope::new`, `scan`, `volumes`,
//! `suggested_roots`. `ScanReport.complete` is the only permission to replace an
//! existing index; cancellation or ANY I/O error makes the report incomplete.
//! `OnDemandElevated` 在 Windows 上支持显式授权的整个本地卷。

pub mod apps;
pub mod compliance;
#[cfg(windows)]
mod journal;
mod local;
pub mod power;
mod revision;
mod scanner;
pub mod service_windows;
mod settings;
mod volume;
pub mod watch_status;
mod watcher;

pub use compliance::{
    generate_compliance_report, render_compliance_markdown, sha256_local_file, BinaryManifestEntry,
    ComplianceReport, DataDirBoundaryCheck, FirewallCheckResult, FirewallRuleSummary,
    OfflinePolicyStatus, ReleaseManifestCheck, MANIFEST_STATUS_MATCHED, MANIFEST_STATUS_MISSING,
    MANIFEST_STATUS_UNLISTED, RELEASE_MANIFEST_FILENAME, WINDOWS_OFFLINE_FIREWALL_RULE_PREFIX,
};
#[cfg(windows)]
pub use journal::{
    read_multi_volume_status, read_scoped_journal_changes, scan_authorized_volume_filtered,
    JournalRead, JournalReset, JournalStatus, NativeJournalChanges, NativePage, NativeVolume,
    UsnRecord, VolumeJournalInfo,
};
pub use local::{
    atomic_write_local, atomic_write_local_with_durability, create_local_dir_all,
    create_local_dir_new, create_local_new, open_local_document, open_local_read,
    open_or_create_local_lock, publish_local_dir_new, remove_local_file, validate_local_path,
    write_local_new, write_local_replace, LocalPageProbe, LocalWriteOutcome,
};
pub use power::{
    apply_background_eco_qos, current_power_policy, pace_background_scan, process_io_bytes,
    query_power_status, restore_background_thread_priority, should_throttle_background,
    AdaptiveThrottle, PowerPolicy, PowerStatus, ThrottleDecision,
    CRITICAL_BATTERY_THRESHOLD_PERCENT, DEFERRED_BATTERY_THRESHOLD_PERCENT,
    FULL_POLICY_MAX_CONCURRENCY, LIGHT_SYNC_MAX_BYTES, LOW_BATTERY_THRESHOLD_PERCENT,
};
pub use revision::{file_change_time_ticks, FileIdentity, FileRevision, FileTimestamp};
#[cfg(windows)]
pub use scanner::priority_entries;
pub use scanner::{
    inspect_scoped_entry, scan, scan_resilient_after, scan_resilient_with_batches,
    scan_resilient_with_exclusions, scan_with_batches, scan_with_exclusions, FileEntry,
    NativeCheckpoint, ResilientScanOutcome, RootScanStatus, ScanError, ScanProgress, ScanReport,
};
pub use service_windows::{
    client_scan_root_at, format_explorer_context_menu_command, format_fast_service_command,
    install_fast_service, is_explorer_context_menu_registered, query_service_pipe_ping,
    register_explorer_context_menu, run_service_pipe_server, run_service_pipe_server_at,
    send_service_pipe_request, service_status, signal_service_pipe_stop, uninstall_fast_service,
    unregister_explorer_context_menu, ScannedEntry, ServicePing, ServiceRequest, ServiceResponse,
    ServiceState, StreamedScanResult, EXPLORER_CONTEXT_MENU_ARGS, FAST_SERVICE_BINARY_ARGS,
    FAST_SERVICE_DISPLAY_NAME, FAST_SERVICE_NAME, FAST_SERVICE_PIPE_NAME, FAST_SERVICE_PIPE_SDDL,
    FAST_SERVICE_PROTOCOL_VERSION, SCAN_BATCH_MAX_ENTRIES, SCAN_STREAM_MAX_TOTAL_ENTRIES,
};
pub use settings::{ContentScopeMode, Scope, Settings, SetupState, SpeedMode, SETTINGS_VERSION};
pub use volume::{suggested_roots, volumes, VolumeCapability};
pub use watch_status::{
    load_watch_status_tolerant, write_watch_status_atomic,
    write_watch_status_atomic_with_durability, WatchIdentityChangedRoot, WatchOfflineRoot,
    WatchScanStats, WatchStatusSnapshot, WATCH_STATUS_FILE, WATCH_STATUS_SCHEMA_VERSION,
};
pub use watcher::{
    monotonic_ms, RootWatchEvent, ScopeWatcher, WatchEvent, WatchNotice, WatchedRootStatus,
};

/// 非 Windows 平台下的多卷原生日志状态摘要（与 Windows 端字段保持完全一致）。
#[cfg(not(windows))]
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct VolumeJournalInfo {
    /// 规范化后的卷根路径。
    pub root: String,
    /// 文件系统类型。
    pub filesystem: String,
    /// 是否为原生 USN 日志候选卷（非 Windows 平台恒为 `false`）。
    pub candidate: bool,
    /// 日志唯一标识。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub journal_id: Option<u64>,
    /// 起始有效游标。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_usn: Option<i64>,
    /// 下一待写入游标。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_usn: Option<i64>,
    /// 卷唯一 GUID 设备路径。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_id: Option<String>,
    /// 平台说明或不可用原因。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// 非 Windows 平台下返回空列表，保证跨平台调用方无需 `#[cfg(windows)]` 即可安全编译。
#[cfg(not(windows))]
pub fn read_multi_volume_status(_settings: &Settings) -> Vec<VolumeJournalInfo> {
    Vec::new()
}

/// 非 Windows 平台下不支持 Windows NTFS/ReFS 原生 MFT 采集，明确返回 `UnsupportedMode`。
#[cfg(not(windows))]
pub fn scan_authorized_volume_filtered(
    _settings: &Settings,
    _volume_root: &std::path::Path,
    _excluded_paths: &[std::path::PathBuf],
    _cancel: &std::sync::atomic::AtomicBool,
    _progress: impl FnMut(ScanProgress),
) -> Result<ScanReport> {
    Err(PlatformError::UnsupportedMode(
        "原生 MFT/USN 卷采集仅支持 Windows 平台".into(),
    ))
}

#[derive(Debug, thiserror::Error)]
pub enum PlatformError {
    #[error("I/O error at {path}: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("Invalid settings: {0}")]
    InvalidSettings(String),
    #[error("Invalid local path: {0}")]
    InvalidPath(String),
    #[error("JSON settings error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("当前条件下无法使用此扫描方式：{0}")]
    UnsupportedMode(String),
}

pub type Result<T> = std::result::Result<T, PlatformError>;

/// 仅比较规范化的本地路径组成部分；不会访问文件系统或跟随链接。
pub fn local_path_within(path: &std::path::Path, root: &std::path::Path) -> Result<bool> {
    Ok(settings::is_within(
        &local::normalize_path(path)?,
        &local::normalize_path(root)?,
    ))
}
