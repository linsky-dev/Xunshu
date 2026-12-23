//! 专业正文工作台与政务公文交互中心。
//!
//! 架构约束：
//! - 正文检索通过独立 CLI 查询进程（`xunshu content-serve`）访问只读 SQLite WAL 快照；
//! - 正文抽取由受限子进程（`xs-content-worker`）完成，默认启用单文件容错隔离（`rebuild_resilient`）
//!   与电池省电退让（`respect_battery: true`），坏文件自动写入死信表（`dead_letters`）；
//! - 集成政务公文多维分面、政策证据摘录篮、相似版本家族（SimHash）与段落级红绿 Diff、
//!   涉密红线自查清单及零字节安全擦除（Shred）。

use anyhow::{ensure, Context as _, Result};
use eframe::egui::{self, Color32, FontId, RichText, Stroke, TextFormat};
use serde_json::{json, Value};
use std::{
    collections::HashSet,
    io::{BufRead, BufReader, Read},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, SyncSender, TryRecvError},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};
use xs_content::{
    BuildOptions, BuildReport, ContainerScope, ContentHit, DeadLetter, DiffOp, GovFacets, GovMeta,
    Location, MatchScope, PreviewExcerpt, SearchMode, SearchResponse, SensitiveRecord,
    SensitivityLevel, SimilarVersion, WorkerOptions,
};
use xs_platform::{ContentScopeMode, FileRevision, Scope, Settings};

use crate::{
    desktop,
    omnibox_tools::{CitationClip, ClipFreshness, EvidenceBasket},
    ACCENT, BACKGROUND, BORDER, ERROR, HIGHLIGHT_BG, HIGHLIGHT_INK, INK, MUTED, SOFT,
};

const PAGE_SIZE: usize = 30;
const MAX_REPLY_BYTES: usize = 8 * 1024 * 1024;
/// 正文工作台后台健康校验间隔（仅窗口可见且未最小化时生效，避免每 3 秒反复打开 SQLite 跑 quick_check）。
const CONTENT_HEALTH_VALIDATION_INTERVAL: Duration = Duration::from_secs(30);
/// 宽查询判定阈值：命中文档数达到此阈值时，禁止后台新代次自动循环重查全量。
pub(crate) const BROAD_QUERY_RESULT_THRESHOLD: usize = 1000;
/// 政策证据摘录篮文件新鲜度缓存有效期（避免 UI 每帧执行最多 100 次同步磁盘 stat）。
const BASKET_FRESHNESS_CACHE_TTL: Duration = Duration::from_secs(5);
/// 正文工作台矮屏逻辑高度阈值（低于此值时默认折叠公文分面筛选条，保证底部命中预览始终可见）。
const SHORT_WORKBENCH_HEIGHT: f32 = 580.0;

/// 涉密警示背景与文字配色。
const WARN_BG: Color32 = Color32::from_rgb(255, 241, 241);
const WARN_BORDER: Color32 = Color32::from_rgb(228, 160, 160);
const URGENCY_BG: Color32 = Color32::from_rgb(255, 245, 232);
const URGENCY_INK: Color32 = Color32::from_rgb(184, 92, 0);
const DIFF_DEL_BG: Color32 = Color32::from_rgb(255, 235, 236);
const DIFF_DEL_INK: Color32 = Color32::from_rgb(164, 38, 44);
const DIFF_INS_BG: Color32 = Color32::from_rgb(230, 248, 236);
const DIFF_INS_INK: Color32 = Color32::from_rgb(16, 118, 62);

fn sibling(name: &str) -> Result<PathBuf> {
    let path =
        xs_runtime::application_exe()?.with_file_name(format!("{name}{}", std::env::consts::EXE_SUFFIX));
    xs_platform::validate_local_path(&path, false).context("正文组件未找到，请修复安装")?;
    Ok(path)
}

enum Reply {
    Ready,
    Search(u64, Result<Box<SearchResponse>, String>),
    Failed(String),
}

struct Client {
    child: Option<Child>,
    commands: SyncSender<Value>,
    replies: Receiver<Reply>,
    ready: bool,
}

impl Client {
    fn spawn(profile: &Path, ctx: &egui::Context) -> Result<Self> {
        let mut command = Command::new(sibling("xunshu")?);
        command
            .arg("--data-dir")
            .arg(profile)
            .arg("content-serve")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
        }
        let mut child = command.spawn().context("无法启动正文查询进程")?;
        let mut writer = child.stdin.take().context("正文控制管道未建立")?;
        let reader = child.stdout.take().context("正文结果管道未建立")?;
        let (commands, command_rx) = mpsc::sync_channel(8);
        let (replies_tx, replies) = mpsc::sync_channel(8);
        commands.try_send(json!({"id":1,"method":"status"}))?;
        thread::spawn(move || {
            while let Ok(command) = command_rx.recv() {
                if desktop::send(&mut writer, &command).is_err() {
                    break;
                }
            }
        });
        let ctx = ctx.clone();
        let profile = profile.to_path_buf();
        thread::spawn(move || {
            let mut reader = BufReader::new(reader);
            while let Ok(Some(value)) = read_reply(&mut reader) {
                let id = value.get("id").and_then(Value::as_u64).unwrap_or(0);
                let ok = value.get("ok") == Some(&Value::Bool(true));
                let reply = match id {
                    0 => continue,
                    1 if ok
                        && value.pointer("/result/protocol").and_then(Value::as_u64) == Some(1) =>
                    {
                        Reply::Ready
                    }
                    1 => Reply::Failed("正文查询组件版本不兼容，请修复安装".into()),
                    _ if !ok => Reply::Search(
                        id,
                        Err(value
                            .get("error")
                            .and_then(Value::as_str)
                            .unwrap_or("正文查询失败")
                            .to_owned()),
                    ),
                    _ => Reply::Search(
                        id,
                        (|| -> Result<Box<SearchResponse>> {
                            let response: SearchResponse = serde_json::from_value(
                                value.get("result").cloned().unwrap_or(Value::Null),
                            )?;
                            xs_content::validate_response(&profile, &response)?;
                            Ok(Box::new(response))
                        })()
                        .map_err(|error| format!("{error:#}")),
                    ),
                };
                if replies_tx.send(reply).is_err() {
                    return;
                }
                ctx.request_repaint();
            }
            let _ = replies_tx.send(Reply::Failed("正文查询进程已断开，可重新搜索".into()));
            ctx.request_repaint();
        });
        Ok(Self {
            child: Some(child),
            commands,
            replies,
            ready: false,
        })
    }

    fn send(&self, command: Value) -> Result<()> {
        self.commands
            .try_send(command)
            .context("正文查询进程暂不可用")
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            // 切换工作台或撤销授权时立即释放界面连接，进程回收无需阻塞窗口线程。
            thread::spawn(move || {
                let _ = child.kill();
                let _ = child.wait();
            });
        }
    }
}

struct InlinePendingRequest {
    id: u64,
    query: String,
    limit: usize,
    path_prefixes: Option<Vec<String>>,
    ext_filter: Option<Vec<String>>,
    file_filter: Option<String>,
    match_scope: MatchScope,
    container_scope: ContainerScope,
}

/// 容器二次筛选短标签（供主界面与正文工作台统一展示）。
pub(crate) fn container_scope_label(scope: ContainerScope) -> &'static str {
    match scope {
        ContainerScope::All => "全部",
        ContainerScope::FilesOnly => "文件夹内",
        ContainerScope::ArchivesOnly => "压缩包内",
    }
}

/// 补扫期间仅延后结果较多的查询。姓名等小结果集随已合并的发布通知重新查找。
fn defer_large_result(total: usize, bulk_sync: bool) -> bool {
    total >= BROAD_QUERY_RESULT_THRESHOLD || (bulk_sync && total >= 50)
}
pub(crate) fn should_defer_passive_inline_refresh(
    preserve_existing: bool,
    allow_defer_passive: bool,
    same_key: bool,
    completed: bool,
    total: usize,
    has_error: bool,
    bulk_sync: bool,
) -> bool {
    preserve_existing
        && allow_defer_passive
        && same_key
        && completed
        && !has_error
        && defer_large_result(total, bulk_sync)
}

/// 构造发送给 `xunshu content-serve` 的 JSON 查询请求。
///
/// 重要语义：`Some(&[])` 表示合法但为空的过滤集合，必须原样写入 `[]` 让底层严格返回 0 命中，绝不可省略！
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_inline_search_request(
    id: u64,
    query: &str,
    limit: usize,
    path_prefixes: Option<&[String]>,
    ext_filter: Option<&[String]>,
    file_filter: Option<&str>,
    match_scope: MatchScope,
    container_scope: ContainerScope,
) -> Value {
    let mut options = serde_json::Map::new();
    options.insert("offset".into(), json!(0));
    options.insert("limit".into(), json!(limit));
    options.insert("exclude_sensitive".into(), json!(false));
    options.insert("match_scope".into(), json!(match_scope));
    options.insert("container_scope".into(), json!(container_scope));
    if let Some(prefixes) = path_prefixes {
        options.insert("path_prefixes".into(), json!(prefixes));
    }
    if let Some(exts) = ext_filter {
        options.insert("ext_filter".into(), json!(exts));
    }
    if let Some(ff) = file_filter.map(str::trim).filter(|s| !s.is_empty()) {
        options.insert("file_filter".into(), json!(ff));
    }
    json!({
        "id": id,
        "method": "search",
        "query": query,
        "mode": SearchMode::Lexical,
        "options": Value::Object(options)
    })
}

/// 面向快捷搜索（`--quick`）与主搜索框的轻量级常驻异步正文融合查询器。
/// 复用独立只读 `xunshu content-serve` 进程，自动防抖、取消过期请求、支持发布代次驱动失效重查与真实耗时统计。
#[derive(Default)]
pub(crate) struct InlineContentSearch {
    client: Option<Client>,
    pub(crate) hits: Vec<ContentHit>,
    pub(crate) total: usize,
    /// 当前页因文件修订变更或已移除而省略的失效结果数。
    pub(crate) omitted_stale: usize,
    /// 在批量补扫或宽查询（`total >= 1000`）静止期间收到新索引代次时置位，提示用户点击刷新，避免后台循环全扫。
    pub(crate) stale_updates_available: bool,
    pub(crate) loading: bool,
    pub(crate) query: String,
    pub(crate) limit: usize,
    pub(crate) path_prefixes: Option<Vec<String>>,
    pub(crate) ext_filter: Option<Vec<String>>,
    pub(crate) file_filter: Option<String>,
    pub(crate) match_scope: MatchScope,
    pub(crate) container_scope: ContainerScope,
    pub(crate) scope_state: Option<String>,
    pub(crate) online_roots: Vec<String>,
    pub(crate) offline_roots: Vec<String>,
    pub(crate) error: Option<String>,
    pub(crate) started_at: Option<Instant>,
    pub(crate) elapsed_ms: Option<f64>,
    pub(crate) last_generation: u64,
    pub(crate) published_generation: u64,
    cache_valid: bool,
    completed: bool,
    due: Option<Instant>,
    id: u64,
    active: Option<u64>,
    pending: Option<InlinePendingRequest>,
}

impl InlineContentSearch {
    /// 清空当前融合正文命中与待发请求，保留常驻连接以维持下次毫秒级响应。
    pub(crate) fn clear(&mut self) {
        self.due = None;
        self.pending = None;
        if let Some(active) = self.active.take() {
            if let Some(client) = &self.client {
                let _ = client.send(json!({"id":0,"method":"cancel","request_id":active}));
            }
        }
        self.id = self.id.wrapping_add(1).max(2);
        self.hits.clear();
        self.total = 0;
        self.omitted_stale = 0;
        self.stale_updates_available = false;
        self.loading = false;
        self.query.clear();
        self.path_prefixes = None;
        self.ext_filter = None;
        self.file_filter = None;
        self.container_scope = ContainerScope::All;
        self.scope_state = None;
        self.online_roots.clear();
        self.offline_roots.clear();
        self.error = None;
        self.started_at = None;
        self.elapsed_ms = None;
        self.cache_valid = false;
        self.completed = false;
    }

    /// 彻底释放底层 `content-serve` 子进程（范围变化、撤销目录或卸载时调用）。
    pub(crate) fn release(&mut self) {
        self.clear();
        self.client = None;
        self.last_generation = 0;
    }

    /// 正文新代次发布时调用：强制使当前相同查询缓存失效，保留常驻 `content-serve` 连接免重启进程。
    pub(crate) fn invalidate_for_publication(&mut self, new_generation: u64) {
        self.published_generation = new_generation;
        self.cache_valid = false;
    }

    /// 本次查询是否已收到明确的正文回包（未返回前绝不展示“正文 0”）。
    pub(crate) fn has_completed(&self) -> bool {
        self.completed && !self.is_busy()
    }

    /// 用户手动点击「索引有更新 · 点击刷新」或批量补扫结束时立即强制重查一次（保留当前结果不闪烁）。
    pub(crate) fn refresh_now(&mut self) {
        if self.query.trim().is_empty() {
            return;
        }
        self.cache_valid = false;
        self.stale_updates_available = false;
        self.schedule_with_options(
            self.query.clone(),
            self.limit.max(1),
            self.path_prefixes.clone(),
            self.ext_filter.clone(),
            self.file_filter.clone(),
            self.match_scope,
            self.container_scope,
            Duration::ZERO,
            true,
            false,
            false,
        );
    }

    /// 调度一次防抖或立即执行的正文并行查询，缓存键包含目录前缀、扩展名、文件属性筛选、匹配作用域、容器范围与发布代次。
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn schedule(
        &mut self,
        query: String,
        limit: usize,
        path_prefixes: Option<Vec<String>>,
        ext_filter: Option<Vec<String>>,
        file_filter: Option<String>,
        match_scope: MatchScope,
        container_scope: ContainerScope,
        immediate: bool,
    ) {
        self.schedule_with_options(
            query,
            limit,
            path_prefixes,
            ext_filter,
            file_filter,
            match_scope,
            container_scope,
            if immediate {
                Duration::ZERO
            } else {
                Duration::from_millis(70)
            },
            false,
            false,
            false,
        );
    }

    /// 带防抖时长、静默刷新保留选项与批量补扫延后控制的调度入口：
    /// - `preserve_existing = true` 时保留列表与选中项不闪烁；
    /// - `allow_defer_passive = true` 且处于 `bulk_sync` 或宽查询（`total >= 1000`）静止态时，
    ///   不自动循环重查全量，改为置位 `stale_updates_available = true` 提示点击刷新。
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn schedule_with_options(
        &mut self,
        query: String,
        limit: usize,
        path_prefixes: Option<Vec<String>>,
        ext_filter: Option<Vec<String>>,
        file_filter: Option<String>,
        match_scope: MatchScope,
        container_scope: ContainerScope,
        debounce: Duration,
        preserve_existing: bool,
        bulk_sync: bool,
        allow_defer_passive: bool,
    ) {
        let trimmed = query.trim().to_owned();
        let norm_file_filter = file_filter
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        if trimmed.is_empty() {
            self.clear();
            return;
        }
        // 空集合 `Some(vec![])` 绝不退化为不限制，直接短路返回 0 结果
        if path_prefixes.as_ref().is_some_and(Vec::is_empty)
            || ext_filter.as_ref().is_some_and(Vec::is_empty)
        {
            self.clear();
            self.query = trimmed;
            self.limit = limit;
            self.path_prefixes = path_prefixes;
            self.ext_filter = ext_filter;
            self.file_filter = norm_file_filter;
            self.match_scope = match_scope;
            self.container_scope = container_scope;
            self.elapsed_ms = Some(0.0);
            self.completed = true;
            self.cache_valid = true;
            return;
        }
        let same_key = self.query == trimmed
            && self.limit == limit
            && self.path_prefixes == path_prefixes
            && self.ext_filter == ext_filter
            && self.file_filter == norm_file_filter
            && self.match_scope == match_scope
            && self.container_scope == container_scope;
        // 静默名称换代与正文发布可能同时到达。同一个正文请求先完成，
        // 主窗口保留的合并刷新会在收到回包后决定是否有必要再查。
        if preserve_existing && same_key && self.is_busy() {
            return;
        }
        if same_key
            && self.cache_valid
            && (self.published_generation == 0 || self.last_generation == self.published_generation)
            && (self.loading || self.completed || self.due.is_some())
        {
            return;
        }
        // 静止宽查询或批量补扫中的较大结果集收到后台新代次：
        // 彻底禁止定时循环自动全扫，仅置位提示标签等待用户点击刷新、改变条件或补扫结束。
        if should_defer_passive_inline_refresh(
            preserve_existing,
            allow_defer_passive,
            same_key,
            self.completed,
            self.total,
            self.error.is_some(),
            bulk_sync,
        ) {
            self.stale_updates_available = true;
            self.cache_valid = false;
            return;
        }
        self.stale_updates_available = false;
        // 输入一变立即淘汰旧回包，防抖期间也不能把上一次结果装回列表。
        // 正在运行的请求保留到回包或断连，仍保持同一连接内只有一个活动请求。
        self.id = self.id.wrapping_add(1).max(2);
        self.pending = None;
        if let (Some(client), Some(active)) = (&self.client, self.active) {
            let _ = client.send(json!({"id":0,"method":"cancel","request_id":active}));
        }
        self.query = trimmed;
        self.limit = limit;
        self.path_prefixes = path_prefixes;
        self.ext_filter = ext_filter;
        self.file_filter = norm_file_filter;
        self.match_scope = match_scope;
        self.container_scope = container_scope;
        self.error = None;
        self.loading = true;
        self.cache_valid = true;
        if !preserve_existing {
            self.hits.clear();
            self.total = 0;
            self.omitted_stale = 0;
            self.scope_state = None;
            self.online_roots.clear();
            self.offline_roots.clear();
            self.completed = false;
            self.elapsed_ms = None;
        }
        self.started_at = Some(Instant::now());
        self.due = Some(Instant::now() + debounce);
    }

    /// 每帧轮询：到点发送查询、消费 `content-serve` 回包。若本帧收到新的正文命中，返回 `true`。
    pub(crate) fn poll(&mut self, profile: &Path, ctx: &egui::Context) -> bool {
        let mut updated = false;
        if let Some(due) = self.due {
            if Instant::now() >= due {
                self.due = None;
                let query = self.query.clone();
                let limit = self.limit.max(1);
                if !query.is_empty() {
                    if self.client.is_none() {
                        match Client::spawn(profile, ctx) {
                            Ok(client) => self.client = Some(client),
                            Err(err) => {
                                self.loading = false;
                                self.completed = true;
                                self.error = Some(format!("{err:#}"));
                            }
                        }
                    }
                    if self.client.is_some() {
                        self.started_at = Some(Instant::now());
                        self.pending = Some(InlinePendingRequest {
                            id: self.id,
                            query,
                            limit,
                            path_prefixes: self.path_prefixes.clone(),
                            ext_filter: self.ext_filter.clone(),
                            file_filter: self.file_filter.clone(),
                            match_scope: self.match_scope,
                            container_scope: self.container_scope,
                        });
                    }
                }
            }
        }

        let mut failed = None;
        if let Some(client) = &mut self.client {
            for reply in client.replies.try_iter() {
                match reply {
                    Reply::Ready => client.ready = true,
                    Reply::Failed(err) => failed = Some(err),
                    Reply::Search(id, result) if self.active == Some(id) => {
                        self.active = None;
                        if id == self.id {
                            self.loading = false;
                            self.completed = true;
                            self.elapsed_ms =
                                self.started_at.map(|t| t.elapsed().as_secs_f64() * 1000.0);
                            match result {
                                Ok(response) => {
                                    self.last_generation = response.generation;
                                    self.published_generation =
                                        self.published_generation.max(response.generation);
                                    self.cache_valid =
                                        self.last_generation == self.published_generation;
                                    self.stale_updates_available =
                                        self.last_generation < self.published_generation;
                                    self.total = response.indexed_total;
                                    self.omitted_stale = response.omitted_stale;
                                    self.hits = response.hits;
                                    self.scope_state = response.scope_state;
                                    self.online_roots = response.online_roots;
                                    self.offline_roots = response.offline_roots;
                                    self.error = None;
                                    updated = true;
                                }
                                Err(err) => {
                                    self.hits.clear();
                                    self.total = 0;
                                    self.omitted_stale = 0;
                                    self.scope_state = None;
                                    self.online_roots.clear();
                                    self.offline_roots.clear();
                                    self.error = Some(err);
                                    updated = true;
                                }
                            }
                        }
                    }
                    Reply::Search(..) => {}
                }
            }
        }

        if failed.is_none() {
            if let Some(client) = &self.client {
                if client.ready && self.active.is_none() {
                    if let Some(req) = self.pending.take() {
                        self.started_at = Some(Instant::now());
                        let payload = build_inline_search_request(
                            req.id,
                            &req.query,
                            req.limit,
                            req.path_prefixes.as_deref(),
                            req.ext_filter.as_deref(),
                            req.file_filter.as_deref(),
                            req.match_scope,
                            req.container_scope,
                        );
                        match client.send(payload) {
                            Ok(()) => self.active = Some(req.id),
                            Err(err) => failed = Some(format!("{err:#}")),
                        }
                    }
                }
            }
        }

        if let Some(err) = failed {
            self.client = None;
            self.active = None;
            self.pending = None;
            self.loading = false;
            self.completed = true;
            self.error = Some(err);
        }

        if self.due.is_some() || self.loading || self.pending.is_some() || self.active.is_some() {
            // IPC 收到回包或断连都会主动唤醒 GUI，仅防抖需要精确唤醒时间。
            let delay = self.due.map_or(Duration::from_millis(250), |d| {
                d.saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(250))
            });
            ctx.request_repaint_after(delay);
        }
        updated
    }

    pub(crate) fn is_busy(&self) -> bool {
        self.due.is_some() || self.loading || self.pending.is_some() || self.active.is_some()
    }
}

fn read_reply(reader: &mut impl BufRead) -> Result<Option<Value>> {
    let mut bytes = Vec::new();
    if reader
        .take((MAX_REPLY_BYTES + 1) as u64)
        .read_until(b'\n', &mut bytes)?
        == 0
    {
        return Ok(None);
    }
    ensure!(
        bytes.len() <= MAX_REPLY_BYTES && bytes.last() == Some(&b'\n'),
        "正文结果超出大小限制或未结束"
    );
    Ok(Some(serde_json::from_slice(&bytes)?))
}

struct Form {
    content_mode: ContentScopeMode,
    roots: String,
    ocr: bool,
    semantic: bool,
}

impl Form {
    fn from_settings(settings: &Settings) -> Self {
        Self {
            content_mode: settings.effective_content_mode(),
            roots: settings
                .content_roots
                .iter()
                .map(|root| root.path.as_str())
                .collect::<Vec<_>>()
                .join("\n"),
            ocr: settings.ocr_enabled,
            semantic: settings.semantic_enabled,
        }
    }

