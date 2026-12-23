//! Watch 与 UI 共享的后台监听状态快照协议（`watch_status.json`）。
//!
//! 设计目标：
//! - 统一 `xs-cli`（写入端）与 `xs-ui`（读取端）的数据契约，消除字段名漂移导致的静默归零；
//! - 向后兼容历史字段别名（`pending_count` / `queued_count`、`retry_count`、`last_online_at`）；
//! - 提供基于本地安全边界的原子写入与容错只读加载（≤ 1 MiB）。

use crate::local::{normalize_path, read_local_file};
use crate::{atomic_write_local_with_durability, create_local_dir_all, LocalWriteOutcome, Result};
use serde::{Deserialize, Serialize};
use std::path::Path;

/// 共享监听状态协议当前版本号。
pub const WATCH_STATUS_SCHEMA_VERSION: u32 = 2;

/// 数据目录下后台监听状态快照文件名。
pub const WATCH_STATUS_FILE: &str = "watch_status.json";

/// 状态快照最大允许字节数（1 MiB），防止异常大文件拖慢界面轮询。
const MAX_WATCH_STATUS_BYTES: usize = 1024 * 1024;

/// 处于离线状态的收录根摘要。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchOfflineRoot {
    /// 规范化后的收录根路径。
    #[serde(default)]
    pub path: String,
    /// 可选的人类可读显示标签（如卷标或目录简称）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// 最近一次确认在线的 Unix 秒级时间戳（兼容旧版 `last_online_at` 字段名）。
    #[serde(
        default,
        alias = "last_online_at",
        skip_serializing_if = "Option::is_none"
    )]
    pub last_online_unix: Option<u64>,
    /// 离线或失联原因说明。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// 检测到目录/卷身份变化、等待用户显式确认的收录根摘要。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchIdentityChangedRoot {
    /// 发生身份变化的收录根路径。
    #[serde(default)]
    pub path: String,
    /// 首次检测到身份变化的 Unix 秒级时间戳。
    #[serde(default)]
    pub detected_at: u64,
    /// 身份变化说明（例如卷序列号或根目录标识变更）。
    #[serde(default)]
    pub reason: String,
}

/// 最近一次扫描/校准的统计分项（区分枚举、复用、重提取与跳过，避免统计口径混淆）。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchScanStats {
    /// 本次扫描枚举到的文件总数。
    #[serde(default)]
    pub enumerated_files: usize,
    /// 修订未变化直接复用的文档数。
    #[serde(default)]
    pub reused_documents: usize,
    /// 实际重新提取正文并入库的文档数。
    #[serde(default)]
    pub reextracted_documents: usize,
    /// 因格式不支持而明确跳过的文件数。
    #[serde(default)]
    pub skipped_unsupported: usize,
    /// 本次统计落盘的 Unix 秒级时间戳。
    #[serde(default)]
    pub recorded_at_unix: u64,
}

