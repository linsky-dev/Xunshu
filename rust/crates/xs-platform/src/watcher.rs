//! 本地文件名与正文范围的单根隔离变更监听。通知不替代带边界校验的扫描。
//!
//! 设计要点：
//! - 为每个收录根维护独立的在线状态、目录/卷身份（`FileIdentity`）、独立原生监听句柄、
//!   最近在线时间与最近错误；
//! - 启动时若部分根暂不可访问，在线根立即开始监听，离线根记为离线态并产生 `RootOffline`；
//! - 运行中单个根离线（改名、拔盘、权限失败或句柄失效）仅卸载该根句柄，其他在线根持续无中断工作；
//! - 轮询循环以低成本周期探测在线根身份与离线根恢复，支持自动重挂并区分原目录恢复与换介质替换。

use crate::local::normalize_path;
use crate::settings::{is_smart_excluded, is_within, same_path, scope_for};
use crate::{FileIdentity, FileRevision, Result, Scope, Settings};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// 兼容既有轮询入口的轻量级事件枚举。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WatchEvent {
    Idle,
    Changed,
    /// 通知丢失或目录拓扑变化。重新订阅后执行完整校准。
    RescanRequired,
}

/// 单个收录根的实时监听状态快照。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WatchedRootStatus {
    /// 规范化后的收录根路径。
    pub path: PathBuf,
    /// 当前是否在线并持有有效原生监听句柄。
    pub online: bool,
    /// 当前是否检测到同路径身份变化并等待用户显式确认。
    #[serde(default)]
    pub identity_changed: bool,
    /// 最近一次确认在线的 Unix 秒级时间戳。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_online_unix: Option<u64>,
    /// 最近一次离线、失效或重挂失败原因。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

/// 单根隔离监听产生的根生命周期事件。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RootWatchEvent {
    /// 某个收录根进入离线态（缺失、改名、拔盘、权限失败或句柄失效）。
    RootOffline { root: PathBuf, reason: String },
    /// 某个离线根已恢复可访问并自动重新挂载独立监听句柄。
    RootOnline {
        root: PathBuf,
        /// 恢复后的目录/卷身份与上次在线时不同（如同路径替换为新目录或同盘符换介质）时为 `true`。
        identity_changed: bool,
    },
    /// 某个在线根发生通知缓冲区溢出或拓扑变化，需要仅对该根执行校准。
    RootRescanRequired { root: PathBuf, reason: String },
}

/// 结构化轮询通知枚举（单次调用即可区分路径变更、单根上下线与全局校准）。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WatchNotice {
    Idle,
    Paths(Vec<PathBuf>),
    /// 单盘通知丢失，句柄已重新挂起。须校准受影响的范围，其他卷继续接收事件。
    RootRescanRequired {
        root: PathBuf,
    },
    RootOffline {
        root: PathBuf,
        reason: String,
    },
    RootOnline {
        root: PathBuf,
        identity_changed: bool,
    },
    RescanRequired,
}

const DEFAULT_PROBE_INTERVAL: Duration = Duration::from_secs(1);
const IDENTITY_CHANGED_ERROR: &str = "收录根目录身份发生变化，等待显式确认";

struct RootWatchState {
    path: PathBuf,
    /// 已确认的目录/卷身份基线；检测到新身份时绝不静默覆盖，仅在显式确认后更新。
    last_identity: Option<FileIdentity>,
    /// 检测到与基线不一致但尚未经用户显式确认的新目录/卷身份。
    pending_identity: Option<FileIdentity>,
    /// 是否已针对当前 `pending_identity` 上报过 `identity_changed = true`，避免重复刷屏。
    identity_change_notified: bool,
    online: bool,
    handle_id: Option<usize>,
    last_online_unix: Option<u64>,
    last_error: Option<String>,
}

impl RootWatchState {
    fn status(&self) -> WatchedRootStatus {
        WatchedRootStatus {
            path: self.path.clone(),
            online: self.online,
            identity_changed: self.pending_identity.is_some(),
            last_online_unix: self.last_online_unix,
            last_error: self.last_error.clone(),
        }
    }
}

static MONOTONIC_EPOCH: OnceLock<Instant> = OnceLock::new();