    fn settings(&self, base: &Settings) -> Result<Settings> {
        let mut settings = base.clone();
        settings.set_content_mode(self.content_mode);
        let enabled = settings.content_enabled;
        settings.ocr_enabled = !cfg!(target_vendor = "win7") && enabled && self.ocr;
        settings.semantic_enabled = !cfg!(target_vendor = "win7") && enabled && self.semantic;
        match self.content_mode {
            ContentScopeMode::FollowName => {
                settings.sync_content_from_roots();
                ensure!(
                    !settings.content_roots.is_empty(),
                    "当前文件名范围为空，请先在「搜索范围与设置」中添加目录，或切换为独立管理正文范围"
                );
            }
            ContentScopeMode::Independent => {
                settings.content_roots = self
                    .roots
                    .lines()
                    .map(str::trim)
                    .filter(|root| !root.is_empty())
                    .map(|path| {
                        ensure!(
                            Path::new(path).is_absolute(),
                            "正文收录目录必须使用本地绝对路径"
                        );
                        let previous = base.content_roots.iter().find(|root| root.path == path);
                        Ok(previous
                            .cloned()
                            .unwrap_or_else(|| Scope::new(path.to_owned())))
                    })
                    .collect::<Result<Vec<_>>>()?;
                ensure!(
                    !settings.content_roots.is_empty(),
                    "请先添加至少一个正文目录"
                );
            }
            ContentScopeMode::Disabled => {}
        }
        settings.validate()?;
        Ok(settings)
    }
}

struct SearchRequest {
    id: u64,
    query: String,
    offset: usize,
    mode: SearchMode,
    exclude_sensitive: bool,
    match_scope: MatchScope,
    container_scope: ContainerScope,
    path_prefixes: Option<Vec<String>>,
    ext_filter: Option<Vec<String>>,
    file_filter: Option<String>,
}

/// 容错构建结果摘要，保留已建、复用与隔离跳过的坏文件统计。
struct LastBuildStats {
    documents: usize,
    reused_documents: usize,
    failed: usize,
    complete: bool,
    durability_warning: Option<String>,
}

/// 相似版本家族与段落 Diff 弹窗状态。
struct SimilarModal {
    open: bool,
    base_path: String,
    base_location: Location,
    base_title: String,
    max_distance: u32,
    loading_versions: Option<Receiver<Result<Vec<SimilarVersion>, String>>>,
    versions: Vec<SimilarVersion>,
    selected_other: Option<(String, Option<Location>)>,
    loading_diff: Option<Receiver<Result<Vec<DiffOp>, String>>>,
    diff_ops: Option<Vec<DiffOp>>,
    only_changes: bool,
    error: Option<String>,
}

impl SimilarModal {
    fn new(base_path: String, base_location: Location, base_title: String) -> Self {
        Self {
            open: true,
            base_path,
            base_location,
            base_title,
            max_distance: 16,
            loading_versions: None,
            versions: Vec::new(),
            selected_other: None,
            loading_diff: None,
            diff_ops: None,
            only_changes: false,
            error: None,
        }
    }
}

type BuildResult = Result<BuildReport, String>;
type MetaRefreshResult = Result<(GovFacets, Vec<DeadLetter>), String>;
type SensitiveAuditResult = Result<Vec<SensitiveRecord>, String>;
type ShredResult = Result<(), String>;

/// 工作台单处命中上下文异步预览结果：显式区分修订不匹配（过期）与正常错误，防止混拼旧摘录与新正文。
enum LocationPreviewOutcome {
    Ready(PreviewExcerpt),
    Stale(String),
    Error(String),
}

type LocationPreviewResult = (String, LocationPreviewOutcome);

type ExportResult = Result<(PathBuf, FileRevision), String>;

/// 只在用户主动提取成员时创建任务，完成后提供文件位置和打开操作。
struct ArchiveExport {
    title: String,
    profile: PathBuf,
    source: PathBuf,
    source_revision: FileRevision,
    cancel: Arc<AtomicBool>,
    pending: Option<Receiver<ExportResult>>,
    destination: Option<(PathBuf, FileRevision)>,
    error: Option<String>,
}

impl Drop for ArchiveExport {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}

/// 为底层文件对象修订版本构造稳定指纹字符串（纳入体积、修改/变更纳秒时间戳与对象身份）。
pub(crate) fn revision_fingerprint(rev: &FileRevision) -> String {
    let mut obj_hex = String::with_capacity(32);
    for b in rev.identity.object {
        use std::fmt::Write as _;
        let _ = write!(&mut obj_hex, "{b:02x}");
    }
    format!(
        "{:x}:{obj_hex}:{}:{}.{}:{}.{}",
        rev.identity.volume,
        rev.size,
        rev.modified.seconds,
        rev.modified.nanoseconds,
        rev.changed.seconds,
        rev.changed.nanoseconds
    )
}

/// 精确区分「原文件存在但修订已变（原文件已修改（待更新））」与「原文件已移除」，杜绝混拼过期摘录。
pub(crate) fn describe_revision_mismatch(
    path: &Path,
    expected_rev: FileRevision,
) -> Option<&'static str> {
    match FileRevision::at_path(path) {
        Ok(cur) if cur == expected_rev => None,
        Ok(_) => Some(
            "原文件已修改（待更新）：原文件已变更，后台正在同步最新正文索引，暂已隐藏过期命中摘录。",
        ),
        Err(xs_platform::PlatformError::Io { source, .. })
            if source.kind() == std::io::ErrorKind::NotFound =>
        {
            Some("原文件已移除：该文件可能已删除、重命名或移动，已隐藏过期命中摘录。")
        }
        Err(_) => {
            if std::fs::symlink_metadata(path).is_err() {
                Some("原文件已移除：该文件可能已删除、重命名或移动，已隐藏过期命中摘录。")
            } else {
                Some(
                    "原文件已修改（待更新）：原文件已变更或暂时无法核验版本，暂已隐藏过期命中摘录。",
                )
            }
        }
    }
}

/// 当归档成员不支持单文件提取时，返回面向用户的清晰灰置原因说明。
pub(crate) fn archive_extract_unsupported_reason(path: &str, location: &Location) -> &'static str {
    let is_zip = Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("zip"));
    if !is_zip {
        "当前仅支持从 ZIP 归档包单文件提取办公文档；非 ZIP 归档（如 7z/RAR/TAR）请点击「打开归档包」由外部归档软件解压。"
    } else if matches!(location, Location::ArchiveEntry { .. }) {
        "该 ZIP 包内成员格式或嵌套层级暂不支持单文件提取，请点击「打开归档包」手动查看。"
    } else {
        "当前条目不支持单文件提取。"
    }
}

/// 校验磁盘当前文件修订是否仍等于命中记录修订后再加载上下文预览，不匹配时返回 `Stale` 绝不混拼旧摘录。
fn load_location_preview_checked(
    path: &Path,
    expected_rev: FileRevision,
    terms: &[String],
    loc: &Location,
    cancel: &AtomicBool,
) -> LocationPreviewOutcome {
    if let Some(msg) = describe_revision_mismatch(path, expected_rev) {
        return LocationPreviewOutcome::Stale(msg.into());
    }
    let res = xs_content::preview_file_around(path, 5000, terms, Some(loc), cancel);
    // 读取后再复核一次修订，消除读取中途原文件被替换的竞态窗口
    if let Some(msg) = describe_revision_mismatch(path, expected_rev) {
        return LocationPreviewOutcome::Stale(msg.into());
    }
    match res {
        Ok(excerpt) => LocationPreviewOutcome::Ready(excerpt),
        Err(err) => LocationPreviewOutcome::Error(format!("{err:#}")),
    }
}

#[derive(Default)]
pub struct Pane {
    client: Option<Client>,
    form: Option<Form>,
    query: String,
    last_query: String,
    offset: usize,
    page_input: usize,
    edit_due: Option<Instant>,
    id: u64,
    active: Option<u64>,
    pending: Option<SearchRequest>,
    results: Option<Arc<SearchResponse>>,
    selected: usize,
    focus_loc_idx: usize,
    loc_preview_key: Option<String>,
    loc_preview_cancel: Option<Arc<AtomicBool>>,
    loc_preview_rx: Option<Receiver<LocationPreviewResult>>,
    loc_preview_data: Option<PreviewExcerpt>,
    loc_preview_stale: Option<String>,
    loc_preview_error: Option<String>,
    expanded_locations: HashSet<String>,
    notice: Option<String>,
    error: Option<String>,
    build: Option<(Arc<AtomicBool>, Receiver<BuildResult>)>,
    last_build: Option<LastBuildStats>,
    last_build_error: Option<String>,
    just_finished_build: bool,
    next_validation: Option<Instant>,
    validation: Option<Receiver<(u64, bool)>>,
    /// 收到新正文代次发布或用户手动刷新时置位，触发单次结果有效性复核。
    validation_requested: bool,
    /// 记录最新返回的正文结果 `(generation, indexed_total)`，供阶段 0 首次绘制埋点消费。
    fresh_paint_trace: Option<(u64, usize)>,
    refresh_after_search: bool,
    /// 在批量补扫或宽查询（`indexed_total >= 1000`）静止期间收到新索引代次时置位，提示点击刷新而不自动循环重查。
    stale_updates_available: bool,
    last_bulk_sync: bool,
    mode: SearchMode,
    last_mode: SearchMode,
    exclude_sensitive: bool,
    last_exclude_sensitive: bool,
    pub(crate) match_scope: MatchScope,
    last_match_scope: MatchScope,
    pub(crate) container_scope: ContainerScope,
    last_container_scope: ContainerScope,
    pub(crate) path_prefixes: Option<Vec<String>>,
    last_path_prefixes: Option<Vec<String>>,
    pub(crate) ext_filter: Option<Vec<String>>,
    last_ext_filter: Option<Vec<String>>,
    pub(crate) file_filter: Option<String>,
    last_file_filter: Option<String>,
    search_started: Option<Instant>,
    pub(crate) elapsed_ms: Option<f64>,
    preserve_selected_path: Option<String>,
    model_check: Option<Receiver<bool>>,
    models_ready: Option<bool>,
    // 政务分面与死信清单状态
    meta_loaded: bool,
    meta_loading: Option<Receiver<MetaRefreshResult>>,
    next_metadata: Option<Instant>,
    facets: GovFacets,
    dead_letters: Vec<DeadLetter>,
    dead_letter_page: usize,
    dead_letter_filter: Option<String>,
    show_facets: bool,
    /// 记录用户是否手动切换过公文分面展开状态（未手动切换时按视口高度自动适应）。
    facets_user_toggled: bool,
    // 政策证据摘录篮（带 5 秒惰性新鲜度缓存，禁止每帧同步磁盘 stat）
    basket: EvidenceBasket,
    show_basket: bool,
    basket_warning: Option<String>,
    basket_freshness_cache: Vec<ClipFreshness>,
    basket_freshness_at: Option<Instant>,
    basket_freshness_version: u64,
    basket_mutation_seq: u64,
    // 相似版本家族与本地红绿 Diff
    similar_modal: Option<SimilarModal>,
    // 涉密红线自查清单
    show_sensitive_modal: bool,
    sensitive_loading: Option<Receiver<SensitiveAuditResult>>,
    sensitive_records: Vec<SensitiveRecord>,
    sensitive_error: Option<String>,
    // 安全擦除（Shred）二次确认状态
    show_shred_modal: bool,
    shred_acknowledged: bool,
    shred_pending: Option<Receiver<ShredResult>>,
    archive_export: Option<ArchiveExport>,
}

impl Pane {
    fn close_archive_export(&mut self) {
        self.archive_export = None;
    }

    /// 综合搜索和正文工作台共用这个导出入口。
    pub(crate) fn start_archive_member_export(
        &mut self,
        profile: &Path,
        ctx: &egui::Context,
        hit: &ContentHit,
        location: &Location,
    ) {
        if self
            .archive_export
            .as_ref()
            .is_some_and(|job| job.pending.is_some())
        {
            return;
        }
        let profile = profile.to_owned();
        let source = PathBuf::from(&hit.path);
        let source_revision = *hit.revision();
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        let title = format_hit_location(&hit.path, location);
        let location = location.clone();
        self.archive_export = Some(ArchiveExport {
            title,
            profile: profile.clone(),
            source: source.clone(),
            source_revision,
            cancel: cancel.clone(),
            pending: Some(rx),
            destination: None,
            error: None,
        });
        let ctx = ctx.clone();
        thread::spawn(move || {
            let result = xs_content::export_archive_office_member(
                &profile,
                &source,
                &location,
                source_revision,
                &cancel,
            )
            .and_then(|path| {
                let revision = FileRevision::at_path(&path)?;
                Ok((path, revision))
            })
            .map_err(|error| format!("{error:#}"));
            let _ = tx.send(result);
            ctx.request_repaint();
        });
    }