/// 后台监听进程（`xunshu watch`）原子落盘的实时状态快照。
///
/// 常见 `state` 取值：
/// `"starting"`、`"syncing"`、`"retrying"`、`"recovering_meta"`、`"partial"`、
/// `"synced"`、`"offline"`、`"offline_partial"`、`"identity_confirm_required"`、
/// `"paused"`、`"deferred"`。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchStatusSnapshot {
    /// 状态协议版本号；写入时若为 0 自动补齐为 [`WATCH_STATUS_SCHEMA_VERSION`]。
    #[serde(default)]
    pub schema_version: u32,
    /// 监听进程 PID。
    #[serde(default)]
    pub pid: u32,
    /// 监听当前主状态标识。
    #[serde(default)]
    pub state: String,
    /// 是否由用户主动暂停后台更新。
    #[serde(default)]
    pub paused: bool,
    /// 本快照落盘时的 Unix 秒级时间戳。
    #[serde(default)]
    pub updated_at: u64,
    /// 当前等待正文处理的任务数（兼容旧版 `pending_count` / `queued_count` 字段名）。
    #[serde(default, alias = "pending_count", alias = "queued_count")]
    pub pending_content: usize,
    /// 同一授权下仍待核对的持久路径条目，未知时返回空值。重叠批次可能含同一路径。
    #[serde(default)]
    pub history_pending_content: Option<usize>,
    /// 本次后台任务已提交或确认无需提取的持久路径条目数。
    #[serde(default)]
    pub history_processed_content: u64,
    /// 本轮历史补扫已处理的文件条目数（开启新一轮历史补扫时重置）。
    #[serde(default)]
    pub history_round_processed: u64,
    /// 跨轮/进程内累计已处理的历史文件条目数（单调递增，与 `history_processed_content` 保持清晰口径）。
    #[serde(default)]
    pub history_cumulative_processed: u64,
    /// 去重后仍待处理的历史文件数估计（未知时为 `None`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_unique_pending: Option<usize>,
    /// 清单无法读取的批次数。含有未知条目时不能宣称全量覆盖。
    #[serde(default)]
    pub history_unreadable_batches: usize,
    /// 当前处于瞬态占用退避重试队列的文件数（兼容旧版 `retry_count` 字段名）。
    #[serde(default, alias = "retry_count")]
    pub retrying_content: usize,
    /// 当前正文处理失败的文件数。
    #[serde(default)]
    pub failed_content: usize,
    /// 是否存在尚未成功发布到元数据文件的已提交正文代次（用于 P0-1 恢复态观测）。
    #[serde(default)]
    pub meta_publish_pending: bool,
    /// 当前处于离线隔离态的收录根列表。
    #[serde(default)]
    pub offline_roots: Vec<WatchOfflineRoot>,
    /// 当前检测到身份变化且等待用户确认的收录根列表。
    #[serde(default)]
    pub identity_changed_roots: Vec<WatchIdentityChangedRoot>,
    /// 当前生效的电源节流策略名称。
    #[serde(default)]
    pub power_policy: String,
    /// 因电池/节能策略延后后台同步的原因说明。
    #[serde(default)]
    pub power_defer_reason: Option<String>,
    /// 最近一次已验证一致可读的正文发布代次。
    #[serde(default)]
    pub last_content_generation: Option<u64>,
    /// 最近一次已验证一致可读的正文同步完成 Unix 秒级时间戳。
    #[serde(default)]
    pub last_content_synced_at: Option<u64>,
    /// 最近一次扫描/校准的明细统计。
    #[serde(default)]
    pub last_scan_stats: Option<WatchScanStats>,
    /// 语义/向量模型健康状态（如 `"ok"` / `"degraded"` / `"unavailable"`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_health: Option<String>,
    /// 模型缺失、损坏或降级时的匿名明确原因说明。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_degraded_reason: Option<String>,
    /// 本轮及跨轮历史补扫中新发现并落盘待处理的非重叠路径累计数。
    #[serde(default)]
    pub history_discovered_new: u64,
    /// 历史补扫中经修订比对确认未变更直接复用的文档累计数。
    #[serde(default)]
    pub history_confirmed_unchanged: u64,
    /// 历史补扫中实际重新抽取并更新入库的文档累计数。
    #[serde(default)]
    pub history_actually_updated: u64,
    /// 汇总 `.resume` 中 deferred 与实时重试队列的当前重试总数。
    #[serde(default)]
    pub history_retrying: usize,
    /// 当前实时队列（含在途批）中最老待同步路径已等待的秒数。
    #[serde(default)]
    pub oldest_live_pending_age_secs: Option<u64>,
    /// 历史持久队列中最老 `pending-body-{run_nanos}-*.json` 批次已等待的秒数。
    #[serde(default)]
    pub oldest_history_pending_age_secs: Option<u64>,
    /// 近 60 秒滚动窗口内已处理的正文文件总数（含实时与历史补扫）。
    #[serde(default)]
    pub minute_processed: u64,
    /// 近 60 秒滚动窗口内实际写入/更新的正文文档数。
    #[serde(default)]
    pub minute_updated: u64,
    /// 近 60 秒滚动窗口内确认未变更直接复用的正文文档数。
    #[serde(default)]
    pub minute_unchanged: u64,
    /// 近 60 秒滚动窗口内处理失败的正文文件数。
    #[serde(default)]
    pub minute_failed: u64,
}