/// 返回自进程首次初始化单调时钟以来的递增毫秒数（基于 `Instant`，无时区、无时钟跳变、无敏感信息）。
pub fn monotonic_ms() -> u64 {
    let origin = MONOTONIC_EPOCH.get_or_init(Instant::now);
    origin.elapsed().as_millis().min(u64::MAX as u128) as u64
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

pub struct ScopeWatcher {
    roots: Vec<RootWatchState>,
    watch_scope: WatchScope,
    backend: imp::Backend,
    probe_interval: Duration,
    last_identity_check: Instant,
    rescan_sticky: bool,
    /// 标记 `rescan_sticky` 是否仅因单根身份变化触发，便于用户显式确认或原介质回归后恢复。
    rescan_sticky_from_identity: bool,
    last_paths: Option<Vec<PathBuf>>,
    /// 最近一次底层通知捕获的单调毫秒时间戳（供观测与端到端延迟统计）。
    last_captured_at_ms: Option<u64>,
    pending_root_events: VecDeque<(RootWatchEvent, u64)>,
}

impl ScopeWatcher {
    /// 仅订阅保存的文件名范围。硬排除优先于任何显式根目录。
    ///
    /// 若部分根目录启动时暂不可访问，在线根将立即建立监听，离线根记为离线态并记录初始
    /// `RootWatchEvent::RootOffline`，绝不因单个根缺失而整体失败。
    pub fn new(settings: &Settings, excluded_paths: &[PathBuf]) -> Result<Self> {
        Self::new_inner(settings, excluded_paths, false)
    }

    /// 订阅保存的文件名范围；当启用正文检索且配置了独立的 `content_roots` 时，
    /// 将去重后的 `roots ∪ content_roots` 逐根独立挂载到底层原生监听器。
    ///
    /// 部分根离线或权限失败时仅隔离该根，其余在线根立即正常工作。
    pub fn new_with_content(settings: &Settings, excluded_paths: &[PathBuf]) -> Result<Self> {
        Self::new_inner(settings, excluded_paths, true)
    }

    fn new_inner(
        settings: &Settings,
        excluded_paths: &[PathBuf],
        include_content_roots: bool,
    ) -> Result<Self> {
        let normalized = settings.normalized()?;
        let persisted_identities = normalized.root_identities;
        let content_roots = if include_content_roots && normalized.content_enabled {
            normalized.content_roots
        } else {
            Vec::new()
        };
        let watch_scope = WatchScope {
            roots: normalized.roots,
            content_roots,
            excluded: excluded_paths
                .iter()
                .map(|path| normalize_path(path))
                .collect::<Result<_>>()?,
            single_file: None,
        };
        let mut candidate_paths: Vec<PathBuf> = Vec::new();
        for scope in watch_scope
            .roots
            .iter()
            .chain(watch_scope.content_roots.iter())
        {
            let path = PathBuf::from(&scope.path);
            if !watch_scope.accepts(&path) {
                continue;
            }
            if candidate_paths
                .iter()
                .any(|existing| same_path(existing, &path))
            {
                continue;
            }
            candidate_paths.push(path);
        }
        let top_paths: Vec<PathBuf> = candidate_paths
            .iter()
            .filter(|candidate| {
                !candidate_paths.iter().any(|existing| {
                    !same_path(candidate, existing)
                        && covered_by_existing_watch(&watch_scope, candidate, existing)
                })
            })
            .cloned()
            .collect();

        let mut backend = imp::Backend::new_empty()?;
        let mut roots = Vec::with_capacity(top_paths.len());
        let mut pending_root_events = VecDeque::new();
        let now = now_unix_secs();
        let captured_at = monotonic_ms();

        for path in top_paths {
            let persisted_identity = persisted_identities
                .iter()
                .find_map(|(raw, identity)| same_path(Path::new(raw), &path).then_some(*identity));
            match FileRevision::at_path(&path) {
                Ok(rev) => {
                    if persisted_identity.is_some_and(|expected| expected != rev.identity) {
                        // 停机期间同路径已被替换为新目录或新介质：保留旧基线并拦截自动挂载。
                        pending_root_events.push_back((
                            RootWatchEvent::RootOnline {
                                root: path.clone(),
                                identity_changed: true,
                            },
                            captured_at,
                        ));
                        roots.push(RootWatchState {
                            path,
                            last_identity: persisted_identity,
                            pending_identity: Some(rev.identity),
                            identity_change_notified: true,
                            online: false,
                            handle_id: None,
                            last_online_unix: None,
                            last_error: Some(IDENTITY_CHANGED_ERROR.into()),
                        });
                        continue;
                    }
                    match backend.attach_root(&watch_scope, &path, rev.identity) {
                        Ok(handle_id) => {
                            roots.push(RootWatchState {
                                path,
                                last_identity: Some(rev.identity),
                                pending_identity: None,
                                identity_change_notified: false,
                                online: true,
                                handle_id: Some(handle_id),
                                last_online_unix: Some(now),
                                last_error: None,
                            });
                        }
                        Err(error) => {
                            let reason = error.to_string();
                            pending_root_events.push_back((
                                RootWatchEvent::RootOffline {
                                    root: path.clone(),
                                    reason: reason.clone(),
                                },
                                captured_at,
                            ));
                            roots.push(RootWatchState {
                                path,
                                last_identity: persisted_identity,
                                pending_identity: None,
                                identity_change_notified: false,
                                online: false,
                                handle_id: None,
                                last_online_unix: None,
                                last_error: Some(reason),
                            });
                        }
                    }
                }
                Err(error) => {
                    let reason = error.to_string();
                    pending_root_events.push_back((
                        RootWatchEvent::RootOffline {
                            root: path.clone(),
                            reason: reason.clone(),
                        },
                        captured_at,
                    ));
                    roots.push(RootWatchState {
                        path,
                        last_identity: persisted_identity,
                        pending_identity: None,
                        identity_change_notified: false,
                        online: false,
                        handle_id: None,
                        last_online_unix: None,
                        last_error: Some(reason),
                    });
                }
            }
        }

        Ok(Self {
            roots,
            watch_scope,
            backend,
            probe_interval: DEFAULT_PROBE_INTERVAL,
            last_identity_check: Instant::now(),
            rescan_sticky: false,
            rescan_sticky_from_identity: false,
            last_paths: Some(Vec::new()),
            last_captured_at_ms: None,
            pending_root_events,
        })
    }

    /// 仅监听指定文件在父目录中的变化，包括原子替换。不会遍历父目录。
    pub fn for_file(path: &Path) -> Result<Self> {
        let path = normalize_path(path)?;
        let parent = path
            .parent()
            .ok_or_else(|| crate::PlatformError::InvalidPath("监听文件必须有父目录".into()))?
            .to_owned();
        let identity = FileRevision::at_path(&parent)?.identity;
        let watch_scope = WatchScope {
            roots: Vec::new(),
            content_roots: Vec::new(),
            excluded: Vec::new(),
            single_file: Some(path),
        };
        let mut backend = imp::Backend::new_empty()?;
        let handle_id = backend.attach_root(&watch_scope, &parent, identity)?;
        Ok(Self {
            roots: vec![RootWatchState {
                path: parent,
                last_identity: Some(identity),
                pending_identity: None,
                identity_change_notified: false,
                online: true,
                handle_id: Some(handle_id),
                last_online_unix: Some(now_unix_secs()),
                last_error: None,
            }],
            watch_scope,
            backend,
            probe_interval: DEFAULT_PROBE_INTERVAL,
            last_identity_check: Instant::now(),
            rescan_sticky: false,
            rescan_sticky_from_identity: false,
            last_paths: Some(Vec::new()),
            last_captured_at_ms: None,
            pending_root_events: VecDeque::new(),
        })
    }

    /// 调整在线根身份巡检与离线根自动重连的探测间隔（默认 1 秒，最小 50 毫秒）。
    pub fn with_probe_interval(mut self, interval: Duration) -> Self {
        self.probe_interval = interval.max(Duration::from_millis(50));
        self
    }

    /// 查询每个收录根的独立在线状态、最近在线时间与最近错误。
    pub fn root_statuses(&self) -> Vec<WatchedRootStatus> {
        self.roots.iter().map(RootWatchState::status).collect()
    }

    /// 返回当前处于在线监听状态的收录根路径列表。
    pub fn online_roots(&self) -> Vec<PathBuf> {
        self.roots
            .iter()
            .filter(|root| root.online)
            .map(|root| root.path.clone())
            .collect()
    }

    /// 返回当前处于离线隔离状态的收录根路径列表。
    pub fn offline_roots(&self) -> Vec<PathBuf> {
        self.roots
            .iter()
            .filter(|root| !root.online)
            .map(|root| root.path.clone())
            .collect()
    }

    /// 返回当前检测到身份变化、等待用户显式确认的收录根路径列表。
    pub fn pending_identity_roots(&self) -> Vec<PathBuf> {
        self.roots
            .iter()
            .filter(|root| root.pending_identity.is_some())
            .map(|root| root.path.clone())
            .collect()
    }

    /// 返回当前所有已确认身份基线的收录根及其 `FileIdentity`（便于持久化到 `Settings::root_identities`）。
    pub fn root_identities(&self) -> Vec<(PathBuf, FileIdentity)> {
        self.roots
            .iter()
            .filter_map(|root| root.last_identity.map(|id| (root.path.clone(), id)))
            .collect()
    }

    /// 查询指定收录根当前的已确认身份基线；待确认新身份不会静默覆盖此值。
    pub fn root_identity(&self, root: &Path) -> Option<FileIdentity> {
        let normalized = normalize_path(root).ok()?;
        self.roots
            .iter()
            .find(|state| same_path(&state.path, &normalized))
            .and_then(|state| state.last_identity)
    }

    /// 在用户显式确认同路径的新目录或新介质后，更新该根的身份基线并恢复原生监听。
    ///
    /// 返回已确认并挂载的新 `FileIdentity`，调用方可随即写入 `Settings::set_root_identity`。
    pub fn confirm_root_identity(&mut self, root: &Path) -> Result<FileIdentity> {
        let normalized = normalize_path(root)?;
        let Some(index) = self
            .roots
            .iter()
            .position(|state| same_path(&state.path, &normalized))
        else {
            return Err(crate::PlatformError::InvalidPath(format!(
                "未找到待确认的监听根目录：{}",
                normalized.display()
            )));
        };

        let root_path = self.roots[index].path.clone();
        let current = FileRevision::at_path(&root_path)?.identity;
        if let Some(old_id) = self.roots[index].handle_id.take() {
            self.backend.detach_root(old_id);
        }
        let new_id = self
            .backend
            .attach_root(&self.watch_scope, &root_path, current)?;
        let now = now_unix_secs();

        let state = &mut self.roots[index];
        state.last_identity = Some(current);
        state.pending_identity = None;
        state.identity_change_notified = false;
        state.handle_id = Some(new_id);
        state.online = true;
        state.last_online_unix = Some(now);
        state.last_error = None;

        // 清除该根在队列中残留的旧身份待确认事件。
        self.pending_root_events.retain(|(event, _)| match event {
            RootWatchEvent::RootOnline {
                root,
                identity_changed: true,
            } => !same_path(root, &root_path),
            RootWatchEvent::RootRescanRequired { root, .. } => !same_path(root, &root_path),
            _ => true,
        });
        if self.rescan_sticky_from_identity
            && self.roots.iter().all(|r| r.pending_identity.is_none())
        {
            self.rescan_sticky = false;
            self.rescan_sticky_from_identity = false;
        }
        Ok(current)
    }

    /// 取出并清空自上次调用以来累积的单根上下线/单根校准事件。
    pub fn take_root_events(&mut self) -> Vec<RootWatchEvent> {
        self.pending_root_events
            .drain(..)
            .map(|(event, _)| event)
            .collect()
    }

    /// 返回最近一次通过监听捕获事件时的单调毫秒时间戳（供全链路耗时观测）。
    pub fn last_captured_at_ms(&self) -> Option<u64> {
        self.last_captured_at_ms
    }

    /// 兼容既有轮询接口：仅产生变更或失效提示。调用方在扫描前需再次校验当前设置的授权代次。
    ///
    /// 多根场景下单个根离线或重连不会返回 `WatchEvent::RescanRequired`，
    /// 在线根持续产生 `WatchEvent::Changed`；单根状态变化可通过 `take_root_events()` 查询。
    pub fn poll(&mut self, timeout: Duration) -> Result<WatchEvent> {
        self.last_paths = None;
        if self.rescan_sticky {
            self.last_captured_at_ms.get_or_insert_with(monotonic_ms);
            return Ok(WatchEvent::RescanRequired);
        }
        // 限制单次等待上限，确保根目录身份核对与离线根恢复探测及时触发。
        let wait = timeout.min(self.probe_interval);
        let outcome = self.backend.poll(&self.watch_scope, wait)?;
        let captured_at = monotonic_ms();
        let mut collected_paths: Option<BTreeSet<PathBuf>> = None;

        match outcome {
            BackendPoll::Idle => {
                collected_paths = Some(BTreeSet::new());
            }
            BackendPoll::Paths(paths) => {
                if !paths.is_empty() {
                    self.last_captured_at_ms = Some(captured_at);
                }
                collected_paths = Some(paths);
            }
            BackendPoll::RootRescan { handle_id, reason } => {
                if let Some(root) = self
                    .roots
                    .iter_mut()
                    .find(|root| root.handle_id == Some(handle_id))
                {
                    self.pending_root_events.push_back((
                        RootWatchEvent::RootRescanRequired {
                            root: root.path.clone(),
                            reason,
                        },
                        captured_at,
                    ));
                }
                if self.is_single_target() {
                    self.last_captured_at_ms = Some(captured_at);
                    self.rescan_sticky = true;
                    self.rescan_sticky_from_identity = false;
                } else {
                    collected_paths = Some(BTreeSet::new());
                }
            }
            BackendPoll::RootFailed { handle_id, reason } => {
                self.mark_handle_offline(handle_id, reason, captured_at);
                if self.watch_scope.single_file.is_some() {
                    self.last_captured_at_ms = Some(captured_at);
                    self.rescan_sticky = true;
                    self.rescan_sticky_from_identity = false;
                } else {
                    collected_paths = Some(BTreeSet::new());
                }
            }
            BackendPoll::GlobalLost => {
                self.last_captured_at_ms = Some(captured_at);
                self.rescan_sticky = true;
                self.rescan_sticky_from_identity = false;
            }
        }

        if self.last_identity_check.elapsed() >= self.probe_interval {
            self.probe_roots();
        }

        if self.rescan_sticky {
            self.last_captured_at_ms.get_or_insert(captured_at);
            return Ok(WatchEvent::RescanRequired);
        }

        match collected_paths {
            Some(paths) => {
                let event = if paths.is_empty() {
                    WatchEvent::Idle
                } else {
                    WatchEvent::Changed
                };
                self.last_paths = Some(paths.into_iter().collect());
                Ok(event)
            }
            None => {
                self.last_captured_at_ms = Some(captured_at);
                self.rescan_sticky = true;
                Ok(WatchEvent::RescanRequired)
            }
        }
    }

    /// 结构化轮询接口（附带底层捕获时的单调毫秒时间戳）：优先交付单根上下线通知，
    /// 其次返回在线根的文件路径变更。
    pub fn poll_notice_timed(&mut self, timeout: Duration) -> Result<(WatchNotice, u64)> {
        if let Some((notice, captured_at_ms)) = self.pop_root_notice_timed() {
            self.last_captured_at_ms = Some(captured_at_ms);
            return Ok((notice, captured_at_ms));
        }
        let event = self.poll(timeout)?;
        match event {
            WatchEvent::Changed => {
                let captured_at_ms = self.last_captured_at_ms.unwrap_or_else(monotonic_ms);
                let paths = self.take_changed_paths().unwrap_or_default();
                if !paths.is_empty() {
                    return Ok((WatchNotice::Paths(paths), captured_at_ms));
                }
                if let Some((notice, ts)) = self.pop_root_notice_timed() {
                    self.last_captured_at_ms = Some(ts);
                    return Ok((notice, ts));
                }
                Ok((WatchNotice::Idle, monotonic_ms()))
            }
            WatchEvent::Idle => {
                if let Some((notice, ts)) = self.pop_root_notice_timed() {
                    self.last_captured_at_ms = Some(ts);
                    return Ok((notice, ts));
                }
                Ok((WatchNotice::Idle, monotonic_ms()))
            }
            WatchEvent::RescanRequired => {
                if let Some((notice, ts)) = self.pop_root_notice_timed() {
                    self.last_captured_at_ms = Some(ts);
                    return Ok((notice, ts));
                }
                let captured_at_ms = self.last_captured_at_ms.unwrap_or_else(monotonic_ms);
                Ok((WatchNotice::RescanRequired, captured_at_ms))
            }
        }
    }

    /// 结构化轮询接口：优先交付单根上下线通知，其次返回在线根的文件路径变更。
    pub fn poll_notice(&mut self, timeout: Duration) -> Result<WatchNotice> {
        self.poll_notice_timed(timeout).map(|(notice, _)| notice)
    }

    /// `poll_notice` 的便捷别名，便于按超时拉取路径变更与单根上下线事件。
    pub fn recv_timeout(&mut self, timeout: Duration) -> Result<WatchNotice> {
        self.poll_notice(timeout)
    }

    /// 取出上次轮询的有界路径集合。路径只是提示，操作前必须重新校验。
    /// `None` 表示需要校准、上次轮询出错，或本批路径已取走。
    pub fn take_changed_paths(&mut self) -> Option<Vec<PathBuf>> {
        self.last_paths.take()
    }

    fn is_single_target(&self) -> bool {
        self.watch_scope.single_file.is_some() || self.roots.len() <= 1
    }

    fn pop_root_notice_timed(&mut self) -> Option<(WatchNotice, u64)> {
        if let Some((event, captured_at_ms)) = self.pending_root_events.pop_front() {
            match event {
                RootWatchEvent::RootOffline { root, reason } => {
                    return Some((WatchNotice::RootOffline { root, reason }, captured_at_ms));
                }
                RootWatchEvent::RootOnline {
                    root,
                    identity_changed,
                } => {
                    return Some((
                        WatchNotice::RootOnline {
                            root,
                            identity_changed,
                        },
                        captured_at_ms,
                    ));
                }
                RootWatchEvent::RootRescanRequired { root, .. } => {
                    if self.is_single_target() {
                        return Some((WatchNotice::RescanRequired, captured_at_ms));
                    }
                    return Some((WatchNotice::RootRescanRequired { root }, captured_at_ms));
                }
            }
        }
        None
    }

    fn mark_handle_offline(&mut self, handle_id: usize, reason: String, captured_at_ms: u64) {
        if let Some(root) = self
            .roots
            .iter_mut()
            .find(|root| root.handle_id == Some(handle_id))
        {
            self.backend.detach_root(handle_id);
            root.handle_id = None;
            root.online = false;
            root.last_error = Some(reason.clone());
            self.pending_root_events.push_back((
                RootWatchEvent::RootOffline {
                    root: root.path.clone(),
                    reason,
                },
                captured_at_ms,
            ));
        }
    }

    /// 周期低成本探测每个收录根：
    /// - 在线根失联 -> 卸载失效句柄、转离线并推送 `RootOffline`（保留旧身份基线）；
    /// - 在线根被原地替换为新身份 -> 卸载旧句柄、保持旧基线不被覆盖、暂停自动挂载并上报
    ///   `RootOnline { root, identity_changed: true }`，等待调用方显式 `confirm_root_identity`；
    /// - 离线根重新出现 -> 若尚无历史基线则建立初始基线并挂载，若与既有基线一致则自动无缝重挂，
    ///   均推送 `RootOnline { root, identity_changed: false }`；仅在已有已确认基线且与当前不一致时
    ///   保留旧基线、不自动挂载，并推送 `RootOnline { root, identity_changed: true }`。
    fn probe_roots(&mut self) {
        self.last_identity_check = Instant::now();
        let now = now_unix_secs();
        let captured_at = monotonic_ms();
        let single_target = self.is_single_target();

        for root in &mut self.roots {
            if root.online {
                match FileRevision::at_path(&root.path) {
                    Ok(current) if root.last_identity == Some(current.identity) => {
                        root.last_online_unix = Some(now);
                    }
                    Ok(current) => {
                        // 目录路径仍存在但身份（卷或对象 ID）发生变化：同路径被新目录或新介质替换。
                        // 绝不静默覆盖 `root.last_identity`，也不在未确认前自动挂载新目录。
                        if let Some(old_id) = root.handle_id.take() {
                            self.backend.detach_root(old_id);
                        }
                        root.online = false;
                        root.pending_identity = Some(current.identity);
                        root.identity_change_notified = true;
                        root.last_error = Some(IDENTITY_CHANGED_ERROR.into());
                        self.pending_root_events.push_back((
                            RootWatchEvent::RootOnline {
                                root: root.path.clone(),
                                identity_changed: true,
                            },
                            captured_at,
                        ));
                        if single_target {
                            if !self.rescan_sticky {
                                self.rescan_sticky_from_identity = true;
                            }
                            self.rescan_sticky = true;
                            self.pending_root_events.push_back((
                                RootWatchEvent::RootRescanRequired {
                                    root: root.path.clone(),
                                    reason: IDENTITY_CHANGED_ERROR.into(),
                                },
                                captured_at,
                            ));
                        }
                    }
                    Err(error) => {
                        let reason = error.to_string();
                        if let Some(old_id) = root.handle_id.take() {
                            self.backend.detach_root(old_id);
                        }
                        root.online = false;
                        root.pending_identity = None;
                        root.identity_change_notified = false;
                        root.last_error = Some(reason.clone());
                        self.pending_root_events.push_back((
                            RootWatchEvent::RootOffline {
                                root: root.path.clone(),
                                reason,
                            },
                            captured_at,
                        ));
                        if self.watch_scope.single_file.is_some() {
                            self.rescan_sticky = true;
                            self.rescan_sticky_from_identity = false;
                        }
                    }
                }
            } else {
                // 离线根或身份待确认根恢复探测。
                match FileRevision::at_path(&root.path) {
                    Ok(current)
                        if root.last_identity.is_none()
                            || root.last_identity == Some(current.identity) =>
                    {
                        // 启动即离线且尚无历史基线的首次上线，或原目录/原介质与既有基线一致时自动挂载。
                        match self.backend.attach_root(
                            &self.watch_scope,
                            &root.path,
                            current.identity,
                        ) {
                            Ok(new_id) => {
                                root.last_identity = Some(current.identity);
                                root.handle_id = Some(new_id);
                                root.online = true;
                                root.pending_identity = None;
                                root.identity_change_notified = false;
                                root.last_online_unix = Some(now);
                                root.last_error = None;
                                self.pending_root_events.push_back((
                                    RootWatchEvent::RootOnline {
                                        root: root.path.clone(),
                                        identity_changed: false,
                                    },
                                    captured_at,
                                ));
                            }
                            Err(error) => {
                                root.last_error = Some(error.to_string());
                            }
                        }
                    }
                    Ok(current) => {
                        // 已有已确认基线但同路径出现不同身份的新目录/新介质：
                        // 绝不静默覆盖旧基线，也不自动挂载，仅对每个新候选身份上报一次待确认事件。
                        let already_notified = root.pending_identity == Some(current.identity)
                            && root.identity_change_notified;
                        if !already_notified {
                            root.pending_identity = Some(current.identity);
                            root.identity_change_notified = true;
                            root.last_error = Some(IDENTITY_CHANGED_ERROR.into());
                            self.pending_root_events.push_back((
                                RootWatchEvent::RootOnline {
                                    root: root.path.clone(),
                                    identity_changed: true,
                                },
                                captured_at,
                            ));
                            if single_target && root.last_identity.is_some() {
                                if !self.rescan_sticky {
                                    self.rescan_sticky_from_identity = true;
                                }
                                self.rescan_sticky = true;
                            }
                        }
                    }
                    Err(error) => {
                        let reason = error.to_string();
                        if root.pending_identity.take().is_some() {
                            root.identity_change_notified = false;
                            root.last_error = Some(reason.clone());
                            self.pending_root_events.push_back((
                                RootWatchEvent::RootOffline {
                                    root: root.path.clone(),
                                    reason,
                                },
                                captured_at,
                            ));
                        } else {
                            root.last_error = Some(reason);
                        }
                    }
                }
            }
        }

        if self.rescan_sticky_from_identity
            && self.roots.iter().all(|r| r.pending_identity.is_none())
        {
            self.rescan_sticky = false;
            self.rescan_sticky_from_identity = false;
        }
    }
}

const CHANGED_PATH_LIMIT: usize = 2048;

#[derive(Debug, Eq, PartialEq)]
enum ChangeBatch {
    Paths(BTreeSet<PathBuf>),
    Lost,
}

enum BackendPoll {
    Idle,
    Paths(BTreeSet<PathBuf>),
    RootRescan { handle_id: usize, reason: String },
    RootFailed { handle_id: usize, reason: String },
    GlobalLost,
}

struct WatchScope {
    roots: Vec<Scope>,
    content_roots: Vec<Scope>,
    excluded: Vec<PathBuf>,
    single_file: Option<PathBuf>,
}

impl WatchScope {
    fn accepts(&self, path: &Path) -> bool {
        if let Some(file) = &self.single_file {
            return same_path(file, path);
        }
        if self.excluded.iter().any(|root| is_within(path, root)) {
            return false;
        }
        let allowed_by_name =
            scope_for(&self.roots, path).is_some_and(|scope| !is_smart_excluded(scope, path));
        let allowed_by_content = scope_for(&self.content_roots, path)
            .is_some_and(|scope| !is_smart_excluded(scope, path));
        allowed_by_name || allowed_by_content
    }
}

/// 判断 `candidate` 是否已被父级监听根 `existing` 完整覆盖（所有中间目录均未被排除）。
fn covered_by_existing_watch(scope: &WatchScope, candidate: &Path, existing: &Path) -> bool {
    if !is_within(candidate, existing) {
        return false;
    }
    let mut cursor = candidate;
    while !same_path(cursor, existing) {
        if !scope.accepts(cursor) {
            return false;
        }
        let Some(parent) = cursor.parent() else {
            return false;
        };
        cursor = parent;
    }
    true
}

#[cfg(target_os = "linux")]
mod imp {
    use super::*;
    use crate::local::imp::{open_child, resolve, Child, DirStream, LocalNode};
    use crate::local::io_error;
    use crate::volume::mount_info;
    use crate::PlatformError;
    use std::collections::HashMap;
    use std::ffi::{CString, OsStr};
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;

    const WATCH_LIMIT: usize = 32_768;
    const TOPOLOGY: u32 =
        libc::IN_CREATE | libc::IN_DELETE | libc::IN_MOVED_FROM | libc::IN_MOVED_TO;
    const LOST: u32 = libc::IN_MOVE_SELF
        | libc::IN_DELETE_SELF
        | libc::IN_UNMOUNT
        | libc::IN_IGNORED
        | libc::IN_Q_OVERFLOW;

    struct Frame {
        node: LocalNode,
        path: PathBuf,
        stream: DirStream,
    }

    pub(super) struct Backend {
        fd: OwnedFd,
        directories: HashMap<i32, (usize, PathBuf)>,
        root_watches: HashMap<usize, Vec<i32>>,
        next_id: usize,
    }

    impl Backend {
        pub(super) fn new_empty() -> Result<Self> {
            let fd = unsafe { libc::inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK) };
            if fd < 0 {
                return Err(io_error(Path::new("inotify"), io::Error::last_os_error()));
            }
            Ok(Self {
                fd: unsafe { OwnedFd::from_raw_fd(fd) },
                directories: HashMap::new(),
                root_watches: HashMap::new(),
                next_id: 1,
            })
        }

        pub(super) fn attach_root(
            &mut self,
            scope: &WatchScope,
            root: &Path,
            expected: FileIdentity,
        ) -> Result<usize> {
            let mounts = mount_info()?;
            let node = resolve(root, false)?.expect("缺失路径必须返回错误");
            if !node.is_dir() || crate::revision::imp::from_stat(&node.stat).identity != expected {
                return Err(PlatformError::InvalidPath(format!(
                    "订阅时目录发生变化：{}",
                    root.display()
                )));
            }
            let handle_id = self.next_id;
            self.next_id += 1;
            let mut added = Vec::new();
            let result = (|| -> Result<()> {
                if scope.single_file.is_some() {
                    let wd = self.add(handle_id, &node, root, libc::IN_MODIFY)?;
                    added.push(wd);
                    return Ok(());
                }
                let root_mount = node.mount_id;
                let (frame, wd) = self.register(handle_id, node, root.to_owned())?;
                added.push(wd);
                let mut stack = vec![frame];
                while let Some(frame) = stack.last_mut() {
                    let Some(entry) = frame.stream.next_entry() else {
                        stack.pop();
                        continue;
                    };
                    let (name, kind) = entry.map_err(|error| io_error(&frame.path, error))?;
                    if !matches!(kind, libc::DT_DIR | libc::DT_UNKNOWN) || name.to_str().is_none() {
                        continue;
                    }
                    let path = frame.path.join(&name);
                    if !scope.accepts(&path) {
                        continue;
                    }
                    let name = CString::new(name.as_bytes())
                        .map_err(|_| PlatformError::InvalidPath("目录名含 NUL".into()))?;
                    if let Child::Node(child) =
                        open_child(&frame.node, &name, &path, Some(root_mount), &mounts)?
                    {
                        if child.is_dir() {
                            let (child_frame, child_wd) = self.register(handle_id, child, path)?;
                            added.push(child_wd);
                            stack.push(child_frame);
                        }
                    }
                }
                Ok(())
            })();
            if let Err(err) = result {
                for wd in added {
                    self.directories.remove(&wd);
                    unsafe {
                        libc::inotify_rm_watch(self.fd.as_raw_fd(), wd);
                    }
                }
                return Err(err);
            }
            self.root_watches.insert(handle_id, added);
            Ok(handle_id)
        }

        pub(super) fn detach_root(&mut self, handle_id: usize) {
            if let Some(wds) = self.root_watches.remove(&handle_id) {
                for wd in wds {
                    self.directories.remove(&wd);
                    unsafe {
                        libc::inotify_rm_watch(self.fd.as_raw_fd(), wd);
                    }
                }
            }
        }

        fn register(
            &mut self,
            handle_id: usize,
            node: LocalNode,
            path: PathBuf,
        ) -> Result<(Frame, i32)> {
            let wd = self.add(handle_id, &node, &path, 0)?;
            Ok((
                Frame {
                    stream: DirStream::new(&node, &path)?,
                    node,
                    path,
                },
                wd,
            ))
        }

        fn add(
            &mut self,
            handle_id: usize,
            node: &LocalNode,
            path: &Path,
            extra_mask: u32,
        ) -> Result<i32> {
            if self.directories.len() >= WATCH_LIMIT {
                return Err(PlatformError::InvalidSettings(
                    "已达目录监听上限，需要定期校准".into(),
                ));
            }
            let pinned = CString::new(format!("/proc/self/fd/{}", node.fd.as_raw_fd()))
                .expect("文件描述符不含 NUL");
            let mask = TOPOLOGY
                | libc::IN_CLOSE_WRITE
                | libc::IN_ATTRIB
                | libc::IN_MOVE_SELF
                | libc::IN_DELETE_SELF
                | libc::IN_ONLYDIR
                | extra_mask;
            let watch =
                unsafe { libc::inotify_add_watch(self.fd.as_raw_fd(), pinned.as_ptr(), mask) };
            if watch < 0 {
                return Err(io_error(path, io::Error::last_os_error()));
            }
            self.directories.insert(watch, (handle_id, path.to_owned()));
            Ok(watch)
        }

        pub(super) fn poll(
            &mut self,
            scope: &WatchScope,
            timeout: Duration,
        ) -> Result<BackendPoll> {
            if self.root_watches.is_empty() {
                if !timeout.is_zero() {
                    std::thread::sleep(timeout);
                }
                return Ok(BackendPoll::Idle);
            }
            let mut descriptor = libc::pollfd {
                fd: self.fd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let ready = unsafe { libc::poll(&mut descriptor, 1, timeout.as_millis() as i32) };
            if ready < 0 {
                let error = io::Error::last_os_error();
                return if error.kind() == io::ErrorKind::Interrupted {
                    Ok(BackendPoll::Idle)
                } else {
                    Err(io_error(Path::new("inotify"), error))
                };
            }
            if ready == 0 {
                return Ok(BackendPoll::Idle);
            }
            if descriptor.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                return Ok(BackendPoll::GlobalLost);
            }
            let mut buffer = [0u8; 32_768];
            let bytes = unsafe {
                libc::read(
                    self.fd.as_raw_fd(),
                    buffer.as_mut_ptr().cast(),
                    buffer.len(),
                )
            };
            if bytes < 0 {
                let error = io::Error::last_os_error();
                return if matches!(
                    error.kind(),
                    io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                ) {
                    Ok(BackendPoll::Idle)
                } else {
                    Err(io_error(Path::new("inotify"), error))
                };
            }
            Ok(self.decode(scope, &buffer[..bytes as usize]))
        }

        fn decode(&self, scope: &WatchScope, mut buffer: &[u8]) -> BackendPoll {
            let mut changed = BTreeSet::new();
            while !buffer.is_empty() {
                let Some(header) = buffer.get(..16) else {
                    return BackendPoll::GlobalLost;
                };
                let watch = i32::from_ne_bytes(header[0..4].try_into().unwrap());
                let mask = u32::from_ne_bytes(header[4..8].try_into().unwrap());
                let length = u32::from_ne_bytes(header[12..16].try_into().unwrap()) as usize;
                if mask & libc::IN_Q_OVERFLOW != 0 || length > buffer.len() - 16 {
                    return BackendPoll::GlobalLost;
                }
                let Some((handle_id, parent)) = self.directories.get(&watch) else {
                    buffer = &buffer[16 + length..];
                    continue;
                };
                if mask & LOST != 0 {
                    return BackendPoll::RootRescan {
                        handle_id: *handle_id,
                        reason: "目录监听句柄收到失效或移动事件".into(),
                    };
                }
                let name = &buffer[16..16 + length];
                let name = OsStr::from_bytes(name.split(|&b| b == 0).next().unwrap_or_default());
                buffer = &buffer[16 + length..];
                let path = parent.join(name);
                if !scope.accepts(&path) {
                    continue;
                }
                if mask & libc::IN_ISDIR != 0 && mask & TOPOLOGY != 0 {
                    return BackendPoll::RootRescan {
                        handle_id: *handle_id,
                        reason: "子目录拓扑变化，需要重新挂载该根监听".into(),
                    };
                }
                if path.to_str().is_none() {
                    return BackendPoll::RootRescan {
                        handle_id: *handle_id,
                        reason: "遇到非 UTF-8 路径，需要重新校准该根".into(),
                    };
                }
                changed.insert(path);
                if changed.len() > CHANGED_PATH_LIMIT {
                    return BackendPoll::RootRescan {
                        handle_id: *handle_id,
                        reason: "单批变更路径数超限，需要重新校准该根".into(),
                    };
                }
            }
            BackendPoll::Paths(changed)
        }
    }
}