    /// 在两个主界面共用的绘制入口调用一次。
    pub(crate) fn render_archive_export(&mut self, ctx: &egui::Context) {
        let Some(job) = &mut self.archive_export else {
            return;
        };
        if let Some(rx) = &job.pending {
            let result = match rx.try_recv() {
                Ok(result) => Some(result),
                Err(TryRecvError::Disconnected) => Some(Err("提取任务异常退出".into())),
                Err(TryRecvError::Empty) => None,
            };
            if let Some(result) = result {
                job.pending = None;
                match result {
                    Ok(destination) => job.destination = Some(destination),
                    Err(error) => job.error = Some(error),
                }
            } else {
                ctx.request_repaint_after(Duration::from_millis(250));
            }
        }
        let mut open = true;
        let mut close = false;
        egui::Window::new("提取包内文档")
            .resizable(true)
            .default_width(480.0)
            .open(&mut open)
            .show(ctx, |ui| {
                ui.label(RichText::new(&job.title).strong());
                if job.pending.is_some() {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label("正在提取选中文件…");
                        if ui.button("取消").clicked() {
                            close = true;
                        }
                    });
                }
                if let Some((path, revision)) = &job.destination {
                    ui.label("已保存独立副本，可在文件夹中复制或编辑。");
                    ui.label(RichText::new(path.display().to_string()).color(MUTED));
                    let mut action = None;
                    ui.horizontal_wrapped(|ui| {
                        if ui.button("打开提取的文档").clicked() {
                            action = Some(path.as_path());
                        }
                        if ui.button("打开所在文件夹").clicked() {
                            action = path.parent();
                        }
                        if ui.button("复制路径").clicked() {
                            ui.ctx().copy_text(path.display().to_string());
                        }
                    });
                    if let Some(target) = action {
                        let result = (|| -> Result<()> {
                            let settings = Settings::load(job.profile.join("settings.json"))?;
                            ensure!(
                                settings.allows_content(&job.source, false)?,
                                "归档包已超出当前授权正文范围"
                            );
                            ensure!(
                                FileRevision::at_path(&job.source)? == job.source_revision,
                                "归档包已改变，请重新提取"
                            );
                            ensure!(
                                FileRevision::at_path(path)? == *revision,
                                "已提取的文件发生变化，请从所在文件夹中核对"
                            );
                            xs_platform::validate_local_path(target, false)?;
                            crate::open_path(target)
                        })();
                        if let Err(err) = result {
                            job.error = Some(format!("{err:#}"));
                        }
                    }
                }
                if let Some(error) = &job.error {
                    ui.colored_label(ERROR, error);
                }
                if job.pending.is_none() && ui.button("关闭").clicked() {
                    close = true;
                }
            });
        if !open || close {
            self.close_archive_export();
        }
    }

    pub fn start(&mut self, query: String, profile: &Path, ctx: &egui::Context) {
        self.start_with_filters(
            query,
            None,
            None,
            None,
            self.match_scope,
            self.container_scope,
            profile,
            ctx,
        );
    }

    /// 携带当前路径前缀、扩展名、文件属性筛选、匹配作用域与容器范围打开正文工作台（用于「在正文工作台展开全部 N 篇」，不丢筛选条件）。
    #[allow(clippy::too_many_arguments)]
    pub fn start_with_filters(
        &mut self,
        query: String,
        path_prefixes: Option<Vec<String>>,
        ext_filter: Option<Vec<String>>,
        file_filter: Option<String>,
        match_scope: MatchScope,
        container_scope: ContainerScope,
        profile: &Path,
        ctx: &egui::Context,
    ) {
        self.query = query;
        desktop::limit_text(&mut self.query, 1024);
        self.path_prefixes = path_prefixes;
        self.ext_filter = ext_filter;
        self.file_filter = file_filter
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        self.match_scope = match_scope;
        self.container_scope = container_scope;
        if self.query.trim().is_empty() {
            self.invalidate_query_edit();
            return;
        }
        if let Err(error) = self.search(profile, ctx, 0) {
            self.error = Some(format!("无法查询正文：{error:#}"));
        }
    }

    /// 清理摘录篮中所有已不再位于当前授权根目录集合内的条目（仅清理内存界面缓存，绝不删除磁盘原文件）。
    pub fn purge_basket_outside_roots(&mut self, authorized_roots: &[String]) -> usize {
        let removed = self.basket.purge_outside_roots(authorized_roots);
        if removed > 0 {
            self.basket_warning = None;
            self.invalidate_basket_freshness_cache();
        }
        removed
    }

    fn invalidate_basket_freshness_cache(&mut self) {
        self.basket_mutation_seq = self.basket_mutation_seq.wrapping_add(1);
        self.basket_freshness_at = None;
    }

    /// 获取摘录篮条目的新鲜度报告：默认复用 5 秒内缓存，仅在超时、内容变更或显式 `force = true` 时执行磁盘 stat。
    fn ensure_basket_freshness(&mut self, now: Instant, force: bool) -> &[ClipFreshness] {
        let stale_cache = force
            || self.basket_freshness_version != self.basket_mutation_seq
            || self.basket_freshness_cache.len() != self.basket.items.len()
            || self
                .basket_freshness_at
                .is_none_or(|at| now.saturating_duration_since(at) >= BASKET_FRESHNESS_CACHE_TTL);
        if stale_cache {
            self.basket_freshness_cache = self.basket.freshness_report();
            self.basket_freshness_at = Some(now);
            self.basket_freshness_version = self.basket_mutation_seq;
        }
        &self.basket_freshness_cache
    }

    /// 合并索引发布通知，用户查询结束后再重查。结果校验独立于界面线程。
    pub fn on_content_publication(&mut self, _profile: &Path, ctx: &egui::Context) {
        self.meta_loaded = false;
        if self.build.is_some() {
            return;
        }
        self.refresh_after_search = true;
        if self.results.is_some() {
            self.validation_requested = true;
        }
        // 正文页不可见时，不因后台逐次提交而启动全部政务分面统计及旧查询。
        ctx.request_repaint();
    }

    /// 消费正文工作台刚收到最新代次结果的匿名单调绘制埋点信息 `(generation, hits_count)`。
    pub(crate) fn take_fresh_paint_trace(&mut self) -> Option<(u64, usize)> {
        self.fresh_paint_trace.take()
    }

    fn refresh_results_if_idle(
        &mut self,
        profile: &Path,
        ctx: &egui::Context,
        bulk_sync: bool,
        bulk_sync_finished: bool,
    ) {
        if self.active.is_some()
            || self.pending.is_some()
            || self.edit_due.is_some()
            || self.build.is_some()
        {
            return;
        }
        // 补扫刚结束（bulk_sync: true -> false）且此前累积了未刷新提示时，自动刷新一次即可。
        let trigger_once_after_bulk =
            bulk_sync_finished && (self.stale_updates_available || self.refresh_after_search);
        if !self.refresh_after_search && !trigger_once_after_bulk {
            return;
        }
        // 工作台中尚未提交的输入不由索引通知擅自发起查询。
        if self.query.trim().is_empty() || self.query.trim() != self.last_query {
            self.refresh_after_search = false;
            return;
        }
        if !trigger_once_after_bulk
            && self
                .results
                .as_ref()
                .is_some_and(|r| defer_large_result(r.indexed_total, bulk_sync))
        {
            // 批量补扫或宽查询静止期间绝不循环全扫，改为提示“索引有更新 · 点击刷新”。
            self.refresh_after_search = false;
            self.stale_updates_available = true;
            return;
        }
        self.refresh_after_search = false;
        self.stale_updates_available = false;
        if let Some(current_path) = self
            .results
            .as_ref()
            .and_then(|r| r.hits.get(self.selected))
            .map(result_identity)
        {
            self.preserve_selected_path = Some(current_path);
        }
        let offset = self.offset;
        if let Err(error) = self.search_internal(profile, ctx, offset, true) {
            self.error = Some(format!("自动刷新正文失败：{error:#}"));
        }
    }

    pub fn first_preview(&self) -> Option<&str> {
        self.results
            .as_ref()?
            .hits
            .first()
            .map(|hit| hit.snippet.as_str())
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub fn building(&self) -> bool {
        self.build.is_some()
    }

    pub fn is_rebuilding(&self) -> bool {
        self.build.is_some()
    }

    pub fn rebuilding_status(&self) -> Option<&str> {
        self.build.as_ref().map(|_| {
            self.notice
                .as_deref()
                .unwrap_or("正在后台建立正文与压缩包索引…")
        })
    }

    pub fn last_rebuild_error(&self) -> Option<&str> {
        self.last_build_error.as_deref()
    }

    pub fn last_build_summary(&self) -> Option<(usize, usize, usize, bool)> {
        self.last_build
            .as_ref()
            .map(|s| (s.documents, s.reused_documents, s.failed, s.complete))
    }

    pub fn take_build_finished(&mut self) -> bool {
        std::mem::take(&mut self.just_finished_build)
    }

    /// 从向导或一键建库提示条安全触发后台容错正文建库（已在建库时直接复用进行中任务）。
    pub fn start_resilient_rebuild(&mut self, profile: &Path, ctx: &egui::Context) -> Result<()> {
        if self.build.is_some() {
            return Ok(());
        }
        self.rebuild(profile, ctx)
    }

    pub fn release(&mut self) {
        self.client = None;
        self.active = None;
        self.pending = None;
        self.results = None;
        self.validation = None;
        self.validation_requested = false;
        self.fresh_paint_trace = None;
        self.refresh_after_search = false;
        self.stale_updates_available = false;
        self.edit_due = None;
        self.close_archive_export();
        self.meta_loaded = false;
        self.meta_loading = None;
        self.next_metadata = None;
        self.facets = GovFacets::default();
        self.dead_letters.clear();
        self.dead_letter_page = 0;
        self.dead_letter_filter = None;
        self.reset_location_preview();
    }

    /// 输入发生变化后，立即撤销旧请求及旧结果；后台回复仍按请求代次核对。
    fn invalidate_query_edit(&mut self) {
        self.id = self.id.wrapping_add(1).max(2);
        self.pending = None;
        self.results = None;
        self.offset = 0;
        self.page_input = 1;
        self.selected = 0;
        self.focus_loc_idx = 0;
        self.elapsed_ms = None;
        self.error = None;
        self.expanded_locations.clear();
        self.preserve_selected_path = None;
        self.validation = None;
        self.validation_requested = false;
        self.refresh_after_search = false;
        self.stale_updates_available = false;
        self.next_validation = None;
        self.edit_due = None;
        self.reset_location_preview();
        if let (Some(active), Some(client)) = (self.active, &self.client) {
            if client
                .send(json!({"id":0,"method":"cancel","request_id":active}))
                .is_err()
            {
                self.client = None;
                self.active = None;
            }
        }
    }

    fn reset_location_preview(&mut self) {
        if let Some(cancel) = self.loc_preview_cancel.take() {
            cancel.store(true, Ordering::Release);
        }
        self.loc_preview_key = None;
        self.loc_preview_rx = None;
        self.loc_preview_data = None;
        self.loc_preview_stale = None;
        self.loc_preview_error = None;
    }

    fn sync_location_preview(&mut self, profile: &Path, hit: &ContentHit, ctx: &egui::Context) {
        let loc = hit_location_at(hit, self.focus_loc_idx).clone();
        let rev_fp = revision_fingerprint(hit.revision());
        let key = format!(
            "{}:{}:{rev_fp}:{}:{}",
            self.last_query,
            hit.path,
            self.focus_loc_idx,
            location_label(&loc)
        );
        if self.loc_preview_key.as_deref() == Some(key.as_str()) {
            return;
        }
        self.reset_location_preview();
        self.loc_preview_key = Some(key.clone());
        let cancel = Arc::new(AtomicBool::new(false));
        self.loc_preview_cancel = Some(cancel.clone());
        let path = PathBuf::from(&hit.path);
        let expected_rev = *hit.revision();
        let terms = extract_workbench_highlight_terms(&self.last_query);
        let profile = profile.to_owned();
        let ctx = ctx.clone();
        let (tx, rx) = mpsc::channel();
        self.loc_preview_rx = Some(rx);
        thread::spawn(move || {
            let check_scope = || -> Result<FileRevision> {
                let settings_path = profile.join("settings.json");
                let revision = FileRevision::at_path(&settings_path)?;
                ensure!(
                    Settings::load(&settings_path)?.allows_content(&path, false)?,
                    "文件已超出授权正文范围"
                );
                ensure!(
                    revision == FileRevision::at_path(&settings_path)?,
                    "授权正文范围正在变更"
                );
                Ok(revision)
            };
            let outcome = match check_scope() {
                Ok(revision) => {
                    let result =
                        load_location_preview_checked(&path, expected_rev, &terms, &loc, &cancel);
                    if check_scope().is_ok_and(|current| current == revision) {
                        result
                    } else {
                        LocationPreviewOutcome::Stale("授权正文范围已变更，已隐藏旧摘录".into())
                    }
                }
                Err(error) => LocationPreviewOutcome::Stale(format!("{error:#}")),
            };
            if !cancel.load(Ordering::Acquire) {
                let _ = tx.send((key, outcome));
                ctx.request_repaint();
            }
        });
    }

    pub fn cancel_build(&self) {
        if let Some((cancel, _)) = &self.build {
            cancel.store(true, Ordering::Release);
        }
    }

    fn refresh_metadata(&mut self, profile: &Path, ctx: &egui::Context) {
        if self.meta_loading.is_some() {
            return;
        }
        if let Some(due) = self.next_metadata.filter(|due| *due > Instant::now()) {
            ctx.request_repaint_after(due.saturating_duration_since(Instant::now()));
            return;
        }
        let dir = profile.to_owned();
        let ctx = ctx.clone();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            xs_platform::apply_background_eco_qos();
            let result = (|| -> Result<(GovFacets, Vec<DeadLetter>)> {
                let facets = xs_content::list_gov_facets(&dir)?;
                let dead_letters = xs_content::list_dead_letters(&dir)?;
                Ok((facets, dead_letters))
            })()
            .map_err(|error| format!("{error:#}"));
            let _ = tx.send(result);
            ctx.request_repaint();
        });
        self.meta_loading = Some(rx);
        self.meta_loaded = true;
        self.next_metadata = Some(Instant::now() + Duration::from_secs(10));
    }

    fn load_sensitive_audit(&mut self, profile: &Path, ctx: &egui::Context) {
        if self.sensitive_loading.is_some() {
            return;
        }
        self.sensitive_error = None;
        let dir = profile.to_owned();
        let ctx = ctx.clone();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let result =
                xs_content::list_sensitive_documents(&dir).map_err(|error| format!("{error:#}"));
            let _ = tx.send(result);
            ctx.request_repaint();
        });
        self.sensitive_loading = Some(rx);
    }

    fn open_similar_modal(&mut self, hit: &ContentHit, profile: &Path, ctx: &egui::Context) {
        let title = hit
            .gov
            .as_ref()
            .and_then(|g| g.title.as_deref())
            .filter(|t| !t.trim().is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| file_name_of(&hit.path).to_owned());
        let mut modal = SimilarModal::new(hit.path.clone(), hit.location.clone(), title);
        start_similar_query(&mut modal, profile, ctx);
        self.similar_modal = Some(modal);
    }

    fn start_shred(&mut self, profile: &Path, ctx: &egui::Context) {
        if self.shred_pending.is_some() {
            return;
        }
        self.cancel_build();
        self.release();
        let dir = profile.to_owned();
        let ctx = ctx.clone();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let result = xs_content::shred_index(&dir).map_err(|error| format!("{error:#}"));
            let _ = tx.send(result);
            ctx.request_repaint();
        });
        self.shred_pending = Some(rx);
        self.notice = Some("正在以零字节覆写并安全擦除正文索引文件…".into());
        self.error = None;
    }

    fn launch(&mut self) -> Result<()> {
        let Some(client) = &self.client else {
            return Ok(());
        };
        if !client.ready || self.active.is_some() {
            return Ok(());
        }
        if let Some(request) = self.pending.take() {
            let mut options = serde_json::Map::new();
            options.insert("offset".into(), json!(request.offset));
            options.insert("limit".into(), json!(PAGE_SIZE));
            options.insert("exclude_sensitive".into(), json!(request.exclude_sensitive));
            options.insert("match_scope".into(), json!(request.match_scope));
            options.insert("container_scope".into(), json!(request.container_scope));
            if let Some(prefixes) = &request.path_prefixes {
                options.insert("path_prefixes".into(), json!(prefixes));
            }
            if let Some(exts) = &request.ext_filter {
                options.insert("ext_filter".into(), json!(exts));
            }
            if let Some(ff) = request
                .file_filter
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                options.insert("file_filter".into(), json!(ff));
            }
            self.search_started = Some(Instant::now());
            client.send(json!({
                "id": request.id,
                "method": "search",
                "query": request.query,
                "mode": request.mode,
                "options": Value::Object(options)
            }))?;
            self.active = Some(request.id);
            self.offset = request.offset;
            self.page_input = self.offset / PAGE_SIZE + 1;
            self.last_query = request.query;
            self.last_mode = request.mode;
            self.last_exclude_sensitive = request.exclude_sensitive;
            self.last_match_scope = request.match_scope;
            self.last_container_scope = request.container_scope;
            self.last_path_prefixes = request.path_prefixes;
            self.last_ext_filter = request.ext_filter;
            self.last_file_filter = request.file_filter;
        }
        Ok(())
    }

    fn search(&mut self, profile: &Path, ctx: &egui::Context, offset: usize) -> Result<()> {
        self.search_internal(profile, ctx, offset, false)
    }

    fn search_internal(
        &mut self,
        profile: &Path,
        ctx: &egui::Context,
        offset: usize,
        preserve_existing: bool,
    ) -> Result<()> {
        let query = self.query.trim().to_owned();
        self.edit_due = None;
        ensure!(!query.is_empty(), "请输入正文关键词或点击政务分面筛选");
        if self.client.is_none() {
            self.client = Some(Client::spawn(profile, ctx)?);
        }
        self.id = self.id.wrapping_add(1).max(2);
        self.error = None;
        self.stale_updates_available = false;
        if !preserve_existing {
            self.refresh_after_search = false;
            self.results = None;
            self.selected = 0;
            self.focus_loc_idx = 0;
            self.elapsed_ms = None;
            self.reset_location_preview();
            self.expanded_locations.clear();
            self.preserve_selected_path = None;
        }
        self.search_started = Some(Instant::now());
        self.pending = Some(SearchRequest {
            id: self.id,
            query,
            offset,
            mode: self.mode,
            exclude_sensitive: self.exclude_sensitive,
            match_scope: self.match_scope,
            container_scope: self.container_scope,
            path_prefixes: self.path_prefixes.clone(),
            ext_filter: self.ext_filter.clone(),
            file_filter: self.file_filter.clone(),
        });
        if let Some(active) = self.active {
            self.client
                .as_ref()
                .unwrap()
                .send(json!({"id":0,"method":"cancel","request_id":active}))?;
        }
        self.launch()
    }

    /// 默认采用容错模式 `rebuild_resilient` 并开启电池供电自适应退让（`respect_battery: true`）。
    fn rebuild(&mut self, profile: &Path, ctx: &egui::Context) -> Result<()> {
        let worker = sibling("xs-content-worker")?;
        let cancel = Arc::new(AtomicBool::new(false));
        let stop = cancel.clone();
        let (tx, rx) = mpsc::channel();
        let profile = profile.to_owned();
        let ctx = ctx.clone();
        let options = BuildOptions {
            worker: WorkerOptions::default(),
            strict_fail_fast: false,
            respect_battery: true,
        };
        thread::spawn(move || {
            let report = xs_content::rebuild_resilient(&profile, &worker, &options, &stop)
                .map_err(|error| format!("{error:#}"));
            let _ = tx.send(report);
            ctx.request_repaint();
        });
        self.release();
        self.build = Some((cancel, rx));
        self.last_build_error = None;
        self.just_finished_build = false;
        self.notice = Some("正在以容错省电模式收录已授权目录正文（坏文件自动隔离）…".into());
        self.error = None;
        Ok(())
    }

    pub fn update(&mut self, profile: &Path, ctx: &egui::Context, visible: bool, bulk_sync: bool) {
        let bulk_sync_finished = self.last_bulk_sync && !bulk_sync;
        self.last_bulk_sync = bulk_sync;
        let minimized = ctx.input(|i| i.viewport().minimized.unwrap_or(false));
        let active_visible = visible && !minimized;
        if active_visible {
            if let Some(due) = self.edit_due {
                if Instant::now() >= due {
                    self.edit_due = None;
                    if let Err(error) = self.search(profile, ctx, 0) {
                        self.error = Some(format!("无法查询正文：{error:#}"));
                    }
                } else {
                    ctx.request_repaint_after(due.saturating_duration_since(Instant::now()));
                }
            }
        }
        if let Some(check) = &self.model_check {
            match check.try_recv() {
                Ok(ready) => {
                    self.models_ready = Some(ready);
                    self.model_check = None;
                }
                Err(TryRecvError::Disconnected) => {
                    self.models_ready = Some(false);
                    self.model_check = None;
                }
                Err(TryRecvError::Empty) => {}
            }
        }
        if let Some(rx) = &self.meta_loading {
            match rx.try_recv() {
                Ok(Ok((facets, dead_letters))) => {
                    self.facets = facets;
                    self.dead_letters = dead_letters;
                    self.meta_loading = None;
                }
                Ok(Err(_)) | Err(TryRecvError::Disconnected) => {
                    self.meta_loading = None;
                    self.meta_loaded = false;
                }
                Err(TryRecvError::Empty) => {}
            }
        }
        if let Some(rx) = &self.sensitive_loading {
            match rx.try_recv() {
                Ok(Ok(records)) => {
                    self.sensitive_records = records;
                    self.sensitive_loading = None;
                }
                Ok(Err(error)) => {
                    self.sensitive_error = Some(error);
                    self.sensitive_loading = None;
                }
                Err(TryRecvError::Disconnected) => {
                    self.sensitive_error = Some("涉密红线自查任务异常退出".into());
                    self.sensitive_loading = None;
                }
                Err(TryRecvError::Empty) => {}
            }
        }
        if let Some(rx) = &self.shred_pending {
            match rx.try_recv() {
                Ok(Ok(())) => {
                    self.shred_pending = None;
                    self.show_shred_modal = false;
                    self.shred_acknowledged = false;
                    self.facets = GovFacets::default();
                    self.dead_letters.clear();
                    self.sensitive_records.clear();
                    self.last_build = None;
                    self.results = None;
                    self.similar_modal = None;
                    self.notice =
                        Some("正文索引已覆写零字节并安全擦除，原始业务文档未受影响。".into());
                }
                Ok(Err(error)) => {
                    self.shred_pending = None;
                    self.error = Some(format!("安全擦除失败：{error}"));
                }
                Err(TryRecvError::Disconnected) => {
                    self.shred_pending = None;
                    self.error = Some("安全擦除任务异常退出".into());
                }
                Err(TryRecvError::Empty) => {}
            }
        }
        if let Some(modal) = &mut self.similar_modal {
            if let Some(rx) = &modal.loading_versions {
                match rx.try_recv() {
                    Ok(Ok(versions)) => {
                        modal.versions = versions;
                        modal.loading_versions = None;
                    }
                    Ok(Err(error)) => {
                        modal.error = Some(error);
                        modal.loading_versions = None;
                    }
                    Err(TryRecvError::Disconnected) => {
                        modal.error = Some("相似版本检索异常退出".into());
                        modal.loading_versions = None;
                    }
                    Err(TryRecvError::Empty) => {}
                }
            }
            if let Some(rx) = &modal.loading_diff {
                match rx.try_recv() {
                    Ok(Ok(ops)) => {
                        modal.diff_ops = Some(ops);
                        modal.loading_diff = None;
                    }
                    Ok(Err(error)) => {
                        modal.error = Some(error);
                        modal.loading_diff = None;
                    }
                    Err(TryRecvError::Disconnected) => {
                        modal.error = Some("段落 Diff 对比异常退出".into());
                        modal.loading_diff = None;
                    }
                    Err(TryRecvError::Empty) => {}
                }
            }
        }

        let mut failure = None;
        let mut recover_page = None;
        if let Some(client) = &mut self.client {
            for reply in client.replies.try_iter() {
                match reply {
                    Reply::Ready => client.ready = true,
                    Reply::Failed(error) => failure = Some(error),
                    Reply::Search(id, result) if self.active == Some(id) => {
                        self.active = None;
                        if id == self.id {
                            self.elapsed_ms = self
                                .search_started
                                .map(|t| t.elapsed().as_secs_f64() * 1000.0);
                            match result {
                                Ok(response) => {
                                    // 删除等变化可能令用户所在页超出新的范围，自动回到最后有效页。
                                    if self.offset > 0 && self.offset >= response.indexed_total {
                                        recover_page = Some(
                                            response.indexed_total.saturating_sub(1) / PAGE_SIZE
                                                * PAGE_SIZE,
                                        );
                                    }
                                    if let Some(prev_path) = self.preserve_selected_path.take() {
                                        self.selected = response
                                            .hits
                                            .iter()
                                            .position(|h| result_identity(h) == prev_path)
                                            .unwrap_or(0);
                                    } else if self.selected >= response.hits.len() {
                                        self.selected = 0;
                                    }
                                    // 上下文预览的文件修订和定位键由绘制入口复核，
                                    // 只更新命中内容就不需要重新打开原文。
                                    self.fresh_paint_trace =
                                        Some((response.generation, response.indexed_total));
                                    self.validation_requested = false;
                                    self.next_validation =
                                        Some(Instant::now() + CONTENT_HEALTH_VALIDATION_INTERVAL);
                                    self.results = Some(Arc::from(response));
                                }
                                Err(error) => self.error = Some(error),
                            }
                        }
                    }
                    Reply::Search(..) => {}
                }
            }
        }
        if let Err(error) = self.launch() {
            failure = Some(error.to_string());
        }
        if let Some(error) = failure {
            self.release();
            self.error = Some(error);
        } else if let Some(offset) = recover_page {
            if let Err(error) = self.search(profile, ctx, offset) {
                self.error = Some(format!("无法定位最新结果页：{error:#}"));
            }
        }
        if let Some(rx) = &self.loc_preview_rx {
            match rx.try_recv() {
                Ok((key, outcome)) => {
                    self.loc_preview_rx = None;
                    if self.loc_preview_key.as_deref() == Some(key.as_str()) {
                        match outcome {
                            LocationPreviewOutcome::Ready(excerpt) => {
                                self.loc_preview_data = Some(excerpt);
                                self.loc_preview_stale = None;
                                self.loc_preview_error = None;
                            }
                            LocationPreviewOutcome::Stale(msg) => {
                                self.loc_preview_data = None;
                                self.loc_preview_stale = Some(msg);
                                self.loc_preview_error = None;
                            }
                            LocationPreviewOutcome::Error(err) => {
                                self.loc_preview_data = None;
                                self.loc_preview_stale = None;
                                self.loc_preview_error = Some(err);
                            }
                        }
                    }
                }
                Err(TryRecvError::Disconnected) => {
                    self.loc_preview_rx = None;
                }
                Err(TryRecvError::Empty) => {}
            }
        }
        if let Some((_, build)) = &self.build {
            let result = match build.try_recv() {
                Ok(report) => Some(report),
                Err(TryRecvError::Disconnected) => Some(Err("正文收录任务异常退出".into())),
                Err(TryRecvError::Empty) => None,
            };
            if let Some(result) = result {
                self.build = None;
                match result {
                    Ok(report) if report.cancelled => {
                        self.notice = Some("已取消正文收录，原索引保持不变".into())
                    }
                    Ok(report) if report.published => {
                        self.last_build = Some(LastBuildStats {
                            documents: report.documents,
                            reused_documents: report.reused_documents,
                            failed: report.failed,
                            complete: report.complete,
                            durability_warning: report.durability_warning.clone(),
                        });
                        self.last_build_error = None;
                        self.just_finished_build = true;
                        let warn = report
                            .durability_warning
                            .as_deref()
                            .map(|w| format!(" · 落盘提示：{w}"))
                            .unwrap_or_default();
                        self.notice = Some(format!(
                            "容错正文索引已更新 · 已建 {} 份 · 增量复用 {} 份 · 隔离跳过坏文件 {} 份{warn}",
                            report.documents, report.reused_documents, report.failed
                        ));
                        self.refresh_metadata(profile, ctx);
                    }
                    Ok(_) => {
                        self.notice = Some("正文索引未发布，原索引保持不变".into());
                    }
                    Err(error) => {
                        self.notice = None;
                        self.last_build_error = Some(error.clone());
                        self.error = Some(error);
                    }
                }
            }
        }
        if let Some(validation) = &self.validation {
            match validation.try_recv() {
                Ok((id, valid)) => {
                    self.validation = None;
                    if id == self.id && !valid {
                        if self
                            .results
                            .as_ref()
                            .is_some_and(|r| defer_large_result(r.indexed_total, bulk_sync))
                        {
                            // 宽查询或批量补扫期间不因新代次清空列表或循环重查，改为提示用户按需点击刷新。
                            self.stale_updates_available = true;
                            self.next_validation = None;
                        } else {
                            self.results = None;
                            self.reset_location_preview();
                            if active_visible && self.build.is_none() {
                                self.on_content_publication(profile, ctx);
                            }
                        }
                    }
                }
                Err(TryRecvError::Disconnected) => self.validation = None,
                Err(TryRecvError::Empty) => {}
            }
        }
        if !active_visible {
            self.next_validation = None;
        }
        let now = Instant::now();
        let is_broad = self
            .results
            .as_ref()
            .is_some_and(|r| r.indexed_total >= BROAD_QUERY_RESULT_THRESHOLD);
        if let Some(response) = self.results.as_ref().filter(|_| {
            active_visible
                && self.validation.is_none()
                && !self.stale_updates_available
                && !(bulk_sync && is_broad)
                && should_run_content_validation(
                    self.validation_requested,
                    self.next_validation,
                    now,
                )
        }) {
            let response = response.clone();
            let profile = profile.to_owned();
            let ctx = ctx.clone();
            let id = self.id;
            let (tx, rx) = mpsc::channel();
            self.validation = Some(rx);
            self.validation_requested = false;
            self.next_validation = Some(now + CONTENT_HEALTH_VALIDATION_INTERVAL);
            thread::spawn(move || {
                xs_platform::apply_background_eco_qos();
                let _ = tx.send((
                    id,
                    xs_content::validate_response(&profile, &response).is_ok(),
                ));
                ctx.request_repaint();
            });
        }
        if active_visible {
            self.refresh_results_if_idle(profile, ctx, bulk_sync, bulk_sync_finished);
            if let Some(due) = self.next_validation.filter(|_| {
                // 宽查询暂停校验时不能用过期的截止时间触发零延迟重绘。
                self.results.is_some()
                    && self.validation.is_none()
                    && !self.stale_updates_available
                    && !(bulk_sync && is_broad)
            }) {
                ctx.request_repaint_after(due.saturating_duration_since(Instant::now()));
            }
        }
        if active_visible
            && (self.build.is_some()
                || self.loc_preview_rx.is_some()
                || self.meta_loading.is_some()
                || self.sensitive_loading.is_some()
                || self.shred_pending.is_some())
        {
            ctx.request_repaint_after(Duration::from_millis(250));
        }
    }

    pub fn ui(
        &mut self,
        ui: &mut egui::Ui,
        profile: &Path,
        settings: &Settings,
        saving: bool,
    ) -> Option<Settings> {
        let mut change = None;
        let viewport_h = ui.ctx().content_rect().height();
        let short_viewport = !should_default_open_facets(viewport_h);
        if !self.facets_user_toggled {
            self.show_facets = !short_viewport;
        }
        if !settings.semantic_enabled
            && matches!(self.mode, SearchMode::Semantic | SearchMode::Hybrid)
        {
            self.mode = SearchMode::Lexical;
            self.release();
        }
        if settings.content_enabled && !self.meta_loaded && self.build.is_none() {
            self.refresh_metadata(profile, ui.ctx());
        }

        egui::ScrollArea::vertical()
            .id_salt("content_workbench_root")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                self.ui_body(ui, profile, settings, saving, short_viewport, &mut change);
            });

        // 浮窗：政策证据摘录篮、相似版本家族 & Diff、涉密红线自查、安全擦除确认
        self.render_basket_window(ui.ctx());
        self.render_similar_window(ui.ctx(), profile);
        self.render_sensitive_window(ui.ctx(), profile);
        self.render_shred_window(ui.ctx(), profile);

        change
    }

    fn ui_body(
        &mut self,
        ui: &mut egui::Ui,
        profile: &Path,
        settings: &Settings,
        saving: bool,
        short_viewport: bool,
        change: &mut Option<Settings>,
    ) {
        let desc_text = "支持 99 种格式与压缩包（.zip/.7z/.tar.gz/.rar/.ofd/.docx/.xlsx/.pdf），以及 GB/T 9704 公文要素筛选、版本 Diff 与涉密自查。";
        ui.horizontal_wrapped(|ui| {
            let title_resp = ui.label(
                RichText::new("正文与公文检索")
                    .size(if short_viewport { 16.0 } else { 18.0 })
                    .strong()
                    .color(INK),
            );
            if short_viewport {
                title_resp.on_hover_text(desc_text);
            }
            ui.add_space(6.0);
            if self.facets.total_documents > 0 {
                pill_badge(
                    ui,
                    &format!(
                        "已索引 {} 份文档（含包内成员）",
                        self.facets.total_documents
                    ),
                    SOFT,
                    ACCENT,
                );
            }
            if !self.dead_letters.is_empty() {
                pill_badge(
                    ui,
                    &format!("隔离坏文件 {} 份", self.dead_letters.len()),
                    URGENCY_BG,
                    URGENCY_INK,
                );
            }
        });
        if !short_viewport {
            ui.add_space(4.0);
            ui.label(RichText::new(desc_text).size(12.5).color(MUTED));
        }
        ui.add_space(if short_viewport { 5.0 } else { 10.0 });

        // 顶部专业工具栏
        let mut start_build = false;
        let mut open_sensitive = false;
        let mut trigger_refresh_meta = false;
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(
                    !saving && self.build.is_none(),
                    egui::Button::new("正文收录范围"),
                )
                .clicked()
            {
                self.form = Some(Form::from_settings(settings));
                let ctx = ui.ctx().clone();
                let (tx, rx) = mpsc::channel();
                self.model_check = Some(rx);
                self.models_ready = None;
                thread::spawn(move || {
                    let _ = tx.send(xs_inference::Assets::installed().is_ok());
                    ctx.request_repaint();
                });
            }
            if self.build.is_some() {
                if ui.button("取消收录").clicked() {
                    self.cancel_build();
                }
                ui.spinner();
            } else if ui
                .add_enabled(
                    !saving && settings.content_enabled && self.shred_pending.is_none(),
                    egui::Button::new("容错更新索引"),
                )
                .on_hover_text(
                    "默认单文件隔离容错模式（rebuild_resilient），电池供电自动低功耗退让",
                )
                .clicked()
            {
                start_build = true;
            }

            if settings.content_enabled {
                let basket_count = self.basket.items.len();
                let basket_label = if basket_count > 0 {
                    format!("政策证据摘录篮 ({basket_count})")
                } else {
                    "政策证据摘录篮".into()
                };
                if ui
                    .selectable_label(self.show_basket, basket_label)
                    .clicked()
                {
                    self.show_basket = !self.show_basket;
                }
                if ui
                    .button("涉密红线自查")
                    .on_hover_text("一键排查本机已索引文档中的绝密/机密/秘密/内部资料标识")
                    .clicked()
                {
                    open_sensitive = true;
                }
                if ui
                    .add_enabled(
                        self.build.is_none() && self.shred_pending.is_none(),
                        egui::Button::new(RichText::new("安全擦除索引").color(ERROR)),
                    )
                    .on_hover_text(
                        "离职/换机安全擦除：逐块覆写零字节并永久删除本机正文索引（需二次确认）",
                    )
                    .clicked()
                {
                    self.shred_acknowledged = false;
                    self.show_shred_modal = true;
                }
                if ui
                    .add_enabled(self.meta_loading.is_none(), egui::Button::new("刷新分面"))
                    .clicked()
                {
                    trigger_refresh_meta = true;
                }
            }
        });
        if start_build {
            if let Err(error) = self.rebuild(profile, ui.ctx()) {
                self.error = Some(error.to_string());
            }
        }
        if open_sensitive {
            self.show_sensitive_modal = true;
            self.load_sensitive_audit(profile, ui.ctx());
        }
        if trigger_refresh_meta {
            self.next_metadata = None;
            self.refresh_metadata(profile, ui.ctx());
            if self.results.is_some() {
                self.validation_requested = true;
            }
        }

        // 收录范围表单
        if let Some(form) = &mut self.form {
            let mut dismiss = false;
            egui::Frame::new()
                .fill(BACKGROUND)
                .stroke(Stroke::new(1.0_f32, BORDER))
                .corner_radius(8)
                .inner_margin(14)
                .show(ui, |ui| {
                    ui.label(RichText::new("正文范围模式").strong().color(INK));
                    ui.horizontal_wrapped(|ui| {
                        ui.radio_value(
                            &mut form.content_mode,
                            ContentScopeMode::FollowName,
                            "跟随文件名范围（推荐）",
                        );
                        ui.radio_value(
                            &mut form.content_mode,
                            ContentScopeMode::Independent,
                            "独立管理正文范围",
                        );
                        ui.radio_value(
                            &mut form.content_mode,
                            ContentScopeMode::Disabled,
                            "关闭正文检索",
                        );
                    });
                    match form.content_mode {
                        ContentScopeMode::FollowName => {
                            ui.label(
                                RichText::new(format!(
                                    "自动同步当前 {} 个文件名目录、后缀白名单与智能排除项，绝不私自扩大范围。",
                                    settings.roots.len()
                                ))
                                .small()
                                .color(MUTED),
                            );
                        }
                        ContentScopeMode::Independent => {
                            ui.label("输入本地绝对路径，每行一个目录（不会自动并入文件名目录）：");
                            ui.add(
                                egui::TextEdit::multiline(&mut form.roots)
                                    .desired_width(f32::INFINITY)
                                    .desired_rows(3),
                            );
                        }
                        ContentScopeMode::Disabled => {
                            ui.label(
                                RichText::new("已关闭正文与压缩包全文检索，仅保留文件名检索。")
                                    .small()
                                    .color(MUTED),
                            );
                        }
                    }
                    if cfg!(target_vendor = "win7") {
                        ui.label("Win7 兼容版未提供 OCR 和语义检索，支持常规办公文档正文。");
                    } else if form.content_mode != ContentScopeMode::Disabled {
                        let models_ready = self.models_ready == Some(true);
                        ui.horizontal_wrapped(|ui| {
                            ui.add_enabled(
                                models_ready || form.ocr,
                                egui::Checkbox::new(
                                    &mut form.ocr,
                                    "启用图片与扫描 PDF 文字识别 (OCR)（较耗 CPU/电量，可随时切换）",
                                ),
                            );
                            ui.add_enabled(
                                models_ready || form.semantic,
                                egui::Checkbox::new(&mut form.semantic, "启用语义检索"),
                            );
                        });
                        let status = match self.models_ready {
                            Some(true) => "内置模型资源已校验",
                            Some(false) => "内置模型资源不可用，请修复安装",
                            None => "正在校验内置模型资源…",
                        };
                        ui.label(RichText::new(status).small().color(MUTED));
                    }
                    ui.horizontal(|ui| {
                        if ui.button("保存正文范围").clicked() {
                            match form.settings(settings) {
                                Ok(candidate) => {
                                    *change = Some(candidate);
                                    dismiss = true;
                                }
                                Err(error) => self.error = Some(error.to_string()),
                            }
                        }
                        if ui.button("取消").clicked() {
                            dismiss = true;
                        }
                    });
                });
            if dismiss {
                self.form = None;
            }
        }

        // 构建摘要与错误/提示信息
        if let Some(error) = &self.error {
            ui.colored_label(ERROR, error);
        }
        if let Some(notice) = &self.notice {
            ui.label(RichText::new(notice).small().color(ACCENT));
        }
        if let Some(stats) = &self.last_build {
            let status_text = format!(
                "最近容错构建：已建 {} 份 · 增量复用 {} 份 · 隔离跳过坏文件 {} 份{}",
                stats.documents,
                stats.reused_documents,
                stats.failed,
                if stats.complete {
                    ""
                } else {
                    "（部分异常文件已隔离至死信表）"
                }
            );
            ui.label(RichText::new(status_text).small().color(MUTED));
            if let Some(warn) = &stats.durability_warning {
                ui.label(
                    RichText::new(format!("落盘提示：{warn}"))
                        .small()
                        .color(URGENCY_INK),
                );
            }
        }

        // 死信清单折叠区（支持按原因分组筛选）
        if settings.content_enabled && !self.dead_letters.is_empty() {
            egui::CollapsingHeader::new(
                RichText::new(format!(
                    "查看死信清单（已隔离跳过 {} 个坏文件/待 OCR/加密/超限文件）",
                    self.dead_letters.len()
                ))
                .color(URGENCY_INK),
            )
            .id_salt("dead_letters_section")
            .default_open(false)
            .show(ui, |ui| {
                // 统计各原因条数并渲染按原因筛选按钮
                let mut reason_counts: Vec<(String, usize)> = Vec::new();
                for item in &self.dead_letters {
                    if let Some((_, c)) = reason_counts
                        .iter_mut()
                        .find(|(code, _)| code == &item.reason_code)
                    {
                        *c += 1;
                    } else {
                        reason_counts.push((item.reason_code.clone(), 1));
                    }
                }
                reason_counts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
                if let Some(active) = &self.dead_letter_filter {
                    if !reason_counts.iter().any(|(code, _)| code == active) {
                        self.dead_letter_filter = None;
                    }
                }
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("按原因筛选：").small().color(MUTED));
                    let all_selected = self.dead_letter_filter.is_none();
                    if ui
                        .selectable_label(
                            all_selected,
                            format!("全部 ({})", self.dead_letters.len()),
                        )
                        .clicked()
                    {
                        self.dead_letter_filter = None;
                        self.dead_letter_page = 0;
                    }
                    for (code, n) in &reason_counts {
                        let selected = self.dead_letter_filter.as_deref() == Some(code.as_str());
                        let label = format!("{} ({n})", dead_letter_reason_label(code));
                        if ui.selectable_label(selected, label).clicked() {
                            self.dead_letter_filter =
                                if selected { None } else { Some(code.clone()) };
                            self.dead_letter_page = 0;
                        }
                    }
                });
                ui.add_space(4.0);
                let filtered_indices: Vec<usize> = self
                    .dead_letters
                    .iter()
                    .enumerate()
                    .filter(|(_, item)| {
                        self.dead_letter_filter
                            .as_deref()
                            .is_none_or(|code| item.reason_code == code)
                    })
                    .map(|(i, _)| i)
                    .collect();
                const EXCEPTION_PAGE_SIZE: usize = 30;
                let count = filtered_indices.len();
                let pages = count.div_ceil(EXCEPTION_PAGE_SIZE).max(1);
                self.dead_letter_page = self.dead_letter_page.min(pages - 1);
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .add_enabled(self.dead_letter_page > 0, egui::Button::new("上一批"))
                        .clicked()
                    {
                        self.dead_letter_page -= 1;
                    }
                    ui.label(format!(
                        "第 {} / {pages} 页（共 {count} 条）",
                        self.dead_letter_page + 1
                    ));
                    if ui
                        .add_enabled(
                            self.dead_letter_page + 1 < pages,
                            egui::Button::new("下一批"),
                        )
                        .clicked()
                    {
                        self.dead_letter_page += 1;
                    }
                });
                egui::ScrollArea::vertical()
                    .id_salt("dead_letters_scroll")
                    .max_height(130.0)
                    .show(ui, |ui| {
                        for &idx in filtered_indices
                            .iter()
                            .skip(self.dead_letter_page * EXCEPTION_PAGE_SIZE)
                            .take(EXCEPTION_PAGE_SIZE)
                        {
                            let item = &self.dead_letters[idx];
                            egui::Frame::new()
                                .fill(BACKGROUND)
                                .stroke(Stroke::new(1.0_f32, BORDER))
                                .corner_radius(6)
                                .inner_margin(8)
                                .show(ui, |ui| {
                                    ui.horizontal_wrapped(|ui| {
                                        pill_badge(
                                            ui,
                                            dead_letter_reason_label(&item.reason_code),
                                            URGENCY_BG,
                                            URGENCY_INK,
                                        );
                                        ui.label(
                                            RichText::new(file_name_of(&item.path))
                                                .strong()
                                                .color(INK),
                                        )
                                        .on_hover_text(&item.path);
                                    });
                                    ui.label(RichText::new(&item.path).small().color(MUTED));
                                    ui.label(RichText::new(&item.error).small().color(ERROR));
                                });
                            ui.add_space(4.0);
                        }
                    });
            });
        }

        if !settings.content_enabled || saving {
            return;
        }

        ui.add_space(if short_viewport { 4.0 } else { 8.0 });
        let mut search = false;
        let query_before = self.query.clone();

        // 政务公文分面筛选条（逻辑高度 < 580pt 时默认折叠，可一键展开/收起）
        let mut facet_token: Option<(String, String)> = None;
        let has_facets = !self.facets.issuers.is_empty()
            || !self.facets.years.is_empty()
            || !self.facets.sensitivities.is_empty()
            || !self.facets.urgencies.is_empty();
        if has_facets {
            ui.horizontal_wrapped(|ui| {
                let toggle_label = if self.show_facets {
                    "▾ 收起政务公文筛选"
                } else {
                    "▸ 展开政务公文筛选（每项单选）"
                };
                if ui
                    .small_button(RichText::new(toggle_label).strong().color(INK))
                    .clicked()
                {
                    self.show_facets = !self.show_facets;
                    self.facets_user_toggled = true;
                }
                if !self.show_facets {
                    let active_summary: Vec<String> = [
                        ("机关", active_facet_value(&self.query, "issuer")),
                        ("年度", active_facet_value(&self.query, "docdate")),
                        ("密级", active_facet_value(&self.query, "secret")),
                        ("急缓", active_facet_value(&self.query, "urgency")),
                    ]
                    .into_iter()
                    .filter_map(|(label, val)| val.map(|v| format!("{label}:{v}")))
                    .collect();
                    if !active_summary.is_empty() {
                        pill_badge(ui, &active_summary.join(" · "), SOFT, ACCENT);
                    }
                }
            });
            if self.show_facets {
                ui.add_space(4.0);
                egui::Frame::new()
                    .fill(BACKGROUND)
                    .stroke(Stroke::new(1.0_f32, BORDER))
                    .corner_radius(8)
                    .inner_margin(if short_viewport { 6 } else { 10 })
                    .show(ui, |ui| {
                        if !self.facets.issuers.is_empty() {
                            ui.horizontal_wrapped(|ui| {
                                ui.label(RichText::new("发文机关").small().strong().color(MUTED));
                                for item in self.facets.issuers.iter().take(8) {
                                    let label = format!("{} ({})", item.value, item.count);
                                    let selected = active_facet_value(&self.query, "issuer")
                                        == Some(item.value.as_str());
                                    if ui.selectable_label(selected, label).clicked() {
                                        facet_token = Some((
                                            "issuer".into(),
                                            if selected {
                                                String::new()
                                            } else {
                                                item.value.clone()
                                            },
                                        ));
                                    }
                                }
                            });
                        }
                        if !self.facets.years.is_empty() {
                            ui.horizontal_wrapped(|ui| {
                                ui.label(RichText::new("成文年度").small().strong().color(MUTED));
                                for item in self.facets.years.iter().take(8) {
                                    let label = format!("{}年 ({})", item.value, item.count);
                                    let selected = active_facet_value(&self.query, "docdate")
                                        == Some(item.value.as_str());
                                    if ui.selectable_label(selected, label).clicked() {
                                        facet_token = Some((
                                            "docdate".into(),
                                            if selected {
                                                String::new()
                                            } else {
                                                item.value.clone()
                                            },
                                        ));
                                    }
                                }
                            });
                        }
                        if !self.facets.sensitivities.is_empty() {
                            ui.horizontal_wrapped(|ui| {
                                ui.label(RichText::new("密级标识").small().strong().color(MUTED));
                                for item in &self.facets.sensitivities {
                                    let level = SensitivityLevel::from_db(&item.value);
                                    let text =
                                        format!("{} ({})", sensitivity_label(level), item.count);
                                    let btn = if level.is_sensitive() {
                                        egui::Button::new(RichText::new(text).color(ERROR))
                                            .fill(WARN_BG)
                                            .stroke(Stroke::new(1.0_f32, WARN_BORDER))
                                    } else {
                                        egui::Button::new(text)
                                    };
                                    let selected = active_facet_value(&self.query, "secret")
                                        == Some(item.value.as_str());
                                    if ui.add(btn.selected(selected)).clicked() {
                                        facet_token = Some((
                                            "secret".into(),
                                            if selected {
                                                String::new()
                                            } else {
                                                item.value.clone()
                                            },
                                        ));
                                    }
                                }
                                if ui
                                    .add(
                                        egui::Button::new(
                                            RichText::new("全部涉密 (secret:any)").color(ERROR),
                                        )
                                        .fill(WARN_BG)
                                        .selected(
                                            active_facet_value(&self.query, "secret")
                                                == Some("any"),
                                        ),
                                    )
                                    .clicked()
                                {
                                    facet_token = Some((
                                        "secret".into(),
                                        if active_facet_value(&self.query, "secret") == Some("any")
                                        {
                                            String::new()
                                        } else {
                                            "any".into()
                                        },
                                    ));
                                }
                            });
                        }
                        if !self.facets.urgencies.is_empty() {
                            ui.horizontal_wrapped(|ui| {
                                ui.label(RichText::new("紧急程度").small().strong().color(MUTED));
                                for item in &self.facets.urgencies {
                                    let label = format!("{} ({})", item.value, item.count);
                                    let btn =
                                        egui::Button::new(RichText::new(label).color(URGENCY_INK))
                                            .fill(URGENCY_BG);
                                    let selected = active_facet_value(&self.query, "urgency")
                                        == Some(item.value.as_str());
                                    if ui.add(btn.selected(selected)).clicked() {
                                        facet_token = Some((
                                            "urgency".into(),
                                            if selected {
                                                String::new()
                                            } else {
                                                item.value.clone()
                                            },
                                        ));
                                    }
                                }
                            });
                        }
                    });
            }
        }
        if let Some((prefix, value)) = facet_token {
            append_facet_token(&mut self.query, &prefix, &value);
            desktop::limit_text(&mut self.query, 1024);
            search = true;
        }

        ui.add_space(8.0);
        // 活跃筛选条：完整展示从主搜索框带入的目录前缀、扩展名、文件属性与容器范围筛选，支持一键清除
        let has_active_filters = self.path_prefixes.is_some()
            || self.ext_filter.is_some()
            || self.file_filter.is_some()
            || self.container_scope != ContainerScope::All;
        if has_active_filters {
            let mut clear_filters = false;
            egui::Frame::new()
                .fill(SOFT)
                .stroke(Stroke::new(1.0_f32, BORDER))
                .corner_radius(7)
                .inner_margin(egui::Margin::symmetric(10, 6))
                .show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new("当前筛选：").small().strong().color(ACCENT));
                        if self.container_scope != ContainerScope::All {
                            pill_badge(
                                ui,
                                &format!("来源：{}", container_scope_label(self.container_scope)),
                                Color32::WHITE,
                                ACCENT,
                            );
                        }
                        if let Some(prefixes) = &self.path_prefixes {
                            let label = if prefixes.is_empty() {
                                "目录：无匹配目录（空交集）".to_owned()
                            } else {
                                format!("位置：{}", prefixes.join(" / "))
                            };
                            pill_badge(ui, &label, Color32::WHITE, INK);
                        }
                        if let Some(exts) = &self.ext_filter {
                            let label = if exts.is_empty() {
                                "类型：空交集".to_owned()
                            } else {
                                format!("类型：{}", exts.join(", "))
                            };
                            pill_badge(ui, &label, Color32::WHITE, INK);
                        }
                        if let Some(ff) = &self.file_filter {
                            pill_badge(ui, &format!("属性：{ff}"), Color32::WHITE, INK);
                        }
                        if ui.small_button("清除筛选").clicked() {
                            clear_filters = true;
                        }
                    });
                });
            if clear_filters {
                self.path_prefixes = None;
                self.ext_filter = None;
                self.file_filter = None;
                self.container_scope = ContainerScope::All;
                if !self.query.trim().is_empty() {
                    search = true;
                }
            }
            ui.add_space(6.0);
        }

        ui.horizontal_wrapped(|ui| {
            if settings.semantic_enabled {
                let previous = self.mode;
                ui.selectable_value(&mut self.mode, SearchMode::Lexical, "关键词");
                ui.selectable_value(&mut self.mode, SearchMode::Semantic, "语义");
                ui.selectable_value(&mut self.mode, SearchMode::Hybrid, "混合 RRF");
                if previous != self.mode {
                    self.release();
                    search = !self.query.trim().is_empty();
                }
                ui.separator();
            }
            ui.label(RichText::new("位置范围：").small().color(MUTED));
            let prev_container = self.container_scope;
            for scope in [
                ContainerScope::All,
                ContainerScope::FilesOnly,
                ContainerScope::ArchivesOnly,
            ] {
                ui.selectable_value(
                    &mut self.container_scope,
                    scope,
                    container_scope_label(scope),
                );
            }
            if prev_container != self.container_scope && !self.query.trim().is_empty() {
                search = true;
            }
            ui.separator();
            ui.label(RichText::new("匹配粒度：").small().color(MUTED));
            let prev_scope = self.match_scope;
            ui.selectable_value(
                &mut self.match_scope,
                MatchScope::Document,
                "同文档（默认）",
            )
            .on_hover_text("同一文档满足全部正/负条件（如“陈知远 沈澜”可跨段命中）");
            ui.selectable_value(&mut self.match_scope, MatchScope::Segment, "同段落")
                .on_hover_text("同一段落内同时满足全部正/负条件");
            if prev_scope != self.match_scope && !self.query.trim().is_empty() {
                search = true;
            }
            ui.separator();
            if ui
                .checkbox(&mut self.exclude_sensitive, "检索时自动排除涉密/内部文档")
                .changed()
                && !self.query.trim().is_empty()
            {
                search = true;
            }
        });

        ui.add_space(4.0);
        ui.horizontal(|ui| {
            let query_id = ui.make_persistent_id("content_workbench_query");
            let is_focused = ui.ctx().memory(|m| m.has_focus(query_id));
            let width = (ui.available_width() - 104.0).max(160.0);
            egui::Frame::new()
                .fill(if is_focused {
                    Color32::WHITE
                } else {
                    BACKGROUND
                })
                .stroke(Stroke::new(
                    if is_focused { 1.5_f32 } else { 1.0_f32 },
                    if is_focused { ACCENT } else { BORDER },
                ))
                .corner_radius(9)
                .inner_margin(egui::Margin::symmetric(12, 6))
                .show(ui, |ui| {
                    let edit = ui.add_sized(
                        [width - 24.0, 26.0],
                        egui::TextEdit::singleline(&mut self.query)
                            .id(query_id)
                            .font(FontId::proportional(15.0))
                            .frame(false)
                            .hint_text("输入正文关键词，如：乡村振兴 issuer:财政部 docdate:2026 urgency:特急"),
                    );
                    desktop::limit_text(&mut self.query, 1024);
                    if edit.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter)) {
                        search = true;
                    }
                });
            let btn = egui::Button::new(RichText::new("搜索正文").size(13.5).color(Color32::WHITE))
                .fill(ACCENT)
                .stroke(Stroke::NONE)
                .corner_radius(9)
                .min_size(egui::vec2(88.0, 38.0));
            if ui.add_enabled(!self.query.trim().is_empty(), btn).clicked() {
                search = true;
            }
        });
        if query_before.trim() != self.query.trim() {
            self.invalidate_query_edit();
            if !search && !self.query.trim().is_empty() && self.mode == SearchMode::Lexical {
                let debounce = Duration::from_millis(300);
                self.edit_due = Some(Instant::now() + debounce);
                ui.ctx().request_repaint_after(debounce);
            }
        }
        if search && !self.query.trim().is_empty() {
            if let Err(error) = self.search(profile, ui.ctx(), 0) {
                self.error = Some(format!("无法查询正文：{error:#}"));
            }
        }
        if (!self.query.trim().is_empty() && self.active.is_some())
            || self.pending.is_some()
            || self.edit_due.is_some()
        {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("正在查询正文…");
                if ui.button("取消查询").clicked() {
                    self.release();
                }
            });
        }

        let mut open_similar_for: Option<ContentHit> = None;
        let page = self.results.clone().and_then(|response| {
            self.show_results(ui, profile, settings, &response, &mut open_similar_for)
        });
        if self.results.is_none() && self.query.trim().is_empty() {
            ui.label(RichText::new("输入关键词或选择公文筛选条件即可查询").color(MUTED));
        } else if self.results.is_none()
            && matches!(self.mode, SearchMode::Semantic | SearchMode::Hybrid)
            && self.active.is_none()
            && self.pending.is_none()
            && self.error.is_none()
        {
            ui.label(RichText::new("按回车或点击搜索正文执行语义检索").color(MUTED));
        }
        if let Some(hit) = open_similar_for {
            self.open_similar_modal(&hit, profile, ui.ctx());
        }
        if let Some(offset) = page {
            if let Err(error) = self.search(profile, ui.ctx(), offset) {
                self.release();
                self.error = Some(format!("无法查询正文：{error:#}"));
            }
        }
    }

    fn show_results(
        &mut self,
        ui: &mut egui::Ui,
        profile: &Path,
        settings: &Settings,
        response: &SearchResponse,
        open_similar_for: &mut Option<ContentHit>,
    ) -> Option<usize> {
        ui.add_space(8.0);
        let mut manual_refresh = false;
        ui.horizontal_wrapped(|ui| {
            let timing = self
                .elapsed_ms
                .map(|ms| format!(" ({ms:.1} ms)"))
                .unwrap_or_default();
            ui.label(
                RichText::new(format!(
                    "索引中匹配 {} 份文档{timing}",
                    response.indexed_total
                ))
                .strong(),
            );
            if response.omitted_stale > 0 {
                ui.label(
                    RichText::new(format!(
                        "有 {} 份文档已更新待同步或已移除",
                        response.omitted_stale
                    ))
                    .small()
                    .color(URGENCY_INK),
                )
                .on_hover_text("已隐藏磁盘修订变化或已移除的旧索引条目，后台同步完成后点击刷新即可查看最新结果");
            }
            if self.stale_updates_available && self.active.is_none() && self.pending.is_none() {
                let refresh_btn = egui::Button::new(
                    RichText::new("索引有更新 · 点击刷新").small().color(ACCENT),
                )
                .fill(SOFT)
                .stroke(Stroke::new(1.0_f32, ACCENT))
                .corner_radius(5);
                if ui
                    .add(refresh_btn)
                    .on_hover_text("后台有新索引代次发布；宽查询与补扫期间暂停自动全扫，点击即可立即刷新")
                    .clicked()
                {
                    manual_refresh = true;
                }
            }
        });
        let mut next = None;
        if manual_refresh {
            self.stale_updates_available = false;
            next = Some(self.offset);
        }
        ui.horizontal_wrapped(|ui| {
            let unchanged_query = self.query.trim() == self.last_query
                && self.mode == self.last_mode
                && self.exclude_sensitive == self.last_exclude_sensitive
                && self.match_scope == self.last_match_scope
                && self.container_scope == self.last_container_scope
                && self.path_prefixes == self.last_path_prefixes
                && self.ext_filter == self.last_ext_filter
                && self.file_filter == self.last_file_filter
                && self.pending.is_none()
                && self.active.is_none();
            let page_count = response.indexed_total.div_ceil(PAGE_SIZE).max(1);
            let current_page = self.offset / PAGE_SIZE + 1;
            let first = if response.hits.is_empty() {
                0
            } else {
                self.offset + 1
            };
            let last = (self.offset + PAGE_SIZE).min(response.indexed_total);
            if ui
                .add_enabled(
                    unchanged_query && self.offset != 0,
                    egui::Button::new("上一页"),
                )
                .clicked()
            {
                next = Some(self.offset.saturating_sub(PAGE_SIZE));
            }
            if ui
                .add_enabled(
                    unchanged_query && self.offset + PAGE_SIZE < response.indexed_total,
                    egui::Button::new("下一页"),
                )
                .clicked()
            {
                next = Some(self.offset + PAGE_SIZE);
            }
            ui.label(format!("第 {current_page} / {page_count} 页"));
            if response.hits.is_empty() {
                ui.label("本页暂无有效文档");
            } else {
                ui.label(format!(
                    "第 {first}–{last} 项 · 本页 {} 条有效结果",
                    response.hits.len()
                ));
            }
            if page_count > 1 {
                ui.add_enabled_ui(unchanged_query, |ui| {
                    ui.label("跳至");
                    ui.add(egui::DragValue::new(&mut self.page_input).range(1..=page_count));
                    if ui.button("跳转").clicked() {
                        next = Some(self.page_input.saturating_sub(1) * PAGE_SIZE);
                    }
                });
            }
        });

        if !response.hits.is_empty() && !ui.ctx().wants_keyboard_input() {
            let (f3_next, f3_prev) = ui.ctx().input_mut(|i| {
                let prev = i.consume_key(egui::Modifiers::SHIFT, egui::Key::F3);
                let next = !prev && i.consume_key(egui::Modifiers::NONE, egui::Key::F3);
                (next, prev)
            });
            if f3_next || f3_prev {
                let counts: Vec<usize> = response
                    .hits
                    .iter()
                    .map(|h| h.all_locations.len().max(1))
                    .collect();
                let (next_doc, next_loc) =
                    step_hit_and_location(self.selected, self.focus_loc_idx, &counts, f3_next);
                self.selected = next_doc;
                self.focus_loc_idx = next_loc;
            }
        }

        ui.add_space(6.0);
        let (list_max_height, preview_max_height) = compute_workbench_heights(
            ui.available_height(),
            response.hits.get(self.selected).is_some(),
        );
        egui::ScrollArea::vertical()
            .id_salt("content_hits")
            .max_height(list_max_height)
            .show(ui, |ui| {
                for (row, hit) in response.hits.iter().enumerate() {
                    let is_selected = self.selected == row;
                    let is_sensitive = hit
                        .gov
                        .as_ref()
                        .is_some_and(|g| g.sensitivity.is_sensitive());
                    let fill = if is_selected {
                        SOFT
                    } else if is_sensitive {
                        WARN_BG
                    } else {
                        Color32::WHITE
                    };
                    let stroke_color = if is_selected {
                        ACCENT
                    } else if is_sensitive {
                        WARN_BORDER
                    } else {
                        BORDER
                    };

                    egui::Frame::new()
                        .fill(fill)
                        .stroke(Stroke::new(1.0_f32, stroke_color))
                        .corner_radius(8)
                        .inner_margin(egui::Margin::symmetric(12, 10))
                        .show(ui, |ui| {
                            let name = result_title(hit);
                            let total_hits = hit.hit_count.max(1);
                            ui.horizontal_wrapped(|ui| {
                                if ui
                                    .selectable_label(
                                        is_selected,
                                        RichText::new(name).strong().color(INK),
                                    )
                                    .on_hover_text(&hit.path)
                                    .clicked()
                                    && self.selected != row
                                {
                                    self.selected = row;
                                    self.focus_loc_idx = 0;
                                }
                                pill_badge(
                                    ui,
                                    &format!("共命中 {total_hits} 处"),
                                    Color32::WHITE,
                                    ACCENT,
                                );
                                if let Some(warn) = hit
                                    .partial_warning
                                    .as_deref()
                                    .filter(|s| !s.trim().is_empty())
                                {
                                    pill_badge(ui, "部分收录", URGENCY_BG, URGENCY_INK)
                                        .on_hover_text(warn);
                                }
                                ui.label(
                                    RichText::new(location_label(&hit.location))
                                        .small()
                                        .color(MUTED),
                                );
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if ui
                                            .small_button("相似版本")
                                            .on_hover_text("基于 64 位 SimHash 聚合公文版本家族并对比红绿段落 Diff")
                                            .clicked()
                                        {
                                            *open_similar_for = Some(hit.clone());
                                        }
                                        if ui
                                            .small_button("加入摘录篮")
                                            .on_hover_text("将本条原文与出处加入政策证据摘录篮")
                                            .clicked()
                                        {
                                            let clip = clip_from_hit(hit);
                                            if self.basket.add(clip) {
                                                self.invalidate_basket_freshness_cache();
                                                self.notice = Some(format!(
                                                    "已加入政策证据摘录篮（当前共 {} 条）",
                                                    self.basket.items.len()
                                                ));
                                            } else {
                                                self.notice = Some(
                                                    "该摘录已在摘录篮中，或摘录篮已满（最多 100 条）"
                                                        .into(),
                                                );
                                            }
                                        }
                                    },
                                );
                            });

                            // 政务公文要素徽章
                            if let Some(gov) = hit.gov.as_ref().filter(|g| !g.is_empty()) {
                                ui.add_space(4.0);
                                render_gov_badges(ui, gov);
                            }

                            // 多处命中位置标签（可展开浏览）
                            if hit.all_locations.len() > 1 {
                                ui.add_space(4.0);
                                let key = result_identity(hit);
                                let expanded = self.expanded_locations.contains(&key);
                                ui.horizontal_wrapped(|ui| {
                                    let toggle_text = if expanded {
                                        format!("收起全部 {} 处位置", hit.all_locations.len())
                                    } else {
                                        format!("展开全部 {} 处命中位置", hit.all_locations.len())
                                    };
                                    if ui.small_button(toggle_text).clicked() {
                                        if expanded {
                                            self.expanded_locations.remove(&key);
                                        } else {
                                            self.expanded_locations.insert(key);
                                        }
                                    }
                                    let preview_limit = if expanded {
                                        hit.all_locations.len()
                                    } else {
                                        3
                                    };
                                    for (loc_i, loc) in
                                        hit.all_locations.iter().take(preview_limit).enumerate()
                                    {
                                        let is_active_loc =
                                            is_selected && self.focus_loc_idx == loc_i;
                                        let btn = egui::Button::new(
                                            RichText::new(location_label(loc)).small().color(
                                                if is_active_loc { Color32::WHITE } else { MUTED },
                                            ),
                                        )
                                        .fill(if is_active_loc { ACCENT } else { Color32::WHITE })
                                        .stroke(Stroke::new(
                                            1.0_f32,
                                            if is_active_loc { ACCENT } else { BORDER },
                                        ))
                                        .corner_radius(4);
                                        if ui
                                            .add(btn)
                                            .on_hover_text("点击跳转到该处命中位置并刷新上下文预览")
                                            .clicked()
                                        {
                                            self.selected = row;
                                            self.focus_loc_idx = loc_i;
                                        }
                                    }
                                    if !expanded && hit.all_locations.len() > 3 {
                                        ui.label(
                                            RichText::new(format!(
                                                "…其余 {} 处",
                                                hit.all_locations.len() - 3
                                            ))
                                            .small()
                                            .color(MUTED),
                                        );
                                    }
                                });
                            }
                        });
                    ui.add_space(6.0);
                }
            });

        if let Some(hit) = response.hits.get(self.selected) {
            let loc_count = hit.all_locations.len().max(1);
            if self.focus_loc_idx >= loc_count {
                self.focus_loc_idx = 0;
            }
            let active_loc = hit_location_at(hit, self.focus_loc_idx).clone();
            self.sync_location_preview(profile, hit, ui.ctx());
            let is_archive = is_archive_member_location(&hit.path, &active_loc);
            let archive_copy = format_archive_member_copy_path(&hit.path, &active_loc);
            let terms = extract_workbench_highlight_terms(&self.last_query);

            ui.add_space(6.0);
            egui::Frame::new()
                .fill(BACKGROUND)
                .stroke(Stroke::new(1.0_f32, BORDER))
                .corner_radius(8)
                .inner_margin(12)
                .show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new(format!(
                                "命中预览 · {} · 共命中 {} 处",
                                format_hit_location(&hit.path, &active_loc),
                                hit.hit_count.max(1)
                            ))
                            .strong()
                            .color(INK),
                        );
                        if hit.all_locations.len() > 1 {
                            ui.separator();
                            if ui
                                .small_button("上一处命中")
                                .on_hover_text("Shift+F3 跳转至本文档上一处命中")
                                .clicked()
                            {
                                self.focus_loc_idx = if self.focus_loc_idx == 0 {
                                    hit.all_locations.len() - 1
                                } else {
                                    self.focus_loc_idx - 1
                                };
                            }
                            ui.label(
                                RichText::new(format!(
                                    "第 {} / {} 处",
                                    self.focus_loc_idx + 1,
                                    hit.all_locations.len()
                                ))
                                .small()
                                .strong()
                                .color(ACCENT),
                            );
                            if ui
                                .small_button("下一处命中")
                                .on_hover_text("F3 跳转至本文档下一处命中")
                                .clicked()
                            {
                                self.focus_loc_idx =
                                    (self.focus_loc_idx + 1) % hit.all_locations.len();
                            }
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if is_archive {
                                let already_filtered = self.path_prefixes.as_ref()
                                    .is_some_and(|paths| paths.len() == 1 && paths.first() == Some(&hit.path));
                                if ui.add_enabled(!already_filtered, egui::Button::new("仅搜此归档").small())
                                    .on_hover_text("保留当前关键词和其他筛选，只显示这个归档包中的匹配")
                                    .clicked()
                                {
                                    self.path_prefixes = Some(vec![hit.path.clone()]);
                                    next = Some(0);
                                }
                                if xs_content::can_export_archive_office_member(&hit.path, &active_loc) {
                                    if ui
                                        .small_button("提取此文档")
                                        .on_hover_text("仅提取选中的办公文件，完成后可直接打开")
                                        .clicked()
                                    {
                                        self.start_archive_member_export(profile, ui.ctx(), hit, &active_loc);
                                    }
                                } else {
                                    ui.add_enabled(false, egui::Button::new("提取此文档").small())
                                        .on_disabled_hover_text(archive_extract_unsupported_reason(
                                            &hit.path,
                                            &active_loc,
                                        ));
                                }
                                if let Some(member_path) = &archive_copy {
                                    if ui
                                        .small_button("复制包内路径")
                                        .on_hover_text(format!("复制包内成员路径：{member_path}"))
                                        .clicked()
                                    {
                                        ui.ctx().copy_text(member_path.clone());
                                        self.notice =
                                            Some(format!("已复制包内成员路径：{member_path}"));
                                    }
                                }
                                if ui
                                    .small_button("打开归档包")
                                    .on_hover_text("使用系统默认程序打开外层归档包")
                                    .clicked()
                                {
                                    let path = Path::new(&hit.path);
                                    match settings
                                        .allows_content(path, false)
                                        .map_err(anyhow::Error::from)
                                        .and_then(|ok| {
                                            ensure!(ok, "该归档包已超出当前授权正文范围");
                                            xs_platform::validate_local_path(path, false)?;
                                            crate::open_path(path)
                                        }) {
                                        Ok(()) => {
                                            self.notice = Some(format!(
                                                "已打开归档包：{}",
                                                file_name_of(&hit.path)
                                            ));
                                        }
                                        Err(err) => {
                                            self.error = Some(format!("打开归档包失败：{err:#}"));
                                        }
                                    }
                                }
                            } else {
                                if ui.small_button("复制路径").clicked() {
                                    ui.ctx().copy_text(hit.path.clone());
                                    self.notice = Some("已复制文档路径".into());
                                }
                                if ui.small_button("打开文档").clicked() {
                                    let path = Path::new(&hit.path);
                                    match settings
                                        .allows_content(path, false)
                                        .map_err(anyhow::Error::from)
                                        .and_then(|ok| {
                                            ensure!(ok, "该文档已超出当前授权正文范围");
                                            xs_platform::validate_local_path(path, false)?;
                                            crate::open_path(path)
                                        }) {
                                        Ok(()) => {}
                                        Err(err) => {
                                            self.error = Some(format!("打开文档失败：{err:#}"));
                                        }
                                    }
                                }
                            }
                        });
                    });
                    ui.label(RichText::new(&hit.path).small().color(MUTED));
                    if let Some(warn) = hit
                        .partial_warning
                        .as_deref()
                        .filter(|s| !s.trim().is_empty())
                    {
                        ui.label(
                            RichText::new(format!("部分收录提示：{warn}"))
                                .small()
                                .color(URGENCY_INK),
                        );
                    }
                    ui.separator();
                    egui::ScrollArea::vertical()
                        .id_salt("content_preview")
                        .min_scrolled_height(90.0)
                        .max_height((preview_max_height - 56.0).max(96.0))
                        .show(ui, |ui| {
                            if let Some(stale_msg) = &self.loc_preview_stale {
                                // 修订不匹配时严禁回退展示过期高亮摘录
                                ui.colored_label(URGENCY_INK, stale_msg);
                            } else if let Some(excerpt) = &self.loc_preview_data {
                                if excerpt.skipped_before > 0 {
                                    ui.label(
                                        RichText::new(format!(
                                            "已定位至命中附近（省略前 {} 段）",
                                            excerpt.skipped_before
                                        ))
                                        .small()
                                        .color(ACCENT),
                                    );
                                    ui.add_space(4.0);
                                }
                                if !excerpt.segments.is_empty() {
                                    for (loc, text) in &excerpt.segments {
                                        ui.label(
                                            RichText::new(format_hit_location(&hit.path, loc))
                                                .small()
                                                .strong()
                                                .color(ACCENT),
                                        );
                                        ui.label(highlight_terms_job(text, &terms, 13.5));
                                        ui.add_space(6.0);
                                    }
                                    if excerpt.truncated {
                                        ui.label(
                                            RichText::new(format!(
                                                "正文已按预览上限截断（共 {} 段），可打开原文件查看更多。",
                                                excerpt.total_segments
                                            ))
                                            .small()
                                            .color(MUTED),
                                        );
                                    }
                                } else {
                                    ui.label(preview(hit));
                                }
                            } else if self.loc_preview_rx.is_some() {
                                ui.horizontal(|ui| {
                                    ui.spinner();
                                    ui.label(
                                        RichText::new("正在校验文件版本并定位命中上下文…")
                                            .small()
                                            .color(MUTED),
                                    );
                                });
                            } else {
                                ui.label(preview(hit));
                                if let Some(err) = &self.loc_preview_error {
                                    ui.add_space(4.0);
                                    ui.label(
                                        RichText::new(format!("上下文定位提示：{err}"))
                                            .small()
                                            .color(MUTED),
                                    );
                                }
                            }
                        });
                });
        } else if self.loc_preview_key.is_some()
            || self.loc_preview_data.is_some()
            || self.loc_preview_stale.is_some()
            || self.loc_preview_rx.is_some()
        {
            self.reset_location_preview();
        }
        next
    }

    fn render_basket_window(&mut self, ctx: &egui::Context) {
        if !self.show_basket {
            return;
        }
        let freshness_list = self.ensure_basket_freshness(Instant::now(), false).to_vec();
        let stale_count = freshness_list.iter().filter(|f| f.is_stale()).count();
        let valid_count = self.basket.items.len().saturating_sub(stale_count);

        let mut open = true;
        let mut remove_idx = None;
        let mut remove_all_stale = false;
        let mut clear_all = false;
        let mut refresh_freshness = false;
        let mut copy_md = false;
        let mut copy_md_valid_only = false;
        let mut copy_safe_ai = false;
        let mut copy_safe_ai_valid_only = false;

        egui::Window::new(format!(
            "政策证据摘录篮（{} 条）",
            self.basket.items.len()
        ))
        .open(&mut open)
        .default_size([600.0, 460.0])
        .show(ctx, |ui| {
            ui.horizontal_wrapped(|ui| {
                let has_items = !self.basket.items.is_empty();
                if ui
                    .add_enabled(has_items, egui::Button::new("复制规范引文 (Markdown)"))
                    .on_hover_text("自动附带文档标题、发文字号与页码/段号出处；若含旧版摘录将拦截提示")
                    .clicked()
                {
                    copy_md = true;
                }
                if ui
                    .add_enabled(
                        has_items,
                        egui::Button::new("复制安全 AI 上下文（自动剔除涉密）"),
                    )
                    .on_hover_text("自动跳过所有含涉密/内部资料标识的条目；若含旧版摘录将拦截提示")
                    .clicked()
                {
                    copy_safe_ai = true;
                }
                if stale_count > 0 {
                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new(format!("移除旧版摘录 ({stale_count})"))
                                    .color(ERROR),
                            )
                            .fill(WARN_BG)
                            .stroke(Stroke::new(1.0_f32, WARN_BORDER)),
                        )
                        .clicked()
                    {
                        remove_all_stale = true;
                    }
                    if valid_count > 0
                        && ui
                            .button(format!("仅复制最新有效项 ({valid_count})"))
                            .clicked()
                    {
                        copy_md_valid_only = true;
                    }
                }
                if ui
                    .add_enabled(has_items, egui::Button::new("重新核验状态"))
                    .on_hover_text("新鲜度默认缓存 5 秒避免高频磁盘访问，点击立即重新核验磁盘文件版本")
                    .clicked()
                {
                    refresh_freshness = true;
                }
                if ui
                    .add_enabled(has_items, egui::Button::new("清空摘录篮"))
                    .clicked()
                {
                    clear_all = true;
                }
            });
            if stale_count > 0 {
                ui.add_space(4.0);
                egui::Frame::new()
                    .fill(URGENCY_BG)
                    .stroke(Stroke::new(1.0_f32, WARN_BORDER))
                    .corner_radius(6)
                    .inner_margin(egui::Margin::symmetric(10, 6))
                    .show(ui, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                RichText::new(format!(
                                    "检测到 {stale_count} 条旧版摘录（原文件已变动或删除，非当前依据）。为防止误引过期依据，已禁止直接整篮复制。"
                                ))
                                .small()
                                .strong()
                                .color(ERROR),
                            );
                            if valid_count > 0
                                && ui.small_button("仅复制有效 AI 上下文").clicked()
                            {
                                copy_safe_ai_valid_only = true;
                            }
                        });
                    });
            }
            if let Some(warn) = &self.basket_warning {
                ui.add_space(4.0);
                ui.colored_label(ERROR, warn);
            }
            ui.separator();
            if self.basket.items.is_empty() {
                ui.label(
                    RichText::new("摘录篮为空。可在正文检索命中卡片中点击“加入摘录篮”收集原文与文号出处。")
                        .color(MUTED),
                );
            } else {
                egui::ScrollArea::vertical()
                    .id_salt("evidence_basket_scroll")
                    .show(ui, |ui| {
                        for (idx, item) in self.basket.items.iter().enumerate() {
                            let freshness = freshness_list
                                .get(idx)
                                .copied()
                                .unwrap_or(ClipFreshness::Unknown);
                            let is_stale = freshness.is_stale();
                            let frame_fill = if is_stale {
                                URGENCY_BG
                            } else if item.sensitive {
                                WARN_BG
                            } else {
                                BACKGROUND
                            };
                            let frame_stroke = if is_stale || item.sensitive {
                                WARN_BORDER
                            } else {
                                BORDER
                            };
                            egui::Frame::new()
                                .fill(frame_fill)
                                .stroke(Stroke::new(1.0_f32, frame_stroke))
                                .corner_radius(6)
                                .inner_margin(8)
                                .show(ui, |ui| {
                                    ui.horizontal_wrapped(|ui| {
                                        ui.strong(format!("{}. {}", idx + 1, item.doc_title));
                                        if let Some(badge) = freshness.stale_badge() {
                                            pill_badge(ui, badge, WARN_BG, ERROR);
                                        } else if freshness == ClipFreshness::Current {
                                            pill_badge(ui, "已核验最新", SOFT, ACCENT);
                                        }
                                        if let Some(doc_no) = &item.doc_no {
                                            pill_badge(ui, doc_no, SOFT, ACCENT);
                                        }
                                        if !item.location_label.is_empty() {
                                            pill_badge(
                                                ui,
                                                &item.location_label,
                                                Color32::WHITE,
                                                MUTED,
                                            );
                                        }
                                        if item.sensitive {
                                            pill_badge(ui, "含涉密/敏感标识", WARN_BG, ERROR);
                                        }
                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| {
                                                if ui.small_button("删除").clicked() {
                                                    remove_idx = Some(idx);
                                                }
                                            },
                                        );
                                    });
                                    ui.label(RichText::new(&item.excerpt).small().color(INK));
                                });
                            ui.add_space(6.0);
                        }
                    });
            }
        });

        self.show_basket = open;
        if let Some(idx) = remove_idx {
            self.basket.remove(idx);
            self.basket_warning = None;
            self.invalidate_basket_freshness_cache();
        }
        if remove_all_stale {
            let removed = self.basket.remove_stale();
            self.basket_warning = None;
            self.invalidate_basket_freshness_cache();
            self.notice = Some(format!("已移除 {removed} 条旧版摘录"));
        }
        if clear_all {
            self.basket.clear();
            self.basket_warning = None;
            self.invalidate_basket_freshness_cache();
            self.notice = Some("已清空政策证据摘录篮".into());
        }
        if refresh_freshness {
            let _ = self.ensure_basket_freshness(Instant::now(), true);
        }
        if copy_md {
            // 复制关键防呆：按需立即复核一次最新磁盘修订，既免每帧 stat 又杜绝误引旧版摘录。
            let live_stale_count = self
                .ensure_basket_freshness(Instant::now(), true)
                .iter()
                .filter(|f| f.is_stale())
                .count();
            if live_stale_count > 0 {
                self.basket_warning = Some(format!(
                    "已拦截复制：摘录篮包含 {live_stale_count} 条旧版摘录（原文件已变动或删除），不可作为当前有效依据静默复制。请先点击「移除旧版摘录」或「仅复制最新有效项」。"
                ));
            } else {
                let (md, exported, _) = self.basket.format_markdown_current_only();
                ctx.copy_text(md);
                self.basket_warning = None;
                self.notice = Some(format!(
                    "已复制 {exported} 条规范引文（Markdown 格式，含文号与位置出处）"
                ));
            }
        }
        if copy_md_valid_only {
            let _ = self.ensure_basket_freshness(Instant::now(), true);
            let (md, exported, skipped_stale) = self.basket.format_markdown_current_only();
            if exported == 0 {
                self.basket_warning =
                    Some("当前没有最新有效摘录可供复制，请先移除旧版摘录并重新采集。".into());
            } else {
                ctx.copy_text(md);
                self.basket_warning = None;
                self.notice = Some(format!(
                    "已仅复制 {exported} 条最新有效引文（已自动排除 {skipped_stale} 条旧版摘录）"
                ));
            }
        }
        if copy_safe_ai {
            let live_stale_count = self
                .ensure_basket_freshness(Instant::now(), true)
                .iter()
                .filter(|f| f.is_stale())
                .count();
            if live_stale_count > 0 {
                self.basket_warning = Some(format!(
                    "已拦截复制：摘录篮包含 {live_stale_count} 条旧版摘录，不可作为当前有效依据直接提供给 AI。请先点击「移除旧版摘录」或「仅复制有效 AI 上下文」。"
                ));
            } else {
                let (safe, _exported, skipped_sensitive, _) =
                    self.basket.format_safe_ai_context_current_only();
                ctx.copy_text(safe);
                self.basket_warning = None;
                self.notice = Some(format!(
                    "已复制安全 AI 上下文（已自动过滤 {skipped_sensitive} 条涉密条目）"
                ));
            }
        }
        if copy_safe_ai_valid_only {
            let _ = self.ensure_basket_freshness(Instant::now(), true);
            let (safe, exported, skipped_sensitive, skipped_stale) =
                self.basket.format_safe_ai_context_current_only();
            if exported == 0 {
                self.basket_warning = Some("没有可供复制的最新非涉密有效摘录。".into());
            } else {
                ctx.copy_text(safe);
                self.basket_warning = None;
                self.notice = Some(format!(
                    "已仅复制 {exported} 条最新有效 AI 上下文（排除 {skipped_stale} 条旧版、{skipped_sensitive} 条涉密）"
                ));
            }
        }
    }

    fn render_similar_window(&mut self, ctx: &egui::Context, profile: &Path) {
        let Some(modal) = &mut self.similar_modal else {
            return;
        };
        let mut open = modal.open;
        let mut requery_similar = false;
        let mut start_diff_path: Option<(String, Option<Location>)> = None;

        egui::Window::new("相似版本家族 & 本地段落 Diff")
            .open(&mut open)
            .default_size([740.0, 520.0])
            .show(ctx, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("基准文档：").strong());
                    ui.label(RichText::new(&modal.base_title).strong().color(ACCENT))
                        .on_hover_text(&modal.base_path);
                });
                ui.label(RichText::new(format_hit_location(&modal.base_path, &modal.base_location)).small().color(MUTED));
                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("SimHash 相似度阈值：").small().color(MUTED));
                    let prev = modal.max_distance;
                    ui.selectable_value(&mut modal.max_distance, 8, "严格 (≤8 bit)");
                    ui.selectable_value(&mut modal.max_distance, 16, "标准 (≤16 bit)");
                    ui.selectable_value(&mut modal.max_distance, 24, "宽松 (≤24 bit)");
                    if prev != modal.max_distance {
                        requery_similar = true;
                    }
                    ui.checkbox(&mut modal.only_changes, "仅看变更段落");
                });
                if let Some(error) = &modal.error {
                    ui.colored_label(ERROR, error);
                }
                ui.separator();

                if modal.loading_versions.is_some() {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label("正在基于 64 位 SimHash 检索同源版本家族…");
                    });
                } else if modal.versions.is_empty() {
                    ui.label(
                        RichText::new("当前阈值下未发现高度相似的历史/修订版本，可尝试切换为“宽松”阈值。")
                            .color(MUTED),
                    );
                } else {
                    ui.label(
                        RichText::new(format!(
                            "发现 {} 份同源相似文档（点击任意版本查看本地红绿段落 Diff）：",
                            modal.versions.len()
                        ))
                        .small()
                        .color(MUTED),
                    );
                    egui::ScrollArea::vertical()
                        .id_salt("similar_versions_list")
                        .max_height(145.0)
                        .show(ui, |ui| {
                            for ver in &modal.versions {
                                let sim_pct = simhash_similarity_percent(ver.distance);
                                let chosen = modal.selected_other.as_ref().is_some_and(|(p,l)| p == &ver.path && l == &ver.location);
                                let title = ver
                                    .title
                                    .as_deref()
                                    .filter(|t| !t.trim().is_empty())
                                    .unwrap_or_else(|| file_name_of(&ver.path));
                                let meta_tail = [
                                    ver.doc_no.as_deref(),
                                    ver.doc_date.as_deref(),
                                ]
                                .into_iter()
                                .flatten()
                                .collect::<Vec<_>>()
                                .join(" · ");
                                let label = if meta_tail.is_empty() {
                                    format!(
                                        "{title}  ·  相似度 {sim_pct:.0}% (汉明距离 {})",
                                        ver.distance
                                    )
                                } else {
                                    format!(
                                        "{title} [{meta_tail}]  ·  相似度 {sim_pct:.0}% (汉明距离 {})",
                                        ver.distance
                                    )
                                };
                                if ui
                                    .selectable_label(chosen, label)
                                    .on_hover_text(ver.location.as_ref().map(|l| format_hit_location(&ver.path,l)).unwrap_or_else(|| ver.path.clone()))
                                    .clicked()
                                {
                                    start_diff_path = Some((ver.path.clone(), ver.location.clone()));
                                }
                            }
                        });
                }

                ui.separator();
                if modal.loading_diff.is_some() {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label("正在计算两份文档的本地段落级 Diff…");
                    });
                } else if let Some(ops) = &modal.diff_ops {
                    let (ins, del, eq) = diff_counts(ops);
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new("段落级对比结果：").strong());
                        pill_badge(ui, &format!("+新增 {ins} 段"), DIFF_INS_BG, DIFF_INS_INK);
                        pill_badge(ui, &format!("-删除 {del} 段"), DIFF_DEL_BG, DIFF_DEL_INK);
                        pill_badge(ui, &format!("保留 {eq} 段"), BACKGROUND, MUTED);
                    });
                    ui.add_space(4.0);
                    egui::ScrollArea::vertical()
                        .id_salt("similar_diff_scroll")
                        .show(ui, |ui| {
                            for op in ops {
                                match op {
                                    DiffOp::Equal(text) if modal.only_changes => {
                                        let _ = text;
                                    }
                                    DiffOp::Equal(text) => {
                                        ui.label(
                                            RichText::new(format!("  {text}"))
                                                .small()
                                                .color(MUTED),
                                        );
                                    }
                                    DiffOp::Delete(text) => {
                                        egui::Frame::new()
                                            .fill(DIFF_DEL_BG)
                                            .corner_radius(4)
                                            .inner_margin(egui::Margin::symmetric(8, 4))
                                            .show(ui, |ui| {
                                                ui.label(
                                                    RichText::new(format!("- {text}"))
                                                        .color(DIFF_DEL_INK),
                                                );
                                            });
                                    }
                                    DiffOp::Insert(text) => {
                                        egui::Frame::new()
                                            .fill(DIFF_INS_BG)
                                            .corner_radius(4)
                                            .inner_margin(egui::Margin::symmetric(8, 4))
                                            .show(ui, |ui| {
                                                ui.label(
                                                    RichText::new(format!("+ {text}"))
                                                        .color(DIFF_INS_INK),
                                                );
                                            });
                                    }
                                }
                            }
                        });
                } else if !modal.versions.is_empty() {
                    ui.label(
                        RichText::new("请点击上方任意相似版本以展开红删绿增段落对比视图。").color(MUTED),
                    );
                }
            });

        modal.open = open;
        if requery_similar {
            start_similar_query(modal, profile, ctx);
        }
        if let Some((other_path, other_location)) = start_diff_path {
            modal.selected_other = Some((other_path.clone(), other_location.clone()));
            let base_location = modal.base_location.clone();
            modal.diff_ops = None;
            modal.error = None;
            let dir = profile.to_owned();
            let base = modal.base_path.clone();
            let ctx = ctx.clone();
            let (tx, rx) = mpsc::channel();
            thread::spawn(move || {
                let result = xs_content::diff_indexed_documents_at(
                    &dir,
                    &base,
                    Some(&base_location),
                    &other_path,
                    other_location.as_ref(),
                )
                .map_err(|error| format!("{error:#}"));
                let _ = tx.send(result);
                ctx.request_repaint();
            });
            modal.loading_diff = Some(rx);
        }
        if !modal.open {
            self.similar_modal = None;
        }
    }

    fn render_sensitive_window(&mut self, ctx: &egui::Context, profile: &Path) {
        if !self.show_sensitive_modal {
            return;
        }
        let mut open = true;
        let mut reload = false;
        let mut copy_report = false;
        let mut copy_path: Option<String> = None;

        egui::Window::new("涉密红线自查清单")
            .open(&mut open)
            .default_size([660.0, 440.0])
            .show(ctx, |ui| {
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .add_enabled(
                            self.sensitive_loading.is_none(),
                            egui::Button::new("重新扫描自查"),
                        )
                        .clicked()
                    {
                        reload = true;
                    }
                    if ui
                        .add_enabled(
                            !self.sensitive_records.is_empty(),
                            egui::Button::new("复制自查摘要"),
                        )
                        .clicked()
                    {
                        copy_report = true;
                    }
                    ui.label(
                        RichText::new(format!(
                            "当前检出 {} 份含涉密/内部敏感标识文档（按密级从高到低排序）",
                            self.sensitive_records.len()
                        ))
                        .small()
                        .color(if self.sensitive_records.is_empty() {
                            ACCENT
                        } else {
                            ERROR
                        }),
                    );
                });
                if let Some(error) = &self.sensitive_error {
                    ui.colored_label(ERROR, error);
                }
                ui.separator();
                if self.sensitive_loading.is_some() {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label("正在扫描本地正文索引中的涉密与敏感文档标识…");
                    });
                } else if self.sensitive_records.is_empty() {
                    ui.label(
                        RichText::new("自查通过：当前正文索引中未发现涉密或内部敏感标识文档。")
                            .color(ACCENT),
                    );
                } else {
                    egui::ScrollArea::vertical()
                        .id_salt("sensitive_audit_scroll")
                        .show(ui, |ui| {
                            for rec in &self.sensitive_records {
                                egui::Frame::new()
                                    .fill(WARN_BG)
                                    .stroke(Stroke::new(1.0_f32, WARN_BORDER))
                                    .corner_radius(6)
                                    .inner_margin(8)
                                    .show(ui, |ui| {
                                        ui.horizontal_wrapped(|ui| {
                                            pill_badge(
                                                ui,
                                                sensitivity_label(rec.sensitivity),
                                                Color32::WHITE,
                                                ERROR,
                                            );
                                            let title = rec
                                                .title
                                                .as_deref()
                                                .filter(|t| !t.trim().is_empty())
                                                .unwrap_or_else(|| file_name_of(&rec.path));
                                            ui.strong(title);
                                            if let Some(doc_no) = &rec.doc_no {
                                                pill_badge(ui, doc_no, SOFT, ACCENT);
                                            }
                                            if let Some(issuer) = &rec.issuer {
                                                pill_badge(ui, issuer, Color32::WHITE, MUTED);
                                            }
                                            if let Some(date) = &rec.doc_date {
                                                pill_badge(ui, date, Color32::WHITE, MUTED);
                                            }
                                            ui.with_layout(
                                                egui::Layout::right_to_left(egui::Align::Center),
                                                |ui| {
                                                    if ui.small_button("复制路径").clicked() {
                                                        copy_path = Some(rec.path.clone());
                                                    }
                                                },
                                            );
                                        });
                                        if let Some(evidence) = &rec.evidence {
                                            ui.label(
                                                RichText::new(format!("命中证据：{evidence}"))
                                                    .small()
                                                    .color(ERROR),
                                            );
                                        }
                                        ui.label(RichText::new(&rec.path).small().color(MUTED));
                                    });
                                ui.add_space(6.0);
                            }
                        });
                }
            });

        self.show_sensitive_modal = open;
        if reload {
            self.load_sensitive_audit(profile, ctx);
        }
        if let Some(path) = copy_path {
            ctx.copy_text(path);
            self.notice = Some("已复制敏感文档路径".into());
        }
        if copy_report {
            let mut summary = String::from("# 寻枢本机涉密红线自查清单\n\n");
            for (idx, rec) in self.sensitive_records.iter().enumerate() {
                summary.push_str(&format!(
                    "{}. [{}] {} · {} · 证据：{}\n",
                    idx + 1,
                    sensitivity_label(rec.sensitivity),
                    rec.path,
                    rec.doc_no.as_deref().unwrap_or("无文号"),
                    rec.evidence.as_deref().unwrap_or("密级标识"),
                ));
            }
            ctx.copy_text(summary);
            self.notice = Some("已复制涉密红线自查清单".into());
        }
    }

    fn render_shred_window(&mut self, ctx: &egui::Context, profile: &Path) {
        if !self.show_shred_modal {
            return;
        }
        let mut open = true;
        let mut execute = false;

        egui::Window::new("安全擦除正文索引（Shred）")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(460.0)
            .show(ctx, |ui| {
                ui.colored_label(
                    ERROR,
                    "高风险操作二次确认：该操作将对本机正文数据库及 WAL/元数据文件逐块覆写零字节并永久删除。",
                );
                ui.add_space(6.0);
                ui.label("• 适用场景：人员离职交接、涉密排查清理、终端移交与换机前防残留。");
                ui.label("• 安全边界：仅销毁寻枢数据目录内的正文索引副本，绝不修改或删除任何原始业务文档。");
                ui.add_space(8.0);
                ui.checkbox(
                    &mut self.shred_acknowledged,
                    "我已确认：立即覆写零字节并永久清除本机正文索引",
                );
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if self.shred_pending.is_some() {
                        ui.spinner();
                        ui.label("正在执行安全擦除…");
                    } else {
                        if ui
                            .add_enabled(
                                self.shred_acknowledged,
                                egui::Button::new(
                                    RichText::new("确认执行安全擦除").color(Color32::WHITE),
                                )
                                .fill(ERROR),
                            )
                            .clicked()
                        {
                            execute = true;
                        }
                        if ui.button("取消").clicked() {
                            self.show_shred_modal = false;
                            self.shred_acknowledged = false;
                        }
                    }
                });
            });

        if !open && self.shred_pending.is_none() {
            self.show_shred_modal = false;
            self.shred_acknowledged = false;
        }
        if execute {
            self.start_shred(profile, ctx);
        }
    }
}

