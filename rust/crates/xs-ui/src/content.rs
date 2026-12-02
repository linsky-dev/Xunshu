//! 正文工作台通过独立 CLI 查询进程访问索引，抽取另由受限 worker 完成。
use anyhow::{ensure, Context as _, Result};
use eframe::egui::{self, Color32, FontId, RichText, TextFormat};
use serde_json::{json, Value};
use std::{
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
use xs_content::{BuildReport, ContentHit, Location, SearchMode, SearchResponse};
use xs_platform::{Scope, Settings};

use crate::{desktop, ACCENT, BACKGROUND, BORDER, ERROR, INK, MUTED};

const MAX_REPLY_BYTES: usize = 8 * 1024 * 1024;
const VALIDATION_INTERVAL: Duration = Duration::from_millis(500);
const VALIDATION_TIMEOUT: Duration = Duration::from_secs(2);
// 给词法结果至少一个绘制帧，语义计算不占用第一批正文的查询时间。
const SEMANTIC_AFTER_LEXICAL: Duration = Duration::from_millis(35);

struct Validation {
    id: u64,
    deadline: Instant,
    receiver: Receiver<bool>,
}

struct DocumentPreview {
    response: Arc<SearchResponse>,
    row: usize,
    cancel: Arc<AtomicBool>,
    receiver: Receiver<Result<Vec<ContentHit>, String>>,
    result: Option<Result<Vec<ContentHit>, String>>,
    at: usize,
}

impl Drop for DocumentPreview {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}

impl Validation {
    fn poll(&self, now: Instant) -> Option<bool> {
        if now >= self.deadline {
            return Some(false);
        }
        match self.receiver.try_recv() {
            Ok(valid) => Some(valid),
            Err(TryRecvError::Disconnected) => Some(false),
            Err(TryRecvError::Empty) => None,
        }
    }
}

fn sibling(name: &str) -> Result<PathBuf> {
    let path =
        std::env::current_exe()?.with_file_name(format!("{name}{}", std::env::consts::EXE_SUFFIX));
    xs_platform::validate_local_path(&path, false).context("正文组件未找到，请修复安装")?;
    Ok(path)
}

enum Reply {
    Ready,
    Search(u64, Result<Box<SearchResponse>, String>),
    Failed(String),
}

struct Client {
    child: Child,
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
            child,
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
        let _ = self.child.kill();
        let _ = self.child.wait();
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
    enabled: bool,
    follows_roots: bool,
    roots: String,
    ocr: bool,
    semantic: bool,
}

impl Form {
    fn from_settings(settings: &Settings) -> Self {
        Self {
            enabled: settings.content_enabled,
            follows_roots: settings.content_follows_roots || !settings.content_enabled,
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
        settings.content_enabled = self.enabled;
        settings.content_follows_roots = self.enabled && self.follows_roots;
        settings.ocr_enabled = self.enabled && self.ocr;
        settings.semantic_enabled = self.enabled && self.semantic;
        if settings.content_follows_roots {
            ensure!(!settings.roots.is_empty(), "请先设置文件收录范围");
            settings.content_roots.clone_from(&settings.roots);
        } else if self.enabled {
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
        settings.validate()?;
        Ok(settings)
    }
}

struct SearchRequest {
    id: u64,
    query: String,
    offset: usize,
    mode: SearchMode,
}

type BuildResult = Result<BuildReport, String>;

#[derive(Default)]
pub struct Pane {
    client: Option<Client>,
    form: Option<Form>,
    query: String,
    page_size: usize,
    extension_filter: Option<xs_content::ExtensionFilter>,
    next_watch: Option<Instant>,
    automatic_watch: bool,
    offset: usize,
    id: u64,
    active: Option<(u64, SearchMode)>,
    pending: Option<SearchRequest>,
    refine_at: Option<Instant>,
    refinement_error: Option<String>,
    results: Option<Arc<SearchResponse>>,
    keyboard_row: Option<usize>,
    document_preview: Option<DocumentPreview>,
    preview_open: bool,
    notice: Option<String>,
    error: Option<String>,
    build: Option<(Arc<AtomicBool>, Receiver<BuildResult>)>,
    watch_status: Option<Receiver<(bool, String)>>,
    next_validation: Option<Instant>,
    validation: Option<Validation>,
    mode: SearchMode,
    model_check: Option<Receiver<bool>>,
    models_ready: Option<bool>,
}

impl Pane {
    pub fn start(
        &mut self,
        query: String,
        profile: &Path,
        ctx: &egui::Context,
        extension_filter: Option<xs_content::ExtensionFilter>,
        quick: bool,
        semantic: bool,
    ) {
        self.query = query;
        self.extension_filter = extension_filter;
        self.mode = if semantic && self.extension_filter.is_none() {
            SearchMode::Hybrid
        } else {
            SearchMode::Lexical
        };
        self.page_size = if quick { 2 } else { 3 };
        desktop::limit_text(&mut self.query, 1024);
        if let Err(error) = self.search(profile, ctx, 0) {
            self.error = Some(format!("无法查询正文：{error:#}"));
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

    pub fn release(&mut self) {
        self.document_preview = None;
        self.preview_open = false;
        self.client = None;
        self.active = None;
        self.pending = None;
        self.refine_at = None;
        self.refinement_error = None;
        self.keyboard_row = None;
        self.results = None;
        self.validation = None;
        self.next_validation = None;
    }

    pub fn cancel_build(&self) {
        if let Some((cancel, _)) = &self.build {
            cancel.store(true, Ordering::Release);
        }
    }

    fn launch(&mut self) -> Result<()> {
        let Some(client) = &self.client else {
            return Ok(());
        };
        if !client.ready || self.active.is_some() {
            return Ok(());
        }
        if let Some(request) = self.pending.take() {
            client.send(
                json!({"id":request.id,"method":"search","query":request.query,"mode":request.mode,
                "options":{"offset":request.offset,"limit":self.page_size,"extension_filter":self.extension_filter}}),
            )?;
            self.active = Some((request.id, request.mode));
            self.offset = request.offset;
        }
        Ok(())
    }

    fn search(&mut self, profile: &Path, ctx: &egui::Context, offset: usize) -> Result<()> {
        let query = self.query.trim();
        ensure!(!query.is_empty(), "请输入正文关键词");
        if self.client.is_none() {
            self.client = Some(Client::spawn(profile, ctx)?);
        }
        self.id = self.id.wrapping_add(1).max(2);
        self.keyboard_row = None;
        self.results = None;
        self.validation = None;
        self.next_validation = None;
        self.refine_at = None;
        self.refinement_error = None;
        self.error = None;
        self.pending = Some(SearchRequest {
            id: self.id,
            query: query.into(),
            offset,
            mode: if offset == 0 {
                SearchMode::Lexical
            } else {
                self.mode
            },
        });
        if let Some((active, _)) = self.active {
            self.client
                .as_ref()
                .unwrap()
                .send(json!({"id":0,"method":"cancel","request_id":active}))?;
        }
        self.launch()
    }

    fn accept_result(
        &mut self,
        id: u64,
        result: Result<Box<SearchResponse>, String>,
        now: Instant,
    ) {
        let Some((active, mode)) = self.active.filter(|(active, _)| *active == id) else {
            return;
        };
        self.active = None;
        if self.id != active {
            return;
        }
        match result {
            Ok(response) => {
                let selected = self.selected_path();
                self.keyboard_row =
                    selected.and_then(|path| response.hits.iter().position(|hit| hit.path == path));
                self.results = Some(Arc::from(response));
                self.validation = None;
                self.next_validation = None;
                if self.offset == 0
                    && self.mode == SearchMode::Hybrid
                    && mode == SearchMode::Lexical
                {
                    self.refine_at = Some(now + SEMANTIC_AFTER_LEXICAL);
                }
            }
            Err(error) if mode == SearchMode::Hybrid && self.results.is_some() => {
                self.refinement_error = Some(error);
            }
            Err(error) => self.error = Some(error),
        }
    }

    fn queue_refinement(&mut self, ctx: &egui::Context, now: Instant) {
        if let Some(due) = self.refine_at {
            if now < due {
                ctx.request_repaint_after(due - now);
            } else {
                self.refine_at = None;
                self.pending = Some(SearchRequest {
                    id: self.id,
                    query: self.query.trim().to_owned(),
                    offset: 0,
                    mode: SearchMode::Hybrid,
                });
            }
        }
    }

    fn rebuild(&mut self, profile: &Path, ctx: &egui::Context) -> Result<()> {
        let worker = sibling("xs-content-worker")?;
        let cancel = Arc::new(AtomicBool::new(false));
        let stop = cancel.clone();
        let (tx, rx) = mpsc::channel();
        let profile = profile.to_owned();
        let ctx = ctx.clone();
        thread::spawn(move || {
            let report =
                xs_content::rebuild(&profile, &worker, &stop).map_err(|error| format!("{error:#}"));
            let _ = tx.send(report);
            ctx.request_repaint();
        });
        self.release();
        self.build = Some((cancel, rx));
        self.notice = Some("正在收录已授权目录中的正文…".into());
        self.error = None;
        Ok(())
    }

    fn watch(&mut self, profile: &Path, ctx: &egui::Context) -> Result<()> {
        ensure!(self.build.is_none(), "正文任务已在运行");
        let worker = sibling("xs-content-worker")?;
        let cancel = Arc::new(AtomicBool::new(false));
        let stop = cancel.clone();
        let (tx, rx) = mpsc::channel();
        let (status_tx, status_rx) = mpsc::sync_channel(4);
        let profile = profile.to_owned();
        let ctx = ctx.clone();
        thread::spawn(move || {
            let outcome = xs_content::watch_changes(&profile, &worker, &stop, |report| {
                if report.cancelled {
                    return;
                }
                let ok = report.published
                    && report.durable
                    && report.complete
                    && report.request_warning.is_none();
                let status = if ok {
                    format!(
                        "实时监控中 · {} · 更新 {} · 删除 {} · 代次 {}",
                        if report.scope_reconciled {
                            "全范围校准"
                        } else {
                            "局部更新"
                        },
                        report.updated_documents,
                        report.removed_documents,
                        report.generation.unwrap_or_default()
                    )
                } else {
                    format!(
                        "实时收录暂未完成（{} 项失败），将重试。{}",
                        report.failed,
                        report
                            .failures
                            .first()
                            .map(|f| f.error.as_str())
                            .unwrap_or("请检查持久化及访问权限")
                    )
                };
                let _ = status_tx.try_send((ok, status));
                ctx.request_repaint();
            })
            .map_err(|error| format!("实时收录已停止：{error:#}"));
            let _ = tx.send(outcome.map(|()| BuildReport {
                cancelled: true,
                ..BuildReport::default()
            }));
            ctx.request_repaint();
        });
        self.build = Some((cancel, rx));
        self.watch_status = Some(status_rx);
        self.notice = Some("正在启动正文实时监控和完整校准…".into());
        self.error = None;
        Ok(())
    }

    pub fn update(&mut self, profile: &Path, ctx: &egui::Context) {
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
        let mut failure = None;
        let mut search_replies = Vec::new();
        if let Some(client) = &mut self.client {
            for reply in client.replies.try_iter() {
                match reply {
                    Reply::Ready => client.ready = true,
                    Reply::Failed(error) => failure = Some(error),
                    Reply::Search(id, result) => search_replies.push((id, result)),
                }
            }
        }
        let now = Instant::now();
        for (id, result) in search_replies {
            self.accept_result(id, result, now);
        }
        self.queue_refinement(ctx, now);
        if let Err(error) = self.launch() {
            failure = Some(error.to_string());
        }
        if let Some(error) = failure {
            self.release();
            self.error = Some(error);
        }
        if let Some(status) = &self.watch_status {
            for (ok, message) in status.try_iter() {
                if ok {
                    self.notice = Some(message);
                    self.error = None;
                } else {
                    self.notice = None;
                    self.error = Some(message);
                }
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
                let was_watching = self.watch_status.take().is_some();
                self.automatic_watch = false;
                match result {
                    Ok(report) if report.cancelled => {
                        self.notice = Some(
                            if was_watching {
                                "正文实时监控已停止，已提交的索引保留"
                            } else {
                                "已取消正文收录，原索引保持不变"
                            }
                            .into(),
                        )
                    }
                    Ok(report) if report.published => {
                        self.notice = Some(if report.unchanged_snapshot {
                            format!(
                                "正文索引已是最新 · {} 份文档 · 代次 {} 保持不变",
                                report.documents,
                                report.generation.unwrap_or_default()
                            )
                        } else {
                            format!(
                                "正文差分索引已发布 · {} 份文档 · 重新抽取 {} · 删除 {} · 复用 {}{}",
                                report.documents,
                                report.updated_documents,
                                report.removed_documents,
                                report.reused_documents,
                                if report.resumed_checkpoint { " · 已从检查点恢复" } else { "" }
                            )
                        })
                    }
                    Ok(report) => {
                        let detail = report.failures.first().map_or_else(
                            || "请检查授权范围、扫描错误或文件占用后重试".to_owned(),
                            |first| format!("首个失败文件：{} · {}", first.path, first.error),
                        );
                        self.notice = None;
                        self.error = Some(format!(
                            "正文索引未发布（{} 项失败），原索引保持不变。{}{}",
                            report.failed,
                            detail,
                            if report.checkpoints_written > 0 {
                                " · 已保存成功文档的检查点，可修复后重试"
                            } else {
                                ""
                            }
                        ));
                    }
                    Err(error) => {
                        self.notice = None;
                        self.error = Some(error);
                    }
                }
            }
        }
        if let Some(validation) = &self.validation {
            if let Some(valid) = validation.poll(Instant::now()) {
                let id = validation.id;
                self.validation = None;
                if id == self.id && !valid {
                    self.results = None;
                    self.error = Some("正文授权、文件或索引复核失败或超时，请重新搜索".into());
                }
            }
        }
        if let Some(response) = self.results.as_ref().filter(|_| {
            self.validation.is_none()
                && self
                    .next_validation
                    .is_none_or(|next| Instant::now() >= next)
        }) {
            let response = response.clone();
            let profile = profile.to_owned();
            let ctx = ctx.clone();
            let id = self.id;
            let (tx, rx) = mpsc::channel();
            let now = Instant::now();
            self.validation = Some(Validation {
                id,
                deadline: now + VALIDATION_TIMEOUT,
                receiver: rx,
            });
            self.next_validation = Some(now + VALIDATION_INTERVAL);
            thread::spawn(move || {
                let _ = tx.send(xs_content::validate_response(&profile, &response).is_ok());
                ctx.request_repaint();
            });
        }
        if self.results.is_some() {
            ctx.request_repaint_after(VALIDATION_INTERVAL);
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
        if !settings.semantic_enabled
            && matches!(self.mode, SearchMode::Semantic | SearchMode::Hybrid)
        {
            self.mode = SearchMode::Lexical;
            self.release();
        }
        ui.label(RichText::new("正文收录").size(26.0).strong().color(INK));
        ui.label(RichText::new("已收录的正文会出现在主窗口与快捷搜索。").color(MUTED));
        if let Some(coverage) = xs_content::coverage(profile) {
            let status = if coverage.complete {
                "上次全范围校准完成".to_owned()
            } else {
                format!("上次校准仅覆盖可读文档 · {} 项无法收录", coverage.failed)
            };
            ui.label(RichText::new(status).small().color(MUTED));
        } else if settings.content_enabled && settings.content_follows_roots {
            ui.label(RichText::new("后台正在准备索引").small().color(MUTED));
        }
        ui.add_space(14.0);
        let mut start_build = false;
        let mut start_watch = false;
        ui.horizontal(|ui| {
            if ui
                .add_enabled(!saving, egui::Button::new("正文收录范围"))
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
                if ui
                    .button(if self.watch_status.is_some() {
                        "停止实时监控"
                    } else {
                        "取消收录"
                    })
                    .clicked()
                {
                    self.cancel_build();
                }
                ui.spinner();
            } else if ui
                .add_enabled(
                    !saving && settings.content_enabled && !settings.content_follows_roots,
                    egui::Button::new("更新正文索引"),
                )
                .clicked()
            {
                start_build = true;
            }
            if ui
                .add_enabled(
                    !saving
                        && settings.content_enabled
                        && !settings.content_follows_roots
                        && self.build.is_none(),
                    egui::Button::new("启动实时收录"),
                )
                .on_hover_text("仅在当前应用运行时监听已授权范围；停止后下次启动先完整校准")
                .clicked()
            {
                start_watch = true;
            }
        });
        if !saving
            && self.build.is_none()
            && ui
                .button("清除未发布任务")
                .on_hover_text("只清理未完成的正文收录进度和变更队列，正式索引和用户文件不受影响")
                .clicked()
        {
            match xs_content::discard_pending_work(profile) {
                Ok(()) => {
                    self.error = None;
                    self.notice = Some("未发布任务已清除".into());
                }
                Err(error) => self.error = Some(error.to_string()),
            }
        }
        if start_watch {
            if let Err(error) = self.watch(profile, ui.ctx()) {
                self.error = Some(error.to_string());
            }
        }
        if start_build {
            if let Err(error) = self.rebuild(profile, ui.ctx()) {
                self.error = Some(error.to_string());
            }
        }
        if let Some(form) = &mut self.form {
            let mut dismiss = false;
            egui::Frame::new()
                .fill(BACKGROUND)
                .stroke(egui::Stroke::new(1.0_f32, BORDER))
                .inner_margin(14)
                .show(ui, |ui| {
                    ui.checkbox(&mut form.enabled, "启用正文收录");
                    if form.enabled {
                        ui.checkbox(&mut form.follows_roots, "跟随文件收录范围");
                        if !form.follows_roots {
                            ui.label("输入本地绝对路径，每行一个目录。");
                            ui.add(
                                egui::TextEdit::multiline(&mut form.roots)
                                    .desired_width(f32::INFINITY)
                                    .desired_rows(3),
                            );
                        }
                        let models_ready = self.models_ready == Some(true);
                        ui.horizontal(|ui| {
                            ui.add_enabled(
                                models_ready || form.ocr,
                                egui::Checkbox::new(&mut form.ocr, "识别图片和扫描 PDF"),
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
                                    change = Some(candidate);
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
        if let Some(error) = &self.error {
            ui.colored_label(ERROR, error);
        }
        if let Some(notice) = &self.notice {
            ui.label(RichText::new(notice).small().color(MUTED));
        }
        change
    }

    pub fn clear_search(&mut self) {
        self.document_preview = None;
        self.preview_open = false;
        if let (Some(request_id), Some(client)) = (
            self.active
                .filter(|(id, _)| *id == self.id)
                .map(|(id, _)| id),
            &self.client,
        ) {
            let _ = client.send(json!({"id":0,"method":"cancel","request_id":request_id}));
        }
        self.id = self.id.wrapping_add(1).max(2);
        self.pending = None;
        self.refine_at = None;
        self.refinement_error = None;
        self.keyboard_row = None;
        self.results = None;
        self.validation = None;
        self.error = None;
    }

    pub fn combined_results(
        &mut self,
        ui: &mut egui::Ui,
        profile: &Path,
        quick: bool,
        basket: &mut crate::basket_ui::Basket,
    ) -> Option<String> {
        let mut open = None;
        let mut next = None;
        let mut add = None;
        let refining = self.refine_at.is_some()
            || self.active == Some((self.id, SearchMode::Hybrid))
            || self
                .pending
                .as_ref()
                .is_some_and(|request| request.mode == SearchMode::Hybrid);
        if refining {
            ui.label(RichText::new("正在补充离线语义结果…").small().color(MUTED));
        } else if let Some(error) = &self.refinement_error {
            ui.label(RichText::new("离线语义暂不可用").small().color(MUTED))
                .on_hover_text(error);
        }
        if let Some(response) = &self.results {
            if response.indexed_total == 0 {
                return None;
            }
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(format!(
                        "{} · {} 份",
                        if response.mode == SearchMode::Lexical {
                            "正文命中"
                        } else {
                            "正文与离线语义"
                        },
                        response.indexed_total
                    ))
                    .strong()
                    .color(ACCENT),
                );
                if !refining && self.offset > 0 && ui.small_button("上一组").clicked() {
                    next = Some(self.offset.saturating_sub(self.page_size));
                }
                if !refining
                    && self.offset + self.page_size < response.indexed_total
                    && ui.small_button("下一组").clicked()
                {
                    next = Some(self.offset + self.page_size);
                }
            });
            for (row, hit) in response.hits.iter().enumerate() {
                let name = Path::new(&hit.path)
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or(&hit.path);
                let response = ui
                    .add(
                        egui::Button::selectable(
                            self.keyboard_row == Some(row),
                            format!("{name}  ·  {}", location(&hit.location)),
                        )
                        .truncate(),
                    )
                    .on_hover_text(format!("{}\n{}", hit.path, hit.evidence.label()));
                if response.clicked() {
                    self.keyboard_row = Some(row);
                }
                if response.double_clicked() {
                    open = Some(hit.path.clone());
                }
                response.context_menu(|ui| {
                    if ui.button("打开文件").clicked() {
                        open = Some(hit.path.clone());
                        ui.close();
                    }
                    if ui.button("加入汇编篮").clicked() {
                        add = Some(row);
                        ui.close();
                    }
                });
                if !quick {
                    ui.add(egui::Label::new(preview(hit)).truncate());
                } else {
                    ui.add(
                        egui::Label::new(RichText::new(&hit.snippet).small().color(MUTED))
                            .truncate(),
                    );
                }
            }
            ui.separator();
        } else if self.has_visible_search() {
            ui.label(RichText::new("正在补充正文命中…").small().color(MUTED));
        } else if let Some(error) = &self.error {
            ui.label(RichText::new("正文暂不可用").small().color(MUTED))
                .on_hover_text(error);
        }
        if let Some((row, response)) = add.zip(self.results.as_ref()) {
            basket.add(xs_content::basket::Item::from_content(
                profile, response, row,
            ));
        }
        if let Some(offset) = next {
            if let Err(error) = self.search(profile, ui.ctx(), offset) {
                self.clear_search();
                self.error = Some(error.to_string());
            }
        }
        open
    }

    pub fn open_hit(&self, profile: &Path, path: &str) -> Result<()> {
        crate::open_path(self.authorized_path(profile, path)?)
    }

    pub fn authorized_path<'a>(&self, profile: &Path, path: &'a str) -> Result<&'a Path> {
        let response = self
            .results
            .as_ref()
            .context("正文结果已更新，请重新选择")?;
        ensure!(
            response.hits.iter().any(|hit| hit.path == path),
            "正文结果已变更"
        );
        xs_content::validate_response(profile, response)?;
        Ok(Path::new(path))
    }

    pub fn has_visible_search(&self) -> bool {
        self.hit_count() != 0
            || self.pending.is_some()
            || self.refine_at.is_some()
            || self.active.is_some_and(|(id, _)| id == self.id)
    }

    pub fn hit_count(&self) -> usize {
        self.results
            .as_ref()
            .map_or(0, |response| response.hits.len())
    }

    pub fn selected_row(&self) -> Option<usize> {
        self.keyboard_row
    }

    pub fn basket_selection(&self, profile: &Path) -> Option<Result<xs_content::basket::Item>> {
        let response = self.results.as_ref()?;
        let row = self.keyboard_row?;
        response.hits.get(row)?;
        Some(xs_content::basket::Item::from_content(
            profile, response, row,
        ))
    }

    pub fn select_row(&mut self, row: Option<usize>) {
        if row != self.keyboard_row {
            self.document_preview = None;
            self.preview_open = false;
        }
        self.keyboard_row = row;
    }

    pub fn inline_preview(&mut self, ui: &mut egui::Ui, profile: &Path) -> bool {
        let (Some(response), Some(row)) = (self.results.as_ref(), self.keyboard_row) else {
            self.document_preview = None;
            return false;
        };
        let Some(hit) = response.hits.get(row) else {
            return false;
        };
        if self
            .document_preview
            .as_ref()
            .is_none_or(|job| job.row != row || !Arc::ptr_eq(response, &job.response))
        {
            let profile = profile.to_path_buf();
            let query = self.query.clone();
            let ctx = ui.ctx().clone();
            let response = Arc::clone(response);
            let task_response = Arc::clone(&response);
            let cancel = Arc::new(AtomicBool::new(false));
            let task_cancel = Arc::clone(&cancel);
            let (sender, receiver) = mpsc::channel();
            thread::spawn(move || {
                let result = xs_content::preview_matches(
                    &profile,
                    &task_response,
                    row,
                    &query,
                    &task_cancel,
                );
                let _ = sender.send(result.map_err(|error| format!("{error:#}")));
                ctx.request_repaint();
            });
            self.document_preview = Some(DocumentPreview {
                response,
                row,
                cancel,
                receiver,
                result: None,
                at: 0,
            });
        }
        let preview_state = self
            .document_preview
            .as_mut()
            .expect("正文预览任务已初始化");
        if preview_state.result.is_none() {
            preview_state.result = match preview_state.receiver.try_recv() {
                Ok(result) => Some(result),
                Err(TryRecvError::Disconnected) => Some(Err("正文预览任务已中断".into())),
                Err(TryRecvError::Empty) => None,
            };
        }
        let current = match &preview_state.result {
            Some(Ok(matches)) => {
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new(format!(
                            "命中 {}/{} 段",
                            preview_state.at + 1,
                            matches.len()
                        ))
                        .small()
                        .color(MUTED),
                    );
                    if ui
                        .add_enabled(preview_state.at > 0, egui::Button::new("上一处").small())
                        .clicked()
                    {
                        preview_state.at -= 1;
                    }
                    if ui
                        .add_enabled(
                            preview_state.at + 1 < matches.len(),
                            egui::Button::new("下一处").small(),
                        )
                        .clicked()
                    {
                        preview_state.at += 1;
                    }
                });
                egui::ComboBox::from_id_salt("match_location")
                    .selected_text(location(&matches[preview_state.at].location))
                    .show_ui(ui, |ui| {
                        for (index, candidate) in matches.iter().enumerate() {
                            ui.selectable_value(
                                &mut preview_state.at,
                                index,
                                location(&candidate.location),
                            );
                        }
                    });
                &matches[preview_state.at]
            }
            Some(Err(error)) => {
                ui.colored_label(ERROR, error);
                return true;
            }
            None => {
                ui.spinner();
                hit
            }
        };
        ui.label(
            RichText::new(
                Path::new(&current.path)
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy(),
            )
            .small()
            .strong()
            .color(ACCENT),
        );
        egui::ScrollArea::vertical()
            .id_salt("body_preview_passage")
            .max_height(180.0)
            .show(ui, |ui| {
                ui.add(egui::Label::new(preview(current)).wrap());
            });
        if ui.small_button("复制本段").clicked() {
            if let Err(error) = xs_content::validate_response(profile, response) {
                self.error = Some(format!("{error:#}"));
            } else {
                ui.ctx().copy_text(current.snippet.clone());
            }
        }
        true
    }

    pub fn open_document_preview(&mut self) {
        self.preview_open = self.keyboard_row.is_some();
    }

    pub fn preview_window(&mut self, ctx: &egui::Context, profile: &Path) {
        if !self.preview_open {
            return;
        }
        if self.keyboard_row.is_none() || self.results.is_none() {
            self.preview_open = false;
            return;
        }
        let mut open = true;
        egui::Window::new("正文命中预览")
            .open(&mut open)
            .default_width(460.0)
            .show(ctx, |ui| {
                self.inline_preview(ui, profile);
            });
        self.preview_open = open;
    }

    pub fn selected_path(&self) -> Option<&str> {
        Some(
            self.results
                .as_ref()?
                .hits
                .get(self.keyboard_row?)?
                .path
                .as_str(),
        )
    }

    pub fn first_path(&self) -> Option<&str> {
        self.results
            .as_ref()?
            .hits
            .first()
            .map(|hit| hit.path.as_str())
    }

    pub fn sync_background(&mut self, profile: &Path, ctx: &egui::Context, enabled: bool) {
        if !enabled {
            if self.automatic_watch {
                self.cancel_build();
            }
        } else if self.build.is_none() && self.next_watch.is_none_or(|next| Instant::now() >= next)
        {
            self.next_watch = Some(Instant::now() + Duration::from_secs(10));
            match self.watch(profile, ctx) {
                Ok(()) => self.automatic_watch = true,
                Err(error) => self.error = Some(error.to_string()),
            }
            ctx.request_repaint_after(Duration::from_secs(10));
        }
    }
}

impl Drop for Pane {
    fn drop(&mut self) {
        self.cancel_build();
    }
}

fn location(value: &Location) -> String {
    match value {
        Location::Text { line } => format!("第 {line} 行"),
        Location::Paragraph { number } => format!("第 {number} 段"),
        Location::Slide { number } => format!("第 {number} 张幻灯片"),
        Location::Page { number } => format!("第 {number} 页"),
        Location::PageRegion {
            number,
            image,
            x,
            y,
            ..
        } => {
            if *image == 0 {
                format!("第 {number} 页 · 整页文字 · 坐标 {x}, {y}")
            } else {
                format!("第 {number} 页 · 图片 {image} · 坐标 {x}, {y}")
            }
        }
        Location::ImageRegion { x, y, .. } => format!("图片文字 · 坐标 {x}, {y}"),
        Location::Cell { sheet, address } => format!("工作表 {sheet} · {address}"),
        Location::Metadata { field } => format!("文件属性 · {field}"),
        Location::ArchiveMember { member, inner } => match inner {
            Some(inner) => format!("!/{member} · {}", location(inner)),
            None => format!("!/{member}"),
        },
    }
}

fn preview(hit: &ContentHit) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    let normal = TextFormat {
        font_id: FontId::proportional(15.0),
        color: INK,
        ..Default::default()
    };
    let highlighted = TextFormat {
        color: ACCENT,
        background: Color32::from_rgb(223, 244, 239),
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

#[cfg(test)]
mod validation_tests {
    use super::*;

    #[test]
    fn lexical_reply_schedules_optional_refinement_and_new_input_cancels_it() {
        let now = Instant::now();
        let ctx = egui::Context::default();
        let revision = json!({"identity":{"volume":1,"object":[0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0]},
            "size":1,"modified":{"seconds":0,"nanoseconds":0},"changed":{"seconds":0,"nanoseconds":0}});
        let response = || {
            serde_json::from_value::<SearchResponse>(json!({
                "generation": 1, "mode": "lexical", "indexed_total": 0,
                "omitted_stale": 0, "hits": [], "scope_token": "synthetic",
                "settings_revision": revision, "catalog_revision": revision,
            }))
            .unwrap()
        };
        let mut pane = Pane::default();
        pane.clear_search();
        pane.id = 3;
        pane.active = Some((2, SearchMode::Lexical));
        pane.query = "夏季预算".into();
        pane.mode = SearchMode::Hybrid;
        pane.accept_result(2, Ok(Box::new(response())), now);
        assert!(pane.results.is_none());
        pane.active = Some((3, SearchMode::Lexical));
        pane.accept_result(3, Ok(Box::new(response())), now);
        assert!(pane.results.is_some());
        pane.queue_refinement(&ctx, now);
        assert!(pane.pending.is_none());
        pane.queue_refinement(&ctx, now + SEMANTIC_AFTER_LEXICAL);
        assert_eq!(pane.pending.as_ref().unwrap().mode, SearchMode::Hybrid);
        pane.pending = None;
        pane.active = Some((3, SearchMode::Hybrid));
        pane.accept_result(3, Err("语义失败".into()), now);
        assert!(pane.results.is_some());
        assert_eq!(pane.refinement_error.as_deref(), Some("语义失败"));
        pane.refine_at = Some(now);
        pane.clear_search();
        pane.queue_refinement(&ctx, now);
        assert!(pane.pending.is_none());
        assert!(pane.results.is_none());
    }

    #[test]
    fn preview_validation_fails_closed_on_timeout_or_disconnect() {
        let now = Instant::now();
        let (tx, rx) = mpsc::channel();
        let validation = Validation {
            id: 7,
            deadline: now + VALIDATION_TIMEOUT,
            receiver: rx,
        };
        assert_eq!(validation.poll(now), None);
        assert_eq!(validation.poll(now + VALIDATION_TIMEOUT), Some(false));
        tx.send(true).unwrap();
        // Even a late success cannot extend the authorization deadline.
        assert_eq!(validation.poll(now + VALIDATION_TIMEOUT), Some(false));
        assert_eq!(validation.poll(now), Some(true));
        drop(tx);
        assert_eq!(validation.poll(now), Some(false));
        let (tx, rx) = mpsc::channel();
        let denied = Validation {
            id: 8,
            deadline: now + VALIDATION_TIMEOUT,
            receiver: rx,
        };
        tx.send(false).unwrap();
        assert_eq!(denied.poll(now), Some(false));
    }
}