#[cfg(windows)]
mod imp {
    use super::*;
    use crate::local::imp::{file_info, guard};
    use crate::local::io_error;
    use crate::PlatformError;
    use std::cell::UnsafeCell;
    use std::collections::HashMap;
    use std::fs::{File, OpenOptions};
    use std::io;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::Foundation::{
        ERROR_IO_PENDING, ERROR_NOTIFY_ENUM_DIR, INVALID_HANDLE_VALUE, WAIT_TIMEOUT,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        ReadDirectoryChangesW, FILE_ATTRIBUTE_DIRECTORY, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_FLAG_OVERLAPPED, FILE_LIST_DIRECTORY,
        FILE_NOTIFY_CHANGE_ATTRIBUTES, FILE_NOTIFY_CHANGE_CREATION, FILE_NOTIFY_CHANGE_DIR_NAME,
        FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SECURITY,
        FILE_NOTIFY_CHANGE_SIZE, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE,
    };
    use windows_sys::Win32::System::Threading::{CreateEventW, ResetEvent};
    use windows_sys::Win32::System::IO::{
        CancelIoEx, CreateIoCompletionPort, GetOverlappedResult, GetQueuedCompletionStatus,
        OVERLAPPED,
    };

    // 按卷保留 64 KiB 通知缓冲，连续保存长中文文件名时减少丢批。
    const BUFFER_WORDS: usize = 16_384;