impl Drop for Pane {
    fn drop(&mut self) {
        self.cancel_build();
    }
}

fn start_similar_query(modal: &mut SimilarModal, profile: &Path, ctx: &egui::Context) {
    modal.error = None;
    modal.versions.clear();
    modal.diff_ops = None;
    modal.selected_other = None;
    let dir = profile.to_owned();
    let base_path = modal.base_path.clone();
    let base_location = modal.base_location.clone();
    let max_distance = modal.max_distance;
    let ctx = ctx.clone();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let result = xs_content::find_similar_versions_at(
            &dir,
            &base_path,
            Some(&base_location),
            max_distance,
        )
        .map_err(|error| format!("{error:#}"));
        let _ = tx.send(result);
        ctx.request_repaint();
    });
    modal.loading_versions = Some(rx);
}

fn render_gov_badges(ui: &mut egui::Ui, gov: &GovMeta) {
    ui.horizontal_wrapped(|ui| {
        if gov.sensitivity != SensitivityLevel::None {
            let label = format!("敏感/涉密警示：{}", sensitivity_label(gov.sensitivity));
            let resp = pill_badge(ui, &label, Color32::WHITE, ERROR);
            if let Some(evidence) = &gov.sensitivity_evidence {
                resp.on_hover_text(format!("命中依据：{evidence}"));
            }
        }
        if let Some(urgency) = &gov.urgency {
            pill_badge(ui, urgency, URGENCY_BG, URGENCY_INK);
        }
        if let Some(doc_no) = &gov.doc_no {
            pill_badge(ui, doc_no, Color32::WHITE, ACCENT);
        }
        if let Some(issuer) = &gov.issuer {
            pill_badge(ui, issuer, Color32::WHITE, INK);
        }
        if let Some(doc_date) = &gov.doc_date {
            pill_badge(ui, doc_date, Color32::WHITE, MUTED);
        }
    });
}