impl WatchStatusSnapshot {
    /// 判断该状态快照相对于 `now_unix` 是否已经过期。
    ///
    /// 当 `updated_at == 0`（缺失有效时间戳）或距离当前时间严格超过 `max_age_secs` 秒时返回 `true`。
    pub fn is_stale(&self, now_unix: u64, max_age_secs: u64) -> bool {
        self.updated_at == 0 || now_unix.saturating_sub(self.updated_at) > max_age_secs
    }
}

/// 容错只读加载 `dir/watch_status.json`。
///
/// 仅读取 ≤ 1 MiB 的本地普通文件；文件不存在、超出大小上限、路径非法或 JSON 损坏时返回 `None`，
/// 绝不向外抛出错误或中断界面刷新。
pub fn load_watch_status_tolerant(dir: &Path) -> Option<WatchStatusSnapshot> {
    let path = dir.join(WATCH_STATUS_FILE);
    let bytes = read_local_file(&path, MAX_WATCH_STATUS_BYTES).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// 将监听状态快照原子写入 `dir/watch_status.json`（默认持久化落盘）。
///
/// 若 `snapshot.schema_version == 0`，落盘副本会自动填入 [`WATCH_STATUS_SCHEMA_VERSION`]。
pub fn write_watch_status_atomic(
    dir: &Path,
    snapshot: &WatchStatusSnapshot,
) -> Result<LocalWriteOutcome> {
    write_watch_status_atomic_with_durability(dir, snapshot, true)
}

/// 将监听状态快照原子写入 `dir/watch_status.json`，允许按需指定 `durable`：
/// - `durable = true`：执行 `sync_all` + 写穿替换，保障强持久性；
/// - `durable = false`：跳过 fsync，仅做原子替换，适用于高频状态心跳降 I/O。
pub fn write_watch_status_atomic_with_durability(
    dir: &Path,
    snapshot: &WatchStatusSnapshot,
    durable: bool,
) -> Result<LocalWriteOutcome> {
    let path = normalize_path(&dir.join(WATCH_STATUS_FILE))?;
    if let Some(parent) = path.parent() {
        create_local_dir_all(parent)?;
    }
    let mut to_write = snapshot.clone();
    if to_write.schema_version == 0 {
        to_write.schema_version = WATCH_STATUS_SCHEMA_VERSION;
    }
    let mut bytes = serde_json::to_vec_pretty(&to_write)?;
    bytes.push(b'\n');
    atomic_write_local_with_durability(&path, &bytes, true, durable)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static FIXTURE_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let stamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "xs-watch-status-{tag}-{}-{}-{stamp}",
                std::process::id(),
                FIXTURE_SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn atomic_write_and_tolerant_load_roundtrip_real_snapshot() {
        let dir = TempDir::new("roundtrip");
        let snapshot = WatchStatusSnapshot {
            schema_version: 0, // 验证写入时自动补齐为 WATCH_STATUS_SCHEMA_VERSION
            pid: 4242,
            state: "recovering_meta".into(),
            paused: false,
            updated_at: 1_760_000_123,
            pending_content: 7,
            history_pending_content: Some(125_000),
            history_processed_content: 314,
            history_round_processed: 128,
            history_cumulative_processed: 1_024,
            history_unique_pending: Some(96_000),
            history_unreadable_batches: 2,
            retrying_content: 3,
            failed_content: 1,
            meta_publish_pending: true,
            offline_roots: vec![WatchOfflineRoot {
                path: r"E:\Archive".into(),
                label: Some("外置盘".into()),
                last_online_unix: Some(1_760_000_000),
                reason: Some("驱动器已拔出".into()),
            }],
            identity_changed_roots: vec![WatchIdentityChangedRoot {
                path: r"F:\Docs".into(),
                detected_at: 1_760_000_100,
                reason: "卷序列号发生变化".into(),
            }],
            power_policy: "battery_light".into(),
            power_defer_reason: Some("电池电量偏低，暂缓全量重提取".into()),
            last_content_generation: Some(18),
            last_content_synced_at: Some(1_760_000_050),
            last_scan_stats: Some(WatchScanStats {
                enumerated_files: 120,
                reused_documents: 110,
                reextracted_documents: 8,
                skipped_unsupported: 2,
                recorded_at_unix: 1_760_000_120,
            }),
            model_health: Some("degraded".into()),
            model_degraded_reason: Some("model_weights_missing".into()),
            history_discovered_new: 512,
            history_confirmed_unchanged: 480,
            history_actually_updated: 32,
            history_retrying: 5,
            oldest_live_pending_age_secs: Some(3),
            oldest_history_pending_age_secs: Some(95),
            minute_processed: 120,
            minute_updated: 18,
            minute_unchanged: 100,
            minute_failed: 2,
        };

        let outcome = write_watch_status_atomic(&dir.0, &snapshot).unwrap();
        assert!(outcome.is_durable());

        let raw = fs::read_to_string(dir.0.join(WATCH_STATUS_FILE)).unwrap();
        assert!(raw.contains("\"pending_content\": 7"));
        assert!(raw.contains("\"retrying_content\": 3"));
        assert!(raw.contains("\"last_online_unix\": 1760000000"));
        assert!(raw.contains("\"meta_publish_pending\": true"));
        assert!(raw.contains("\"history_round_processed\": 128"));
        assert!(raw.contains("\"history_cumulative_processed\": 1024"));
        assert!(raw.contains("\"history_unique_pending\": 96000"));
        assert!(raw.contains("\"model_health\": \"degraded\""));
        assert!(raw.contains("\"model_degraded_reason\": \"model_weights_missing\""));
        assert!(raw.contains("\"history_discovered_new\": 512"));
        assert!(raw.contains("\"history_confirmed_unchanged\": 480"));
        assert!(raw.contains("\"history_actually_updated\": 32"));
        assert!(raw.contains("\"history_retrying\": 5"));
        assert!(raw.contains("\"oldest_live_pending_age_secs\": 3"));
        assert!(raw.contains("\"oldest_history_pending_age_secs\": 95"));
        assert!(raw.contains("\"minute_processed\": 120"));
        assert!(raw.contains("\"minute_updated\": 18"));
        assert!(raw.contains("\"minute_unchanged\": 100"));
        assert!(raw.contains("\"minute_failed\": 2"));

        let loaded = load_watch_status_tolerant(&dir.0).expect("有效状态文件应成功反序列化");
        let mut expected = snapshot;
        expected.schema_version = WATCH_STATUS_SCHEMA_VERSION;
        assert_eq!(loaded, expected);

        // 验证非持久原子心跳写入（durable = false）同样可完整原子替换并反序列化。
        let relaxed_outcome =
            write_watch_status_atomic_with_durability(&dir.0, &expected, false).unwrap();
        assert!(!relaxed_outcome.is_durable());
        let reloaded = load_watch_status_tolerant(&dir.0).expect("非持久原子落盘后应可读");
        assert_eq!(reloaded, expected);
    }

    #[test]
    fn deserializes_legacy_ui_and_rc1_field_aliases() {
        // 兼容旧 UI 侧字段名：pending_count / retry_count / last_online_at，以及忽略未知扩展字段
        let legacy_pending_count = r#"{
            "state": "retrying",
            "paused": true,
            "updated_at": 1760000500,
            "pending_count": 11,
            "retry_count": 4,
            "offline_roots": [
                {
                    "path": "D:\\Work",
                    "label": "工作盘",
                    "last_online_at": 1760000100,
                    "reason": "离线"
                }
            ],
            "future_unknown_field": "ignored"
        }"#;
        let parsed: WatchStatusSnapshot = serde_json::from_str(legacy_pending_count).unwrap();
        assert_eq!(parsed.schema_version, 0);
        assert_eq!(parsed.state, "retrying");
        assert!(parsed.paused);
        assert_eq!(parsed.pending_content, 11);
        assert_eq!(parsed.retrying_content, 4);
        assert_eq!(parsed.failed_content, 0);
        assert_eq!(parsed.offline_roots.len(), 1);
        assert_eq!(
            parsed.offline_roots[0].last_online_unix,
            Some(1_760_000_100)
        );
        assert_eq!(parsed.offline_roots[0].label.as_deref(), Some("工作盘"));

        // 兼容旧别名 queued_count
        let legacy_queued_count = r#"{
            "state": "syncing",
            "updated_at": 1760000600,
            "queued_count": 5
        }"#;
        let parsed_queued: WatchStatusSnapshot = serde_json::from_str(legacy_queued_count).unwrap();
        assert_eq!(parsed_queued.pending_content, 5);
        assert_eq!(parsed_queued.retrying_content, 0);
    }

    #[test]
    fn is_stale_handles_missing_boundary_and_future_timestamps() {
        let mut snap = WatchStatusSnapshot::default();
        assert!(snap.is_stale(1_760_000_000, 60));

        snap.updated_at = 1_000;
        assert!(!snap.is_stale(1_000, 60));
        assert!(!snap.is_stale(1_060, 60));
        assert!(snap.is_stale(1_061, 60));
        // 时钟回拨时 saturating_sub 为 0，不误判过期
        assert!(!snap.is_stale(950, 60));
    }

    #[test]
    fn tolerant_loader_returns_none_for_missing_corrupt_or_oversized_files() {
        let dir = TempDir::new("tolerant");
        // 文件不存在
        assert!(load_watch_status_tolerant(&dir.0).is_none());

        // 损坏 JSON
        fs::write(dir.0.join(WATCH_STATUS_FILE), b"{not valid json").unwrap();
        assert!(load_watch_status_tolerant(&dir.0).is_none());

        // 超过 1 MiB 上限
        let oversized = vec![b' '; MAX_WATCH_STATUS_BYTES + 16];
        fs::write(dir.0.join(WATCH_STATUS_FILE), oversized).unwrap();
        assert!(load_watch_status_tolerant(&dir.0).is_none());
    }

    #[test]
    fn deserializes_legacy_schema_v2_json_without_new_optional_fields() {
        let legacy_v2 = r#"{
            "schema_version": 2,
            "pid": 8848,
            "state": "syncing",
            "paused": false,
            "updated_at": 1760001234,
            "pending_content": 12,
            "history_pending_content": 4500,
            "history_processed_content": 210,
            "history_unreadable_batches": 1,
            "retrying_content": 2,
            "failed_content": 0,
            "meta_publish_pending": false,
            "offline_roots": [],
            "identity_changed_roots": [],
            "power_policy": "full",
            "power_defer_reason": null,
            "last_content_generation": 9,
            "last_content_synced_at": 1760001200,
            "last_scan_stats": null
        }"#;
        let parsed: WatchStatusSnapshot = serde_json::from_str(legacy_v2).unwrap();
        assert_eq!(parsed.schema_version, 2);
        assert_eq!(parsed.pid, 8848);
        assert_eq!(parsed.state, "syncing");
        assert_eq!(parsed.pending_content, 12);
        assert_eq!(parsed.history_pending_content, Some(4500));
        assert_eq!(parsed.history_processed_content, 210);
        assert_eq!(parsed.history_unreadable_batches, 1);
        assert_eq!(parsed.last_content_generation, Some(9));
        // 新增扩展字段均安全回退默认值，保持与旧版 schema 2 JSON 100% 无损兼容。
        assert_eq!(parsed.history_round_processed, 0);
        assert_eq!(parsed.history_cumulative_processed, 0);
        assert_eq!(parsed.history_unique_pending, None);
        assert_eq!(parsed.model_health, None);
        assert_eq!(parsed.model_degraded_reason, None);
        assert_eq!(parsed.history_discovered_new, 0);
        assert_eq!(parsed.history_confirmed_unchanged, 0);
        assert_eq!(parsed.history_actually_updated, 0);
        assert_eq!(parsed.history_retrying, 0);
        assert_eq!(parsed.oldest_live_pending_age_secs, None);
        assert_eq!(parsed.oldest_history_pending_age_secs, None);
        assert_eq!(parsed.minute_processed, 0);
        assert_eq!(parsed.minute_updated, 0);
        assert_eq!(parsed.minute_unchanged, 0);
        assert_eq!(parsed.minute_failed, 0);
    }
}