    struct DirectoryWatch {
        root: PathBuf,
        file: File,
        completed: OwnedHandle,
        overlapped: Box<UnsafeCell<OVERLAPPED>>,
        buffer: Box<UnsafeCell<[u32; BUFFER_WORDS]>>,
        recursive: bool,
        pending: bool,
    }

    // 句柄与固定地址缓冲区随所有权移交，完成前仅由内核访问该缓冲区。
    unsafe impl Send for DirectoryWatch {}

    impl DirectoryWatch {
        fn arm(&mut self) -> Result<()> {
            debug_assert!(!self.pending);
            if unsafe { ResetEvent(self.completed.as_raw_handle()) } == 0 {
                return Err(io_error(&self.root, io::Error::last_os_error()));
            }
            unsafe {
                self.overlapped.get().write(OVERLAPPED {
                    hEvent: self.completed.as_raw_handle(),
                    ..OVERLAPPED::default()
                });
            }
            let mask = FILE_NOTIFY_CHANGE_FILE_NAME
                | FILE_NOTIFY_CHANGE_DIR_NAME
                | FILE_NOTIFY_CHANGE_ATTRIBUTES
                | FILE_NOTIFY_CHANGE_SIZE
                | FILE_NOTIFY_CHANGE_LAST_WRITE
                | FILE_NOTIFY_CHANGE_CREATION
                | FILE_NOTIFY_CHANGE_SECURITY;
            let started = unsafe {
                ReadDirectoryChangesW(
                    self.file.as_raw_handle(),
                    self.buffer.get().cast(),
                    (BUFFER_WORDS * 4) as u32,
                    i32::from(self.recursive),
                    mask,
                    null_mut(),
                    self.overlapped.get(),
                    None,
                )
            };
            if started == 0 {
                let error = io::Error::last_os_error();
                if error.raw_os_error() != Some(ERROR_IO_PENDING as i32) {
                    return Err(io_error(&self.root, error));
                }
            }
            self.pending = true;
            Ok(())
        }
    }