fn pill_badge(ui: &mut egui::Ui, text: &str, fill: Color32, color: Color32) -> egui::Response {
    egui::Frame::new()
        .fill(fill)
        .stroke(Stroke::new(1.0_f32, BORDER))
        .corner_radius(5)
        .inner_margin(egui::Margin::symmetric(6, 2))
        .show(ui, |ui| ui.label(RichText::new(text).small().color(color)))
        .response
}

fn clip_from_hit(hit: &ContentHit) -> CitationClip {
    let gov = hit.gov.as_ref();
    let doc_title = gov
        .and_then(|g| g.title.as_deref())
        .filter(|t| !t.trim().is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| file_name_of(&hit.path).to_owned());
    let recorded_at_unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    CitationClip {
        path: hit.path.clone(),
        doc_title,
        doc_no: gov.and_then(|g| g.doc_no.clone()),
        location_label: location_label(&hit.location),
        excerpt: hit.snippet.clone(),
        sensitive: gov.is_some_and(|g| g.sensitivity.is_sensitive()),
        file_revision: Some(*hit.revision()),
        recorded_at_unix,
    }
}

fn file_name_of(path: &str) -> &str {
    Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(path)
}

fn sensitivity_label(level: SensitivityLevel) -> &'static str {
    match level {
        SensitivityLevel::None => "公开/非密",
        SensitivityLevel::Internal => "内部资料",
        SensitivityLevel::Secret => "秘密",
        SensitivityLevel::Confidential => "机密",
        SensitivityLevel::TopSecret => "绝密",
    }
}

pub(crate) fn dead_letter_reason_label(code: &str) -> &'static str {
    match code {
        "needs_ocr" => "待 OCR 识别",
        "locked" => "暂时被占用",
        "empty_text" => "空文本/无可读正文",
        "ocr_model_unavailable" => "OCR 模型不可用",
        "encrypted" => "已加密受保护",
        "oversized" => "超出大小上限",
        "timeout" => "解析超时",
        "unsupported" => "格式暂不支持",
        "cloud_placeholder" => "云盘占位符（未下载）",
        "unauthorized" => "未在授权范围",
        "corrupted" => "文件结构损坏",
        _ => "抽取异常",
    }
}

/// 保留带空格的引号短语及引号筛选值，避免改写普通关键词。
fn query_tokens(query: &str) -> Vec<&str> {
    let mut tokens = Vec::new();
    let mut start = None;
    let mut quoted = false;
    for (idx, c) in query.char_indices() {
        if c.is_whitespace() && !quoted {
            if let Some(first) = start.take() {
                tokens.push(&query[first..idx]);
            }
            continue;
        }
        start.get_or_insert(idx);
        if c == '"' {
            quoted = !quoted;
        }
    }
    if let Some(first) = start {
        tokens.push(&query[first..]);
    }
    tokens
}

fn is_facet_token(token: &str, prefix: &str) -> bool {
    token
        .split_once(':')
        .is_some_and(|(key, _)| key.eq_ignore_ascii_case(prefix))
}