    impl Drop for DirectoryWatch {
        fn drop(&mut self) {
            if self.pending {
                let mut transferred = 0;
                // CancelIoEx 仅请求取消。内核完成前不得释放重叠 I/O 结构。
                unsafe {
                    CancelIoEx(self.file.as_raw_handle(), self.overlapped.get());
                    GetOverlappedResult(
                        self.file.as_raw_handle(),
                        self.overlapped.get(),
                        &mut transferred,
                        1,
                    );
                }
            }
        }
    }

    pub(super) struct Backend {
        watches: HashMap<usize, DirectoryWatch>,
        port: OwnedHandle,
        next_id: usize,
    }

    impl Backend {
        pub(super) fn new_empty() -> Result<Self> {
            let port = unsafe { CreateIoCompletionPort(INVALID_HANDLE_VALUE, null_mut(), 0, 1) };
            if port.is_null() {
                return Err(io_error(Path::new("IOCP"), io::Error::last_os_error()));
            }
            Ok(Self {
                watches: HashMap::new(),
                port: unsafe { OwnedHandle::from_raw_handle(port) },
                next_id: 1,
            })
        }

        pub(super) fn attach_root(
            &mut self,
            scope: &WatchScope,
            root: &Path,
            identity: FileIdentity,
        ) -> Result<usize> {
            let _guard = guard(root, false)?;
            let file = OpenOptions::new()
                .read(true)
                .access_mode(FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
                .custom_flags(
                    FILE_FLAG_BACKUP_SEMANTICS
                        | FILE_FLAG_OPEN_REPARSE_POINT
                        | FILE_FLAG_OVERLAPPED,
                )
                .open(root)
                .map_err(|error| io_error(root, error))?;
            let info = file_info(&file, root)?;
            let observed = crate::revision::imp::from_info(&file, root, &info)?.identity;
            if info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY == 0 || observed != identity {
                return Err(PlatformError::InvalidPath(format!(
                    "订阅时目录发生变化：{}",
                    root.display()
                )));
            }
            let handle_id = self.next_id;
            self.next_id += 1;
            let associated = unsafe {
                CreateIoCompletionPort(
                    file.as_raw_handle(),
                    self.port.as_raw_handle(),
                    handle_id,
                    0,
                )
            };
            if associated.is_null() {
                return Err(io_error(root, io::Error::last_os_error()));
            }
            let completed = unsafe { CreateEventW(null(), 1, 0, null()) };
            if completed.is_null() {
                return Err(io_error(root, io::Error::last_os_error()));
            }
            let mut watch = DirectoryWatch {
                root: root.to_owned(),
                file,
                completed: unsafe { OwnedHandle::from_raw_handle(completed) },
                overlapped: Box::new(UnsafeCell::new(OVERLAPPED::default())),
                buffer: Box::new(UnsafeCell::new([0; BUFFER_WORDS])),
                recursive: scope.single_file.is_none(),
                pending: false,
            };
            watch.arm()?;
            self.watches.insert(handle_id, watch);
            Ok(handle_id)
        }

        pub(super) fn detach_root(&mut self, handle_id: usize) {
            self.watches.remove(&handle_id);
        }

        pub(super) fn poll(
            &mut self,
            scope: &WatchScope,
            timeout: Duration,
        ) -> Result<BackendPoll> {
            if self.watches.is_empty() {
                if !timeout.is_zero() {
                    std::thread::sleep(timeout);
                }
                return Ok(BackendPoll::Idle);
            }
            let mut transferred = 0;
            let mut key = 0;
            let mut overlapped = null_mut();
            let success = unsafe {
                GetQueuedCompletionStatus(
                    self.port.as_raw_handle(),
                    &mut transferred,
                    &mut key,
                    &mut overlapped,
                    timeout.as_millis() as u32,
                )
            } != 0;
            let error = (!success).then(io::Error::last_os_error);
            if overlapped.is_null() {
                return match error {
                    Some(error) if error.raw_os_error() == Some(WAIT_TIMEOUT as i32) => {
                        Ok(BackendPoll::Idle)
                    }
                    Some(error) => Err(io_error(Path::new("IOCP"), error)),
                    None => Ok(BackendPoll::GlobalLost),
                };
            }
            let Some(watch) = self.watches.get_mut(&key) else {
                // 已卸载离线根的延迟取消完成包：安全忽略，绝不影响其他在线根。
                return Ok(BackendPoll::Idle);
            };
            if watch.overlapped.get() != overlapped {
                return Ok(BackendPoll::Idle);
            }
            watch.pending = false;

            if let Some(error) = error {
                if error.raw_os_error() == Some(ERROR_NOTIFY_ENUM_DIR as i32) {
                    return match watch.arm() {
                        Ok(()) => Ok(BackendPoll::RootRescan {
                            handle_id: key,
                            reason: "目录通知缓冲区溢出，需要对该根校准".into(),
                        }),
                        Err(arm_err) => {
                            self.watches.remove(&key);
                            Ok(BackendPoll::RootFailed {
                                handle_id: key,
                                reason: arm_err.to_string(),
                            })
                        }
                    };
                }
                let reason = io_error(&watch.root, error).to_string();
                self.watches.remove(&key);
                return Ok(BackendPoll::RootFailed {
                    handle_id: key,
                    reason,
                });
            }

            if transferred == 0 || transferred as usize > BUFFER_WORDS * 4 {
                return match watch.arm() {
                    Ok(()) => Ok(BackendPoll::RootRescan {
                        handle_id: key,
                        reason: "目录通知返回空或越界长度，需要对该根校准".into(),
                    }),
                    Err(arm_err) => {
                        self.watches.remove(&key);
                        Ok(BackendPoll::RootFailed {
                            handle_id: key,
                            reason: arm_err.to_string(),
                        })
                    }
                };
            }

            // 完成包到达后，内核已交还缓冲区。
            let bytes = unsafe {
                std::slice::from_raw_parts(watch.buffer.get().cast::<u8>(), transferred as usize)
            };
            // 在解析及权限检查前重新挂起目录监听，缩短同卷连续写入的空窗。
            let owned = bytes.to_vec();
            if let Err(arm_err) = watch.arm() {
                self.watches.remove(&key);
                return Ok(BackendPoll::RootFailed {
                    handle_id: key,
                    reason: arm_err.to_string(),
                });
            }
            match decode(scope, &watch.root, &owned) {
                ChangeBatch::Paths(paths) => Ok(BackendPoll::Paths(paths)),
                ChangeBatch::Lost => Ok(BackendPoll::RootRescan {
                    handle_id: key,
                    reason: "目录变更记录超出单批上限或解析受限，需要对该根校准".into(),
                }),
            }
        }
    }