fn active_facet_value<'a>(query: &'a str, prefix: &str) -> Option<&'a str> {
    query_tokens(query)
        .into_iter()
        .rev()
        .find(|token| is_facet_token(token, prefix))
        .and_then(|token| token.split_once(':'))
        .map(|(_, value)| value.trim_matches('"'))
}

/// 将同一单选分面替换为新的值。原有年份、机关和密级等条件不会隐性叠加。
pub(crate) fn append_facet_token(query: &mut String, prefix: &str, value: &str) {
    let value = value.trim();
    let mut tokens = query_tokens(query);
    tokens.retain(|part| !is_facet_token(part, prefix));
    let mut next = tokens.join(" ");
    if !value.is_empty() {
        if !next.is_empty() {
            next.push(' ');
        }
        if value.chars().any(char::is_whitespace) {
            next.push_str(&format!("{prefix}:\"{value}\""));
        } else {
            next.push_str(&format!("{prefix}:{value}"));
        }
    }
    *query = next;
}

/// 根据 64 位 SimHash 汉明距离换算百分比相似度。
fn simhash_similarity_percent(distance: u32) -> f64 {
    let clamped = distance.min(64) as f64;
    ((64.0 - clamped) / 64.0) * 100.0
}

fn diff_counts(ops: &[DiffOp]) -> (usize, usize, usize) {
    let mut inserts = 0usize;
    let mut deletes = 0usize;
    let mut equals = 0usize;
    for op in ops {
        match op {
            DiffOp::Insert(_) => inserts += 1,
            DiffOp::Delete(_) => deletes += 1,
            DiffOp::Equal(_) => equals += 1,
        }
    }
    (inserts, deletes, equals)
}

/// 判断正文工作台是否应当触发一次结果有效性后台校验（收到发布通知/手动刷新，或达到 30s 健康间隔）。
fn should_run_content_validation(
    validation_requested: bool,
    next_validation: Option<Instant>,
    now: Instant,
) -> bool {
    validation_requested || next_validation.is_some_and(|next| now >= next)
}

/// 根据视口逻辑高度决定公文分面筛选条默认是否展开（低于 580pt 时默认折叠，确保矮屏可直达结果与预览）。
fn should_default_open_facets(viewport_height: f32) -> bool {
    !viewport_height.is_finite() || viewport_height >= SHORT_WORKBENCH_HEIGHT
}

/// 弹性分配正文工作台结果列表与底部“命中预览”的高度，确保 667×440 与 911×512 下预览区始终可见可操作。
fn compute_workbench_heights(available_h: f32, has_selected_hit: bool) -> (f32, f32) {
    if !has_selected_hit {
        return (available_h.clamp(120.0, 420.0), 0.0);
    }
    if available_h >= 340.0 {
        let list_h = (available_h * 0.50).clamp(140.0, 320.0);
        let preview_h = (available_h - list_h - 14.0).max(150.0);
        (list_h, preview_h)
    } else {
        let list_h = (available_h * 0.42).clamp(92.0, 160.0);
        let preview_h = (available_h - list_h - 10.0).max(115.0);
        (list_h, preview_h)
    }
}

/// 规范化用于结果身份比对的外层完整路径（Windows 下折叠大小写并统一正斜杠）。
pub(crate) fn normalize_path_identity(path: &str) -> String {
    if let Some(norm) = crate::query_plan::normalize_compare_key(path) {
        return norm;
    }
    let slash = path.trim().replace('\\', "/");
    if cfg!(windows) {
        slash.to_lowercase()
    } else {
        slash
    }
}

/// 提取归档内成员的规范化相对路径（例如 `附件/细则.docx` 或 `外层.zip!/内层/细则.docx`）；
/// 普通文件与 DOCX 辅助部件返回 `None`。
pub(crate) fn archive_member_entry_path(path: &str, location: &Location) -> Option<String> {
    if !is_archive_member_location(path, location) {
        return None;
    }
    let mut entries = Vec::new();
    let mut cur = location;
    while let Location::ArchiveEntry { entry, inner } = cur {
        let normalized: String = entry
            .replace('\\', "/")
            .split('/')
            .filter(|seg| !seg.is_empty() && *seg != ".")
            .collect::<Vec<_>>()
            .join("/");
        if !normalized.is_empty() {
            entries.push(normalized);
        }
        cur = inner.as_ref();
    }
    if entries.is_empty() {
        return None;
    }
    Some(entries.join("!/"))
}

/// 基于规范化完整外层路径与可选归档成员路径构造全局唯一结果身份，杜绝跨目录同名归档碰撞。
pub(crate) fn location_identity(path: &str, location: &Location) -> String {
    let outer = normalize_path_identity(path);
    match archive_member_entry_path(path, location) {
        Some(entry) => format!("{outer}!/{entry}"),
        None => outer,
    }
}

/// 刷新、展开和恢复选中项时严格区分跨目录同名归档及同一归档内的不同文档。
pub(crate) fn result_identity(hit: &ContentHit) -> String {
    location_identity(&hit.path, &hit.location)
}

/// 搜索结果以实际成员名为标题，容器路径另列在定位信息中。
pub(crate) fn result_title(hit: &ContentHit) -> &str {
    let mut name = file_name_of(&hit.path);
    let mut location = &hit.location;
    while let Location::ArchiveEntry { entry, inner } = location {
        if is_docx_aux_entry(name, entry) {
            break;
        }
        name = file_name_of(entry);
        location = inner;
    }
    name
}

/// 将 `xs_content::Location`（含嵌套归档与邮件分区）格式化为可读中文定位标签。
pub(crate) fn location_label(location: &Location) -> String {
    match location {
        Location::Text { line: 0 } => "仅收录名称".into(),
        Location::Text { line } => format!("第 {line} 行"),
        Location::Paragraph { number: 0 } => "文档元信息".into(),
        Location::Paragraph { number } => format!("第 {number} 段"),
        Location::Slide { number } => format!("第 {number} 张幻灯片"),
        Location::Page { number } => format!("第 {number} 页"),
        Location::PageRegion {
            number,
            image,
            x,
            y,
            ..
        } => format!("第 {number} 页 · 图片 {image} · 坐标 {x}, {y}"),
        Location::ImageRegion { x, y, .. } => format!("图片文字 · 坐标 {x}, {y}"),
        Location::Cell { sheet, address } => format!("工作表 {sheet} · {address}"),
        Location::ArchiveEntry { entry, inner } => {
            format!("归档内: {entry} · {}", location_label(inner))
        }
        Location::MailSection { section } => format!("邮件: {section}"),
    }
}

/// 面向融合列表与实时预览栏的紧凑位置标签：压缩包显示 `报送包.7z › 细则.docx · 第 2 段`。
pub(crate) fn format_hit_location(path: &str, location: &Location) -> String {
    match location {
        Location::ArchiveEntry { entry, inner } => {
            let archive_name = file_name_of(path);
            let nested = format_inner_archive_location(entry, inner);
            format!("{archive_name} › {nested}")
        }
        _ => location_label(location),
    }
}

fn format_inner_archive_location(entry: &str, inner: &Location) -> String {
    match inner {
        Location::ArchiveEntry {
            entry: sub,
            inner: sub_inner,
        } => format!(
            "{entry} › {}",
            format_inner_archive_location(sub, sub_inner)
        ),
        _ => format!("{entry} · {}", location_label(inner)),
    }
}

/// 判断给定路径与定位的命中来源短标签（供同名文件区分：`正文` / `页眉` / `页脚` / `脚注` / `尾注` / `批注` / `压缩包成员` / `OCR` / `表格` / `邮件`）。
pub(crate) fn hit_source_label(path: &str, location: &Location) -> &'static str {
    match location {
        Location::ArchiveEntry { entry, .. } => {
            if is_docx_aux_entry(path, entry) {
                if entry.starts_with("页眉(") {
                    "页眉"
                } else if entry.starts_with("页脚(") {
                    "页脚"
                } else if entry == "脚注" {
                    "脚注"
                } else if entry == "尾注" {
                    "尾注"
                } else if entry == "批注" {
                    "批注"
                } else {
                    "正文"
                }
            } else {
                "压缩包成员"
            }
        }
        Location::PageRegion { .. } | Location::ImageRegion { .. } => "OCR",
        Location::Cell { .. } => "表格",
        Location::MailSection { section } => {
            if section.contains("附件") {
                "邮件附件"
            } else {
                "邮件"
            }
        }
        Location::Slide { .. } => "幻灯片",
        Location::Text { .. } | Location::Paragraph { .. } | Location::Page { .. } => "正文",
    }
}

/// 判断是否为 Word（DOCX 等）内部辅助部件（页眉/页脚/脚注/尾注/批注），此类文档应直接打开原文档而非视为压缩包。
pub(crate) fn is_docx_aux_entry(path: &str, entry: &str) -> bool {
    let ext = Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    let is_word = matches!(ext.as_str(), "docx" | "docm" | "dotx" | "dotm");
    let is_aux = entry.starts_with("页眉(")
        || entry.starts_with("页脚(")
        || matches!(entry, "脚注" | "尾注" | "批注");
    is_word && is_aux
}

/// 判断给定路径与定位是否属于真正的压缩包/归档内成员（排除 DOCX 页眉/页脚/脚注/尾注/批注辅助部件）。
pub(crate) fn is_archive_member_location(path: &str, location: &Location) -> bool {
    match location {
        Location::ArchiveEntry { entry, .. } => !is_docx_aux_entry(path, entry),
        _ => false,
    }
}

/// 为归档内成员命中构造可复制的包内路径，例如 `2026年度综合报送材料.7z!/附件/细则.docx`。
/// 对非归档文档或 DOCX 辅助部件返回 `None`。
pub(crate) fn format_archive_member_copy_path(path: &str, location: &Location) -> Option<String> {
    archive_member_entry_path(path, location)
        .map(|entry| format!("{}!/{entry}", file_name_of(path)))
}

/// 获取指定文档第 `loc_idx` 处命中的 `Location`，越界或无多处列表时回退到主定位 `hit.location`。
pub(crate) fn hit_location_at(hit: &ContentHit, loc_idx: usize) -> &Location {
    hit.all_locations.get(loc_idx).unwrap_or(&hit.location)
}

/// 统一 `F3` / `Shift+F3` 步进：文档内有多处命中时优先在同文档 `all_locations` 逐处跳转，到达边界后再切下一篇/上一篇文档。
pub(crate) fn step_hit_and_location(
    doc_idx: usize,
    loc_idx: usize,
    doc_loc_counts: &[usize],
    forward: bool,
) -> (usize, usize) {
    if doc_loc_counts.is_empty() {
        return (0, 0);
    }
    let cur_doc = doc_idx.min(doc_loc_counts.len() - 1);
    let cur_count = doc_loc_counts[cur_doc].max(1);
    let cur_loc = loc_idx.min(cur_count - 1);
    if forward {
        if cur_loc + 1 < cur_count {
            (cur_doc, cur_loc + 1)
        } else {
            ((cur_doc + 1) % doc_loc_counts.len(), 0)
        }
    } else if cur_loc > 0 {
        (cur_doc, cur_loc - 1)
    } else {
        let prev_doc = if cur_doc == 0 {
            doc_loc_counts.len() - 1
        } else {
            cur_doc - 1
        };
        let prev_count = doc_loc_counts[prev_doc].max(1);
        (prev_doc, prev_count - 1)
    }
}

fn extract_workbench_highlight_terms(raw_query: &str) -> Vec<String> {
    let mut terms = Vec::new();
    for raw in raw_query.split_whitespace() {
        let tok = raw.trim_matches(|c| matches!(c, '"' | '<' | '>' | '(' | ')' | '!'));
        if tok.is_empty()
            || tok.contains(':')
            || matches!(
                tok.to_ascii_uppercase().as_str(),
                "AND" | "OR" | "NOT" | "|"
            )
            || tok.to_ascii_uppercase().starts_with("NEAR/")
        {
            continue;
        }
        terms.push(tok.to_owned());
    }
    terms
}

/// 使用暖黄高亮（`HIGHLIGHT_BG` / `HIGHLIGHT_INK`）渲染正文命中摘录。
pub(crate) fn highlight_snippet_job(hit: &ContentHit, font_size: f32) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    let normal = TextFormat {
        font_id: FontId::proportional(font_size),
        color: INK,
        ..Default::default()
    };
    let highlighted = TextFormat {
        color: HIGHLIGHT_INK,
        background: HIGHLIGHT_BG,
        ..normal.clone()
    };
    let mut end = 0;
    for range in &hit.highlights {
        let (Some(before), Some(found)) = (
            hit.snippet.get(end..range.start),
            hit.snippet.get(range.start..range.end),
        ) else {
            continue;
        };
        job.append(before, 0.0, normal.clone());
        job.append(found, 0.0, highlighted.clone());
        end = range.end;
    }
    job.append(&hit.snippet[end..], 0.0, normal);
    job
}

/// 在实时预览正文中按关键词列表做不区分 ASCII 大小写的暖黄高亮。
pub(crate) fn highlight_terms_job(
    text: &str,
    terms: &[String],
    font_size: f32,
) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    let normal = TextFormat {
        font_id: FontId::proportional(font_size),
        color: INK,
        ..Default::default()
    };
    let highlighted = TextFormat {
        color: HIGHLIGHT_INK,
        background: HIGHLIGHT_BG,
        ..normal.clone()
    };
    let clean_terms: Vec<String> = terms
        .iter()
        .map(|t| t.trim().to_ascii_lowercase())
        .filter(|t| !t.is_empty())
        .collect();
    if clean_terms.is_empty() {
        job.append(text, 0.0, normal);
        return job;
    }

    // 使用字节级安全查找（仅对 ASCII 做 lowercase，保持 UTF-8 字节边界与原字符串长度完全一致）。
    let lower_bytes: Vec<u8> = text.bytes().map(|b| b.to_ascii_lowercase()).collect();
    let mut spans: Vec<(usize, usize)> = Vec::new();
    for term in &clean_terms {
        let needle = term.as_bytes();
        if needle.is_empty() || needle.len() > lower_bytes.len() {
            continue;
        }
        let mut pos = 0usize;
        while pos + needle.len() <= lower_bytes.len() {
            if &lower_bytes[pos..pos + needle.len()] == needle
                && text.is_char_boundary(pos)
                && text.is_char_boundary(pos + needle.len())
            {
                spans.push((pos, pos + needle.len()));
                pos += needle.len();
            } else {
                pos += 1;
            }
        }
    }
    if spans.is_empty() {
        job.append(text, 0.0, normal);
        return job;
    }
    spans.sort_by_key(|&(s, e)| (s, std::cmp::Reverse(e)));
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(spans.len());
    for (s, e) in spans {
        if let Some(last) = merged.last_mut() {
            if s <= last.1 {
                last.1 = last.1.max(e);
                continue;
            }
        }
        merged.push((s, e));
    }

    let mut cursor = 0usize;
    for (s, e) in merged {
        if s > cursor {
            job.append(&text[cursor..s], 0.0, normal.clone());
        }
        job.append(&text[s..e], 0.0, highlighted.clone());
        cursor = e;
    }
    if cursor < text.len() {
        job.append(&text[cursor..], 0.0, normal);
    }
    job
}

fn preview(hit: &ContentHit) -> egui::text::LayoutJob {
    highlight_snippet_job(hit, 14.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_refresh_does_not_freeze_empty_name_or_small_office_queries() {
        let defer =
            |n, bulk| should_defer_passive_inline_refresh(true, true, true, true, n, false, bulk);
        assert!(!defer(0, true));
        assert!(!defer(15, true));
        assert!(defer(50, true));
        assert!(!defer(50, false));
        assert!(defer(BROAD_QUERY_RESULT_THRESHOLD, false));
    }

    #[test]
    fn location_label_formats_archive_entry_and_mail_section() {
        let nested = Location::ArchiveEntry {
            entry: "附件/预算明细.xlsx".into(),
            inner: Box::new(Location::Cell {
                sheet: "汇总".into(),
                address: "B12".into(),
            }),
        };
        assert_eq!(
            location_label(&nested),
            "归档内: 附件/预算明细.xlsx · 工作表 汇总 · B12"
        );
        let mail = Location::MailSection {
            section: "body".into(),
        };
        assert_eq!(location_label(&mail), "邮件: body");
    }

    #[test]
    fn append_facet_token_replaces_single_value_and_quotes_spaces() {
        let mut q = String::from("乡村振兴");
        append_facet_token(&mut q, "issuer", "财政部");
        assert_eq!(q, "乡村振兴 issuer:财政部");
        append_facet_token(&mut q, "issuer", "财政部");
        assert_eq!(q, "乡村振兴 issuer:财政部");
        append_facet_token(&mut q, "docdate", "2026");
        assert_eq!(q, "乡村振兴 issuer:财政部 docdate:2026");
        append_facet_token(&mut q, "issuer", "省 发改委");
        assert_eq!(q, "乡村振兴 docdate:2026 issuer:\"省 发改委\"");
        append_facet_token(&mut q, "docdate", "2025");
        assert_eq!(q, "乡村振兴 issuer:\"省 发改委\" docdate:2025");
        assert_eq!(active_facet_value(&q, "issuer"), Some("省 发改委"));
        let mut q =
            String::from("\"docdate:2024 原句\" DOCDate:2025 docdate:2026 issuer:\"省 发改委\"");
        append_facet_token(&mut q, "docdate", "2027");
        assert_eq!(q, "\"docdate:2024 原句\" issuer:\"省 发改委\" docdate:2027");
        append_facet_token(&mut q, "issuer", "");
        assert_eq!(q, "\"docdate:2024 原句\" docdate:2027");
    }

    #[test]
    fn editing_query_invalidates_queued_request_and_resets_result_page() {
        let mut pane = Pane::default();
        pane.id = 42;
        pane.query = "新的关键词".into();
        pane.last_query = "旧查询".into();
        pane.pending = Some(SearchRequest {
            id: 42,
            query: pane.last_query.clone(),
            offset: 60,
            mode: SearchMode::Lexical,
            exclude_sensitive: false,
            match_scope: MatchScope::Document,
            container_scope: ContainerScope::All,
            path_prefixes: None,
            ext_filter: None,
            file_filter: None,
        });
        pane.offset = 60;
        pane.page_input = 3;
        pane.selected = 5;
        pane.focus_loc_idx = 2;
        pane.refresh_after_search = true;
        pane.invalidate_query_edit();
        assert_eq!(pane.query, "新的关键词");
        assert_ne!(pane.id, 42);
        assert!(pane.pending.is_none());
        assert!(pane.results.is_none());
        assert_eq!(
            (
                pane.offset,
                pane.page_input,
                pane.selected,
                pane.focus_loc_idx
            ),
            (0, 1, 0, 0)
        );
        assert!(!pane.refresh_after_search);
    }

    #[test]
    fn diff_counts_and_simhash_similarity_are_accurate() {
        let ops = vec![
            DiffOp::Equal("第一条".into()),
            DiffOp::Delete("旧标准".into()),
            DiffOp::Insert("新标准".into()),
            DiffOp::Insert("补充条款".into()),
        ];
        assert_eq!(diff_counts(&ops), (2, 1, 1));
        assert!((simhash_similarity_percent(0) - 100.0).abs() < 1e-6);
        assert!((simhash_similarity_percent(16) - 75.0).abs() < 1e-6);
        assert!((simhash_similarity_percent(80) - 0.0).abs() < 1e-6);
    }

    #[test]
    fn build_inline_search_request_passes_path_prefixes_ext_file_filter_and_container_scope() {
        let prefixes = vec![r"D:\项目\财务".to_owned()];
        let exts = vec!["pdf".to_owned(), "ofd".to_owned()];
        let req = build_inline_search_request(
            7,
            "云帆台账",
            8,
            Some(&prefixes),
            Some(&exts),
            Some("size:>1GB dm:2026-01-01..2026-12-31"),
            MatchScope::Document,
            ContainerScope::ArchivesOnly,
        );
        assert_eq!(req["id"], 7);
        assert_eq!(req["method"], "search");
        assert_eq!(req["query"], "云帆台账");
        assert_eq!(req["options"]["limit"], 8);
        assert_eq!(req["options"]["match_scope"], "document");
        assert_eq!(req["options"]["container_scope"], "archives_only");
        assert_eq!(req["options"]["path_prefixes"], json!([r"D:\项目\财务"]));
        assert_eq!(req["options"]["ext_filter"], json!(["pdf", "ofd"]));
        assert_eq!(
            req["options"]["file_filter"],
            json!("size:>1GB dm:2026-01-01..2026-12-31")
        );

        // 反序列化为 xs_content::SearchOptions 验证协议 100% 兼容
        let parsed: xs_content::SearchOptions =
            serde_json::from_value(req["options"].clone()).unwrap();
        assert_eq!(parsed.path_prefixes, Some(prefixes));
        assert_eq!(parsed.ext_filter, Some(exts));
        assert_eq!(
            parsed.file_filter.as_deref(),
            Some("size:>1GB dm:2026-01-01..2026-12-31")
        );
        assert_eq!(parsed.match_scope, MatchScope::Document);
        assert_eq!(parsed.container_scope, ContainerScope::ArchivesOnly);

        // 空过滤集合 `Some(&[])` 必须原样保留为 `[]`，绝不可省略退化为不限制！
        let empty_filter = build_inline_search_request(
            9,
            "云帆台账",
            8,
            Some(&[]),
            Some(&[]),
            None,
            MatchScope::Segment,
            ContainerScope::FilesOnly,
        );
        let parsed_empty: xs_content::SearchOptions =
            serde_json::from_value(empty_filter["options"].clone()).unwrap();
        assert_eq!(parsed_empty.path_prefixes, Some(Vec::new()));
        assert_eq!(parsed_empty.ext_filter, Some(Vec::new()));
        assert_eq!(parsed_empty.file_filter, None);
        assert_eq!(parsed_empty.match_scope, MatchScope::Segment);
        assert_eq!(parsed_empty.container_scope, ContainerScope::FilesOnly);

        // None 时不写入多余字段，默认 container_scope 为 all
        let plain = build_inline_search_request(
            8,
            "报告",
            5,
            None,
            None,
            None,
            MatchScope::Document,
            ContainerScope::All,
        );
        assert_eq!(plain["options"]["container_scope"], "all");
        assert!(plain["options"].get("path_prefixes").is_none());
        assert!(plain["options"].get("ext_filter").is_none());
        assert!(plain["options"].get("file_filter").is_none());
    }

    #[test]
    fn inline_content_invalidate_for_publication_and_filter_changes_force_requery() {
        let mut search = InlineContentSearch::default();
        search.schedule(
            "蓝鲸新材料".into(),
            8,
            None,
            None,
            Some("size:>1KB".into()),
            MatchScope::Document,
            ContainerScope::All,
            true,
        );
        assert!(search.is_busy());
        assert!(!search.has_completed());
        // 模拟首次查询完成（命中 0 条，代次 1）
        search.due = None;
        search.loading = false;
        search.completed = true;
        search.last_generation = 1;
        search.published_generation = 1;
        assert!(search.has_completed());

        // 同代次相同查询（含相同 file_filter 与 container_scope）命中缓存，不会重新触发
        search.schedule(
            "蓝鲸新材料".into(),
            8,
            None,
            None,
            Some("size:>1KB".into()),
            MatchScope::Document,
            ContainerScope::All,
            true,
        );
        assert!(!search.loading);
        assert!(search.due.is_none());

        // 切换容器筛选（文件夹内 / 压缩包内）必须立即打破缓存并刷新
        search.schedule(
            "蓝鲸新材料".into(),
            8,
            None,
            None,
            Some("size:>1KB".into()),
            MatchScope::Document,
            ContainerScope::ArchivesOnly,
            true,
        );
        assert!(search.loading);
        assert!(search.due.is_some());
        assert_eq!(search.container_scope, ContainerScope::ArchivesOnly);

        // 模拟完成后，修改 file_filter 必须打破缓存并重新触发查询
        search.due = None;
        search.loading = false;
        search.completed = true;
        search.schedule(
            "蓝鲸新材料".into(),
            8,
            None,
            None,
            Some("size:>1GB".into()),
            MatchScope::Document,
            ContainerScope::ArchivesOnly,
            true,
        );
        assert!(search.loading);
        assert!(search.due.is_some());

        // 模拟完成，再测试新代次 2 发布使小查询缓存失效并自动重查
        search.due = None;
        search.loading = false;
        search.completed = true;
        search.invalidate_for_publication(2);
        search.schedule_with_options(
            "蓝鲸新材料".into(),
            8,
            None,
            None,
            Some("size:>1GB".into()),
            MatchScope::Document,
            ContainerScope::ArchivesOnly,
            Duration::from_millis(120),
            true,
            false,
            true,
        );
        assert!(search.loading);
        assert!(search.due.is_some());
    }

    #[test]
    fn silent_name_refresh_keeps_identical_inflight_body_query() {
        let mut search = InlineContentSearch::default();
        search.schedule_with_options(
            "蓝鲸".into(),
            8,
            None,
            None,
            None,
            MatchScope::Document,
            ContainerScope::All,
            Duration::ZERO,
            false,
            false,
            false,
        );
        let id = search.id;
        search.due = None;
        search.active = Some(id);
        search.invalidate_for_publication(2);
        search.schedule_with_options(
            "蓝鲸".into(),
            8,
            None,
            None,
            None,
            MatchScope::Document,
            ContainerScope::All,
            Duration::ZERO,
            true,
            false,
            true,
        );
        assert_eq!(search.id, id);
        assert_eq!(search.active, Some(id));
        assert!(search.due.is_none());
        // 上一次小查询完成后，待刷新的新正文代次在非 bulk_sync 下仍能发起新的请求。
        search.active = None;
        search.loading = false;
        search.completed = true;
        search.schedule_with_options(
            "蓝鲸".into(),
            8,
            None,
            None,
            None,
            MatchScope::Document,
            ContainerScope::All,
            Duration::ZERO,
            true,
            false,
            true,
        );
        assert_ne!(search.id, id);
        assert!(search.due.is_some());
    }

    #[test]
    fn bulk_refresh_coalesces_small_queries_and_defers_broad_results() {
        let mut search = InlineContentSearch {
            query: "party".into(),
            limit: 8,
            total: 4000,
            completed: true,
            last_generation: 1,
            published_generation: 1,
            started_at: Some(Instant::now() - Duration::from_secs(120)),
            match_scope: MatchScope::Document,
            container_scope: ContainerScope::All,
            ..Default::default()
        };
        let passive_refresh = |s: &mut InlineContentSearch, bulk_sync: bool| {
            s.schedule_with_options(
                "party".into(),
                8,
                None,
                None,
                None,
                MatchScope::Document,
                ContainerScope::All,
                Duration::ZERO,
                true,
                bulk_sync,
                true,
            )
        };
        // 即使距离上次查询已经超过 120s，静止宽查询收到新代次发布时也绝不自动循环重查！
        search.invalidate_for_publication(2);
        passive_refresh(&mut search, false);
        assert!(!search.is_busy());
        assert!(!search.loading);
        assert!(search.due.is_none());
        assert!(search.stale_updates_available);

        // 连续再来多个新代次，仍然保持静止不自动重查，仅维持 stale_updates_available = true
        search.invalidate_for_publication(3);
        passive_refresh(&mut search, true);
        assert!(!search.is_busy());
        assert!(search.stale_updates_available);

        // 用户手动点击刷新：立即发起一次重查并清除提示标志
        search.refresh_now();
        assert!(search.loading);
        assert!(search.due.is_some());
        assert!(!search.stale_updates_available);

        // 小查询在补扫期间自动跟进新代次，同一时间只能有一项工作
        let mut small_bulk = InlineContentSearch {
            query: "通知".into(),
            limit: 8,
            total: 12,
            completed: true,
            last_generation: 1,
            published_generation: 1,
            match_scope: MatchScope::Document,
            container_scope: ContainerScope::All,
            ..Default::default()
        };
        small_bulk.invalidate_for_publication(2);
        small_bulk.schedule_with_options(
            "通知".into(),
            8,
            None,
            None,
            None,
            MatchScope::Document,
            ContainerScope::All,
            Duration::ZERO,
            true,
            true,
            true,
        );
        assert!(small_bulk.is_busy());
        assert!(!small_bulk.stale_updates_available);
        let queued_id = small_bulk.id;
        small_bulk.invalidate_for_publication(3);
        small_bulk.schedule_with_options(
            "通知".into(),
            8,
            None,
            None,
            None,
            MatchScope::Document,
            ContainerScope::All,
            Duration::ZERO,
            true,
            true,
            true,
        );
        assert_eq!(small_bulk.id, queued_id);
        assert!(small_bulk.due.is_some());

        // 当用户切换筛选（如容器改为压缩包内）立即执行，不受延后拦截
        small_bulk.schedule_with_options(
            "通知".into(),
            8,
            None,
            None,
            None,
            MatchScope::Document,
            ContainerScope::ArchivesOnly,
            Duration::ZERO,
            false,
            true,
            true,
        );
        assert!(small_bulk.loading);
        assert!(!small_bulk.stale_updates_available);
        small_bulk.clear();
        assert!(!small_bulk.stale_updates_available);
    }

    #[test]
    fn inline_content_new_input_invalidates_old_reply_before_debounce() {
        let old_id = 7;
        let (commands, _command_rx) = mpsc::sync_channel(8);
        let (reply_tx, replies) = mpsc::sync_channel(8);
        let mut search = InlineContentSearch {
            client: Some(Client {
                child: None,
                commands,
                replies,
                ready: true,
            }),
            id: old_id,
            active: Some(old_id),
            query: "旧正文".into(),
            ..Default::default()
        };
        search.schedule_with_options(
            "新正文".into(),
            8,
            None,
            None,
            None,
            MatchScope::Document,
            ContainerScope::All,
            Duration::from_secs(10),
            false,
            false,
            false,
        );
        reply_tx
            .send(Reply::Search(old_id, Err("旧请求的错误".into())))
            .unwrap();
        assert!(!search.poll(Path::new("."), &egui::Context::default()));
        assert!(search.active.is_none());
        assert!(search.error.is_none());
        assert!(search.loading);
        assert!(search.due.is_some());
    }

    #[test]
    fn dead_letter_reason_labels_cover_all_r27_categories() {
        assert_eq!(dead_letter_reason_label("needs_ocr"), "待 OCR 识别");
        assert_eq!(dead_letter_reason_label("locked"), "暂时被占用");
        assert_eq!(dead_letter_reason_label("empty_text"), "空文本/无可读正文");
        assert_eq!(
            dead_letter_reason_label("ocr_model_unavailable"),
            "OCR 模型不可用"
        );
        assert_eq!(
            dead_letter_reason_label("cloud_placeholder"),
            "云盘占位符（未下载）"
        );
        assert_eq!(dead_letter_reason_label("oversized"), "超出大小上限");
        assert_eq!(dead_letter_reason_label("encrypted"), "已加密受保护");
        assert_eq!(dead_letter_reason_label("corrupted"), "文件结构损坏");
        assert_eq!(dead_letter_reason_label("unsupported"), "格式暂不支持");
        assert_eq!(dead_letter_reason_label("unknown_code"), "抽取异常");
    }

    #[test]
    fn basket_freshness_uses_five_second_cache_and_invalidates_on_mutation() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("依据.txt");
        std::fs::write(&file, "第一版内容").unwrap();
        let rev = FileRevision::at_path(&file).unwrap();

        let mut pane = Pane::default();
        pane.basket.add(CitationClip {
            path: file.to_string_lossy().into_owned(),
            doc_title: "依据.txt".into(),
            doc_no: None,
            location_label: "第 1 行".into(),
            excerpt: "第一版内容".into(),
            sensitive: false,
            file_revision: Some(rev),
            recorded_at_unix: 0,
        });
        let t0 = Instant::now();
        assert_eq!(
            pane.ensure_basket_freshness(t0, false),
            &[ClipFreshness::Current]
        );
        // 磁盘文件在 2 秒内发生变化：在 5 秒 TTL 内走缓存不触发每帧同步磁盘 stat
        std::fs::write(&file, "第二版内容，长度已变").unwrap();
        assert_eq!(
            pane.ensure_basket_freshness(t0 + Duration::from_secs(2), false),
            &[ClipFreshness::Current]
        );
        // 超过 5 秒后惰性刷新，立即识别为已变动
        assert_eq!(
            pane.ensure_basket_freshness(t0 + Duration::from_secs(6), false),
            &[ClipFreshness::Modified]
        );
        // 强制按需刷新（如复制前或手动点击核验）立刻刷新，无须等待 TTL
        std::fs::remove_file(&file).unwrap();
        assert_eq!(
            pane.ensure_basket_freshness(t0 + Duration::from_secs(6), true),
            &[ClipFreshness::Missing]
        );
    }

    #[test]
    fn describe_revision_mismatch_distinguishes_modified_from_removed() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("公文.txt");
        std::fs::write(&file, "版本一").unwrap();
        let rev = FileRevision::at_path(&file).unwrap();
        assert_eq!(describe_revision_mismatch(&file, rev), None);

        std::fs::write(&file, "版本二：内容已修改").unwrap();
        let modified_msg = describe_revision_mismatch(&file, rev).unwrap();
        assert!(modified_msg.contains("原文件已修改（待更新）"));
        assert!(!modified_msg.contains("原文件已移除"));

        std::fs::remove_file(&file).unwrap();
        let removed_msg = describe_revision_mismatch(&file, rev).unwrap();
        assert!(removed_msg.contains("原文件已移除"));
        assert!(!removed_msg.contains("原文件已修改（待更新）"));
    }

    #[test]
    fn pane_broad_query_defers_passive_refresh_until_bulk_sync_ends() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        let mut pane = Pane::default();
        pane.query = "party".into();
        pane.last_query = "party".into();
        pane.results = Some(Arc::new(
            serde_json::from_value(json!({
                "generation": 1,
                "mode": "lexical",
                "indexed_total": 2500,
                "omitted_stale": 0,
                "hits": [],
                "scope_token": "tok",
                "settings_revision": FileRevision::at_path(tmp.path()).unwrap(),
                "catalog_revision": FileRevision::at_path(tmp.path()).unwrap()
            }))
            .unwrap(),
        ));
        pane.refresh_after_search = true;
        // 宽查询静止收到新代次：不自动发新请求，改为置位 stale_updates_available
        pane.refresh_results_if_idle(tmp.path(), &ctx, true, false);
        assert!(pane.pending.is_none());
        assert!(!pane.refresh_after_search);
        assert!(pane.stale_updates_available);
    }

    #[test]
    fn load_location_preview_checked_returns_stale_when_disk_revision_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("通知.txt");
        std::fs::write(&file, "第一版正文：旧关键词甲").unwrap();
        let old_rev = FileRevision::at_path(&file).unwrap();
        let cancel = AtomicBool::new(false);
        let loc = Location::Text { line: 1 };

        // 修订一致时正常返回 Ready
        let ok =
            load_location_preview_checked(&file, old_rev, &["旧关键词甲".into()], &loc, &cancel);
        assert!(matches!(ok, LocationPreviewOutcome::Ready(_)));

        // 修改磁盘文件后，用旧修订请求必须返回 Stale，绝不混拼新正文与旧摘录
        std::fs::write(&file, "第二版正文：已彻底替换的新内容，长度变化").unwrap();
        let stale =
            load_location_preview_checked(&file, old_rev, &["旧关键词甲".into()], &loc, &cancel);
        assert!(matches!(stale, LocationPreviewOutcome::Stale(_)));

        // 删除文件后同样返回 Stale
        std::fs::remove_file(&file).unwrap();
        let missing =
            load_location_preview_checked(&file, old_rev, &["旧关键词甲".into()], &loc, &cancel);
        assert!(matches!(missing, LocationPreviewOutcome::Stale(_)));
    }

    #[test]
    fn content_form_three_state_preserves_speed_mode_and_never_widens_scope() {
        let root_a = if cfg!(windows) {
            r"C:\Alpha"
        } else {
            "/tmp/alpha"
        };
        let root_b = if cfg!(windows) {
            r"C:\Beta"
        } else {
            "/tmp/beta"
        };
        let base = Settings {
            mode: xs_platform::SpeedMode::FastService,
            roots: vec![Scope {
                path: root_a.into(),
                extensions: Some(vec!["pdf".into(), "docx".into()]),
                smart_excludes: false,
            }],
            content_roots: vec![Scope::new(root_b)],
            content_enabled: true,
            content_mode: Some(ContentScopeMode::Independent),
            ..Settings::default()
        };

        // 独立模式保留独立正文目录，不并入文件名根，且不覆盖 SpeedMode
        let form_ind = Form::from_settings(&base);
        assert_eq!(form_ind.content_mode, ContentScopeMode::Independent);
        let saved_ind = form_ind.settings(&base).unwrap();
        assert_eq!(saved_ind.mode, xs_platform::SpeedMode::FastService);
        assert_eq!(saved_ind.content_roots.len(), 1);
        assert_eq!(saved_ind.content_roots[0].path, root_b);

        // 切换为跟随文件名范围：完整同步路径、扩展名白名单与 smart_excludes
        let mut form_follow = form_ind;
        form_follow.content_mode = ContentScopeMode::FollowName;
        let saved_follow = form_follow.settings(&base).unwrap();
        assert_eq!(saved_follow.mode, xs_platform::SpeedMode::FastService);
        assert_eq!(
            saved_follow.content_mode,
            Some(ContentScopeMode::FollowName)
        );
        assert_eq!(saved_follow.content_roots, saved_follow.roots);

        // 关闭模式：关闭正文与 OCR
        let mut form_off = Form::from_settings(&saved_follow);
        form_off.content_mode = ContentScopeMode::Disabled;
        form_off.ocr = true;
        let saved_off = form_off.settings(&saved_follow).unwrap();
        assert!(!saved_off.content_enabled);
        assert!(!saved_off.ocr_enabled);
        assert_eq!(saved_off.content_mode, Some(ContentScopeMode::Disabled));
    }

    #[test]
    fn hit_source_label_identifies_body_aux_archive_and_ocr() {
        assert_eq!(
            hit_source_label(r"D:\财务\a.txt", &Location::Text { line: 1 }),
            "正文"
        );
        assert_eq!(
            hit_source_label(
                r"D:\公文\通知.docx",
                &Location::ArchiveEntry {
                    entry: "页眉(header1.xml)".into(),
                    inner: Box::new(Location::Paragraph { number: 1 }),
                }
            ),
            "页眉"
        );
        assert_eq!(
            hit_source_label(
                r"D:\公文\通知.docx",
                &Location::ArchiveEntry {
                    entry: "页脚(footer1.xml)".into(),
                    inner: Box::new(Location::Paragraph { number: 1 }),
                }
            ),
            "页脚"
        );
        assert_eq!(
            hit_source_label(
                r"D:\报送\材料.zip",
                &Location::ArchiveEntry {
                    entry: "清册.txt".into(),
                    inner: Box::new(Location::Text { line: 3 }),
                }
            ),
            "压缩包成员"
        );
        assert_eq!(
            hit_source_label(
                r"D:\扫描\相片.png",
                &Location::ImageRegion {
                    x: 10,
                    y: 20,
                    width: 100,
                    height: 30,
                }
            ),
            "OCR"
        );
    }

    #[test]
    fn archive_member_detection_distinguishes_archives_from_docx_aux_parts() {
        let zip_loc = Location::ArchiveEntry {
            entry: "附件/细则.docx".into(),
            inner: Box::new(Location::Paragraph { number: 3 }),
        };
        assert!(is_archive_member_location(
            r"D:\报送\2026年度综合报送材料.7z",
            &zip_loc
        ));
        assert_eq!(
            format_archive_member_copy_path(r"D:\报送\2026年度综合报送材料.7z", &zip_loc)
                .as_deref(),
            Some("2026年度综合报送材料.7z!/附件/细则.docx")
        );

        // DOCX 页眉/页脚/脚注/尾注/批注辅助部件不视为归档包，仍按原文档打开
        for aux_entry in [
            "页眉(header1.xml)",
            "页脚(footer1.xml)",
            "脚注",
            "尾注",
            "批注",
        ] {
            let docx_aux = Location::ArchiveEntry {
                entry: aux_entry.into(),
                inner: Box::new(Location::Paragraph { number: 1 }),
            };
            assert!(
                !is_archive_member_location(r"D:\公文\通知.docx", &docx_aux),
                "DOCX 辅助部件 {aux_entry} 不应被当作压缩包成员"
            );
            assert_eq!(
                format_archive_member_copy_path(r"D:\公文\通知.docx", &docx_aux),
                None
            );
        }
    }

    #[test]
    fn step_hit_and_location_advances_within_document_before_switching_documents() {
        // 第 0 篇有 3 处命中，第 1 篇有 1 处命中，第 2 篇有 2 处命中
        let counts = [3usize, 1, 2];
        assert_eq!(step_hit_and_location(0, 0, &counts, true), (0, 1));
        assert_eq!(step_hit_and_location(0, 1, &counts, true), (0, 2));
        // 到第 0 篇末尾后切到第 1 篇第 0 处
        assert_eq!(step_hit_and_location(0, 2, &counts, true), (1, 0));
        // 第 1 篇仅 1 处，直接切到第 2 篇第 0 处
        assert_eq!(step_hit_and_location(1, 0, &counts, true), (2, 0));
        assert_eq!(step_hit_and_location(2, 0, &counts, true), (2, 1));
        // 环回第 0 篇第 0 处
        assert_eq!(step_hit_and_location(2, 1, &counts, true), (0, 0));

        // 反向 Shift+F3：优先同文档回退，跨文档回到上一篇最后一处
        assert_eq!(step_hit_and_location(0, 2, &counts, false), (0, 1));
        assert_eq!(step_hit_and_location(1, 0, &counts, false), (0, 2));
        assert_eq!(step_hit_and_location(0, 0, &counts, false), (2, 1));
    }

    #[test]
    fn result_identity_distinguishes_same_name_archives_across_directories() {
        let tmp = tempfile::tempdir().unwrap();
        let sample = tmp.path().join("sample.zip");
        std::fs::write(&sample, b"fixture").unwrap();
        let rev = FileRevision::at_path(&sample).unwrap();

        let loc_a = Location::ArchiveEntry {
            entry: r"附件\通知.docx".into(),
            inner: Box::new(Location::Paragraph { number: 2 }),
        };
        let loc_b = Location::ArchiveEntry {
            entry: "附件/通知.docx".into(),
            inner: Box::new(Location::Paragraph { number: 5 }),
        };
        let hit_a: ContentHit = serde_json::from_value(json!({
            "path": r"D:\A\材料.zip",
            "location": loc_a,
            "score": 1.0,
            "snippet": "通知",
            "highlights": [],
            "revision": rev
        }))
        .unwrap();
        let hit_b: ContentHit = serde_json::from_value(json!({
            "path": r"D:\B\材料.zip",
            "location": loc_b,
            "score": 1.0,
            "snippet": "通知",
            "highlights": [],
            "revision": rev
        }))
        .unwrap();
        let hit_a_slash: ContentHit = serde_json::from_value(json!({
            "path": "d:/a/材料.zip",
            "location": Location::ArchiveEntry {
                entry: "附件/通知.docx".into(),
                inner: Box::new(Location::Paragraph { number: 1 }),
            },
            "score": 1.0,
            "snippet": "通知",
            "highlights": [],
            "revision": rev
        }))
        .unwrap();

        assert_ne!(
            result_identity(&hit_a),
            result_identity(&hit_b),
            "不同目录的同名压缩包同名成员绝不可发生身份碰撞"
        );
        assert_eq!(
            result_identity(&hit_a),
            result_identity(&hit_a_slash),
            "同一归档成员的不同斜杠与大小写写法必须规范化为同一身份"
        );
        assert_eq!(result_identity(&hit_a), "d:/a/材料.zip!/附件/通知.docx");
        assert_eq!(result_identity(&hit_b), "d:/b/材料.zip!/附件/通知.docx");
        // 面向用户复制格式保持友好可读
        assert_eq!(
            format_archive_member_copy_path(&hit_a.path, &hit_a.location).as_deref(),
            Some("材料.zip!/附件/通知.docx")
        );
    }

    #[test]
    fn workbench_validation_and_short_viewport_adaptation_behave_accurately() {
        let now = Instant::now();
        // 刚返回结果尚未到 30s 且无发布触发时，绝不立即反复触发 validate_response
        assert!(!should_run_content_validation(false, None, now));
        assert!(!should_run_content_validation(
            false,
            Some(now + Duration::from_secs(29)),
            now
        ));
        // 收到新代次发布通知或到达 30s 健康间隔时触发一次校验
        assert!(should_run_content_validation(true, None, now));
        assert!(should_run_content_validation(
            false,
            Some(now),
            now + Duration::from_secs(1)
        ));

        // 矮屏（< 580pt，如 667×440 与 911×512）默认折叠公文分面，高屏默认展开
        assert!(!should_default_open_facets(440.0));
        assert!(!should_default_open_facets(512.0));
        assert!(!should_default_open_facets(579.0));
        assert!(should_default_open_facets(580.0));
        assert!(should_default_open_facets(768.0));

        // 矮屏下列表与底部命中预览均保留清晰可视高度
        let (list_short, preview_short) = compute_workbench_heights(220.0, true);
        assert!((92.0..=160.0).contains(&list_short));
        assert!(preview_short >= 115.0);
        let (list_tall, preview_tall) = compute_workbench_heights(520.0, true);
        assert!((140.0..=320.0).contains(&list_tall));
        assert!(preview_tall >= 150.0);
    }
}