    fn decode(scope: &WatchScope, root: &Path, mut bytes: &[u8]) -> ChangeBatch {
        let mut changed = BTreeSet::new();
        loop {
            let Some(header) = bytes.get(..12) else {
                return ChangeBatch::Lost;
            };
            let next = u32::from_le_bytes(header[..4].try_into().unwrap()) as usize;
            let length = u32::from_le_bytes(header[8..12].try_into().unwrap()) as usize;
            if length == 0 || !length.is_multiple_of(2) || length > bytes.len() - 12 {
                return ChangeBatch::Lost;
            }
            let utf16: Vec<_> = bytes[12..12 + length]
                .as_chunks::<2>()
                .0
                .iter()
                .copied()
                .map(u16::from_le_bytes)
                .collect();
            let Ok(name) = String::from_utf16(&utf16) else {
                return ChangeBatch::Lost;
            };
            let Ok(path) = normalize_path(&root.join(name)) else {
                return ChangeBatch::Lost;
            };
            if !is_within(&path, root) {
                return ChangeBatch::Lost;
            }
            if scope.accepts(&path) {
                changed.insert(path);
                if changed.len() > CHANGED_PATH_LIMIT {
                    return ChangeBatch::Lost;
                }
            }
            if next == 0 {
                return ChangeBatch::Paths(changed);
            }
            if next < 12 + length || next > bytes.len() || !next.is_multiple_of(4) {
                return ChangeBatch::Lost;
            }
            bytes = &bytes[next..];
        }
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
mod imp {
    use super::*;
    pub(super) struct Backend;
    impl Backend {
        pub(super) fn new_empty() -> Result<Self> {
            Err(crate::PlatformError::InvalidPath(
                "当前平台不支持目录监听".into(),
            ))
        }
        pub(super) fn attach_root(
            &mut self,
            _: &WatchScope,
            _: &Path,
            _: FileIdentity,
        ) -> Result<usize> {
            Err(crate::PlatformError::InvalidPath(
                "当前平台不支持目录监听".into(),
            ))
        }
        pub(super) fn detach_root(&mut self, _: usize) {}
        pub(super) fn poll(&mut self, _: &WatchScope, _: Duration) -> Result<BackendPoll> {
            Ok(BackendPoll::GlobalLost)
        }
    }
}

#[cfg(all(test, any(windows, target_os = "linux")))]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    static WATCHER_FIXTURE_ID: AtomicU64 = AtomicU64::new(0);

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(tag: &str) -> Self {
            let nonce = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "xs-watcher-{tag}-{}-{}-{nonce}",
                std::process::id(),
                WATCHER_FIXTURE_ID.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn wait_for_path(watcher: &mut ScopeWatcher, target: &Path, limit: Duration) -> bool {
        let deadline = Instant::now() + limit;
        while Instant::now() < deadline {
            match watcher.poll_notice(Duration::from_millis(30)).unwrap() {
                WatchNotice::Paths(paths) if paths.iter().any(|p| same_path(p, target)) => {
                    return true;
                }
                WatchNotice::RescanRequired => panic!("单根离线隔离模式下在线根不应触发全局重扫"),
                _ => {}
            }
        }
        false
    }

    #[test]
    fn startup_with_offline_root_keeps_online_root_working_immediately() {
        let fixture = TempDirGuard::new("start-offline");
        let root_a = fixture.0.join("root_a");
        let root_b = fixture.0.join("root_b_missing");
        fs::create_dir_all(&root_a).unwrap();

        let settings = Settings {
            roots: vec![
                Scope::new(root_a.to_str().unwrap()),
                Scope::new(root_b.to_str().unwrap()),
            ],
            content_roots: vec![Scope::new(root_b.to_str().unwrap())],
            content_enabled: true,
            ..Settings::default()
        };

        // 带着 B 离线状态启动 ScopeWatcher::new_with_content 必须成功，不得整体报错！
        let mut watcher = ScopeWatcher::new_with_content(&settings, &[])
            .expect("部分根缺失时必须成功创建单根隔离监听器")
            .with_probe_interval(Duration::from_millis(100));

        let online = watcher.online_roots();
        let offline = watcher.offline_roots();
        // 多根模式的校准信号不能在转成结构化通知时被吞掉。
        watcher.pending_root_events.push_front((
            RootWatchEvent::RootRescanRequired {
                root: root_a.clone(),
                reason: "合成溢出".into(),
            },
            123,
        ));
        assert_eq!(
            watcher.pop_root_notice_timed(),
            Some((
                WatchNotice::RootRescanRequired {
                    root: root_a.clone()
                },
                123
            ))
        );
        assert!(
            online.iter().any(|p| same_path(p, &root_a)),
            "online={online:?}"
        );
        assert!(
            offline.iter().any(|p| same_path(p, &root_b)),
            "offline={offline:?}"
        );

        let statuses = watcher.root_statuses();
        let st_a = statuses
            .iter()
            .find(|s| same_path(&s.path, &root_a))
            .unwrap();
        let st_b = statuses
            .iter()
            .find(|s| same_path(&s.path, &root_b))
            .unwrap();
        assert!(st_a.online && st_a.last_online_unix.is_some() && st_a.last_error.is_none());
        assert!(!st_b.online && st_b.last_online_unix.is_none() && st_b.last_error.is_some());

        // 初始事件必须包含 RootOffline(B)。
        let first = watcher.poll_notice(Duration::from_millis(50)).unwrap();
        assert!(
            matches!(first, WatchNotice::RootOffline { ref root, .. } if same_path(root, &root_b)),
            "expected initial RootOffline(B), got {first:?}"
        );

        // 在在线根 A 新增文件，1 秒内必须收到 WatchNotice::Paths。
        let doc_a = root_a.join("live_a.txt");
        fs::write(&doc_a, b"hello online root").unwrap();
        assert!(
            wait_for_path(&mut watcher, &doc_a, Duration::from_secs(1)),
            "在线根 A 新增文件未在 1 秒内收到 Paths 事件"
        );
    }

    #[test]
    fn runtime_root_rename_isolates_offline_root_and_auto_recovers_without_restart() {
        let fixture = TempDirGuard::new("runtime-offline");
        let root_a = fixture.0.join("root_a");
        let root_b = fixture.0.join("root_b");
        let root_b_moved = fixture.0.join("root_b_offline");
        fs::create_dir_all(&root_a).unwrap();
        fs::create_dir_all(&root_b).unwrap();

        let settings = Settings {
            roots: vec![Scope::new(root_a.to_str().unwrap())],
            content_roots: vec![Scope::new(root_b.to_str().unwrap())],
            content_enabled: true,
            ..Settings::default()
        };

        let mut watcher = ScopeWatcher::new_with_content(&settings, &[])
            .unwrap()
            .with_probe_interval(Duration::from_millis(80));
        assert_eq!(watcher.online_roots().len(), 2);
        assert!(watcher.offline_roots().is_empty());

        // 1. 运行期间将 B 改名模拟离线：必须自动产生 RootOffline(B)。
        fs::rename(&root_b, &root_b_moved).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut saw_offline = false;
        while Instant::now() < deadline {
            if let WatchNotice::RootOffline { root, .. } =
                watcher.poll_notice(Duration::from_millis(30)).unwrap()
            {
                if same_path(&root, &root_b) {
                    saw_offline = true;
                    break;
                }
            }
        }
        assert!(saw_offline, "将 B 改名离线后必须收到 RootOffline(B)");
        assert!(watcher
            .offline_roots()
            .iter()
            .any(|p| same_path(p, &root_b)));
        assert!(watcher.online_roots().iter().any(|p| same_path(p, &root_a)));

        // 2. B 离线期间，A 新增、修改、删除文件均须立即收到事件！
        let file_a = root_a.join("work.txt");
        fs::write(&file_a, b"v1").unwrap();
        assert!(wait_for_path(&mut watcher, &file_a, Duration::from_secs(1)));
        fs::write(&file_a, b"v2-updated").unwrap();
        assert!(wait_for_path(&mut watcher, &file_a, Duration::from_secs(1)));
        fs::remove_file(&file_a).unwrap();
        assert!(wait_for_path(&mut watcher, &file_a, Duration::from_secs(1)));

        // 3. 将 B 改回原名：无需重启监听器，自动产生 RootOnline(B, identity_changed=false) 并恢复监听！
        fs::rename(&root_b_moved, &root_b).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut recovered_identity_changed = None;
        while Instant::now() < deadline {
            if let WatchNotice::RootOnline {
                root,
                identity_changed,
            } = watcher.poll_notice(Duration::from_millis(30)).unwrap()
            {
                if same_path(&root, &root_b) {
                    recovered_identity_changed = Some(identity_changed);
                    break;
                }
            }
        }
        assert_eq!(
            recovered_identity_changed,
            Some(false),
            "原目录改回原名后必须自动产生 RootOnline(B) 且 identity_changed=false"
        );
        assert!(watcher.offline_roots().is_empty());
        assert_eq!(watcher.online_roots().len(), 2);

        // 4. 恢复后的 B 无需重启即可立刻收到新文件事件。
        let file_b = root_b.join("after_recover.txt");
        fs::write(&file_b, b"back online").unwrap();
        assert!(
            wait_for_path(&mut watcher, &file_b, Duration::from_secs(1)),
            "恢复后的 B 根无需重启监听器即可收到变更事件"
        );

        // 5. 若将 B 改名并在同路径重建新目录（模拟同盘符换新介质），必须报告 identity_changed = true、
        //    保留旧基线不被静默覆盖、暂停自动监听新目录，且 A 持续在线。
        let old_b_identity = watcher
            .root_identity(&root_b)
            .expect("在线根 B 必须已记录身份基线");
        let root_b_old2 = fixture.0.join("root_b_old2");
        fs::rename(&root_b, &root_b_old2).unwrap();
        fs::create_dir(&root_b).unwrap();
        let new_b_identity = FileRevision::at_path(&root_b).unwrap().identity;
        assert_ne!(old_b_identity, new_b_identity);

        let deadline = Instant::now() + Duration::from_secs(2);
        let mut saw_identity_changed = false;
        while Instant::now() < deadline {
            if let WatchNotice::RootOnline {
                root,
                identity_changed,
            } = watcher.poll_notice(Duration::from_millis(30)).unwrap()
            {
                if same_path(&root, &root_b) && identity_changed {
                    saw_identity_changed = true;
                    break;
                }
            }
        }
        assert!(
            saw_identity_changed,
            "多根模式下同路径替换为新目录必须报告 RootOnline(identity_changed=true)"
        );
        assert_eq!(
            watcher.root_identity(&root_b),
            Some(old_b_identity),
            "检测到身份变化时绝不得静默覆盖旧基线"
        );
        assert!(
            watcher
                .pending_identity_roots()
                .iter()
                .any(|p| same_path(p, &root_b)),
            "未确认的新目录必须处于待确认集合中"
        );
        let st_b = watcher
            .root_statuses()
            .into_iter()
            .find(|s| same_path(&s.path, &root_b))
            .unwrap();
        assert!(!st_b.online && st_b.identity_changed);

        // 未确认前写入替代目录不得自动上报变更事件，但在线根 A 持续正常。
        let unconfirmed_b = root_b.join("unconfirmed.txt");
        fs::write(&unconfirmed_b, b"blocked until confirmed").unwrap();
        assert!(
            !wait_for_path(&mut watcher, &unconfirmed_b, Duration::from_millis(250)),
            "未确认的替代目录不得静默自动监听"
        );
        let file_a_after = root_a.join("still_alive.txt");
        fs::write(&file_a_after, b"ok").unwrap();
        assert!(wait_for_path(
            &mut watcher,
            &file_a_after,
            Duration::from_secs(1)
        ));

        // 6. 显式调用 confirm_root_identity 后更新基线并恢复新目录实时监听。
        let confirmed_id = watcher.confirm_root_identity(&root_b).unwrap();
        assert_eq!(confirmed_id, new_b_identity);
        assert_eq!(watcher.root_identity(&root_b), Some(new_b_identity));
        assert!(watcher.pending_identity_roots().is_empty());
        assert!(watcher.online_roots().iter().any(|p| same_path(p, &root_b)));

        let confirmed_file = root_b.join("after_confirm.txt");
        fs::write(&confirmed_file, b"now authorized").unwrap();
        assert!(
            wait_for_path(&mut watcher, &confirmed_file, Duration::from_secs(1)),
            "显式确认新身份后必须立即恢复新目录监听"
        );
    }

    #[test]
    fn identity_change_preserves_baseline_across_restart_and_recovers_when_original_returns() {
        let fixture = TempDirGuard::new("restart-identity");
        let root_a = fixture.0.join("root_a");
        let root_b = fixture.0.join("root_b");
        let root_b_original = fixture.0.join("root_b_original");
        let root_b_substitute = fixture.0.join("root_b_substitute");
        fs::create_dir_all(&root_a).unwrap();
        fs::create_dir_all(&root_b).unwrap();

        let orig_a_id = FileRevision::at_path(&root_a).unwrap().identity;
        let orig_b_id = FileRevision::at_path(&root_b).unwrap().identity;

        let mut settings = Settings {
            roots: vec![
                Scope::new(root_a.to_str().unwrap()),
                Scope::new(root_b.to_str().unwrap()),
            ],
            ..Settings::default()
        };
        settings.set_root_identity(&root_a, orig_a_id).unwrap();
        settings.set_root_identity(&root_b, orig_b_id).unwrap();

        // 模拟停机期间同路径替换为新目录（换新介质）
        fs::rename(&root_b, &root_b_original).unwrap();
        fs::create_dir(&root_b).unwrap();

        let mut watcher = ScopeWatcher::new(&settings, &[])
            .unwrap()
            .with_probe_interval(Duration::from_millis(80));

        // 启动时即识别停机期间的身份变化，保持旧基线并拦截自动挂载
        assert!(watcher.online_roots().iter().any(|p| same_path(p, &root_a)));
        assert!(watcher
            .offline_roots()
            .iter()
            .any(|p| same_path(p, &root_b)));
        assert!(watcher
            .pending_identity_roots()
            .iter()
            .any(|p| same_path(p, &root_b)));
        assert_eq!(watcher.root_identity(&root_b), Some(orig_b_id));

        let first = watcher.poll_notice(Duration::from_millis(50)).unwrap();
        assert!(
            matches!(
                first,
                WatchNotice::RootOnline {
                    ref root,
                    identity_changed: true
                } if same_path(root, &root_b)
            ),
            "停机期间换盘启动后必须立即上报 identity_changed=true，实际={first:?}"
        );

        // 用户未确认替代盘，而是移走替代目录并插回原目录：因旧基线未被覆盖，自动无缝恢复！
        fs::rename(&root_b, &root_b_substitute).unwrap();
        fs::rename(&root_b_original, &root_b).unwrap();

        let deadline = Instant::now() + Duration::from_secs(2);
        let mut recovered_original = false;
        while Instant::now() < deadline {
            if let WatchNotice::RootOnline {
                root,
                identity_changed: false,
            } = watcher.poll_notice(Duration::from_millis(30)).unwrap()
            {
                if same_path(&root, &root_b) {
                    recovered_original = true;
                    break;
                }
            }
        }
        assert!(
            recovered_original,
            "旧基线未被静默覆盖时，原目录回归必须自动无缝恢复（identity_changed=false）"
        );
        assert!(watcher.pending_identity_roots().is_empty());
        assert!(watcher.online_roots().iter().any(|p| same_path(p, &root_b)));

        let live_file = root_b.join("original_back.txt");
        fs::write(&live_file, b"restored").unwrap();
        assert!(wait_for_path(
            &mut watcher,
            &live_file,
            Duration::from_secs(1)
        ));
    }

    #[test]
    fn startup_offline_root_without_baseline_comes_online_without_identity_conflict() {
        let fixture = TempDirGuard::new("offline-no-baseline");
        let root_a = fixture.0.join("root_a");
        let root_b = fixture.0.join("root_b_later");
        fs::create_dir_all(&root_a).unwrap();

        // root_b 启动时离线且 settings.root_identities 中尚无该根基线（last_identity == None）。
        let settings = Settings {
            roots: vec![
                Scope::new(root_a.to_str().unwrap()),
                Scope::new(root_b.to_str().unwrap()),
            ],
            ..Settings::default()
        };
        let mut watcher = ScopeWatcher::new(&settings, &[])
            .unwrap()
            .with_probe_interval(Duration::from_millis(80));

        assert_eq!(watcher.root_identity(&root_b), None);
        let initial = watcher.poll_notice(Duration::from_millis(50)).unwrap();
        assert!(matches!(
            initial,
            WatchNotice::RootOffline { ref root, .. } if same_path(root, &root_b)
        ));

        // 首次上线必须自动挂载、建立初始基线，且绝不误判为 identity_changed = true。
        fs::create_dir_all(&root_b).unwrap();
        let expected_b_id = FileRevision::at_path(&root_b).unwrap().identity;

        let deadline = Instant::now() + Duration::from_secs(2);
        let mut first_online = None;
        while Instant::now() < deadline {
            if let WatchNotice::RootOnline {
                root,
                identity_changed,
            } = watcher.poll_notice(Duration::from_millis(30)).unwrap()
            {
                if same_path(&root, &root_b) {
                    first_online = Some(identity_changed);
                    break;
                }
            }
        }
        assert_eq!(
            first_online,
            Some(false),
            "无历史基线的启动离线根首次上线不应误判为 identity_changed=true"
        );
        assert_eq!(watcher.root_identity(&root_b), Some(expected_b_id));
        assert!(watcher.pending_identity_roots().is_empty());
        assert!(watcher.online_roots().iter().any(|p| same_path(p, &root_b)));

        let first_doc = root_b.join("first_online.txt");
        fs::write(&first_doc, b"ok").unwrap();
        assert!(wait_for_path(
            &mut watcher,
            &first_doc,
            Duration::from_secs(1)
        ));

        // 已建立基线后若同路径被替换为新目录，此时才应触发 identity_changed = true。
        let root_b_old = fixture.0.join("root_b_old");
        fs::rename(&root_b, &root_b_old).unwrap();
        fs::create_dir(&root_b).unwrap();

        let deadline = Instant::now() + Duration::from_secs(2);
        let mut conflict_reported = false;
        while Instant::now() < deadline {
            if let WatchNotice::RootOnline {
                root,
                identity_changed: true,
            } = watcher.poll_notice(Duration::from_millis(30)).unwrap()
            {
                if same_path(&root, &root_b) {
                    conflict_reported = true;
                    break;
                }
            }
        }
        assert!(
            conflict_reported,
            "已建立基线后同路径替换为新目录必须触发 identity_changed=true"
        );
        assert_eq!(watcher.root_identity(&root_b), Some(expected_b_id));
    }

    #[test]
    fn monotonic_ms_and_poll_notice_timed_report_capture_timestamps() {
        let fixture = TempDirGuard::new("timed-notice");
        let root = fixture.0.join("root");
        fs::create_dir_all(&root).unwrap();
        let settings = Settings {
            roots: vec![Scope::new(root.to_str().unwrap())],
            ..Settings::default()
        };
        let mut watcher = ScopeWatcher::new(&settings, &[])
            .unwrap()
            .with_probe_interval(Duration::from_millis(100));

        let t0 = monotonic_ms();
        let doc = root.join("timed.txt");
        fs::write(&doc, b"hello").unwrap();

        let deadline = Instant::now() + Duration::from_secs(2);
        let mut captured = None;
        while Instant::now() < deadline {
            let (notice, ts) = watcher
                .poll_notice_timed(Duration::from_millis(30))
                .unwrap();
            if let WatchNotice::Paths(paths) = notice {
                if paths.iter().any(|p| same_path(p, &doc)) {
                    captured = Some(ts);
                    break;
                }
            }
        }
        let t1 = monotonic_ms();
        let captured = captured.expect("应通过 poll_notice_timed 收到文件变更通知");
        assert!(
            t0 <= captured && captured <= t1,
            "t0={t0}, captured={captured}, t1={t1}"
        );
        assert_eq!(watcher.last_captured_at_ms(), Some(captured));
    }
}
