#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

//! 寻枢离线桌面。查询和扫描在后台运行，拖放在原生窗口线程交给系统处理。
use anyhow::{bail, ensure, Context as _, Result};
use desktop::{HostMessage, RendererMessage, View};
use eframe::egui::{self, Color32, FontId, RichText, Stroke, Vec2};
use std::{
    cell::RefCell,
    io::Read,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender},
        Arc, OnceLock,
    },
    time::{Duration, Instant},
};
use xs_content::{ContainerScope, ContentStatusSummary, MatchScope};
use xs_core::index::{ColumnSort, SortColumn};
use xs_core::{operations, DupeReport, DupeStrategy, Index, SearchOptions, SearchResponse};
use xs_platform::{
    load_watch_status_tolerant, ContentScopeMode, FileRevision, PowerStatus, ScanProgress, Scope,
    ServiceState, Settings, SetupState, WatchIdentityChangedRoot, WatchOfflineRoot,
    WatchStatusSnapshot, WATCH_STATUS_FILE,
};

mod activity;
mod carriers_ui;
mod connectors_ui;
mod content;
mod desktop;
mod diagnostics;
mod omnibox_tools;
mod query_plan;
mod scope_estimate;
mod utility;

const CANVAS: Color32 = Color32::from_rgb(246, 248, 247);
const SURFACE: Color32 = Color32::WHITE;
const BACKGROUND: Color32 = CANVAS;
const BORDER: Color32 = Color32::from_rgb(226, 232, 229);
const INK: Color32 = Color32::from_rgb(20, 34, 31);
const MUTED: Color32 = Color32::from_rgb(88, 105, 100);
const ACCENT: Color32 = Color32::from_rgb(11, 110, 92);
const SOFT: Color32 = Color32::from_rgb(233, 245, 241);
const HIGHLIGHT_BG: Color32 = Color32::from_rgb(255, 242, 198);
const HIGHLIGHT_INK: Color32 = Color32::from_rgb(122, 62, 0);
const ERROR: Color32 = Color32::from_rgb(184, 48, 48);
const PAGE_SIZE: usize = 200;
const MAX_FILE_OFFSET: usize = 10_000;
const QUICK_PAGE_SIZE: usize = 5;
/// 右侧实时预览栏显示的最小窗口逻辑宽度。
const LIVE_PREVIEW_MIN_WIDTH: f32 = 1030.0;
/// 顶栏进入紧凑文案模式的逻辑宽度阈值。
const HEADER_COMPACT_WIDTH: f32 = 920.0;
/// 顶栏将次要辅助按钮收纳进「更多」菜单的逻辑宽度阈值。
const HEADER_NARROW_WIDTH: f32 = 780.0;
/// 搜索框内嵌显示双通道统计文案的最小框宽阈值（低于此值移至下方单行提示防压盖）。
const SEARCH_INLINE_STATS_MIN_WIDTH: f32 = 620.0;
/// 可见静止态下的无条件兜底重绘间隔（事件、输入与后台消息仍立即唤醒，大幅压低静止 CPU）。
const IDLE_REPAINT_INTERVAL: Duration = Duration::from_secs(15);
/// 主列表与内联正文分栏时，正文区标题、分隔线与提示条的实际估算开销（pt）。
const CONTENT_SECTION_HEADER_OVERHEAD: f32 = 76.0;
/// 标准高度窗口（剩余高度 >= 320pt，如 1040×700）下内联正文 ScrollArea 的保底高度（pt），保证稳定展示至少 2 张摘要卡。
const MIN_CONTENT_SCROLL_HEIGHT_STANDARD: f32 = 190.0;
/// 触发内联正文保底高度的剩余区域最小高度阈值（pt）。
const STANDARD_SPLIT_TOTAL_MIN_HEIGHT: f32 = 320.0;
#[cfg(test)]
const QUICK_CONTENT_LIMIT: usize = query_plan::PLAN_QUICK_CONTENT_LIMIT;
#[cfg(test)]
const QUICK_CONTENT_ONLY_LIMIT: usize = query_plan::PLAN_CONTENT_ONLY_LIMIT;
#[cfg(test)]
const MAIN_INLINE_CONTENT_LIMIT: usize = query_plan::PLAN_MAIN_CONTENT_LIMIT;
const DEFAULT_SCREENSHOT_DELAY_MS: u64 = 1500;

/// 原版寻枢应用图标（PNG，100% 沿用原始设计资产）。
const APP_ICON_PNG: &[u8] = include_bytes!("../../../assets/xunshu.png");

fn decode_app_icon_rgba() -> Result<(Vec<u8>, u32, u32)> {
    let image = image::load_from_memory_with_format(APP_ICON_PNG, image::ImageFormat::Png)
        .context("解码寻枢内置应用图标失败")?
        .into_rgba8();
    let (width, height) = image.dimensions();
    Ok((image.into_raw(), width, height))
}

fn load_viewport_icon() -> Option<egui::IconData> {
    decode_app_icon_rgba()
        .ok()
        .map(|(rgba, width, height)| egui::IconData {
            rgba,
            width,
            height,
        })
}

fn load_app_icon_texture(ctx: &egui::Context) -> Option<egui::TextureHandle> {
    let (rgba, width, height) = decode_app_icon_rgba().ok()?;
    let color = egui::ColorImage::from_rgba_unmultiplied([width as usize, height as usize], &rgba);
    Some(ctx.load_texture("xunshu_app_icon", color, egui::TextureOptions::LINEAR))
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum DesktopMode {
    Default,
    ExitBackground,
    Background,
    Standalone,
    Renderer,
}

#[derive(Debug)]
struct Args {
    data_dir: PathBuf,
    smoke_test: bool,
    query: String,
    font: Option<PathBuf>,
    view: View,
    mode: DesktopMode,
    content: bool,
    screenshot_out: Option<PathBuf>,
    screenshot_delay_ms: u64,
    select_first: bool,
    window_size: Option<(f32, f32)>,
    open_wizard: bool,
}

fn parse_window_size(raw: &str) -> Result<(f32, f32)> {
    let trimmed = raw.trim();
    let (w_str, h_str) = trimmed
        .split_once('x')
        .or_else(|| trimmed.split_once('X'))
        .context("--window-size 必须采用 <宽>x<高> 格式，例如 1243x830")?;
    let w: f32 = w_str
        .trim()
        .parse()
        .context("--window-size 宽度必须为正整数或浮点数")?;
    let h: f32 = h_str
        .trim()
        .parse()
        .context("--window-size 高度必须为正整数或浮点数")?;
    ensure!(
        w.is_finite() && h.is_finite() && w >= 480.0 && h >= 360.0 && w <= 7680.0 && h <= 4320.0,
        "--window-size 超出合理窗口范围（宽 480..7680，高 360..4320）"
    );
    Ok((w, h))
}

impl Args {
    fn parse() -> Result<Self> {
        Self::parse_from(std::env::args_os().skip(1))
    }

    fn parse_from<I, T>(iter: I) -> Result<Self>
    where
        I: IntoIterator<Item = T>,
        T: Into<std::ffi::OsString>,
    {
        let mut data_dir = None;
        let mut smoke_test = false;
        let mut query = String::new();
        let mut folder: Option<String> = None;
        let mut font = None;
        let mut view = View::Main;
        let mut mode = DesktopMode::Default;
        let mut content = false;
        let mut screenshot_out = None;
        let mut screenshot_delay_ms = DEFAULT_SCREENSHOT_DELAY_MS;
        let mut select_first = false;
        let mut window_size = None;
        let mut open_wizard = false;
        let mut args = iter.into_iter().map(Into::into);
        while let Some(arg) = args.next() {
            match arg.to_str() {
                Some("--data-dir") => {
                    data_dir = Some(PathBuf::from(
                        args.next().context("--data-dir 需要本地目录路径")?,
                    ))
                }
                Some("--query") => {
                    query = args
                        .next()
                        .context("--query 需要查询文本")?
                        .into_string()
                        .map_err(|_| anyhow::anyhow!("查询文本必须为 UTF-8"))?
                }
                Some("--folder") => {
                    let raw = args
                        .next()
                        .context("--folder 需要本地目录路径")?
                        .into_string()
                        .map_err(|_| anyhow::anyhow!("目录路径必须为 UTF-8"))?;
                    let trimmed = raw.trim().trim_matches('"');
                    ensure!(!trimmed.is_empty(), "--folder 不能为空");
                    ensure!(
                        looks_like_absolute_path(trimmed),
                        "--folder 必须为本地绝对目录路径"
                    );
                    folder = Some(trimmed.to_owned());
                }
                Some("--font") => {
                    font = Some(PathBuf::from(
                        args.next().context("--font 需要本地字体路径")?,
                    ))
                }
                Some("--screenshot-out") => {
                    screenshot_out = Some(PathBuf::from(
                        args.next().context("--screenshot-out 需要输出 PNG 路径")?,
                    ));
                }
                Some("--screenshot-delay-ms") => {
                    let raw = args
                        .next()
                        .context("--screenshot-delay-ms 需要非负毫秒数")?
                        .into_string()
                        .map_err(|_| anyhow::anyhow!("--screenshot-delay-ms 必须为 UTF-8 数字"))?;
                    screenshot_delay_ms = raw
                        .parse::<u64>()
                        .context("--screenshot-delay-ms 必须为非负整数")?;
                }
                Some("--window-size") => {
                    let raw = args
                        .next()
                        .context("--window-size 需要 <宽>x<高> 尺寸，例如 1243x830")?
                        .into_string()
                        .map_err(|_| anyhow::anyhow!("--window-size 必须为 UTF-8 字符串"))?;
                    window_size = Some(parse_window_size(&raw)?);
                }
                Some("--open-wizard") => open_wizard = true,
                Some("--select-first") => select_first = true,
                Some("--smoke-test") => smoke_test = true,
                Some("--quick") => view = View::Quick,
                Some("--content") => content = true,
                Some("--background") => mode = DesktopMode::Background,
                Some("--exit-background") => mode = DesktopMode::ExitBackground,
                Some("--standalone") => mode = DesktopMode::Standalone,
                Some("--desktop-render") => mode = DesktopMode::Renderer,
                Some("--help" | "-h") => {
                    println!(
                        "寻枢 Rust 原生界面\n\nxs-ui [--data-dir 绝对路径] [--query 查询文本] [--folder 本地目录] [--font 本地字体] [--quick | --content] [--standalone | --background | --smoke-test] [--window-size 宽x高] [--open-wizard] [--screenshot-out PNG路径] [--screenshot-delay-ms 毫秒] [--select-first]\n\n--folder 以指定目录作为 ancestor 过滤起点打开搜索。\n--quick 打开快捷搜索框。\n--content 直接打开正文页。\n--standalone 单独显示窗口，不启动托盘。\n--background 在 Windows 启动常驻托盘，不显示窗口。\n--exit-background 仅退出所选数据目录的常驻实例，必须指定 --data-dir。\n--smoke-test 验证原生窗口，不启动扫描。\n--window-size 指定初始窗口尺寸（如 1243x830、1366x768）。\n--open-wizard 启动后直接拉起推荐范围向导。\n--screenshot-out 渲染完成后从 GPU 帧缓冲导出 PNG 截图并退出。\n--screenshot-delay-ms 触发截图前等待毫秒数（默认 1500）。\n--select-first 自动选中首条命中结果。"
                    );
                    std::process::exit(0);
                }
                _ => bail!("无法识别的参数：{}", arg.to_string_lossy()),
            }
        }
        if let Some(dir) = folder {
            let prefix = format!("ancestor:\"{}\" ", dir.trim_end_matches('"'));
            query = if query.trim().is_empty() {
                prefix
            } else {
                format!("{prefix}{}", query.trim_start())
            };
        }
        if mode == DesktopMode::ExitBackground {
            ensure!(
                cfg!(windows)
                    && data_dir.is_some()
                    && !smoke_test
                    && !content
                    && !open_wizard
                    && screenshot_out.is_none()
                    && query.is_empty(),
                "退出常驻实例须单独指定 --data-dir"
            );
        }
        let data_dir = match data_dir {
            Some(p) => p,
            None => operations::default_data_dir()?,
        };
        ensure!(data_dir.is_absolute(), "--data-dir 必须为本地绝对路径");
        if screenshot_out.is_some() || open_wizard {
            mode = DesktopMode::Standalone;
        }
        if content {
            ensure!(
                view == View::Main
                    && matches!(mode, DesktopMode::Default | DesktopMode::Standalone),
                "正文页只能在独立主窗口中直接打开"
            );
            mode = DesktopMode::Standalone;
        }
        desktop::limit_query(&mut query);
        Ok(Self {
            data_dir,
            smoke_test,
            query,
            font,
            view,
            mode,
            content,
            screenshot_out,
            screenshot_delay_ms,
            select_first,
            window_size,
            open_wizard,
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Filter {
    All,
    Files,
    Folders,
}
impl Filter {
    fn label(self) -> &'static str {
        match self {
            Self::All => "全部对象",
            Self::Files => "仅文件",
            Self::Folders => "仅文件夹",
        }
    }
    pub(crate) fn query(self, query: &str) -> String {
        let prefix = match self {
            Self::All => return query.to_owned(),
            Self::Files => "file:",
            Self::Folders => "folder:",
        };
        if query.trim().is_empty() {
            prefix.to_owned()
        } else {
            format!("{prefix} <{query}>")
        }
    }
}

/// 主窗口工作区预设视图：一键切换政务公文、统计表格、演示文稿、扫描与图片或 Everything 1.5 风格查重。
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub(crate) enum WorkspacePreset {
    #[default]
    All,
    GovDocs,
    Spreadsheets,
    Presentations,
    ScansAndImages,
    Duplicates,
}

impl WorkspacePreset {
    const ALL: [Self; 6] = [
        Self::All,
        Self::GovDocs,
        Self::Spreadsheets,
        Self::Presentations,
        Self::ScansAndImages,
        Self::Duplicates,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::All => "全部类型",
            Self::GovDocs => "政务公文",
            Self::Spreadsheets => "统计表格",
            Self::Presentations => "演示文稿",
            Self::ScansAndImages => "扫描与图片",
            Self::Duplicates => "查重 (dupe:size)",
        }
    }

    fn hint_syntax(self) -> &'static str {
        match self {
            Self::All => "显示全部已索引文件与目录",
            Self::GovDocs => "ext:ofd,doc,docx,docm,dot,dotx,dotm,wps,wpt,pdf,rtf,odt,ott",
            Self::Presentations => "ext:ppt,pptx,pptm,pps,ppsx,ppsm,pot,potx,potm,dps,dpt,odp,otp",
            Self::Spreadsheets => "ext:xls,xlsx,xlsm,xlsb,xlt,xltx,xltm,et,ett,ods,ots,csv,tsv",
            Self::ScansAndImages => "ext:png,jpg,jpeg,tif,tiff,webp",
            Self::Duplicates => "dupe:size",
        }
    }

    /// `xs-query` 的 `ext:` 使用分号 `;` 分隔扩展名。
    fn filter_expr(self) -> &'static str {
        match self {
            Self::All => "",
            Self::GovDocs => "ext:ofd;doc;docx;docm;dot;dotx;dotm;wps;wpt;pdf;rtf;odt;ott",
            Self::Presentations => "ext:ppt;pptx;pptm;pps;ppsx;ppsm;pot;potx;potm;dps;dpt;odp;otp",
            Self::Spreadsheets => "ext:xls;xlsx;xlsm;xlsb;xlt;xltx;xltm;et;ett;ods;ots;csv;tsv",
            Self::ScansAndImages => "ext:png;jpg;jpeg;tif;tiff;webp",
            Self::Duplicates => "dupe:size",
        }
    }

    pub(crate) fn apply(self, query: &str) -> String {
        let trimmed = query.trim();
        match self {
            Self::All => trimmed.to_owned(),
            Self::Duplicates => {
                if trimmed.to_ascii_lowercase().contains("dupe:") {
                    trimmed.to_owned()
                } else if trimmed.is_empty() {
                    "dupe:size".to_owned()
                } else {
                    format!("dupe:size <{trimmed}>")
                }
            }
            _ => {
                let expr = self.filter_expr();
                if trimmed.is_empty() {
                    expr.to_owned()
                } else {
                    format!("{expr} <{trimmed}>")
                }
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum TypePolicy {
    All,
    Documents,
    PdfAndWord,
    Media,
    Code,
    Archives,
    Custom,
    Directories,
}
impl TypePolicy {
    const ALL: [Self; 8] = [
        Self::All,
        Self::Documents,
        Self::PdfAndWord,
        Self::Media,
        Self::Code,
        Self::Archives,
        Self::Custom,
        Self::Directories,
    ];
    fn label(self) -> &'static str {
        match self {
            Self::All => "所有文件类型",
            Self::Documents => "常用文档",
            Self::PdfAndWord => "PDF 和 Word",
            Self::Media => "图片、音频与视频",
            Self::Code => "源代码与文本",
            Self::Archives => "压缩归档",
            Self::Custom => "自定义后缀",
            Self::Directories => "仅文件夹",
        }
    }
    fn extensions(self, custom: &str) -> Result<Option<Vec<String>>> {
        let list = match self {
            Self::All => return Ok(None),
            Self::Directories => return Ok(Some(Vec::new())),
            Self::Documents => {
                "pdf ofd doc docx docm dot dotm dotx wps wpt xls xlsx xlsm xlsb xlt xltx xltm et ett ppt pptx pptm pps ppsx ppsm pot potx potm dps dpt txt csv tsv odt ods odp ott ots otp rtf eml"
            }
            Self::PdfAndWord => "pdf ofd doc docx wps docm dot dotx dotm",
            Self::Media => "jpg jpeg png gif webp svg bmp tif tiff mp3 wav flac mp4 mkv mov avi",
            Self::Code => {
                "rs py js ts tsx jsx html css json toml yaml yml xml sql sh c cpp h java go txt md"
            }
            Self::Archives => "zip rar 7z tar gz tgz bz2 xz zst cab iso",
            Self::Custom => custom,
        };
        let values: Vec<String> = list
            .split(|c: char| c.is_whitespace() || c == ',' || c == ';' || c == '，' || c == '；')
            .filter(|x| !x.is_empty())
            .map(|x| x.trim_start_matches('.').to_ascii_lowercase())
            .collect();
        ensure!(
            !values.is_empty(),
            "自定义后缀不能为空；如只收录目录，请选择“仅文件夹”。"
        );
        Ok(Some(values))
    }
}

#[derive(Clone)]
struct EditableScope {
    path: String,
    policy: TypePolicy,
    custom: String,
    smart_excludes: bool,
}
impl From<&Scope> for EditableScope {
    fn from(scope: &Scope) -> Self {
        Self {
            path: scope.path.clone(),
            policy: match &scope.extensions {
                None => TypePolicy::All,
                Some(v) if v.is_empty() => TypePolicy::Directories,
                Some(_) => TypePolicy::Custom,
            },
            custom: scope
                .extensions
                .as_ref()
                .map(|v| v.join(", "))
                .unwrap_or_default(),
            smart_excludes: scope.smart_excludes,
        }
    }
}
impl EditableScope {
    fn into_scope(self) -> Result<Scope> {
        Ok(Scope {
            path: self.path.trim().to_owned(),
            extensions: self.policy.extensions(&self.custom)?,
            smart_excludes: self.smart_excludes,
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WizardStage {
    Welcome,
    Scope,
    Review,
}
struct Wizard {
    stage: WizardStage,
    roots: Vec<EditableScope>,
    draft_path: String,
    global_policy: TypePolicy,
    global_custom: String,
    global_smart_excludes: bool,
    content_mode: ContentScopeMode,
    ocr_enabled: bool,
    custom_mode_active: bool,
    focus_custom_path: bool,
    error: Option<String>,
    volumes: Option<Result<Vec<VolumeCard>, String>>,
    estimate: Option<WizardEstimate>,
}

/// 根据当前视口尺寸计算三段式向导窗口的自适应宽高与中间滚动体最大高度（确保页头与固定底栏永不被裁切）。
fn wizard_viewport_bounds(screen_w: f32, screen_h: f32) -> (f32, f32, f32) {
    let max_w = (screen_w - 36.0).clamp(540.0, 740.0);
    let max_h = (screen_h - 36.0).clamp(420.0, 660.0);
    // 顶部标题+步骤条约 72px，底部分割线+操作栏+内边距约 110px，为错误提示预留余量
    let body_max_h = (max_h - 190.0).max(200.0);
    (max_w, max_h, body_max_h)
}

enum WizardEstimate {
    Running(EstimateTask),
    Ready(Result<scope_estimate::Estimate, String>),
}

struct EstimateTask {
    cancel: Arc<AtomicBool>,
    result: Receiver<Result<scope_estimate::Estimate, String>>,
}

impl Drop for EstimateTask {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}
impl Wizard {
    fn new(settings: &Settings, welcome: bool) -> Self {
        let roots: Vec<EditableScope> = settings.roots.iter().map(EditableScope::from).collect();
        let (global_policy, global_custom, global_smart_excludes) = roots
            .first()
            .map(|first| (first.policy, first.custom.clone(), first.smart_excludes))
            .unwrap_or((TypePolicy::All, String::new(), true));
        // 新用户首次配置（尚未完成向导且未显式关闭正文）默认推荐「跟随文件名范围」；
        // 已有配置严格尊重 `effective_content_mode()`，绝不私自扩大既有权限。
        let content_mode = if settings.setup_state != SetupState::Completed
            && settings.content_mode.is_none()
            && !settings.content_enabled
        {
            ContentScopeMode::FollowName
        } else {
            settings.effective_content_mode()
        };
        Self {
            stage: if welcome {
                WizardStage::Welcome
            } else {
                WizardStage::Scope
            },
            roots,
            draft_path: String::new(),
            global_policy,
            global_custom,
            global_smart_excludes,
            content_mode,
            // 仅在全新配置的确认页预选，已保存的关闭选择继续生效。
            ocr_enabled: !cfg!(target_vendor = "win7") && (settings.ocr_enabled
                || (settings.setup_state != SetupState::Completed
                    && settings.roots.is_empty()
                    && settings.content_roots.is_empty()
                    && settings.content_mode.is_none())),
            custom_mode_active: false,
            focus_custom_path: false,
            error: None,
            volumes: None,
            estimate: None,
        }
    }
    fn has_root(&self, path: &str) -> bool {
        self.roots.iter().any(|root| {
            if cfg!(windows) {
                root.path.eq_ignore_ascii_case(path)
            } else {
                root.path == path
            }
        })
    }
    fn toggle_volume(&mut self, path: &str, selected: bool) {
        if selected {
            if !self.has_root(path) {
                self.roots.push(EditableScope {
                    path: path.to_owned(),
                    policy: self.global_policy,
                    custom: self.global_custom.clone(),
                    smart_excludes: self.global_smart_excludes,
                });
            }
        } else {
            self.roots.retain(|root| {
                if cfg!(windows) {
                    !root.path.eq_ignore_ascii_case(path)
                } else {
                    root.path != path
                }
            });
        }
    }
    fn apply_global_policy(&mut self) {
        for root in &mut self.roots {
            root.policy = self.global_policy;
            root.custom = self.global_custom.clone();
            root.smart_excludes = self.global_smart_excludes;
        }
    }
    fn select_common_dirs(&mut self) {
        let suggested: Vec<EditableScope> = xs_platform::suggested_roots()
            .iter()
            .filter(|scope| {
                let path = Path::new(&scope.path);
                xs_platform::validate_local_path(path, false).is_ok()
                    && std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir())
            })
            .map(|scope| EditableScope {
                path: scope.path.clone(),
                policy: self.global_policy,
                custom: self.global_custom.clone(),
                smart_excludes: self.global_smart_excludes,
            })
            .collect();
        if suggested.is_empty() {
            self.error =
                Some("未检测到桌面/文档/下载目录，请在下方勾选本地磁盘或手动添加目录。".into());
        } else {
            self.roots = suggested;
            self.error = None;
        }
    }
    fn select_all_fixed_volumes(&mut self) {
        let Some(Ok(volumes)) = &self.volumes else {
            self.error = Some("正在探测本地固定磁盘，请稍候重试。".into());
            return;
        };
        let fixed: Vec<EditableScope> = volumes
            .iter()
            .filter(|card| card.volume.standard_supported)
            .map(|card| EditableScope {
                path: card.volume.root.clone(),
                policy: self.global_policy,
                custom: self.global_custom.clone(),
                smart_excludes: self.global_smart_excludes,
            })
            .collect();
        if fixed.is_empty() {
            self.error = Some("未发现可用的本地固定盘，请手动添加目录。".into());
        } else {
            self.roots = fixed;
            self.error = None;
        }
    }
    fn candidate(&self, previous: &Settings) -> Result<Settings> {
        ensure!(!self.roots.is_empty(), "请至少添加一个本地目录。");
        let mut settings = previous.clone();
        settings.roots = self
            .roots
            .iter()
            .cloned()
            .map(EditableScope::into_scope)
            .collect::<Result<_>>()?;
        // 严格按三态正文范围模式更新，保留用户既有 SpeedMode 不覆盖！
        settings.set_content_mode(self.content_mode);
        if self.content_mode == ContentScopeMode::FollowName {
            settings.sync_content_from_roots();
        }
        settings.ocr_enabled = settings.content_enabled && self.ocr_enabled;
        settings.complete_setup();
        settings.validate()?;
        Ok(settings)
    }

    fn read_estimate(&mut self) {
        if let Some(WizardEstimate::Running(task)) = &self.estimate {
            match task.result.try_recv() {
                Ok(result) => self.estimate = Some(WizardEstimate::Ready(result)),
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.estimate = Some(WizardEstimate::Ready(Err("估算进程异常结束".into())));
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
    }

    fn start_estimate(&mut self, settings: Settings, dir: PathBuf, ctx: egui::Context) {
        let (sender, result) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = cancel.clone();
        self.estimate = Some(
            match std::thread::Builder::new()
                .name("xunshu-scope-estimate".into())
                .spawn(move || {
                    let result = scope_estimate::estimate(&settings, &dir, &worker_cancel)
                        .map_err(|error| error.to_string());
                    let _ = sender.send(result);
                    ctx.request_repaint();
                }) {
                Ok(_) => WizardEstimate::Running(EstimateTask { cancel, result }),
                Err(error) => WizardEstimate::Ready(Err(format!("无法启动估算：{error}"))),
            },
        );
    }
}

#[derive(Clone, Copy)]
enum SaveAction {
    Defer,
    Apply,
    Content,
}
struct Loaded {
    settings: Settings,
    persisted: bool,
    index: Option<Arc<Index>>,
    name_dirs: Option<Arc<query_plan::DirectoryCatalog>>,
    notice: Option<String>,
    offer_setup: bool,
}
#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct ScanSummary {
    published: bool,
    coverage_complete: bool,
    durability_warning: Option<String>,
    indexed: usize,
    cancelled: bool,
    elapsed_ms: f64,
    errors: Vec<String>,
    skipped: u64,
}
struct SettingsSaved {
    settings: Settings,
    warning: Option<String>,
}
enum Message {
    ExplorerPaths(Vec<PathBuf>),
    SystemStatus(PowerStatus, ServiceState),
    InstalledApps(Vec<xs_platform::apps::AppEntry>),
    Loaded {
        request: u64,
        silent: bool,
        result: std::result::Result<Loaded, String>,
    },
    /// 后台基于内存中已有 `Arc<Index>` 按需构建完成目录表（零重读磁盘 `.xsi`）。
    NameDirsBuilt {
        generation: u64,
        dirs: Arc<query_plan::DirectoryCatalog>,
    },
    Search {
        request: u64,
        epoch: u64,
        result: std::result::Result<SearchResponse, String>,
    },
    SearchPreview {
        request: u64,
        epoch: u64,
        response: SearchResponse,
    },
    Dupe {
        request: u64,
        epoch: u64,
        result: std::result::Result<Box<DupeReport>, String>,
    },
    Activity(std::result::Result<activity::Activity, String>),
    ExternalChange(Option<Vec<String>>),
    ContentPublished(Box<ContentPublication>),
    WatchStatus(Option<WatchStatusSnapshot>),
    Progress {
        request: u64,
        progress: ScanProgress,
    },
    Scan {
        request: u64,
        result: std::result::Result<ScanSummary, String>,
    },
    Saved {
        action: SaveAction,
        result: std::result::Result<SettingsSaved, String>,
    },
    ResultAction {
        request: u64,
        epoch: u64,
        result: Result<ActionOutcome, String>,
    },
    LivePreview {
        request: u64,
        key: String,
        result: Result<Box<LivePreviewPayload>, String>,
    },
    VolumeCards(Result<Vec<VolumeCard>, String>),
    PickedFolder(Option<String>),
}

/// 统一选中状态：同时覆盖文件命中列表与融合正文命中列表，保证互斥与连续键盘导航。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Selection {
    File(usize),
    Content(usize),
}

/// 后台监听状态快照允许的最大陈旧时长（秒）；超过 90 秒或缺失时按“状态未知/待连接”处理。
const WATCH_STATUS_STALE_SECS: u64 = 90;

fn current_unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 统一判断 `WatchStatusSnapshot` 的新鲜度：缺失或过期绝不误判为 0 排队或已完成。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WatchStatusView<'a> {
    Missing,
    Stale(&'a WatchStatusSnapshot),
    Fresh(&'a WatchStatusSnapshot),
}

fn evaluate_watch_status(
    snapshot: Option<&WatchStatusSnapshot>,
    now_unix: u64,
) -> WatchStatusView<'_> {
    match snapshot {
        None => WatchStatusView::Missing,
        Some(ws) if ws.is_stale(now_unix, WATCH_STATUS_STALE_SECS) => WatchStatusView::Stale(ws),
        Some(ws) => WatchStatusView::Fresh(ws),
    }
}

/// 判断后台监听是否处于大批量补扫节流态；快照缺失或过期时立刻复位为 `false`，避免节流永久卡死。
fn is_watch_bulk_sync(snapshot: Option<&WatchStatusSnapshot>, now_unix: u64) -> bool {
    match evaluate_watch_status(snapshot, now_unix) {
        WatchStatusView::Fresh(s) => {
            matches!(s.state.as_str(), "syncing" | "retrying")
                || s.history_pending_content.is_some_and(|n| n > 0)
        }
        WatchStatusView::Missing | WatchStatusView::Stale(_) => false,
    }
}

/// 格式化已分离的历史补扫统计：区分本轮已处理、跨轮累计已处理与去重待处理估计。
fn format_watch_history_progress(ws: &WatchStatusSnapshot) -> String {
    let round = if ws.history_round_processed == 0
        && ws.history_cumulative_processed == 0
        && ws.history_processed_content > 0
    {
        ws.history_processed_content
    } else {
        ws.history_round_processed
    };
    let cumulative = ws
        .history_cumulative_processed
        .max(ws.history_processed_content)
        .max(round);
    let pending = match (ws.history_unique_pending, ws.history_pending_content) {
        (Some(unique), _) => format!("{unique} 份（去重文件估计）"),
        (None, Some(raw)) => format!("约 {raw} 项（待去重统计）"),
        (None, None) => "统计中".to_owned(),
    };
    format!("本轮已处理 {round} 项 · 跨轮累计已处理 {cumulative} 项 · 待处理 {pending}")
}

/// 格式化待更新队列最老等待时长（秒 -> 中文可读时长）。
fn format_wait_age(age_secs: Option<u64>) -> String {
    match age_secs {
        None => "无积压".to_owned(),
        Some(0) => "不足 1 秒".to_owned(),
        Some(s) if s < 60 => format!("{s} 秒"),
        Some(s) if s < 3600 => {
            let mins = s / 60;
            let rem = s % 60;
            if rem == 0 {
                format!("{mins} 分钟")
            } else {
                format!("{mins} 分 {rem} 秒")
            }
        }
        Some(s) => {
            let hours = s / 3600;
            let mins = (s % 3600) / 60;
            if mins == 0 {
                format!("{hours} 小时")
            } else {
                format!("{hours} 小时 {mins} 分")
            }
        }
    }
}

/// 格式化历史补扫的新发现 / 确认未变 / 实际已更新与重试细分明细。
fn format_watch_history_breakdown(ws: &WatchStatusSnapshot) -> String {
    format!(
        "新发现 {} · 确认未变 {} · 实际已更新 {} · 历史重试 {}",
        ws.history_discovered_new,
        ws.history_confirmed_unchanged,
        ws.history_actually_updated,
        ws.history_retrying,
    )
}

/// 格式化近 1 分钟后台同步吞吐统计（全为 0 时返回 `None`）。
fn format_watch_minute_throughput(ws: &WatchStatusSnapshot) -> Option<String> {
    if ws.minute_processed == 0
        && ws.minute_updated == 0
        && ws.minute_unchanged == 0
        && ws.minute_failed == 0
    {
        return None;
    }
    Some(format!(
        "近 1 分钟：已处理 {}（更新 {} · 未变 {} · 失败 {}）",
        ws.minute_processed, ws.minute_updated, ws.minute_unchanged, ws.minute_failed,
    ))
}

/// 最小化期间是否跳过 `watch_status.json` 读盘、索引轮询与 GUI 唤醒（仅保留授权撤销检查）。
fn should_skip_monitor_work_while_minimized(
    minimized: bool,
    first: bool,
    profile_scope_changed: bool,
) -> bool {
    minimized && !first && !profile_scope_changed
}

/// 计算主列表中文件名区与内联正文 ScrollArea 的高度分配，返回 `(file_list_height, content_scroll_height)`：
/// - 计入正文区实际头部开销（`~76 pt`）；
/// - 当 `show_content_section` 为真且总高度 `remaining >= 320 pt` 时，限制 `file_list_height <= (shared * 0.48).min((shared - 200.0).max(100.0))`，
///   并稳定保障正文 ScrollArea 获得 `>= 190 pt` 高度，使 1040×700 下完整清晰展示至少 2 条正文摘要卡片。
fn compute_split_file_and_content_heights(
    remaining: f32,
    show_content_section: bool,
    file_count: usize,
    row_height: f32,
) -> (f32, f32) {
    let remaining = remaining.max(0.0);
    if !show_content_section {
        return (remaining, 0.0);
    }
    let shared = (remaining - CONTENT_SECTION_HEADER_OVERHEAD).max(0.0);
    let natural_files = (row_height + 2.0) * file_count as f32;
    let max_files = if remaining >= STANDARD_SPLIT_TOTAL_MIN_HEIGHT {
        let ratio_cap = (shared * 0.48).min((shared - 200.0).max(100.0));
        let floor_cap = (shared - MIN_CONTENT_SCROLL_HEIGHT_STANDARD).max(0.0);
        ratio_cap.min(floor_cap)
    } else {
        (shared * 0.48).min((shared - 80.0).max(0.0))
    };
    let file_h = natural_files.min(max_files.max(0.0));
    let content_h = (shared - file_h).max(0.0);
    (file_h, content_h)
}

/// 格式化过期监听快照的提示（统一 UTC+8 且不显示时区名），绝不伪报在线。
/// 返回 `(底栏精炼文案, 覆盖明细/悬浮完整说明)`。
fn format_stale_watch_notice(ws: &WatchStatusSnapshot) -> (String, String) {
    if ws.updated_at > 0 {
        let full_time = xs_platform::compliance::format_datetime(ws.updated_at as i64);
        let short_time = format_hh_mm(ws.updated_at as i64);
        let compact = if short_time.is_empty() {
            "监听已过期/未连接".to_owned()
        } else {
            format!("监听已过期（最后更新 {short_time}）")
        };
        let detail = if full_time.is_empty() {
            "后台监听状态已过期（超过 90 秒未刷新），不作为在线或已完成依据。".to_owned()
        } else {
            format!(
                "后台监听已离线或状态过期 · 最后更新：{full_time}（超过 90 秒未刷新，不伪报在线或已完成）。"
            )
        };
        (compact, detail)
    } else {
        (
            "监听已过期/未连接".to_owned(),
            "后台监听状态已过期且无有效更新时间，不作为在线或已完成依据。".to_owned(),
        )
    }
}

/// 从正文摘要与新鲜监听快照中提取模型降级或不可用告警，返回 `(状态短标, 明确原因)`。
fn resolve_model_health_alert(
    content_summary: Option<&ContentStatusSummary>,
    watch_status: Option<&WatchStatusSnapshot>,
    now_unix: u64,
) -> Option<(&'static str, String)> {
    let classify = |health: &str, reason: Option<&str>| -> Option<(&'static str, String)> {
        let label = match health.trim().to_ascii_lowercase().as_str() {
            "degraded" => "模型降级",
            "unavailable" => "模型不可用",
            _ => return None,
        };
        let detail = reason
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("内置识别或语义模型暂不可用，已自动退回纯关键词与常规解析。")
            .to_owned();
        Some((label, detail))
    };

    if let Some(summary) = content_summary {
        if let Some(alert) = classify(
            &summary.model_health,
            summary.model_degraded_reason.as_deref(),
        ) {
            return Some(alert);
        }
    }
    if let WatchStatusView::Fresh(ws) = evaluate_watch_status(watch_status, now_unix) {
        if let Some(health) = ws.model_health.as_deref() {
            if let Some(alert) = classify(health, ws.model_degraded_reason.as_deref()) {
                return Some(alert);
            }
        }
    }
    None
}

/// 为旧用户一键开启本地 OCR：严格保留原有文件名范围、正文范围、排除项、扩展名与语义设置，绝不重设范围。
fn enable_local_ocr_preserving_scope(settings: &Settings) -> Settings {
    let mut next = settings.clone();
    next.ocr_enabled = true;
    next
}

/// 判断一次设置保存是否仅开启了本地 OCR（未修改任何收录目录、排除项或语义配置），以便保持旧文本立即可用。
fn is_only_ocr_enabled_upgrade(prev: Option<&Settings>, next: &Settings) -> bool {
    let Some(prev) = prev else {
        return false;
    };
    prev.content_enabled
        && next.content_enabled
        && !prev.ocr_enabled
        && next.ocr_enabled
        && prev.semantic_enabled == next.semantic_enabled
        && prev.content_mode == next.content_mode
        && prev.mode == next.mode
        && prev.roots == next.roots
        && prev.content_roots == next.content_roots
}

/// 将大结构移交后台线程析构，避免在 UI 绘制线程释放数十万条目造成卡顿。
fn drop_in_background<T: Send + 'static>(value: Option<T>) {
    if let Some(value) = value {
        std::thread::spawn(move || drop(value));
    }
}

fn drop_heavy_caches_in_background(
    index: Option<Arc<Index>>,
    name_dirs: Option<Arc<query_plan::DirectoryCatalog>>,
    content_dirs: Option<Arc<query_plan::DirectoryCatalog>>,
) {
    if index.is_some() || name_dirs.is_some() || content_dirs.is_some() {
        std::thread::spawn(move || drop((index, name_dirs, content_dirs)));
    }
}

/// 阶段 0 UI 首次正确绘制匿名单调事件（严格不包含任何查询词、文件名、路径或正文内容）。
#[derive(serde::Serialize)]
struct UiFirstPaintTrace<'a> {
    stage: &'static str,
    channel: &'a str,
    generation: u64,
    hits_count: usize,
    mono_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    query_id: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    scheduled_mono_ms: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct UiSearchStamp {
    id: u64,
    scheduled_mono_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct UiPaintKey {
    generation: u64,
    hits_count: usize,
    query: Option<UiSearchStamp>,
}

static UI_TRACE_PATH: OnceLock<Option<PathBuf>> = OnceLock::new();

fn ui_trace_file() -> Option<&'static Path> {
    UI_TRACE_PATH
        .get_or_init(|| {
            std::env::var_os("XS_TRACE_FILE")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        })
        .as_deref()
}

/// 以追加 JSONL 行形式落盘一条匿名单调绘制事件；失败静默忽略，绝不干扰 UI 渲染。
fn append_ui_first_paint_trace_to(path: &Path, channel: &str, key: UiPaintKey) {
    use std::io::Write as _;
    if xs_platform::validate_local_path(path, true).is_err() {
        return;
    }
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        let _ = xs_platform::create_local_dir_all(parent);
    }
    let event = UiFirstPaintTrace {
        stage: "ui_first_paint",
        channel,
        generation: key.generation,
        hits_count: key.hits_count,
        mono_ms: xs_platform::monotonic_ms(),
        query_id: key.query.map(|query| query.id),
        scheduled_mono_ms: key.query.map(|query| query.scheduled_mono_ms),
    };
    let Ok(line) = serde_json::to_string(&event) else {
        return;
    };
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(file, "{line}");
    }
}

/// 判断右侧实时预览面板在当前窗口逻辑宽度下是否实际可见。
fn is_live_preview_panel_visible(show_live_preview: bool, viewport_width: f32) -> bool {
    show_live_preview && (!viewport_width.is_finite() || viewport_width >= LIVE_PREVIEW_MIN_WIDTH)
}

/// 根据搜索框可用宽度与实际测量统计文本宽度，计算 `(输入框宽度, 是否框内显示统计)`，彻底防压盖。
fn compute_search_box_layout(box_width: f32, has_query: bool, stats_width: f32) -> (f32, bool) {
    let icon_reserve = 26.0;
    let clear_reserve = if has_query { 28.0 } else { 0.0 };
    let show_inline = stats_width > 0.0
        && box_width >= SEARCH_INLINE_STATS_MIN_WIDTH
        && (box_width - icon_reserve - clear_reserve - stats_width - 20.0) >= 260.0;
    let right_reserve = if show_inline {
        clear_reserve + stats_width + 16.0
    } else {
        clear_reserve + 8.0
    };
    let edit_w = (box_width - icon_reserve - right_reserve).max(120.0);
    (edit_w, show_inline)
}

/// 计算主列表当前页码与可达最大页码（受 `MAX_FILE_OFFSET` 限制）。
fn compute_file_page_bounds(total: usize, offset: usize, page_size: usize) -> (usize, usize) {
    let page_size = page_size.max(1);
    let max_offset_pages = MAX_FILE_OFFSET / page_size + 1;
    let total_pages = total.div_ceil(page_size).max(1).min(max_offset_pages);
    let current_page = (offset / page_size + 1).min(total_pages);
    (current_page, total_pages)
}

/// 将用户输入的页码安全夹紧并转换为目标 `offset`。
fn target_offset_for_page(page: usize, max_page: usize, page_size: usize) -> usize {
    let clamped = page.clamp(1, max_page.max(1));
    ((clamped - 1) * page_size.max(1)).min(MAX_FILE_OFFSET)
}

fn format_offline_root_badge(off: &WatchOfflineRoot) -> String {
    let name = off
        .label
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            Path::new(&off.path)
                .file_name()
                .and_then(|n| n.to_str())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or(off.path.as_str());
    let time = off
        .last_online_unix
        .map(|u| format_hh_mm(u as i64))
        .filter(|s| !s.is_empty())
        .map(|hhmm| format!("上次在线 {hhmm}，"))
        .unwrap_or_default();
    format!("离线：{name}（{time}不可打开）")
}

/// 首次扫描历史提示记录（避免“首次扫描 16 项”与“当前索引 25 项”同屏矛盾）。
#[derive(Clone, Debug)]
struct LastScanNotice {
    finished_at_unix: i64,
    indexed: usize,
    elapsed_secs: f64,
    skipped: u64,
    durability_warning: Option<String>,
}

impl LastScanNotice {
    fn format_for_current(&self, current_index_len: Option<usize>) -> String {
        let hhmm = format_hh_mm(self.finished_at_unix);
        let time_tag = if hhmm.is_empty() {
            String::new()
        } else {
            format!(" ({hhmm})")
        };
        let base = match current_index_len {
            Some(cur) if cur != self.indexed => format!(
                "首次扫描{time_tag}：{} 项 · 当前索引已更新至 {cur} 项（耗时 {:.1} 秒，按策略跳过 {} 项）。",
                self.indexed, self.elapsed_secs, self.skipped
            ),
            _ => format!(
                "扫描完成{time_tag}：{} 项，耗时 {:.1} 秒，按策略跳过 {} 项。",
                self.indexed, self.elapsed_secs, self.skipped
            ),
        };
        match &self.durability_warning {
            Some(warning) => format!("{base} 新索引已发布，落盘持久性未确认：{warning}"),
            None => base,
        }
    }
}

/// 从 `content.meta.json` 轻量提取 `(generation, updated_at, scope_token)`，避免打开 SQLite。
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Deserialize)]
struct LightContentMeta {
    #[serde(default)]
    generation: u64,
    #[serde(default)]
    updated_at: u64,
    #[serde(default)]
    scope_token: String,
}

fn read_light_content_meta(dir: &Path) -> Option<(FileRevision, LightContentMeta)> {
    let path = dir.join("content.meta.json");
    let rev = FileRevision::at_path(&path).ok()?;
    let bytes = std::fs::read(&path).ok()?;
    let meta = serde_json::from_slice::<LightContentMeta>(&bytes).ok()?;
    Some((rev, meta))
}

/// 判断正文发布快照是否发生实质变化（用于自动刷新判定与单元测试）。
#[allow(clippy::too_many_arguments)]
fn content_publication_changed(
    prev_rev: Option<&FileRevision>,
    prev_gen: u64,
    prev_updated_at: u64,
    prev_scope: &str,
    cur_rev: Option<&FileRevision>,
    cur_gen: u64,
    cur_updated_at: u64,
    cur_scope: &str,
) -> bool {
    prev_rev != cur_rev
        || prev_gen != cur_gen
        || prev_updated_at != cur_updated_at
        || prev_scope != cur_scope
}

/// 零结果 9 态精确诊断（明确告知用户本次查了哪里、为何为零、还有哪些未收/需 OCR/离线）。
#[derive(Clone, Debug, PartialEq, Eq)]
enum ZeroResultDiagnosis {
    /// 1. 未启用正文检索
    Disabled,
    /// 2. 已启用正文但尚未建库
    MissingIndex,
    /// 3. 正在收录/建库中（含前台建库或后台队列）
    Indexing { detail: String },
    /// 4. 正在查询中（未返回前绝不显示“未找到”）
    Searching,
    /// 5. 路径或扩展名筛选范围无效/交集为空
    InvalidScope { reason: String },
    /// 6. 路径超出当前已授权目录范围
    UnauthorizedScope { reason: String },
    /// 7. 已完整查询为 0，但库内存在需 OCR / 加密 / 失败 / 部分收录文档
    PartialOrNeedsOcr { summary: String },
    /// 8. 存在离线根目录导致部分或全部资料暂时不可达
    OfflineRoot { all_offline: bool, summary: String },
    /// 9. 完整查询后确实为零
    TrulyEmpty { scope_hint: String },
}

#[allow(clippy::too_many_arguments)]
fn diagnose_zero_results(
    plan: &query_plan::UnifiedQueryPlan,
    content_status: &ContentIndexStatus,
    name_searching: bool,
    content_busy: bool,
    content_summary: Option<&ContentStatusSummary>,
    watch_status: Option<&WatchStatusSnapshot>,
    now_unix: u64,
    content_scope_state: Option<&str>,
    content_offline_roots: &[String],
    scope_hint: &str,
) -> ZeroResultDiagnosis {
    // 1. 属性筛选语法错误优先显式提示，绝不静默放宽或误报为空
    if let Some(reason) = &plan.file_filter_error {
        return ZeroResultDiagnosis::InvalidScope {
            reason: reason.clone(),
        };
    }
    // 2. 路径未授权、待建索引或范围交集为空优先明示
    if let query_plan::PathConstraint::Unauthorized { reason } = &plan.path_constraint {
        return ZeroResultDiagnosis::UnauthorizedScope {
            reason: reason.clone(),
        };
    }
    if let query_plan::PathConstraint::PendingIndex { reason } = &plan.path_constraint {
        return ZeroResultDiagnosis::Indexing {
            detail: reason.clone(),
        };
    }
    if let query_plan::PathConstraint::EmptyImpossible { reason } = &plan.path_constraint {
        return ZeroResultDiagnosis::InvalidScope {
            reason: reason.clone(),
        };
    }
    if let Some(reason) = &plan.ext_impossible_reason {
        return ZeroResultDiagnosis::InvalidScope {
            reason: reason.clone(),
        };
    }
    if name_searching || content_busy {
        return ZeroResultDiagnosis::Searching;
    }
    let watch_view = evaluate_watch_status(watch_status, now_unix);
    let recovering_meta = content_summary.is_some_and(|s| s.meta_publish_pending)
        || matches!(
            watch_view,
            WatchStatusView::Fresh(ws) if ws.meta_publish_pending || ws.state == "recovering_meta"
        );
    if recovering_meta {
        return ZeroResultDiagnosis::Indexing {
            detail: "正文索引正在自动恢复发布，完成后自动呈现最新结果。".into(),
        };
    }
    if matches!(content_status, ContentIndexStatus::Building) {
        return ZeroResultDiagnosis::Indexing {
            detail: "正在后台建立或更新正文索引，完成后自动呈现最新结果。".into(),
        };
    }
    if let WatchStatusView::Fresh(ws) = watch_view {
        let active_queue = ws.pending_content + ws.retrying_content;
        if active_queue > 0 && !ws.paused {
            return ZeroResultDiagnosis::Indexing {
                detail: format!(
                    "后台仍有 {} 项待同步、{} 项待重试，完成后结果将自动刷新。",
                    ws.pending_content, ws.retrying_content
                ),
            };
        }
    }
    if matches!(content_status, ContentIndexStatus::Disabled) && !plan.folders_only {
        return ZeroResultDiagnosis::Disabled;
    }
    if matches!(content_status, ContentIndexStatus::Missing) && !plan.folders_only {
        return ZeroResultDiagnosis::MissingIndex;
    }
    // 全部离线或部分离线：绝不将 0 命中误导为“确实没有”
    let all_offline = content_scope_state == Some("all_offline")
        || matches!(watch_view, WatchStatusView::Fresh(ws) if ws.state == "offline");
    if let WatchStatusView::Fresh(ws) = watch_view {
        if !ws.offline_roots.is_empty() {
            let badges: Vec<String> = ws
                .offline_roots
                .iter()
                .map(format_offline_root_badge)
                .collect();
            return ZeroResultDiagnosis::OfflineRoot {
                all_offline,
                summary: badges.join(" · "),
            };
        }
    }
    if all_offline || !content_offline_roots.is_empty() {
        let summary = if content_offline_roots.is_empty() {
            "全部已授权目录当前离线不可访问".to_owned()
        } else {
            content_offline_roots
                .iter()
                .map(|p| format!("离线：{p}"))
                .collect::<Vec<_>>()
                .join(" · ")
        };
        return ZeroResultDiagnosis::OfflineRoot {
            all_offline,
            summary,
        };
    }
    if let Some(summary) = content_summary {
        let gap = format_content_coverage_gaps(summary);
        if !gap.is_empty() && !plan.folders_only {
            return ZeroResultDiagnosis::PartialOrNeedsOcr {
                summary: format!("正文索引含 {} 个源文件 · {gap}", summary.documents),
            };
        }
    }
    ZeroResultDiagnosis::TrulyEmpty {
        scope_hint: scope_hint.to_owned(),
    }
}

/// 将 `ContentStatusSummary` 中的需 OCR / 加密 / 损坏 / 占用 / 部分收录汇总为普通人看得懂的中文短句。
fn format_content_coverage_gaps(summary: &ContentStatusSummary) -> String {
    let mut parts = Vec::new();
    if summary.needs_ocr_count > 0 {
        parts.push(format!("{} 份需 OCR", summary.needs_ocr_count));
    }
    if summary.encrypted_count > 0 {
        parts.push(format!("{} 份加密需密码", summary.encrypted_count));
    }
    if summary.partial_documents > 0 {
        parts.push(format!("{} 份部分收录", summary.partial_documents));
    }
    if summary.locked_count > 0 {
        parts.push(format!("{} 份暂被占用重试中", summary.locked_count));
    }
    let failed = summary.corrupt_count + summary.other_failed_count;
    if failed > 0 {
        parts.push(format!("{failed} 份读取失败"));
    }
    let unsupported = summary.unsupported_files.max(summary.unsupported_count);
    if unsupported > 0 {
        parts.push(format!("{unsupported} 份格式暂不支持"));
    }
    parts.join("、")
}

// documents 已包含部分收录的源文件。一个 ZIP 在覆盖统计中只占一份，在结果中可命中多篇。
fn coverage_counts(summary: &ContentStatusSummary) -> (usize, usize) {
    (
        summary.documents.saturating_sub(summary.partial_documents),
        summary.documents + summary.dead_letters_total,
    )
}

/// 格式化底部状态栏的可读正文覆盖摘要。
fn format_content_coverage_summary(summary: &ContentStatusSummary) -> String {
    let gaps = format_content_coverage_gaps(summary);
    if gaps.is_empty() {
        format!("正文索引 · {} 个源文件", summary.documents)
    } else {
        format!("正文索引 · {} 个源文件 · {gaps}", summary.documents)
    }
}

/// 分页区贴合中央内容区底边，状态栏由外层面板管理。极短窗口优先保证分页可见。
fn split_results_area(
    area: egui::Rect,
    has_files: bool,
    control_height: f32,
) -> (egui::Rect, egui::Rect) {
    let height = if has_files {
        (control_height + 14.0)
            .max(40.0)
            .min(area.height().max(0.0))
    } else {
        0.0
    };
    let mut pager = area;
    pager.min.y = area.bottom() - height;
    let mut list = area;
    list.max.y = (pager.top() - if has_files { 4.0 } else { 0.0 }).max(area.top());
    (list, pager)
}

fn format_hh_mm(secs: i64) -> String {
    if secs <= 0 {
        return String::new();
    }
    xs_platform::compliance::format_datetime(secs)
        .get(11..16)
        .unwrap_or_default()
        .to_owned()
}

/// 快捷搜索与主搜索框的并行正文检索路由计划（含目录、扩展名与文件属性同步过滤条件）。
#[derive(Clone, Debug, PartialEq, Eq)]
struct InlineContentPlan {
    query: String,
    content_only: bool,
    limit: usize,
    path_prefixes: Option<Vec<String>>,
    ext_filter: Option<Vec<String>>,
    file_filter: Option<String>,
}

/// 主窗口与快捷搜索对正文索引运行状态的划分（禁止把缺库/建库中/元数据恢复/失败伪装成“无匹配”）。
#[derive(Clone, Debug, PartialEq, Eq)]
enum ContentIndexStatus {
    Disabled,
    Building,
    RecoveringMeta,
    Missing,
    Failed(String),
    ReadyWithSkipped { documents: usize, failed: usize },
    Ready,
}

#[allow(clippy::too_many_arguments)]
fn classify_content_status(
    content_enabled: bool,
    meta_exists: bool,
    is_rebuilding: bool,
    recovering_meta: bool,
    last_rebuild_error: Option<&str>,
    inline_error: Option<&str>,
    content_summary: Option<&ContentStatusSummary>,
    last_build_summary: Option<(usize, usize, usize, bool)>,
) -> ContentIndexStatus {
    if !content_enabled {
        return ContentIndexStatus::Disabled;
    }
    if is_rebuilding {
        return ContentIndexStatus::Building;
    }
    if recovering_meta {
        return ContentIndexStatus::RecoveringMeta;
    }
    if let Some(err) = last_rebuild_error.filter(|e| !e.trim().is_empty()) {
        return ContentIndexStatus::Failed(err.to_owned());
    }
    if !meta_exists {
        return ContentIndexStatus::Missing;
    }
    if let Some(err) = inline_error.filter(|e| !e.trim().is_empty()) {
        let lower = err.to_ascii_lowercase();
        if err.contains("尚未建立")
            || err.contains("未找到正文索引")
            || err.contains("缺少正文")
            || lower.contains("content.meta")
        {
            return ContentIndexStatus::Missing;
        }
        return ContentIndexStatus::Failed(err.to_owned());
    }
    // 单一快照事实源：优先采用最新 `ContentStatusSummary` 的文档与异常计数，杜绝同窗口旧横幅（9 份）与状态栏（12 篇）矛盾
    if let Some(summary) = content_summary {
        let failed = summary.encrypted_count
            + summary.corrupt_count
            + summary.other_failed_count
            + summary.locked_count;
        if failed > 0 {
            return ContentIndexStatus::ReadyWithSkipped {
                documents: summary.documents,
                failed,
            };
        }
        return ContentIndexStatus::Ready;
    }
    if let Some((documents, _reused, failed, _complete)) = last_build_summary {
        if failed > 0 {
            return ContentIndexStatus::ReadyWithSkipped { documents, failed };
        }
    }
    ContentIndexStatus::Ready
}

/// 右侧实时预览栏的后台加载载荷。
struct LivePreviewPayload {
    path: String,
    name: String,
    size: Option<u64>,
    modified: Option<i64>,
    source: String,
    gov: Option<xs_content::GovMeta>,
    snippet_hit: Option<(String, xs_content::ContentHit, usize)>,
    body: LivePreviewPayloadBody,
}

enum LivePreviewPayloadBody {
    Image(egui::ColorImage),
    Segments {
        segments: Vec<(String, String)>,
        truncated: bool,
        skipped_before: usize,
        total_segments: usize,
    },
    Info(String),
}

enum LivePreviewState {
    Idle,
    Loading {
        path: String,
        name: String,
    },
    Ready(Box<LivePreviewReady>),
    Error {
        path: String,
        name: String,
        message: String,
    },
}

struct LivePreviewReady {
    path: String,
    name: String,
    size: Option<u64>,
    modified: Option<i64>,
    source: String,
    gov: Option<xs_content::GovMeta>,
    snippet_hit: Option<(String, xs_content::ContentHit, usize)>,
    body: LivePreviewReadyBody,
}

enum LivePreviewReadyBody {
    Image(egui::TextureHandle),
    Segments {
        segments: Vec<(String, String)>,
        truncated: bool,
        skipped_before: usize,
        total_segments: usize,
    },
    Info(String),
}

struct VolumeCard {
    volume: xs_platform::VolumeCapability,
    capacity: Option<u64>,
}

#[derive(Clone, Copy)]
enum ResultAction {
    Open,
    OpenParent,
    CopyPath,
    CopyArchiveMember,
    ExtractArchiveMember,
    Preview,
    QuickSwitch,
}

#[allow(clippy::large_enum_variant)]
enum ActionOutcome {
    Opened,
    CopyPath(String),
    CopyArchiveMember(String),
    Preview(Preview<egui::ColorImage>),
}

struct Preview<I> {
    path: String,
    /// 若预览的是归档内成员，则记录规范化成员路径（如 `附件/细则.docx`）；普通文件为 `None`。
    entry: Option<String>,
    /// 规范化唯一标识（外层完整路径 + 可选 `!/成员路径`），用于 Space 切换与过期校验精确比对。
    identity: String,
    name: String,
    content: PreviewContent<I>,
    find_query: String,
    find_index: usize,
    /// 打开放大预览时记录的底层文件对象修订版本，用于校验结果变更或文件修改后的过期性。
    bound_revision: Option<FileRevision>,
}

impl<I> Preview<I> {
    /// 精确判断当前弹窗是否与选中项 `(path, entry)` 对应同一文件或同一归档成员。
    fn matches_target(&self, path: &str, entry: Option<&str>) -> bool {
        let outer = content::normalize_path_identity(path);
        let expected_identity = match entry {
            Some(member) if !member.is_empty() => format!("{outer}!/{member}"),
            _ => outer,
        };
        self.identity == expected_identity
    }
}

enum PreviewContent<I> {
    Text {
        text: String,
        truncated: bool,
        skipped_before: usize,
        total_segments: usize,
    },
    Image(I),
}

fn discover_volume_cards() -> Result<Vec<VolumeCard>, String> {
    let volumes = xs_platform::volumes().map_err(|error| error.to_string())?;
    Ok(volumes
        .into_iter()
        .filter(|volume| volume.local && volume.fixed)
        .map(|volume| {
            let capacity = (volume.standard_supported
                && xs_platform::validate_local_path(Path::new(&volume.root), false).is_ok())
            .then(|| fs2::total_space(&volume.root).ok())
            .flatten();
            VolumeCard { volume, capacity }
        })
        .collect())
}

/// Request IDs, independent of persisted generation numbers, protect the UI
/// against late worker results after a scope edit, reload, or fast new query.
/// 同时缓存当前已加载内存索引的全深度目录集合，避免每次路径解析重复磁盘遍历。
#[derive(Default)]
struct SearchGate {
    request: u64,
    epoch: u64,
}
impl SearchGate {
    fn next(&mut self) -> u64 {
        self.request = self.request.wrapping_add(1);
        self.request
    }
    fn invalidate_index(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        self.next();
    }
    fn accepts(&self, request: u64, epoch: u64) -> bool {
        request == self.request && epoch == self.epoch
    }
}

// 模式与输入文字不变时，渲染、导航和派发共享同一份查询计划。
#[derive(Clone, Copy, PartialEq, Eq)]
struct QueryPlanMode {
    filter: Filter,
    workspace: WorkspacePreset,
    smart_mode: bool,
    quick_view: bool,
    quick_content_only: bool,
    match_scope: MatchScope,
}

#[derive(Default)]
struct QueryPlanCache {
    current: RefCell<Option<(QueryPlanMode, Arc<query_plan::UnifiedQueryPlan>)>>,
}

impl QueryPlanCache {
    fn get_or_build(
        &self,
        query: &str,
        mode: QueryPlanMode,
        build: impl FnOnce() -> query_plan::UnifiedQueryPlan,
    ) -> Arc<query_plan::UnifiedQueryPlan> {
        if let Some((cached_mode, plan)) = self.current.borrow().as_ref() {
            if *cached_mode == mode && plan.raw_query == query {
                return Arc::clone(plan);
            }
        }
        let plan = Arc::new(build());
        self.current.replace(Some((mode, Arc::clone(&plan))));
        plan
    }

    fn clear(&mut self) {
        self.current.get_mut().take();
    }
}

struct ContentPublication {
    present: bool,
    generation: u64,
    scope_token: String,
    settings_scope: Option<String>,
    summary: Option<ContentStatusSummary>,
    dirs: Option<Arc<query_plan::DirectoryCatalog>>,
}

fn publication_is_due(
    last: Option<Instant>,
    now: Instant,
    interval: Duration,
    force: bool,
) -> bool {
    force || last.is_none_or(|at| now.saturating_duration_since(at) >= interval)
}

/// 大量补扫代次连续发布时合并静态窗口读取；用户查询则优先跟进。
fn name_publication_interval(bulk_sync: bool, requested_by_user: bool) -> Duration {
    if !bulk_sync {
        Duration::from_millis(120)
    } else if requested_by_user {
        Duration::from_secs(1)
    } else {
        Duration::from_secs(15)
    }
}

#[derive(Default)]
struct ProfileMonitorDemand {
    name_refresh: AtomicBool,
    minimized: AtomicBool,
}

/// 统计会读取文档与死信表。查询只观察发布文件，统计按独立预算追上代次。
fn content_summary_refresh_due(
    last: Option<Instant>,
    now: Instant,
    bulk_sync: bool,
    dirty: bool,
    force: bool,
) -> bool {
    force
        || (dirty
            && publication_is_due(
                last,
                now,
                Duration::from_secs(if bulk_sync { 30 } else { 3 }),
                false,
            ))
}

struct App {
    data_dir: PathBuf,
    tx: Sender<Message>,
    rx: Receiver<Message>,
    settings: Option<Settings>,
    persisted: bool,
    index: Option<Arc<Index>>,
    loading: bool,
    load_request: u64,
    load_active: bool,
    pending_reload: Option<(bool, bool)>,
    query: String,
    filter: Filter,
    workspace: WorkspacePreset,
    smart_mode: bool,
    offset: usize,
    /// 主列表分页栏页码跳转输入值（1-based）。
    file_page_input: usize,
    sort: Option<ColumnSort>,
    budget_ms: u64,
    search_due: Option<Instant>,
    gate: SearchGate,
    search_cancel: Option<Arc<AtomicBool>>,
    searching: bool,
    results: Option<SearchResponse>,
    dupe_report: Option<Box<DupeReport>>,
    selected: Option<Selection>,
    search_error: Option<String>,
    inline_content: content::InlineContentSearch,
    quick_content_only: bool,
    match_scope: MatchScope,
    container_scope: ContainerScope,
    content_meta_present: bool,
    pending_content_publication: Option<ContentPublication>,
    last_content_generation: u64,
    last_content_scope_token: String,
    content_summary: Option<ContentStatusSummary>,
    name_dirs: Option<Arc<query_plan::DirectoryCatalog>>,
    /// 当前内存 `name_dirs` 对应的索引代次（仅在索引换代时才按需失效/重建）。
    name_dirs_generation: Option<u64>,
    /// 正在后台基于现有 `Arc<Index>` 构建目录表的目标索引代次，防重复派发。
    name_dirs_building_generation: Option<u64>,
    content_dirs: Option<Arc<query_plan::DirectoryCatalog>>,
    query_plan_cache: QueryPlanCache,
    watch_status: Option<WatchStatusSnapshot>,
    /// 记录上一帧后台是否处于批量补扫态，用于捕获 `true -> false` 结束边沿自动刷新一次。
    last_bulk_sync: bool,
    /// 最小化期间收到的 `Message::ExternalChange` 推迟至窗口恢复后一次性重载。
    deferred_external_reload: bool,
    pending_auto_refresh_due: Option<Instant>,
    preserve_selection_path: Option<(bool, String)>,
    /// 静默自动刷新发起的查询标记：即使当前无选中项也保留页码、滚动与旧列表避免闪烁。
    preserve_existing_on_search: bool,
    /// 阶段 0 单调时钟埋点：待本帧渲染完毕后落盘的最新名称/正文代次。
    pending_name_paint_trace: Option<UiPaintKey>,
    pending_content_paint_trace: Option<UiPaintKey>,
    last_traced_name_key: Option<UiPaintKey>,
    last_traced_content_key: Option<UiPaintKey>,
    query_search_stamp: Option<UiSearchStamp>,
    last_scan_notice: Option<LastScanNotice>,
    show_coverage_modal: bool,
    open_wizard_on_load: bool,
    app_icon_tex: Option<egui::TextureHandle>,
    show_live_preview: bool,
    show_sidebar: bool,
    compact_results: bool,
    name_only: bool,
    live_preview_req: u64,
    live_preview_key: Option<String>,
    live_preview_cancel: Option<Arc<AtomicBool>>,
    live_preview_loc_idx: usize,
    live_preview: LivePreviewState,
    modal_preview_cancel: Option<Arc<AtomicBool>>,
    screenshot_out: Option<PathBuf>,
    screenshot_delay: Duration,
    screenshot_requested: bool,
    screenshot_requested_at: Option<Instant>,
    screenshot_saved: bool,
    select_first: bool,
    scan_request: u64,
    scan_cancel: Option<Arc<AtomicBool>>,
    scan_progress: Option<ScanProgress>,
    scan_started: Option<Instant>,
    saving: bool,
    opening: bool,
    picking_folder: bool,
    preview: Option<Preview<egui::TextureHandle>>,
    high_contrast: bool,
    wizard: Option<Wizard>,
    notice: Option<String>,
    error: Option<String>,
    show_help: bool,
    started: Instant,
    smoke_test: bool,
    smoke_exit_requested: bool,
    close_after_save: bool,
    cjk_font: bool,
    view: View,
    view_queries: [String; 2],
    view_filters: [Filter; 2],
    view_positions: [Option<egui::Pos2>; 2],
    desktop_commands: Option<Receiver<HostMessage>>,
    close_notified: bool,
    focus_query: bool,
    ime_composing: bool,
    monitor_stop: Arc<AtomicBool>,
    monitor_demand: Arc<ProfileMonitorDemand>,
    directory_demand: Arc<AtomicBool>,
    activity: activity::Activity,
    activity_busy: bool,
    show_activity: bool,
    utility: utility::Pane,
    diagnostics: diagnostics::Pane,
    connectors: connectors_ui::ConnectorsPane,
    carriers: carriers_ui::CarriersPane,
    installed_apps: Vec<xs_platform::apps::AppEntry>,
    open_explorer_paths: Vec<PathBuf>,
    explorer_busy: bool,
    system_busy: bool,
    explorer_paths_updated: Option<Instant>,
    power_status: PowerStatus,
    service_state: ServiceState,
    system_status_updated: Instant,
    content_tab: bool,
    content: content::Pane,
    close_after_content: bool,
    initial_content_query: Option<String>,
    content_smoke_since: Option<Instant>,
    #[cfg(windows)]
    native_window: Option<windows_sys::Win32::Foundation::HWND>,
    #[cfg(windows)]
    focus_native_until: Option<Instant>,
}

fn send(tx: &Sender<Message>, ctx: &egui::Context, message: Message) {
    let _ = tx.send(message);
    ctx.request_repaint();
}

fn monitor_profile(
    dir: PathBuf,
    stop: Arc<AtomicBool>,
    demand: Arc<ProfileMonitorDemand>,
    directory_demand: Arc<AtomicBool>,
    tx: Sender<Message>,
    ctx: egui::Context,
    monitor_name: bool,
) {
    std::thread::spawn(move || {
        xs_platform::apply_background_eco_qos();
        // 空闲时仅比较修订，不反复读设置、解码目录或打开索引快照。
        let settings_path = operations::settings_path(&dir);
        let pointer = dir.join("index").join("CURRENT.json");
        let meta_path = dir.join("content.meta.json");
        let mut settings_rev = None;
        let mut pointer_rev = FileRevision::at_path(&pointer).ok();
        let mut scopes = None;
        let mut last_summary_read = None::<Instant>;
        let mut last_content_poll = None::<Instant>;
        let mut summary_dirty = true;
        let mut summary = None::<ContentStatusSummary>;
        let mut last_directory_read = None::<Instant>;
        let mut directory_generation = 0;
        let mut content_dirs = None;
        let mut last_name_load = None::<Instant>;
        let mut prev_content = None::<(FileRevision, LightContentMeta)>;
        let mut prev_watch = None;
        let mut last_watch_snapshot = None::<WatchStatusSnapshot>;
        let mut was_watch_fresh = false;
        let mut bulk_sync = false;
        let mut was_requested = false;
        let mut first = true;
        let mut was_minimized = false;
        while !stop.load(Ordering::Relaxed) {
            let now = Instant::now();
            let now_unix = current_unix_secs();
            let revision = FileRevision::at_path(&settings_path).ok();
            let mut profile_scope_changed = false;
            if first || settings_rev != revision {
                let current = operations::load_settings(&dir)
                    .and_then(|settings| {
                        Ok((
                            settings.scope_token()?,
                            settings.content_scope_token()?,
                            settings.content_enabled,
                        ))
                    })
                    .ok();
                profile_scope_changed = !first && current != scopes;
                scopes = current;
                settings_rev = if scopes.is_some() { revision } else { None };
            }
            let settings_scope = scopes.as_ref().map(|(_, content, _)| content);
            let content_enabled = scopes.as_ref().is_some_and(|(_, _, enabled)| *enabled);

            // 最小化守卫前移到 watch_status.json 读盘与 send(WatchStatus) 之前：
            // 最小化期间仅低频核查 settings.json 授权撤销，不再每 750ms 读盘并唤醒 GUI 事件循环。
            let minimized = demand.minimized.load(Ordering::Relaxed);
            let restored = was_minimized && !minimized;
            was_minimized = minimized;
            if should_skip_monitor_work_while_minimized(minimized, first, profile_scope_changed) {
                std::thread::sleep(Duration::from_millis(1000));
                continue;
            }

            let was_bulk = bulk_sync;
            let watch_rev = FileRevision::at_path(&dir.join(WATCH_STATUS_FILE)).ok();
            if first || restored || watch_rev != prev_watch {
                prev_watch = watch_rev;
                let snapshot = load_watch_status_tolerant(&dir);
                last_watch_snapshot = snapshot.clone();
                send(&tx, &ctx, Message::WatchStatus(snapshot));
            }
            // 每轮均定期复检 watch_status 新鲜度：若后台 watch 异常退出且快照过期，立刻解除 bulk_sync 节流。
            let now_watch_fresh = matches!(
                evaluate_watch_status(last_watch_snapshot.as_ref(), now_unix),
                WatchStatusView::Fresh(_)
            );
            bulk_sync = is_watch_bulk_sync(last_watch_snapshot.as_ref(), now_unix);
            if was_watch_fresh && !now_watch_fresh {
                ctx.request_repaint();
            }
            was_watch_fresh = now_watch_fresh;
            let requested = directory_demand.load(Ordering::Relaxed);
            let started = requested && !was_requested;
            was_requested = requested;
            let force = first || restored || profile_scope_changed || (was_bulk && !bulk_sync);
            let pointer_now = FileRevision::at_path(&pointer).ok();
            // 仅在索引指针文件或授权范围真实变化时触发名称重载，绝不因 `path:` 需求重读磁盘 `.xsi` 索引。
            let user_requested = demand.name_refresh.load(Ordering::Relaxed);
            let name_throttle = name_publication_interval(bulk_sync, user_requested);
            if pointer_now == pointer_rev {
                demand.name_refresh.store(false, Ordering::Relaxed);
            }
            if monitor_name
                && (profile_scope_changed
                    || (pointer_now != pointer_rev
                        && publication_is_due(
                            last_name_load,
                            now,
                            name_throttle,
                            force || pointer_now.is_none(),
                        )))
            {
                demand.name_refresh.store(false, Ordering::Relaxed);
                pointer_rev = pointer_now;
                last_name_load = Some(now);
                let retained = profile_scope_changed.then(|| {
                    let settings = operations::load_settings(&dir).ok();
                    App::retained_content_roots(settings.as_ref())
                });
                send(&tx, &ctx, Message::ExternalChange(retained));
            }
            // 只用小型发布文件跟踪实时查询代次。补扫期间合并连续代次，停扫后立即追上。
            let refresh_interval = Duration::from_millis(if bulk_sync { 8000 } else { 120 });
            let refresh_dirs = requested
                && prev_content.as_ref().is_some_and(|(_, meta)| {
                    meta.generation > 0 && meta.generation != directory_generation
                })
                && publication_is_due(
                    last_directory_read,
                    now,
                    Duration::from_secs(if bulk_sync { 20 } else { 0 }),
                    force || started,
                );
            let meta_rev = FileRevision::at_path(&meta_path).ok();
            let meta_changed = meta_rev.as_ref() != prev_content.as_ref().map(|(r, _)| r);
            let refresh_meta = force
                || (meta_changed
                    && (meta_rev.is_none()
                        || publication_is_due(last_content_poll, now, refresh_interval, false)));
            let refresh_summary = content_enabled
                && content_summary_refresh_due(
                    last_summary_read,
                    now,
                    bulk_sync,
                    summary_dirty
                        || meta_changed
                        || matches!(
                            evaluate_watch_status(last_watch_snapshot.as_ref(), now_unix),
                            WatchStatusView::Fresh(s) if s.meta_publish_pending
                        ),
                    first || profile_scope_changed,
                );
            if !refresh_meta && !refresh_dirs && !refresh_summary {
                std::thread::sleep(Duration::from_millis(if bulk_sync { 800 } else { 600 }));
                continue;
            }
            let cur_content = if refresh_meta {
                last_content_poll = Some(now);
                read_light_content_meta(&dir)
            } else {
                prev_content.clone()
            };
            let prev_rev = prev_content.as_ref().map(|(rev, _)| rev);
            let (prev_gen, prev_upd, prev_scope) = prev_content
                .as_ref()
                .map(|(_, m)| (m.generation, m.updated_at, m.scope_token.as_str()))
                .unwrap_or((0, 0, ""));
            let cur_rev = cur_content.as_ref().map(|(rev, _)| rev);
            let (cur_gen, cur_upd, cur_scope) = cur_content
                .as_ref()
                .map(|(_, m)| (m.generation, m.updated_at, m.scope_token.as_str()))
                .unwrap_or((0, 0, ""));
            let publication_changed = content_publication_changed(
                prev_rev, prev_gen, prev_upd, prev_scope, cur_rev, cur_gen, cur_upd, cur_scope,
            );
            let changed_scope = profile_scope_changed || prev_scope != cur_scope;
            if changed_scope || !content_enabled {
                summary = None;
            }
            summary_dirty |= publication_changed || changed_scope;
            if refresh_summary {
                last_summary_read = Some(now);
                match xs_content::content_status_summary(&dir) {
                    Ok(next) => {
                        summary = next;
                        summary_dirty = false;
                    }
                    Err(_) => {
                        // 写入竞争等暂时性错误按统计预算重试，同范围内继续提供上次有效统计。
                        summary_dirty = true;
                    }
                }
            }
            if force || refresh_dirs || publication_changed || refresh_summary {
                // 保留合法快照的代次。低频读出的旧统计不能把实时查询代次回退。
                let (generation, scope_token) = summary
                    .as_ref()
                    .filter(|s| s.generation >= cur_gen)
                    .map_or((cur_gen, cur_scope.to_owned()), |s| {
                        (s.generation, s.scope_token.clone())
                    });
                if cur_rev.is_none()
                    || generation == 0
                    || prev_scope != cur_scope
                    || profile_scope_changed
                {
                    content_dirs = None;
                    directory_generation = 0;
                }
                if requested
                    && cur_rev.is_some()
                    && generation > 0
                    && generation != directory_generation
                    && publication_is_due(
                        last_directory_read,
                        now,
                        Duration::from_secs(if bulk_sync { 20 } else { 0 }),
                        force || started || prev_scope != cur_scope,
                    )
                {
                    last_directory_read = Some(now);
                    if let Ok(paths) = xs_content::list_indexed_directories(&dir) {
                        content_dirs = Some(Arc::new(query_plan::DirectoryCatalog::new(paths)));
                        directory_generation = generation;
                    }
                }
                let publication = ContentPublication {
                    present: cur_rev.is_some(),
                    generation,
                    scope_token,
                    settings_scope: settings_scope.cloned(),
                    summary: summary.clone(),
                    dirs: content_dirs.clone(),
                };
                prev_content = cur_content;
                send(&tx, &ctx, Message::ContentPublished(Box::new(publication)));
            }
            first = false;
            std::thread::sleep(Duration::from_millis(if bulk_sync { 700 } else { 500 }));
        }
    });
}

fn run_scan(
    dir: &Path,
    cancel: &AtomicBool,
    mut progress: impl FnMut(ScanProgress),
) -> std::result::Result<ScanSummary, String> {
    let mut last = Instant::now() - Duration::from_secs(1);
    operations::rebuild(dir, cancel, |mut update| {
        if last.elapsed() >= Duration::from_millis(100) {
            if let Some(path) = &mut update.current_path {
                desktop::limit_query(path);
            }
            progress(update);
            last = Instant::now();
        }
    })
    .map(|outcome| ScanSummary {
        published: outcome.published,
        coverage_complete: outcome.report.complete && !outcome.report.cancelled,
        durability_warning: outcome.durability_warning,
        indexed: outcome.indexed,
        cancelled: outcome.report.cancelled,
        elapsed_ms: outcome.elapsed_ms,
        errors: outcome
            .report
            .errors
            .iter()
            .take(8)
            .map(|error| {
                let mut text = error.to_string();
                desktop::limit_text(&mut text, 800);
                text
            })
            .collect(),
        skipped: outcome.report.skipped_links
            + outcome.report.skipped_mounts
            + outcome.report.skipped_excluded
            + outcome.report.skipped_non_utf8
            + outcome.report.skipped_special,
    })
    .map_err(|error| format!("{error:#}"))
}

fn load_state(dir: &Path, offer_setup: bool, load_dirs: bool) -> Result<Loaded> {
    xs_platform::validate_local_path(dir, true)?;
    let path = operations::settings_path(dir);
    xs_platform::validate_local_path(&path, true)?;
    let persisted = match std::fs::symlink_metadata(&path) {
        Ok(_) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => return Err(e.into()),
    };
    let mut settings = if persisted {
        operations::load_settings(dir)?
    } else {
        Settings::default()
    };
    let offer_setup = offer_setup && settings.should_remind();
    let mut notice = None;
    let mut persisted = persisted;
    if offer_setup {
        let mut offered = settings.clone();
        offered.record_reminder();
        match operations::save_settings(dir, &offered) {
            Ok(commit) => {
                settings = operations::load_settings(dir)?;
                persisted = true;
                notice = commit
                    .warning()
                    .map(|warning| format!("提醒次数已保存；落盘持久性未确认：{warning}"));
            }
            Err(e) => notice = Some(format!("无法保存向导提醒次数：{e}")),
        }
    }
    let store = xs_core::persistence::Store::open(dir.join("index"))?;
    let index = if store.has_snapshot()? {
        match operations::load_index(dir) {
            Ok(index) => Some(Arc::new(index)),
            Err(e) => {
                notice = Some(format!("索引未加载：{e:#}"));
                None
            }
        }
    } else {
        None
    };
    let name_dirs = index.as_ref().filter(|_| load_dirs).map(|index| {
        Arc::new(query_plan::DirectoryCatalog::new(
            index.indexed_directories(),
        ))
    });
    Ok(Loaded {
        settings,
        persisted,
        index,
        name_dirs,
        notice,
        offer_setup,
    })
}

fn save_settings(
    dir: &Path,
    expected: Option<&Settings>,
    candidate: &Settings,
    action: SaveAction,
) -> Result<SettingsSaved> {
    let path = operations::settings_path(dir);
    xs_platform::validate_local_path(&path, true)?;
    match expected {
        Some(expected) => ensure!(
            &operations::load_settings(dir)? == expected,
            "配置已被其他窗口或命令行修改。请关闭向导，点击“重新加载”后再设置。"
        ),
        None => ensure!(
            !path.try_exists()?,
            "配置已由其他进程创建。请重新加载后再设置。"
        ),
    }
    candidate.validate()?;
    let validate_roots = match action {
        SaveAction::Apply => candidate.roots.as_slice(),
        SaveAction::Content if candidate.content_enabled => candidate.content_roots.as_slice(),
        _ => &[],
    };
    if !validate_roots.is_empty() {
        for scope in validate_roots {
            let root = Path::new(&scope.path);
            xs_platform::validate_local_path(root, false)?;
            ensure!(
                std::fs::symlink_metadata(root)?.is_dir(),
                "范围必须是本地文件夹：{}",
                scope.path
            );
        }
    }
    let commit = operations::save_settings(dir, candidate)?;
    let mut warning = commit.warning().map(str::to_owned);
    // A readback error after commit cannot turn a completed save into failure.
    let settings = match operations::load_settings(dir) {
        Ok(settings) => settings,
        Err(error) => {
            warning = Some(format!(
                "配置已保存，但重新读取失败，请重新加载：{error:#}{}",
                warning.map(|s| format!("；{s}")).unwrap_or_default()
            ));
            candidate.clone()
        }
    };
    Ok(SettingsSaved { settings, warning })
}

impl App {
    fn new(
        cc: &eframe::CreationContext<'_>,
        args: Args,
        view_queries: [String; 2],
        font: Option<Vec<u8>>,
    ) -> Self {
        let cjk_font = configure_ui(&cc.egui_ctx, font);
        let initial_content_query = (args.content
            && !view_queries[View::Main.index()].trim().is_empty())
        .then(|| view_queries[View::Main.index()].clone());
        let (tx, rx) = mpsc::channel();
        let monitor_stop = Arc::new(AtomicBool::new(false));
        let monitor_demand = Arc::new(ProfileMonitorDemand::default());
        let directory_demand = Arc::new(AtomicBool::new(false));
        monitor_profile(
            args.data_dir.clone(),
            monitor_stop.clone(),
            monitor_demand.clone(),
            directory_demand.clone(),
            tx.clone(),
            cc.egui_ctx.clone(),
            !args.smoke_test,
        );
        let desktop_commands = (args.mode == DesktopMode::Renderer).then(|| {
            let (tx, rx) = mpsc::sync_channel(8);
            let ctx = cc.egui_ctx.clone();
            std::thread::spawn(move || {
                let mut input = std::io::stdin().lock();
                while let Ok(Some(command)) = desktop::receive(&mut input) {
                    if tx.send(command).is_err() {
                        break;
                    }
                    ctx.request_repaint();
                }
                drop(tx);
                ctx.request_repaint();
            });
            rx
        });
        let app_icon_tex = load_app_icon_texture(&cc.egui_ctx);
        let mut app = Self {
            data_dir: args.data_dir,
            tx,
            rx,
            settings: None,
            persisted: false,
            index: None,
            loading: true,
            load_request: 0,
            load_active: false,
            pending_reload: None,
            query: view_queries[args.view.index()].clone(),
            filter: Filter::All,
            workspace: WorkspacePreset::All,
            smart_mode: true,
            offset: 0,
            file_page_input: 1,
            sort: None,
            budget_ms: 2500,
            search_due: None,
            gate: SearchGate::default(),
            search_cancel: None,
            searching: false,
            results: None,
            dupe_report: None,
            selected: None,
            search_error: None,
            inline_content: content::InlineContentSearch::default(),
            quick_content_only: false,
            match_scope: MatchScope::Document,
            container_scope: ContainerScope::All,
            content_meta_present: false,
            pending_content_publication: None,
            last_content_generation: 0,
            last_content_scope_token: String::new(),
            content_summary: None,
            name_dirs: None,
            name_dirs_generation: None,
            name_dirs_building_generation: None,
            content_dirs: None,
            query_plan_cache: QueryPlanCache::default(),
            watch_status: None,
            last_bulk_sync: false,
            deferred_external_reload: false,
            pending_auto_refresh_due: None,
            preserve_selection_path: None,
            preserve_existing_on_search: false,
            pending_name_paint_trace: None,
            pending_content_paint_trace: None,
            last_traced_name_key: None,
            last_traced_content_key: None,
            query_search_stamp: None,
            last_scan_notice: None,
            show_coverage_modal: false,
            open_wizard_on_load: args.open_wizard,
            app_icon_tex,
            show_live_preview: true,
            show_sidebar: true,
            compact_results: true,
            name_only: false,
            live_preview_req: 0,
            live_preview_key: None,
            live_preview_cancel: None,
            live_preview_loc_idx: 0,
            live_preview: LivePreviewState::Idle,
            modal_preview_cancel: None,
            screenshot_out: args.screenshot_out,
            screenshot_delay: Duration::from_millis(args.screenshot_delay_ms),
            screenshot_requested: false,
            screenshot_requested_at: None,
            screenshot_saved: false,
            select_first: args.select_first,
            scan_request: 0,
            scan_cancel: None,
            scan_progress: None,
            scan_started: None,
            saving: false,
            opening: false,
            picking_folder: false,
            preview: None,
            high_contrast: false,
            wizard: None,
            notice: None,
            error: None,
            show_help: false,
            started: Instant::now(),
            smoke_test: args.smoke_test,
            smoke_exit_requested: false,
            close_after_save: false,
            cjk_font,
            view: args.view,
            view_queries,
            view_filters: [Filter::All; 2],
            view_positions: [None; 2],
            desktop_commands,
            close_notified: false,
            focus_query: true,
            ime_composing: false,
            monitor_stop,
            monitor_demand,
            directory_demand,
            activity: activity::Activity::default(),
            activity_busy: false,
            show_activity: false,
            utility: utility::Pane::default(),
            diagnostics: diagnostics::Pane::default(),
            connectors: connectors_ui::ConnectorsPane::default(),
            carriers: carriers_ui::CarriersPane::default(),
            installed_apps: Vec::new(),
            open_explorer_paths: Vec::new(),
            explorer_busy: false,
            system_busy: false,
            explorer_paths_updated: None,
            power_status: PowerStatus::default(),
            service_state: ServiceState::NotInstalled,
            system_status_updated: Instant::now(),
            content_tab: args.content,
            content: content::Pane::default(),
            close_after_content: false,
            initial_content_query,
            content_smoke_since: None,
            #[cfg(windows)]
            native_window: desktop::windows::native_window(cc),
            #[cfg(windows)]
            focus_native_until: (args.mode == DesktopMode::Renderer && args.view == View::Quick)
                .then(|| Instant::now() + Duration::from_millis(600)),
        };
        app.emit_desktop(&RendererMessage::Ready);
        let tx = app.tx.clone();
        let ctx = cc.egui_ctx.clone();
        std::thread::spawn(move || {
            send(
                &tx,
                &ctx,
                Message::InstalledApps(xs_platform::apps::discover_installed_apps()),
            )
        });
        app.refresh_system_status(&cc.egui_ctx);
        app.reload(&cc.egui_ctx, app.view == View::Main);
        app
    }

    fn emit_desktop(&self, event: &RendererMessage) {
        if self.desktop_commands.is_some() {
            let _ = desktop::send(&mut std::io::stdout().lock(), event);
        }
    }

    fn query_edited(&mut self) {
        self.name_only = false;
        desktop::limit_query(&mut self.query);
        self.emit_desktop(&RendererMessage::Query {
            view: self.view,
            query: self.query.clone(),
        });
    }

    fn switch_view(&mut self, ctx: &egui::Context, view: View, query: Option<String>) {
        use egui::ViewportCommand as Cmd;
        if view != self.view {
            let (title, size, minimum) = view_geometry(view);
            ctx.send_viewport_cmd(Cmd::Maximized(false));
            ctx.send_viewport_cmd(Cmd::Title(title.into()));
            ctx.send_viewport_cmd(Cmd::Decorations(view == View::Main));
            ctx.send_viewport_cmd(Cmd::WindowLevel(if view == View::Quick {
                egui::WindowLevel::AlwaysOnTop
            } else {
                egui::WindowLevel::Normal
            }));
            // 分别记住两个窗口的外边框原点，避免装饰变化造成累积偏移。
            let position = ctx.input(|input| input.viewport().outer_rect.map(|rect| rect.min));
            self.view_positions[self.view.index()] = position;
            if let Some(position) = self.view_positions[view.index()].or(position) {
                ctx.send_viewport_cmd(Cmd::OuterPosition(position));
            }
            ctx.send_viewport_cmd(Cmd::MinInnerSize(minimum));
            ctx.send_viewport_cmd(Cmd::InnerSize(size));
            self.view_queries[self.view.index()] = std::mem::take(&mut self.query);
            self.view_filters[self.view.index()] = self.filter;
            self.view = view;
            if view == View::Quick {
                self.refresh_explorer_paths(ctx);
            } else {
                self.quick_content_only = false;
                if self.content_tab {
                    self.content.on_content_publication(&self.data_dir, ctx);
                }
            }
            self.inline_content.clear();
            self.reset_live_preview();
            self.query.clone_from(&self.view_queries[view.index()]);
            self.filter = self.view_filters[view.index()];
            self.emit_desktop(&RendererMessage::View(view));
            self.schedule_search(true);
        }
        if let Some(query) = query.filter(|query| *query != self.query) {
            self.query = query;
            self.query_edited();
            self.schedule_search(true);
        }
        self.focus_query = true;
        #[cfg(windows)]
        {
            self.focus_native_until = self
                .desktop_commands
                .is_some()
                .then(|| Instant::now() + Duration::from_millis(600));
        }
        ctx.send_viewport_cmd(Cmd::Minimized(false));
        ctx.send_viewport_cmd(Cmd::Focus);
    }

    fn desktop_messages(&mut self, ctx: &egui::Context) {
        loop {
            let Some(receiver) = &self.desktop_commands else {
                return;
            };
            match receiver.try_recv() {
                Ok(HostMessage::Show { view, query }) => self.switch_view(ctx, view, query),
                Ok(HostMessage::FileDialog(hwnd)) => {
                    #[cfg(windows)]
                    desktop::windows::set_cached_file_dialog(hwnd);
                    #[cfg(not(windows))]
                    let _ = hwnd;
                }
                Ok(HostMessage::Hide) => self.request_close(ctx),
                Ok(HostMessage::ScanStarted) => self.mark_scan(),
                Ok(HostMessage::ScanProgress(progress)) => {
                    self.mark_scan();
                    self.scan_progress = Some(progress);
                }
                Ok(HostMessage::ScanFinished(result)) => {
                    let _ = self.tx.send(Message::Scan {
                        request: self.scan_request,
                        result,
                    });
                    ctx.request_repaint();
                }
                Ok(HostMessage::Boot { .. }) => {}
                Err(mpsc::TryRecvError::Empty) => return,
                Err(mpsc::TryRecvError::Disconnected) => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    return;
                }
            }
        }
    }

    fn ime_active_this_frame(&mut self, ctx: &egui::Context) -> bool {
        let mut active = self.ime_composing;
        ctx.input(|input| {
            for event in &input.events {
                match event {
                    egui::Event::Ime(egui::ImeEvent::Preedit(text)) => {
                        active = true;
                        self.ime_composing = !text.is_empty();
                    }
                    egui::Event::Ime(egui::ImeEvent::Commit(_)) => {
                        active = true;
                        self.ime_composing = false;
                    }
                    egui::Event::Ime(egui::ImeEvent::Disabled)
                    | egui::Event::WindowFocused(false) => {
                        self.ime_composing = false;
                    }
                    _ => {}
                }
            }
        });
        active
    }

    fn cancel_modal_preview(&mut self) {
        if let Some(cancel) = self.modal_preview_cancel.take() {
            cancel.store(true, Ordering::Release);
            self.opening = false;
        }
    }

    fn reset_live_preview(&mut self) {
        if let Some(cancel) = self.live_preview_cancel.take() {
            cancel.store(true, Ordering::Release);
        }
        self.live_preview_req = self.live_preview_req.wrapping_add(1);
        self.live_preview_key = None;
        self.live_preview_loc_idx = 0;
        self.live_preview = LivePreviewState::Idle;
    }

    fn content_meta_exists(&self) -> bool {
        self.content_meta_present
    }

    fn is_meta_publish_recovering(&self) -> bool {
        if self
            .content_summary
            .as_ref()
            .is_some_and(|summary| summary.meta_publish_pending)
        {
            return true;
        }
        matches!(
            evaluate_watch_status(self.watch_status.as_ref(), current_unix_secs()),
            WatchStatusView::Fresh(ws) if ws.meta_publish_pending || ws.state == "recovering_meta"
        )
    }

    fn content_index_status(&self) -> ContentIndexStatus {
        let content_enabled = self
            .settings
            .as_ref()
            .is_some_and(|settings| settings.content_enabled);
        classify_content_status(
            content_enabled,
            self.content_meta_exists(),
            self.content.is_rebuilding(),
            self.is_meta_publish_recovering(),
            self.content.last_rebuild_error(),
            self.inline_content.error.as_deref(),
            self.content_summary.as_ref(),
            self.content.last_build_summary(),
        )
    }

    fn retained_content_roots(settings: Option<&Settings>) -> Vec<String> {
        let Some(settings) = settings else {
            return Vec::new();
        };
        if !settings.content_enabled {
            return Vec::new();
        }
        settings
            .content_roots
            .iter()
            .map(|root| root.path.clone())
            .collect()
    }

    /// 确认某目录/移动介质的新物理身份并落盘到 `Settings.root_identities`。
    fn confirm_identity_changed_root(
        &mut self,
        ctx: &egui::Context,
        changed: &WatchIdentityChangedRoot,
    ) {
        let Some(mut next_settings) = self.settings.clone() else {
            return;
        };
        let root_path = Path::new(&changed.path);
        match FileRevision::at_path(root_path) {
            Ok(rev) => {
                if let Err(err) = next_settings.set_root_identity(root_path, rev.identity) {
                    self.error = Some(format!("记录目录身份失败：{err}"));
                    return;
                }
                self.error = None;
                self.notice = Some(format!(
                    "已确认收录新目录/介质身份：{}，正在保存设置并同步索引…",
                    changed.path
                ));
                self.save(ctx, next_settings, SaveAction::Content);
            }
            Err(err) => {
                self.error = Some(format!(
                    "无法读取目录「{}」的当前物理身份（可能已拔出或不可访问）：{err}",
                    changed.path
                ));
            }
        }
    }

    fn trigger_content_rebuild(&mut self, ctx: &egui::Context) {
        if self.content.is_rebuilding() {
            return;
        }
        self.inline_content.release();
        match self.content.start_resilient_rebuild(&self.data_dir, ctx) {
            Ok(()) => {
                self.error = None;
                self.notice = Some(
                    "已启动后台容错正文与压缩包建库，文件名可先搜，建库完成后自动呈现正文命中。"
                        .into(),
                );
            }
            Err(err) => {
                self.error = Some(format!("无法启动正文建库：{err:#}"));
            }
        }
    }

    /// 在主窗口与快捷搜索结果区上方展示正文四态轻提示条，返回是否点击了「立即建立/重试建库」。
    fn render_content_status_banner(
        &self,
        ui: &mut egui::Ui,
        status: &ContentIndexStatus,
        compact: bool,
    ) -> bool {
        let mut trigger_rebuild = false;
        match status {
            ContentIndexStatus::Building => {
                let detail = self
                    .content
                    .rebuilding_status()
                    .unwrap_or("正在后台建立正文与压缩包索引…");
                egui::Frame::new()
                    .fill(SOFT)
                    .stroke(Stroke::new(1.0_f32, BORDER))
                    .corner_radius(7)
                    .inner_margin(egui::Margin::symmetric(10, if compact { 6 } else { 8 }))
                    .show(ui, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            // 建库可能持续数小时。进度通知驱动刷新，避免动画长期占用整帧。
                            ui.label(
                                RichText::new(
                                    "正在后台建立正文与压缩包索引…（文件名已可搜，完成后自动呈现正文命中）",
                                )
                                .size(12.0)
                                .color(ACCENT),
                            )
                            .on_hover_text(detail);
                        });
                    });
            }
            ContentIndexStatus::RecoveringMeta => {
                egui::Frame::new()
                    .fill(SOFT)
                    .stroke(Stroke::new(1.0_f32, BORDER))
                    .corner_radius(7)
                    .inner_margin(egui::Margin::symmetric(10, if compact { 6 } else { 8 }))
                    .show(ui, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                RichText::new(
                                    "正文索引正在自动恢复发布…（无需手动重建，恢复后将自动呈现最新结果）",
                                )
                                .size(12.0)
                                .color(ACCENT),
                            );
                        });
                    });
            }
            ContentIndexStatus::Missing => {
                egui::Frame::new()
                    .fill(Color32::from_rgb(255, 249, 236))
                    .stroke(Stroke::new(1.0_f32, Color32::from_rgb(232, 200, 134)))
                    .corner_radius(7)
                    .inner_margin(egui::Margin::symmetric(10, if compact { 6 } else { 8 }))
                    .show(ui, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                RichText::new("正文索引尚未建立，当前仅检索文件名")
                                    .size(12.0)
                                    .strong()
                                    .color(Color32::from_rgb(154, 92, 0)),
                            );
                            if ui
                                .add(primary("立即建立正文索引"))
                                .on_hover_text("在后台以容错省电模式收录已授权目录正文与压缩包")
                                .clicked()
                            {
                                trigger_rebuild = true;
                            }
                        });
                    });
            }
            ContentIndexStatus::Failed(err) => {
                egui::Frame::new()
                    .fill(Color32::from_rgb(255, 243, 242))
                    .stroke(Stroke::new(1.0_f32, Color32::from_rgb(230, 165, 165)))
                    .corner_radius(7)
                    .inner_margin(egui::Margin::symmetric(10, if compact { 6 } else { 8 }))
                    .show(ui, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                RichText::new(format!("正文索引异常：{}", shorten(err, 90)))
                                    .size(12.0)
                                    .color(ERROR),
                            )
                            .on_hover_text(err);
                            if ui.small_button("重试建库").clicked() {
                                trigger_rebuild = true;
                            }
                        });
                    });
            }
            ContentIndexStatus::ReadyWithSkipped { documents, failed } => {
                egui::Frame::new()
                    .fill(CANVAS)
                    .stroke(Stroke::new(1.0_f32, BORDER))
                    .corner_radius(7)
                    .inner_margin(egui::Margin::symmetric(10, 5))
                    .show(ui, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                RichText::new(format!(
                                    "正文索引含 {documents} 个源文件，另有 {failed} 份异常/加密/占用文件（详见覆盖明细）"
                                ))
                                .size(11.5)
                                .color(MUTED),
                            );
                            if ui.small_button("重试建库").clicked() {
                                trigger_rebuild = true;
                            }
                        });
                    });
            }
            ContentIndexStatus::Disabled | ContentIndexStatus::Ready => {}
        }
        trigger_rebuild
    }

    fn apply_content_publication(&mut self, ctx: &egui::Context, publication: ContentPublication) {
        // 外部修改设置时，发布通知可能先于设置加载完成。保留快照，按当前授权范围安装。
        if self.settings.is_none()
            || publication.settings_scope.as_ref().is_some_and(|scope| {
                self.settings
                    .as_ref()
                    .and_then(|s| s.content_scope_token().ok())
                    .as_ref()
                    != Some(scope)
            })
        {
            self.pending_content_publication = Some(publication);
            return;
        }
        self.pending_content_publication = None;
        let scope_changed = !self.last_content_scope_token.is_empty()
            && publication.scope_token != self.last_content_scope_token;
        let search_snapshot_changed = self.last_content_generation != publication.generation
            || self.content_meta_present != publication.present
            || scope_changed;
        if scope_changed {
            let retained = Self::retained_content_roots(self.settings.as_ref());
            self.clear_revoked_scope_caches(&retained);
        }
        self.content_meta_present = publication.present;
        self.last_content_generation = publication.generation;
        self.last_content_scope_token = publication.scope_token;
        self.content_summary = publication.summary;
        let directories_changed = match (&self.content_dirs, &publication.dirs) {
            (Some(previous), Some(next)) => !Arc::ptr_eq(previous, next),
            (None, None) => false,
            _ => true,
        };
        if directories_changed {
            let old_content_dirs = std::mem::replace(&mut self.content_dirs, publication.dirs);
            drop_in_background(old_content_dirs);
            self.query_plan_cache.clear();
        }
        if !search_snapshot_changed && !directories_changed {
            return;
        }
        // 只让查询缓存接收新代次。同一结果修订的预览可与其他文档的索引进度独立。
        self.inline_content
            .invalidate_for_publication(publication.generation);

        if self.view == View::Main && self.content_tab {
            self.content.on_content_publication(&self.data_dir, ctx);
        } else if !self.query.trim().is_empty() {
            // 短合并 80ms，兼顾连续发布防抖与实时变更 < 800ms 首帧可见。
            self.pending_auto_refresh_due
                .get_or_insert_with(|| Instant::now() + Duration::from_millis(80));
        }
    }

    /// 范围撤销或缩小时，立即清空全部旧结果、正文缓存、预览与已撤销范围的摘录篮条目（绝不删除用户磁盘文件）。
    fn clear_revoked_scope_caches(&mut self, retained_content_roots: &[String]) {
        self.cancel_query();
        self.gate.invalidate_index();
        drop_in_background(self.content_dirs.take());
        self.content_meta_present = false;
        self.content_summary = None;
        self.query_plan_cache.clear();
        self.results = None;
        self.dupe_report = None;
        self.selected = None;
        self.preserve_selection_path = None;
        self.preserve_existing_on_search = false;
        self.preview = None;
        self.cancel_modal_preview();
        self.reset_live_preview();
        self.inline_content.release();
        self.content.release();
        self.content
            .purge_basket_outside_roots(retained_content_roots);
    }

    /// 返回当前选中项用于放大预览弹窗精确比对的 `(path, entry)`；不可预览对象返回 `None`。
    fn selected_preview_target(&self) -> Option<(String, Option<String>)> {
        match self.selected {
            Some(Selection::File(n)) => self
                .results
                .as_ref()
                .and_then(|r| r.results.get(n))
                .filter(|h| h.source == "local" && !h.is_dir)
                .map(|h| (h.path.clone(), None)),
            Some(Selection::Content(n)) => self.inline_content.hits.get(n).map(|hit| {
                let focus_loc = content::hit_location_at(hit, self.live_preview_loc_idx);
                let entry = content::archive_member_entry_path(&hit.path, focus_loc);
                (hit.path.clone(), entry)
            }),
            None => None,
        }
    }

    /// 收到正文查询新回包（包括 `1→0`、`2→1`、`0→1` 或查询变更）后，严格核对选中项、右侧预览栏与放大预览弹窗：
    /// 若原选中路径已消失或修订已变化，立即清空选中与预览，杜绝旧摘录残留。
    fn reconcile_selection_and_previews_after_content_update(&mut self) {
        self.restore_preserved_selection();
        let valid_selection = match self.selected {
            Some(Selection::File(idx)) => idx < self.visible_file_count(),
            Some(Selection::Content(idx)) => idx < self.visible_content_count(),
            None => false,
        };
        if !valid_selection {
            self.selected = None;
            self.reset_live_preview();
        }
        // 核对放大预览弹窗：严格按 `(path, entry)` / 唯一身份比对，避免同 ZIP 其他成员掩盖已消失成员。
        if let Some(modal) = &self.preview {
            let still_in_files = modal.entry.is_none()
                && self.results.as_ref().is_some_and(|r| {
                    r.results
                        .iter()
                        .take(self.visible_file_count())
                        .any(|h| content::normalize_path_identity(&h.path) == modal.identity)
                });
            let matching_content_hit = self
                .inline_content
                .hits
                .iter()
                .take(self.visible_content_count())
                .find(|h| content::result_identity(h) == modal.identity);
            let revision_changed = modal.bound_revision.is_some_and(|expected| {
                matching_content_hit.is_some_and(|h| *h.revision() != expected)
                    || FileRevision::at_path(Path::new(&modal.path))
                        .ok()
                        .is_none_or(|cur| cur != expected)
            });
            if (!still_in_files && matching_content_hit.is_none()) || revision_changed {
                self.preview = None;
                self.cancel_modal_preview();
            }
        }
    }

    /// 记录当前选中路径，供自动刷新返回后原地恢复选中项。
    fn capture_selection_path(&mut self) {
        self.preserve_selection_path = match self.selected {
            Some(Selection::File(row)) => self
                .results
                .as_ref()
                .and_then(|r| r.results.get(row))
                .map(|hit| (false, hit.path.clone())),
            Some(Selection::Content(row)) => self
                .inline_content
                .hits
                .get(row)
                .map(|hit| (true, content::result_identity(hit))),
            None => None,
        };
    }

    /// 尝试根据自动刷新前记录的路径恢复选中项；对应通道已就绪但未命中时立刻闭环清理，避免悬空污染下次翻页。
    fn restore_preserved_selection(&mut self) {
        let Some((is_content, path)) = self.preserve_selection_path.as_ref() else {
            self.ensure_default_selection();
            return;
        };
        let is_content = *is_content;
        if is_content {
            if let Some(pos) = self
                .inline_content
                .hits
                .iter()
                .take(self.visible_content_count())
                .position(|h| content::result_identity(h) == *path)
            {
                self.selected = Some(Selection::Content(pos));
                self.preserve_selection_path = None;
                return;
            }
            if !self.inline_content.is_busy() {
                self.preserve_selection_path = None;
            }
        } else {
            if let Some(pos) = self.results.as_ref().and_then(|r| {
                r.results
                    .iter()
                    .take(self.visible_file_count())
                    .position(|h| h.path == *path)
            }) {
                self.selected = Some(Selection::File(pos));
                self.preserve_selection_path = None;
                return;
            }
            if !self.searching {
                self.preserve_selection_path = None;
            }
        }
        self.ensure_default_selection();
    }

    /// 到点执行合并后的自动重查（绝不改变输入框焦点与光标位置，不清空旧列表防闪烁）。
    fn execute_pending_auto_refresh(&mut self) {
        let Some(due) = self.pending_auto_refresh_due else {
            return;
        };
        if Instant::now() < due {
            return;
        }
        if self.content_tab || self.query.trim().is_empty() {
            self.pending_auto_refresh_due = None;
            return;
        }
        // 用户查找仍在进行时合并自动重查，避免索引连续发布时反复打断同一个请求。
        if self.inline_content.is_busy() {
            self.pending_auto_refresh_due = Some(Instant::now() + Duration::from_millis(250));
            return;
        }
        self.pending_auto_refresh_due = None;
        self.capture_selection_path();
        let bulk_sync = is_watch_bulk_sync(self.watch_status.as_ref(), current_unix_secs());
        let plan = self.current_query_plan();
        if plan.should_run_content {
            self.inline_content.schedule_with_options(
                plan.clean_content_query.clone(),
                plan.content_limit,
                plan.content_path_prefixes(),
                plan.ext_filter.clone(),
                plan.file_filter.clone(),
                plan.match_scope,
                self.container_scope,
                Duration::ZERO,
                true,
                bulk_sync,
                true,
            );
        } else {
            self.inline_content.clear();
        }
    }

    /// 主框、快捷框和键盘导航共享同一查询计划，重绘只增加引用。
    fn current_query_plan(&self) -> Arc<query_plan::UnifiedQueryPlan> {
        let mode = QueryPlanMode {
            filter: self.filter,
            workspace: if self.view == View::Main {
                self.workspace
            } else {
                WorkspacePreset::All
            },
            smart_mode: self.smart_mode,
            quick_view: self.view == View::Quick,
            quick_content_only: self.quick_content_only,
            match_scope: self.match_scope,
        };
        self.query_plan_cache.get_or_build(&self.query, mode, || {
            // 普通关键词不需要目录枚举。用户输入目录条件后再基于内存 `Arc<Index>` 后台构建目录表。
            let raw = self.query.to_ascii_lowercase();
            let needs_dir_catalog = raw.contains("ancestor:") || raw.contains("path:");
            self.directory_demand
                .store(needs_dir_catalog, Ordering::Relaxed);
            let content_enabled = self.settings.as_ref().is_some_and(|s| s.content_enabled);
            let name_roots: Vec<_> = self
                .settings
                .iter()
                .flat_map(|s| s.roots.iter().map(|r| r.path.clone()))
                .collect();
            let content_roots: Vec<_> = self
                .settings
                .iter()
                .flat_map(|s| s.content_roots.iter().map(|r| r.path.clone()))
                .collect();
            let has_any_roots = !name_roots.is_empty() || !content_roots.is_empty();
            // 当查询需要目录解析而内存 `name_dirs` 尚未就绪时，令 `coverage_pending = true`，
            // 返回 `PendingIndex` 等待后台建表完成后自动重查，彻底消除 400ms+ 假 0 结果闪烁。
            let coverage_pending = self.index.as_ref().is_none_or(|i| !i.coverage_complete())
                || (needs_dir_catalog && self.name_dirs.is_none());
            let resolver = query_plan::IndexBackedDirectoryResolver::snapshots(
                self.name_dirs.clone(),
                self.content_dirs.clone(),
                coverage_pending,
            );
            query_plan::build_unified_query_plan_with_resolver(
                &query_plan::QueryPlanInput {
                    raw_query: &self.query,
                    filter: mode.filter,
                    workspace: mode.workspace,
                    smart_mode: mode.smart_mode,
                    content_enabled,
                    quick_view: mode.quick_view,
                    quick_content_only: mode.quick_content_only,
                    match_scope: mode.match_scope,
                    name_roots: &name_roots,
                    content_roots: &content_roots,
                    enforce_authorized_roots: has_any_roots,
                },
                &resolver,
            )
        })
    }

    /// 当查询触发目录解析需求且内存中已有 `Arc<Index>` 时，直接在后台线程基于现有内存索引构建 `name_dirs`
    /// （绝不重读/校验磁盘 `.xsi` 索引），并保留直到索引代次变更才按需失效重建。
    fn ensure_name_dirs_if_needed(&mut self, ctx: &egui::Context) {
        if !self.directory_demand.load(Ordering::Relaxed) {
            return;
        }
        let Some(index) = self.index.as_ref() else {
            return;
        };
        let generation = index.generation();
        if self.name_dirs.is_some() && self.name_dirs_generation == Some(generation) {
            return;
        }
        if self.name_dirs_building_generation == Some(generation) {
            return;
        }
        self.name_dirs_building_generation = Some(generation);
        let index = Arc::clone(index);
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            xs_platform::apply_background_eco_qos();
            let dirs = Arc::new(query_plan::DirectoryCatalog::new(
                index.indexed_directories(),
            ));
            send(&tx, &ctx, Message::NameDirsBuilt { generation, dirs });
        });
    }

    fn current_inline_plan(&self) -> Option<InlineContentPlan> {
        let plan = self.current_query_plan();
        if !plan.should_run_content {
            return None;
        }
        Some(InlineContentPlan {
            query: plan.clean_content_query.clone(),
            content_only: plan.content_only,
            limit: plan.content_limit,
            path_prefixes: plan.content_path_prefixes(),
            ext_filter: plan.ext_filter.clone(),
            file_filter: plan.file_filter.clone(),
        })
    }

    fn visible_file_count(&self) -> usize {
        if self.current_inline_plan().is_some_and(|p| p.content_only) {
            return 0;
        }
        let raw = self
            .results
            .as_ref()
            .map_or(0, |response| response.results.len());
        if self.view == View::Quick {
            raw.min(QUICK_PAGE_SIZE)
        } else {
            raw
        }
    }

    fn visible_content_count(&self) -> usize {
        // 文件翻页只影响名称结果。正文命中固定在首页，可独立进入工作台翻页。
        if self.view == View::Main && (self.offset != 0 || self.name_only) {
            return 0;
        }
        let Some(plan) = self.current_inline_plan() else {
            return 0;
        };
        self.inline_content.hits.len().min(plan.limit)
    }

    /// 构造当前统一列表顺序：`[File(0..F), Content(0..C)]`，用于键盘 `↑/↓` 连续导航与默认首条选中。
    fn unified_items(&self) -> Vec<Selection> {
        let f = self.visible_file_count();
        let c = self.visible_content_count();
        let mut items = Vec::with_capacity(f + c);
        for i in 0..f {
            items.push(Selection::File(i));
        }
        for i in 0..c {
            items.push(Selection::Content(i));
        }
        items
    }

    fn ensure_default_selection(&mut self) {
        let items = self.unified_items();
        self.selected = resolve_default_selection(&items, self.selected);
    }

    fn navigate(&mut self, down: bool) {
        let items = self.unified_items();
        let next = next_unified_selection(&items, self.selected, down);
        if next != self.selected {
            self.selected = next;
            self.live_preview_loc_idx = 0;
        }
    }

    fn step_content_hit_location(&mut self, forward: bool) {
        let content_count = self.visible_content_count();
        if content_count == 0 {
            return;
        }
        let counts: Vec<usize> = self
            .inline_content
            .hits
            .iter()
            .take(content_count)
            .map(|h| h.all_locations.len().max(1))
            .collect();
        let cur_doc = match self.selected {
            Some(Selection::Content(idx)) if idx < content_count => idx,
            _ => {
                self.selected = Some(Selection::Content(0));
                self.live_preview_loc_idx = 0;
                return;
            }
        };
        let (next_doc, next_loc) =
            content::step_hit_and_location(cur_doc, self.live_preview_loc_idx, &counts, forward);
        self.selected = Some(Selection::Content(next_doc));
        self.live_preview_loc_idx = next_loc;
    }

    fn request_close(&mut self, ctx: &egui::Context) {
        if self.content.building() {
            self.content.cancel_build();
            self.close_after_content = true;
        } else if needs_defer_on_close(self.settings.as_ref(), self.wizard.is_some()) {
            self.close_after_save = true;
            if !self.saving {
                self.defer(ctx);
            }
        } else {
            if !self.close_notified {
                self.close_notified = true;
                self.emit_desktop(&RendererMessage::Closing);
            }
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    fn cancel_query(&mut self) {
        if let Some(cancel) = self.search_cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        self.searching = false;
    }

    fn activity_job(&mut self, ctx: &egui::Context, edit: Option<activity::Edit>) {
        if self.activity_busy {
            return;
        }
        self.activity_busy = true;
        let dir = self.data_dir.clone();
        let ctx = ctx.clone();
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let result = match edit {
                Some(edit) => activity::Activity::edit(&dir, edit),
                None => activity::Activity::load(&dir),
            }
            .map_err(|error| format!("{error:#}"));
            send(&tx, &ctx, Message::Activity(result));
        });
    }

    fn activity_panel(&mut self, ctx: &egui::Context) {
        if !self.show_activity {
            return;
        }
        let mut open = true;
        let mut next = None;
        let mut edit = None;
        egui::Window::new("搜索历史与书签")
            .open(&mut open)
            .default_width(420.0)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    let query = self.query.trim();
                    if ui
                        .add_enabled(
                            !self.activity_busy && !query.is_empty(),
                            egui::Button::new("收藏当前查询"),
                        )
                        .clicked()
                    {
                        edit = Some(activity::Edit::Bookmark(query.to_owned()));
                    }
                    if ui
                        .add_enabled(
                            !self.activity_busy && !self.activity.history.is_empty(),
                            egui::Button::new("清空搜索历史"),
                        )
                        .clicked()
                    {
                        edit = Some(activity::Edit::ClearHistory);
                    }
                });
                if self.activity_busy {
                    ui.spinner();
                }
                egui::ScrollArea::vertical()
                    .max_height(380.0)
                    .show(ui, |ui| {
                        ui.label(RichText::new("查询书签").strong());
                        for saved in &self.activity.bookmarks {
                            ui.horizontal(|ui| {
                                if ui.small_button("移除").clicked() {
                                    edit = Some(activity::Edit::ForgetBookmark(saved.clone()));
                                }
                                if ui.add(egui::Button::new(saved).truncate()).clicked() {
                                    next = Some(saved.clone());
                                }
                            });
                        }
                        ui.add_space(10.0);
                        ui.label(RichText::new("最近显式搜索").strong());
                        for saved in &self.activity.history {
                            if ui.add(egui::Button::new(saved).truncate()).clicked() {
                                next = Some(saved.clone());
                            }
                        }
                    });
            });
        self.show_activity = open;
        if let Some(edit) = edit {
            self.activity_job(ctx, Some(edit));
        }
        if let Some(query) = next {
            self.query = query;
            self.query_edited();
            self.show_activity = false;
            self.focus_query = true;
            self.schedule_search(true);
        }
    }
    fn refresh_explorer_paths(&mut self, ctx: &egui::Context) {
        if self.explorer_busy {
            return;
        }
        self.explorer_busy = true;
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            send(&tx, &ctx, Message::ExplorerPaths(current_explorer_paths()))
        });
    }

    fn refresh_system_status(&mut self, ctx: &egui::Context) {
        if self.system_busy {
            return;
        }
        self.system_busy = true;
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            send(
                &tx,
                &ctx,
                Message::SystemStatus(
                    xs_platform::query_power_status(),
                    xs_platform::service_status(),
                ),
            )
        });
    }

    fn jump_to_content_tab(&mut self, ctx: &egui::Context, keyword: String) {
        let plan = self.current_query_plan();
        let keyword = if keyword.trim().is_empty() {
            plan.clean_content_query.clone()
        } else {
            keyword.trim().to_owned()
        };
        let path_prefixes = plan.content_path_prefixes();
        let ext_filter = plan.ext_filter.clone();
        let file_filter = plan.file_filter.clone();
        let match_scope = plan.match_scope;
        let container_scope = self.container_scope;
        if self.view == View::Quick {
            self.switch_view(ctx, View::Main, Some(String::new()));
        }
        self.content_tab = true;
        self.cancel_query();
        self.search_due = None;
        self.inline_content.release();
        if !keyword.is_empty() {
            self.content.start_with_filters(
                keyword,
                path_prefixes,
                ext_filter,
                file_filter,
                match_scope,
                container_scope,
                &self.data_dir,
                ctx,
            );
        }
    }

    fn launch_installed_app(&mut self, ctx: &egui::Context, name: &str, launch_target: &str) {
        match connectors_ui::launch_app_entry(launch_target) {
            Ok(()) => {
                self.error = None;
                self.notice = Some(format!("已启动本机应用：{name}"));
                if self.view == View::Quick {
                    self.request_close(ctx);
                }
            }
            Err(err) => {
                self.error = Some(format!("启动应用「{name}」失败：{err:#}"));
            }
        }
    }

    fn quick_switch_directory(&mut self, ctx: &egui::Context, dir: &Path) {
        #[cfg(windows)]
        {
            match desktop::windows::jump_active_file_dialog(dir) {
                Ok(true) => {
                    self.error = None;
                    self.notice = Some(format!("已将文件对话框跳转至：{}", dir.display()));
                    if self.view == View::Quick {
                        self.request_close(ctx);
                    }
                }
                Ok(false) => {
                    if let Err(err) = open_path(dir) {
                        self.error =
                            Some(format!("未检测到打开/保存对话框，且打开目录失败：{err:#}"));
                    } else {
                        self.notice = Some(format!(
                            "未检测到打开/保存对话框，已直接打开目录：{}",
                            dir.display()
                        ));
                        if self.view == View::Quick {
                            self.request_close(ctx);
                        }
                    }
                }
                Err(err) => {
                    self.error = Some(format!("快速跳转目录失败：{err:#}"));
                }
            }
        }
        #[cfg(not(windows))]
        {
            let _ = (ctx, dir);
            self.error = Some("对话框快速跳转仅支持 Windows 文件对话框".into());
        }
    }

    fn schedule_search(&mut self, immediate: bool) {
        self.schedule_search_internal(immediate, false);
    }

    fn schedule_search_internal(&mut self, immediate: bool, preserve_existing: bool) {
        if !preserve_existing {
            self.monitor_demand
                .name_refresh
                .store(true, Ordering::Relaxed);
        }
        self.cancel_query();
        let request = self.gate.next();
        if ui_trace_file().is_some() && !preserve_existing {
            // 首屏时间从界面调度查询计起，包含防抖、读索引和至本帧构建完成的等待。
            self.query_search_stamp = Some(UiSearchStamp {
                id: request,
                scheduled_mono_ms: xs_platform::monotonic_ms(),
            });
            self.pending_name_paint_trace = None;
            self.pending_content_paint_trace = None;
        }
        // 静默名称更新不能吞掉正文换代后的待刷新任务。
        if !preserve_existing {
            self.pending_auto_refresh_due = None;
        }
        self.preserve_existing_on_search = preserve_existing;
        if !preserve_existing {
            self.offset = 0;
            self.file_page_input = 1;
            self.budget_ms = 2500;
            self.results = None;
            self.dupe_report = None;
            self.selected = None;
            self.preserve_selection_path = None;
            self.preview = None;
            self.cancel_modal_preview();
            self.reset_live_preview();
        }
        self.search_error = None;

        if omnibox_tools::evaluate_quick_tool(&self.query).is_some() {
            self.search_due = None;
            self.inline_content.clear();
            return;
        }

        let bulk_sync = is_watch_bulk_sync(self.watch_status.as_ref(), current_unix_secs());
        let plan = self.current_query_plan();
        if plan.should_run_content {
            self.inline_content.schedule_with_options(
                plan.clean_content_query.clone(),
                plan.content_limit,
                plan.content_path_prefixes(),
                plan.ext_filter.clone(),
                plan.file_filter.clone(),
                plan.match_scope,
                self.container_scope,
                if immediate {
                    Duration::ZERO
                } else {
                    Duration::from_millis(70)
                },
                preserve_existing,
                bulk_sync,
                preserve_existing,
            );
        } else {
            self.inline_content.clear();
        }

        if !plan.should_run_name {
            self.search_due = None;
            // 等待目录表后台构建完成时绝不写入假 `total: 0` 快照，消除 400ms+ 假 0 结果闪烁。
            let pending_dir_catalog = matches!(
                plan.path_constraint,
                query_plan::PathConstraint::PendingIndex { .. }
            );
            // 若因路径无效/未授权/空扩展名交集被统一计划短路，立即置为明确的 0 命中快照
            if !plan.content_only && !pending_dir_catalog && plan.scope_block_reason().is_some() {
                self.results = Some(SearchResponse {
                    relaxed: false,
                    generation: self.index.as_ref().map_or(0, |i| i.generation()),
                    results: Vec::new(),
                    total: 0,
                    complete: true,
                    total_relation: "exact".into(),
                    candidate_count: 0,
                    candidate_count_exact: true,
                    examined: 0,
                    elapsed_ms: 0.0,
                    index_entries: self.index.as_ref().map_or(0, |i| i.len()),
                    coverage_complete: self.index.as_ref().is_none_or(|i| i.coverage_complete()),
                });
            }
            return;
        }

        self.search_due = (self.view == View::Main || !self.query.trim().is_empty()).then(|| {
            Instant::now()
                + if immediate {
                    Duration::ZERO
                } else {
                    Duration::from_millis(3)
                }
        });
    }
    fn reload(&mut self, ctx: &egui::Context, offer_setup: bool) {
        self.reload_internal(ctx, offer_setup, false);
    }

    fn reload_internal(&mut self, ctx: &egui::Context, offer_setup: bool, silent: bool) {
        if silent {
            self.capture_selection_path();
        } else {
            self.cancel_query();
            self.gate.invalidate_index();
            self.search_due = None;
            self.results = None;
            self.dupe_report = None;
            self.selected = None;
            self.preserve_selection_path = None;
            self.preserve_existing_on_search = false;
            self.preview = None;
            self.cancel_modal_preview();
            self.inline_content.clear();
            self.reset_live_preview();
            self.loading = true;
        }
        // 连续发布时只保留最后一次重载请求，避免多个线程同时解码同一个大索引。
        if self.load_active {
            let (offer, background) = self.pending_reload.unwrap_or((false, true));
            self.pending_reload = Some((offer || offer_setup, background && silent));
            return;
        }
        self.load_active = true;
        self.load_request = self.load_request.wrapping_add(1);
        let request = self.load_request;
        // 仅在已有目录查询需求时才随新加载构建；平时按需基于内存 `Arc<Index>` 后台构建，不额外拖慢启动。
        let load_dirs = self.directory_demand.load(Ordering::Relaxed);
        let dir = self.data_dir.clone();
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            if silent {
                xs_platform::apply_background_eco_qos();
            }
            send(
                &tx,
                &ctx,
                Message::Loaded {
                    request,
                    silent,
                    result: load_state(&dir, offer_setup, load_dirs).map_err(|e| format!("{e:#}")),
                },
            )
        });
    }
    fn run_search(&mut self, ctx: &egui::Context) {
        self.search_due = None;
        let Some(index) = self.index.clone() else {
            return;
        };
        let plan = self.current_query_plan();
        if !plan.should_run_name {
            let pending_dir_catalog = matches!(
                plan.path_constraint,
                query_plan::PathConstraint::PendingIndex { .. }
            );
            if !plan.content_only && !pending_dir_catalog && plan.scope_block_reason().is_some() {
                self.results = Some(SearchResponse {
                    relaxed: false,
                    generation: index.generation(),
                    results: Vec::new(),
                    total: 0,
                    complete: true,
                    total_relation: "exact".into(),
                    candidate_count: 0,
                    candidate_count_exact: true,
                    examined: 0,
                    elapsed_ms: 0.0,
                    index_entries: index.len(),
                    coverage_complete: index.coverage_complete(),
                });
            }
            return;
        }
        self.cancel_query();
        let request = self.gate.next();
        let epoch = self.gate.epoch;
        let query = plan.effective_name_query.clone();
        let dupe_mode = (self.view == View::Main)
            .then(|| {
                xs_query::Query::parse(&query)
                    .ok()
                    .and_then(|q| q.dupe_mode())
            })
            .flatten();
        let sort = (self.view == View::Main).then_some(self.sort).flatten();
        let options = SearchOptions {
            limit: if self.view == View::Quick {
                QUICK_PAGE_SIZE
            } else {
                PAGE_SIZE
            },
            offset: self.offset,
            time_budget_ms: self.budget_ms,
        };
        let cancel = Arc::new(AtomicBool::new(false));
        self.search_cancel = Some(cancel.clone());
        self.searching = true;
        self.search_error = None;
        let preserve_existing =
            self.preserve_existing_on_search || self.preserve_selection_path.is_some();
        self.preserve_existing_on_search = false;
        if !preserve_existing {
            self.results = None;
            self.dupe_report = None;
            self.selected = None;
        }
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        let dir = self.data_dir.clone();
        let expected_token = self.settings.as_ref().and_then(|s| s.scope_token().ok());
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let boosts = self.activity.frecency_boosts(now);
        std::thread::spawn(move || {
            if let Some(mode) = dupe_mode {
                let result = (|| -> Result<Box<DupeReport>> {
                    let current_settings = operations::load_settings(&dir)?;
                    let current_token = current_settings.scope_token()?;
                    ensure!(
                        expected_token.as_ref() == Some(&current_token),
                        "搜索范围已被其他窗口或命令行修改，请重新加载后再查重。"
                    );
                    operations::validate_index_scope(&index, &current_settings)?;
                    let report = xs_core::find_duplicates(
                        &index,
                        &query,
                        DupeStrategy::from(mode),
                        Some(&cancel),
                    )?;
                    Ok(Box::new(report))
                })()
                .map_err(|e| format!("{e:#}"));
                if !cancel.load(Ordering::Relaxed) {
                    send(
                        &tx,
                        &ctx,
                        Message::Dupe {
                            request,
                            epoch,
                            result,
                        },
                    );
                }
                return;
            }
            let result = (|| -> Result<SearchResponse> {
                let current_settings = operations::load_settings(&dir)?;
                let current_token = current_settings.scope_token()?;
                ensure!(
                    expected_token.as_ref() == Some(&current_token),
                    "搜索范围已被其他窗口或命令行修改，请重新加载后再搜索。"
                );
                operations::validate_index_scope(&index, &current_settings)?;
                // 自动重查已有可用列表，跳过预览查询以避免额外读取和选中项跳动。
                if !preserve_existing
                    && sort.is_none()
                    && options.offset == 0
                    && !query.trim().is_empty()
                {
                    let preview_options = SearchOptions {
                        limit: options.limit.min(16),
                        offset: 0,
                        time_budget_ms: 8,
                    };
                    let preview = operations::search_verified_page(
                        &dir,
                        &current_settings,
                        &preview_options,
                        Some(&cancel),
                        |options| {
                            if boosts.is_empty() {
                                index.search_preview(&query, options, Some(&cancel))
                            } else {
                                index.search_preview_personalized(
                                    &query,
                                    options,
                                    Some(&cancel),
                                    &boosts,
                                )
                            }
                        },
                    );
                    if let Ok(response) = preview {
                        if !response.results.is_empty() && !cancel.load(Ordering::Relaxed) {
                            ensure!(
                                operations::load_settings(&dir)?.scope_token()? == current_token,
                                "查询期间搜索范围已更改，本次结果已丢弃。请重新加载。"
                            );
                            send(
                                &tx,
                                &ctx,
                                Message::SearchPreview {
                                    request,
                                    epoch,
                                    response,
                                },
                            );
                        }
                    }
                }
                let response = operations::search_verified_page(
                    &dir,
                    &current_settings,
                    &options,
                    Some(&cancel),
                    |options| match sort {
                        Some(sort) => index.search_sorted(&query, options, Some(&cancel), sort),
                        None if !boosts.is_empty() => {
                            index.search_personalized(&query, options, Some(&cancel), &boosts)
                        }
                        None => index.search(&query, options, Some(&cancel)),
                    },
                )?;
                ensure!(
                    operations::load_settings(&dir)?.scope_token()? == current_token,
                    "查询期间搜索范围已更改，本次结果已丢弃。请重新加载。"
                );
                Ok(response)
            })()
            .map_err(|e| format!("{e:#}"));
            if !cancel.load(Ordering::Relaxed) {
                send(
                    &tx,
                    &ctx,
                    Message::Search {
                        request,
                        epoch,
                        result,
                    },
                );
            }
        });
    }
    fn scan(&mut self, ctx: &egui::Context) {
        if self.scan_cancel.is_some() || self.settings.as_ref().is_none_or(|s| s.roots.is_empty()) {
            return;
        }
        self.mark_scan();
        if self.desktop_commands.is_some() {
            self.emit_desktop(&RendererMessage::StartScan);
            return;
        }
        let request = self.scan_request;
        let cancel = self.scan_cancel.as_ref().unwrap().clone();
        let dir = self.data_dir.clone();
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let result = run_scan(&dir, &cancel, |progress| {
                send(&tx, &ctx, Message::Progress { request, progress });
            });
            send(&tx, &ctx, Message::Scan { request, result });
        });
    }
    fn mark_scan(&mut self) {
        if self.scan_cancel.is_none() {
            self.scan_request = self.scan_request.wrapping_add(1);
            self.scan_cancel = Some(Arc::new(AtomicBool::new(false)));
            self.scan_started = Some(Instant::now());
            self.scan_progress = None;
            self.error = None;
            self.notice = Some("正在扫描已配置的本地范围；可继续搜索当前索引。".into());
        }
    }
    fn save(&mut self, ctx: &egui::Context, candidate: Settings, action: SaveAction) {
        if self.saving {
            return;
        }
        self.saving = true;
        let expected = if self.persisted {
            self.settings.clone()
        } else {
            None
        };
        let dir = self.data_dir.clone();
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let result = save_settings(&dir, expected.as_ref(), &candidate, action)
                .map_err(|e| format!("{e:#}"));
            send(&tx, &ctx, Message::Saved { action, result });
        });
    }
    fn defer(&mut self, ctx: &egui::Context) {
        if self.saving {
            return;
        }
        let Some(mut candidate) = self.settings.clone() else {
            self.wizard = None;
            return;
        };
        // Closing an already configured settings editor keeps its last committed
        // setup state. An unfinished onboarding is explicitly Deferred.
        if candidate.setup_state == SetupState::Completed {
            self.wizard = None;
            return;
        }
        candidate.defer_setup();
        self.save(ctx, candidate, SaveAction::Defer);
    }
    fn open_selected(&mut self, ctx: &egui::Context) {
        self.result_action(ctx, ResultAction::Open);
    }
    #[cfg(windows)]
    fn drag_result(&mut self, row: usize) {
        let result = (|| -> Result<()> {
            let window = self.native_window.context("当前窗口无法启动文件拖放")?;
            let index = self.index.as_ref().context("索引正在重新加载")?;
            let response = self.results.as_ref().context("结果已更新，请重新拖动")?;
            let hit = response
                .results
                .get(row)
                .context("结果已更新，请重新拖动")?;
            ensure!(
                response.generation == index.generation(),
                "结果代次已更新，请重新拖动"
            );
            let path = authorize_drag(&self.data_dir, index, hit)?;
            desktop::windows::drag_local_file(window, &path)
        })();
        if let Err(error) = result {
            self.error = Some(format!("拖放失败：{error:#}"));
        }
    }
    fn result_action(&mut self, ctx: &egui::Context, action: ResultAction) {
        if self.opening && !matches!(action, ResultAction::Preview) {
            return;
        }
        if matches!(action, ResultAction::Preview) {
            if let Some(prev_cancel) = self.modal_preview_cancel.take() {
                prev_cancel.store(true, Ordering::Release);
            }
        }
        let focus_terms = extract_highlight_terms(&self.query);
        match self.selected {
            Some(Selection::File(n)) => {
                let Some(hit) = self
                    .results
                    .as_ref()
                    .and_then(|r| r.results.get(n))
                    .cloned()
                else {
                    return;
                };
                if matches!(action, ResultAction::Open) && hit.source == "local" {
                    self.activity_job(ctx, Some(activity::Edit::RecordLaunch(hit.path.clone())));
                }
                self.opening = true;
                let Some(index) = self.index.clone() else {
                    self.opening = false;
                    return;
                };
                let cancel = Arc::new(AtomicBool::new(false));
                if matches!(action, ResultAction::Preview) {
                    self.modal_preview_cancel = Some(cancel.clone());
                }
                let dir = self.data_dir.clone();
                let tx = self.tx.clone();
                let ctx = ctx.clone();
                let (request, epoch) = (self.gate.request, self.gate.epoch);
                std::thread::spawn(move || {
                    let result =
                        execute_result_action(&dir, &index, &hit, action, &focus_terms, &cancel)
                            .map_err(|e| format!("{e:#}"));
                    if !cancel.load(Ordering::Acquire) {
                        send(
                            &tx,
                            &ctx,
                            Message::ResultAction {
                                request,
                                epoch,
                                result,
                            },
                        );
                    }
                });
            }
            Some(Selection::Content(n)) => {
                let Some(hit) = self.inline_content.hits.get(n).cloned() else {
                    return;
                };
                let focus_loc = content::hit_location_at(&hit, self.live_preview_loc_idx).clone();
                if matches!(action, ResultAction::ExtractArchiveMember) {
                    if xs_content::can_export_archive_office_member(&hit.path, &focus_loc) {
                        self.content.start_archive_member_export(
                            &self.data_dir,
                            ctx,
                            &hit,
                            &focus_loc,
                        );
                    } else {
                        self.error = Some("当前选中项暂不支持单文件提取".into());
                    }
                    return;
                }
                if matches!(action, ResultAction::Open) {
                    self.activity_job(ctx, Some(activity::Edit::RecordLaunch(hit.path.clone())));
                }
                self.opening = true;
                let cancel = Arc::new(AtomicBool::new(false));
                if matches!(action, ResultAction::Preview) {
                    self.modal_preview_cancel = Some(cancel.clone());
                }
                let dir = self.data_dir.clone();
                let tx = self.tx.clone();
                let ctx = ctx.clone();
                let (request, epoch) = (self.gate.request, self.gate.epoch);
                std::thread::spawn(move || {
                    let result = execute_content_hit_action(
                        &dir,
                        &hit,
                        &focus_loc,
                        action,
                        &focus_terms,
                        &cancel,
                    )
                    .map_err(|e| format!("{e:#}"));
                    if !cancel.load(Ordering::Acquire) {
                        send(
                            &tx,
                            &ctx,
                            Message::ResultAction {
                                request,
                                epoch,
                                result,
                            },
                        );
                    }
                });
            }
            None => {}
        }
    }

    /// 同步更新右侧实时预览栏（仅在主窗口综合搜索且面板实际可见时后台加载；关闭或窄屏隐藏即取消在途解码并复位空闲，杜绝 50ms 空转）。
    fn sync_live_preview(&mut self, ctx: &egui::Context) {
        let preview_panel_visible =
            is_live_preview_panel_visible(self.show_live_preview, ctx.content_rect().width());
        if self.view != View::Main || self.content_tab || !preview_panel_visible {
            if !matches!(self.live_preview, LivePreviewState::Idle)
                || self.live_preview_key.is_some()
                || self.live_preview_cancel.is_some()
            {
                self.reset_live_preview();
            }
            return;
        }
        enum Target<F, C> {
            File(F),
            Content(C, usize),
        }
        let target = match self.selected {
            Some(Selection::File(n)) => self
                .results
                .as_ref()
                .and_then(|r| r.results.get(n))
                .map(Target::File),
            Some(Selection::Content(n)) => self.inline_content.hits.get(n).map(|hit| {
                let max_locs = hit.all_locations.len().max(1);
                let idx = self.live_preview_loc_idx.min(max_locs - 1);
                self.live_preview_loc_idx = idx;
                Target::Content(hit, idx)
            }),
            None => None,
        };
        let Some(target) = target else {
            if !matches!(self.live_preview, LivePreviewState::Idle)
                || self.live_preview_key.is_some()
                || self.live_preview_cancel.is_some()
            {
                self.reset_live_preview();
            }
            return;
        };
        let focus_terms = extract_highlight_terms(&self.query);
        let terms_sig = focus_terms.join("|");
        let (key, path, name) = match &target {
            Target::File(hit) => (
                format!(
                    "file:{}:{}:{}:{}:{}:{terms_sig}",
                    self.query, hit.source, hit.path, hit.size, hit.modified
                ),
                hit.path.clone(),
                if hit.name.is_empty() {
                    hit.path.clone()
                } else {
                    hit.name.clone()
                },
            ),
            Target::Content(hit, loc_idx) => {
                let active_loc = content::hit_location_at(hit, *loc_idx);
                let loc = content::format_hit_location(&hit.path, active_loc);
                let name = content::result_title(hit).to_owned();
                let key = build_content_live_preview_key(
                    &self.query,
                    &self.last_content_scope_token,
                    hit,
                    *loc_idx,
                    &loc,
                    &terms_sig,
                );
                (key, hit.path.clone(), name)
            }
        };
        if self.live_preview_key.as_deref() == Some(key.as_str()) {
            if let (Target::Content(hit, _), LivePreviewState::Ready(ready)) =
                (&target, &mut self.live_preview)
            {
                if let Some((_, shown, _)) = ready.snippet_hit.as_mut() {
                    if !same_content_preview_hit(shown, hit) {
                        ready.name = name;
                        ready.gov = hit.gov.clone();
                        *shown = (**hit).clone();
                    }
                }
            }
            return;
        }
        let target = match target {
            Target::File(hit) => Target::File(hit.clone()),
            Target::Content(hit, idx) => Target::Content(Box::new(hit.clone()), idx),
        };
        if let Some(prev_cancel) = self.live_preview_cancel.take() {
            prev_cancel.store(true, Ordering::Release);
        }
        let cancel = Arc::new(AtomicBool::new(false));
        self.live_preview_cancel = Some(cancel.clone());
        self.live_preview_req = self.live_preview_req.wrapping_add(1);
        let request = self.live_preview_req;
        self.live_preview_key = Some(key.clone());
        self.live_preview = LivePreviewState::Loading {
            path: path.clone(),
            name: name.clone(),
        };
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let result = match target {
                Target::File(hit) => load_live_preview_for_file(&hit, &focus_terms, &cancel),
                Target::Content(hit, loc_idx) => {
                    load_live_preview_for_content(&hit, loc_idx, &focus_terms, &cancel)
                }
            }
            .map(Box::new)
            .map_err(|err| format!("{err:#}"));
            if !cancel.load(Ordering::Acquire) {
                send(
                    &tx,
                    &ctx,
                    Message::LivePreview {
                        request,
                        key,
                        result,
                    },
                );
            }
        });
    }
    fn messages(&mut self, ctx: &egui::Context) {
        while let Ok(message) = self.rx.try_recv() {
            match message {
                Message::InstalledApps(apps) => self.installed_apps = apps,
                Message::ExplorerPaths(paths) => {
                    self.open_explorer_paths = paths;
                    self.explorer_busy = false;
                    self.explorer_paths_updated = Some(Instant::now());
                }
                Message::SystemStatus(power, service) => {
                    self.power_status = power;
                    self.service_state = service;
                    self.system_busy = false;
                    self.system_status_updated = Instant::now();
                }
                Message::Activity(result) => {
                    self.activity_busy = false;
                    match result {
                        Ok(activity) => self.activity = activity,
                        Err(error) => self.error = Some(format!("无法更新搜索历史或书签：{error}")),
                    }
                }
                Message::ExternalChange(retained) => {
                    if let Some(roots) = retained {
                        self.clear_revoked_scope_caches(&roots);
                        drop_heavy_caches_in_background(
                            self.index.take(),
                            self.name_dirs.take(),
                            None,
                        );
                        self.name_dirs_generation = None;
                        self.name_dirs_building_generation = None;
                    }
                    let is_minimized = self.monitor_demand.minimized.load(Ordering::Relaxed);
                    if is_minimized
                        && !self.smoke_test
                        && self.screenshot_out.is_none()
                        && !self.close_after_save
                        && !self.close_after_content
                    {
                        // 最小化期间推迟大索引重载直至窗口恢复，授权撤销缓存已在上方立刻清空。
                        self.deferred_external_reload = true;
                    } else {
                        self.deferred_external_reload = false;
                        self.reload_internal(ctx, false, true);
                    }
                }
                Message::NameDirsBuilt { generation, dirs } => {
                    if self.name_dirs_building_generation == Some(generation) {
                        self.name_dirs_building_generation = None;
                    }
                    if self.index.as_ref().map(|i| i.generation()) == Some(generation) {
                        let old_dirs = self.name_dirs.replace(dirs);
                        self.name_dirs_generation = Some(generation);
                        drop_in_background(old_dirs);
                        self.query_plan_cache.clear();
                        if !self.content_tab && self.directory_demand.load(Ordering::Relaxed) {
                            self.schedule_search_internal(true, true);
                        }
                    } else {
                        drop_in_background(Some(dirs));
                    }
                }
                Message::ContentPublished(publication) => {
                    self.apply_content_publication(ctx, *publication)
                }
                Message::WatchStatus(status) => self.watch_status = status,
                Message::VolumeCards(volumes) => {
                    if let Some(wizard) = &mut self.wizard {
                        wizard.volumes = Some(volumes);
                    }
                }
                Message::PickedFolder(picked) => {
                    self.picking_folder = false;
                    if let (Some(path), Some(wizard)) = (picked, &mut self.wizard) {
                        wizard.draft_path = path;
                        wizard.error = None;
                    }
                }
                Message::Loaded {
                    request,
                    silent,
                    result,
                } if request == self.load_request => {
                    self.load_active = false;
                    let pending_reload = self.pending_reload.take();
                    if let Some((offer, next_silent)) = pending_reload
                        .filter(|(_, next_silent)| !next_silent || self.index.is_none())
                    {
                        self.reload_internal(ctx, offer, next_silent);
                        continue;
                    }
                    self.loading = false;
                    match result {
                        Ok(loaded) => {
                            let name_scope_changed = self
                                .settings
                                .as_ref()
                                .and_then(|settings| settings.scope_token().ok())
                                != loaded.settings.scope_token().ok();
                            let content_changed = self
                                .settings
                                .as_ref()
                                .and_then(|settings| settings.content_scope_token().ok())
                                != loaded.settings.content_scope_token().ok();
                            let only_ocr_upgrade = is_only_ocr_enabled_upgrade(
                                self.settings.as_ref(),
                                &loaded.settings,
                            );
                            if (name_scope_changed || content_changed) && !only_ocr_upgrade {
                                let retained = Self::retained_content_roots(Some(&loaded.settings));
                                self.clear_revoked_scope_caches(&retained);
                            }
                            self.settings = Some(loaded.settings);
                            self.persisted = loaded.persisted;
                            // 同代次保留内存目录表避免反复重建；换代或清空时全部移交后台线程析构。
                            let next_index_gen = loaded.index.as_ref().map(|i| i.generation());
                            let keep_existing_dirs = !name_scope_changed
                                && loaded.name_dirs.is_none()
                                && next_index_gen.is_some()
                                && self.name_dirs.is_some()
                                && self.name_dirs_generation == next_index_gen;
                            let old_dirs = if keep_existing_dirs {
                                None
                            } else {
                                self.name_dirs_generation =
                                    loaded.name_dirs.as_ref().and(next_index_gen);
                                self.name_dirs_building_generation = None;
                                std::mem::replace(&mut self.name_dirs, loaded.name_dirs)
                            };
                            let old_index = std::mem::replace(&mut self.index, loaded.index);
                            drop_heavy_caches_in_background(old_index, old_dirs, None);
                            self.query_plan_cache.clear();
                            // 若历史首次扫描提示正在展示且当前索引总数已更新，同步文案避免同窗口计数矛盾
                            if let Some(scan_note) = &self.last_scan_notice {
                                self.notice = Some(
                                    scan_note
                                        .format_for_current(self.index.as_ref().map(|i| i.len())),
                                );
                            }
                            if let Some(publication) = self.pending_content_publication.take() {
                                self.apply_content_publication(ctx, publication);
                            }
                            if self
                                .notice
                                .as_deref()
                                .is_some_and(|s| s.starts_with("正在分批补扫"))
                            {
                                self.notice = None;
                            }
                            if loaded.notice.is_some() {
                                self.notice = loaded.notice;
                            }
                            self.error = None;
                            if self.open_wizard_on_load {
                                self.open_wizard_on_load = false;
                                self.start_wizard(ctx, false);
                                if let Some(w) = self.wizard.as_mut() {
                                    if w.roots.is_empty() {
                                        w.select_common_dirs();
                                    }
                                    w.stage = WizardStage::Scope;
                                }
                            } else if loaded.offer_setup {
                                self.start_wizard(ctx, true);
                            }
                            if self.content_tab {
                                if let Some(query) = self.initial_content_query.take() {
                                    self.content.start(query, &self.data_dir, ctx);
                                }
                            } else {
                                let preserve_existing = (silent
                                    || self.preserve_selection_path.is_some())
                                    && !name_scope_changed
                                    && (!content_changed || only_ocr_upgrade);
                                self.schedule_search_internal(true, preserve_existing);
                            }
                        }
                        Err(e) => {
                            drop_heavy_caches_in_background(
                                self.index.take(),
                                self.name_dirs.take(),
                                None,
                            );
                            self.name_dirs_generation = None;
                            self.name_dirs_building_generation = None;
                            self.settings = None;
                            self.preserve_selection_path = None;
                            self.preserve_existing_on_search = false;
                            self.error = Some(format!("配置加载失败：{e}"));
                        }
                    }
                    if let Some((offer, next_silent)) = pending_reload {
                        // 先安装已完成的快照，连续发布也允许结果及时推进。
                        self.reload_internal(ctx, offer, next_silent);
                    }
                }
                Message::Search {
                    request,
                    epoch,
                    result,
                } if self.gate.accepts(request, epoch) => {
                    self.searching = false;
                    self.search_cancel = None;
                    match result {
                        Ok(response) => {
                            // 静默刷新若遇文件删除令当前页超出新总数，自动回退至最后有效页重查。
                            if self.offset > 0
                                && response.complete
                                && response.results.is_empty()
                                && response.total > 0
                            {
                                let (_, max_page) = compute_file_page_bounds(
                                    response.total,
                                    self.offset,
                                    PAGE_SIZE,
                                );
                                let fallback_offset =
                                    target_offset_for_page(max_page, max_page, PAGE_SIZE);
                                if fallback_offset != self.offset {
                                    self.offset = fallback_offset;
                                    self.file_page_input = max_page;
                                    self.preserve_selection_path = None;
                                    self.preserve_existing_on_search = false;
                                    self.run_search(ctx);
                                    continue;
                                }
                            }
                            let prev_file_key = match self.selected {
                                Some(Selection::File(row)) => self
                                    .results
                                    .as_ref()
                                    .and_then(|r| r.results.get(row))
                                    .map(|hit| hit.key()),
                                _ => None,
                            };
                            let kept_content = matches!(self.selected, Some(Selection::Content(_)));
                            if !kept_content {
                                self.selected = prev_file_key
                                    .and_then(|key| {
                                        response.results.iter().position(|hit| {
                                            hit.path == key.path && hit.source == key.source
                                        })
                                    })
                                    .map(Selection::File);
                            }
                            let trace_key = UiPaintKey {
                                generation: response.generation,
                                hits_count: response.total,
                                query: self.query_search_stamp,
                            };
                            let (cur_page, _) =
                                compute_file_page_bounds(response.total, self.offset, PAGE_SIZE);
                            self.file_page_input = cur_page;
                            // Frecency 已由索引内核在全局 Top-K 前计算，无须分页后二次重排。
                            self.results = Some(response);
                            if self.preserve_selection_path.is_some() {
                                self.restore_preserved_selection();
                                if matches!(self.preserve_selection_path, Some((false, _)))
                                    || !self.inline_content.is_busy()
                                {
                                    self.preserve_selection_path = None;
                                }
                            } else {
                                self.ensure_default_selection();
                            }
                            if ui_trace_file().is_some()
                                && self.last_traced_name_key != Some(trace_key)
                            {
                                self.pending_name_paint_trace = Some(trace_key);
                            }
                        }
                        Err(e) => {
                            self.results = None;
                            self.preserve_selection_path = None;
                            self.preserve_existing_on_search = false;
                            self.search_error = Some(e);
                        }
                    }
                }
                Message::SearchPreview {
                    request,
                    epoch,
                    response,
                } if self.gate.accepts(request, epoch) => {
                    if ui_trace_file().is_some() {
                        self.pending_name_paint_trace = Some(UiPaintKey {
                            generation: response.generation,
                            hits_count: response.results.len(),
                            query: self.query_search_stamp,
                        });
                    }
                    self.results = Some(response);
                    self.ensure_default_selection();
                }
                Message::Dupe {
                    request,
                    epoch,
                    result,
                } if self.gate.accepts(request, epoch) => {
                    self.searching = false;
                    self.search_cancel = None;
                    self.results = None;
                    self.selected = None;
                    match result {
                        Ok(report) => self.dupe_report = Some(report),
                        Err(e) => {
                            self.dupe_report = None;
                            self.search_error = Some(e);
                        }
                    }
                }
                Message::Progress { request, progress }
                    if request == self.scan_request && self.scan_cancel.is_some() =>
                {
                    self.scan_progress = Some(progress)
                }
                Message::Scan { request, result } if request == self.scan_request => {
                    self.scan_cancel = None;
                    self.scan_progress = None;
                    self.scan_started = None;
                    match result {
                        Ok(summary) if summary.published && summary.coverage_complete => {
                            self.reload(ctx, false);
                            let scan_note = LastScanNotice {
                                finished_at_unix: current_unix_secs() as i64,
                                indexed: summary.indexed,
                                elapsed_secs: summary.elapsed_ms / 1000.0,
                                skipped: summary.skipped,
                                durability_warning: summary.durability_warning,
                            };
                            self.notice = Some(scan_note.format_for_current(Some(summary.indexed)));
                            self.last_scan_notice = Some(scan_note);
                        }
                        Ok(summary) if summary.published => {
                            self.reload(ctx, false);
                            self.notice = Some(format!(
                                "{}，已发布的 {} 项仍可搜索，收录范围尚未覆盖完整。",
                                if summary.cancelled {
                                    "扫描已取消"
                                } else {
                                    "正在分批补扫"
                                },
                                summary.indexed,
                            ));
                            if !summary.errors.is_empty() {
                                self.error = Some(summary.errors.join("\n"));
                            }
                        }
                        Ok(summary) => {
                            self.notice = Some(if summary.cancelled {
                                "扫描已取消，未替换已保存的索引。若范围已更改，请重新扫描。".into()
                            } else {
                                "扫描未完整完成，未替换原索引。".into()
                            });
                            if !summary.errors.is_empty() {
                                self.error = Some(summary.errors.join("\n"));
                            }
                        }
                        Err(e) => self.error = Some(format!("扫描失败，原索引未替换：{e}")),
                    }
                }
                Message::Saved { action, result } => {
                    self.saving = false;
                    match result {
                        Ok(saved) => {
                            let settings = saved.settings;
                            let changed = self.settings.as_ref().and_then(|s| s.scope_token().ok())
                                != settings.scope_token().ok();
                            let content_changed = self
                                .settings
                                .as_ref()
                                .and_then(|s| s.content_scope_token().ok())
                                != settings.content_scope_token().ok();
                            let only_ocr_upgrade =
                                is_only_ocr_enabled_upgrade(self.settings.as_ref(), &settings);
                            if (changed || content_changed) && !only_ocr_upgrade {
                                let retained = Self::retained_content_roots(Some(&settings));
                                self.clear_revoked_scope_caches(&retained);
                            }
                            self.settings = Some(settings);
                            self.query_plan_cache.clear();
                            self.persisted = true;
                            if let Some(publication) = self.pending_content_publication.take() {
                                self.apply_content_publication(ctx, publication);
                            }
                            if !matches!(action, SaveAction::Content) {
                                self.wizard = None;
                            }
                            // 统一自动建库/增量更新触发链路：向导、设置页与正文页保存有效正文配置时走同一路径
                            let should_auto_build_content = !self.close_after_save
                                && self.settings.as_ref().is_some_and(|s| {
                                    s.content_enabled && !s.content_roots.is_empty()
                                })
                                && (content_changed || !self.content_meta_exists());
                            // 桌面宿主已托管监听器，避免设置保存时重复发起两次遍历。
                            if self.desktop_commands.is_some()
                                && !self.close_after_save
                                && matches!(action, SaveAction::Apply | SaveAction::Content)
                            {
                                if changed {
                                    drop_heavy_caches_in_background(
                                        self.index.take(),
                                        self.name_dirs.take(),
                                        None,
                                    );
                                    self.name_dirs_generation = None;
                                    self.name_dirs_building_generation = None;
                                }
                                self.reload_internal(ctx, false, only_ocr_upgrade);
                                self.notice = Some(if only_ocr_upgrade {
                                    "已开启本地文字识别 (OCR)，原收录范围与已建正文保持立即可用；后台将自动增量补录扫描件与图片。"
                                        .into()
                                } else {
                                    "已保存收录范围。自动同步运行时将按设置更新索引。".into()
                                });
                            } else if matches!(action, SaveAction::Apply) && !self.close_after_save
                            {
                                if changed {
                                    drop_heavy_caches_in_background(
                                        self.index.take(),
                                        self.name_dirs.take(),
                                        None,
                                    );
                                    self.name_dirs_generation = None;
                                    self.name_dirs_building_generation = None;
                                }
                                self.scan(ctx);
                                if should_auto_build_content {
                                    self.trigger_content_rebuild(ctx);
                                    if self.error.is_none() {
                                        self.notice = Some(
                                            "正在扫描文件名，并已同步在后台启动容错正文与压缩包索引更新…".into(),
                                        );
                                    }
                                }
                            } else if matches!(action, SaveAction::Content) {
                                if should_auto_build_content {
                                    self.trigger_content_rebuild(ctx);
                                    if self.error.is_none() {
                                        self.notice = Some(if only_ocr_upgrade {
                                            "已开启本地文字识别 (OCR)，原收录范围与已建正文保持可用，正在后台增量补录图片与扫描页…".into()
                                        } else {
                                            "正文范围已保存，已自动在后台启动容错正文与压缩包索引更新…".into()
                                        });
                                    }
                                } else {
                                    self.notice = Some("正文范围设置已保存。".into());
                                }
                                if content_changed && !only_ocr_upgrade && !self.content_tab {
                                    self.schedule_search(true);
                                }
                            } else if content_changed && !only_ocr_upgrade && !self.content_tab {
                                self.schedule_search(true);
                            }
                            if let Some(warning) = saved.warning {
                                self.notice = Some(format!("配置已保存：{warning}"));
                            }
                        }
                        Err(e) => {
                            self.close_after_save = false;
                            if let Some(wizard) = self.wizard.as_mut() {
                                wizard.error = Some(e);
                            } else {
                                self.error = Some(e);
                            }
                        }
                    }
                }
                Message::ResultAction {
                    request,
                    epoch,
                    result,
                } => {
                    self.opening = false;
                    self.modal_preview_cancel = None;
                    if self.gate.accepts(request, epoch) {
                        match result {
                            Err(error) => self.error = Some(format!("操作未完成：{error}")),
                            Ok(ActionOutcome::Opened) if self.view == View::Quick => {
                                self.request_close(ctx)
                            }
                            Ok(ActionOutcome::Opened) => {}
                            Ok(ActionOutcome::CopyPath(path)) => {
                                ctx.copy_text(path);
                                self.notice = Some("已复制文件路径".into());
                            }
                            Ok(ActionOutcome::CopyArchiveMember(member)) => {
                                ctx.copy_text(member.clone());
                                self.notice = Some(format!("已复制包内成员路径：{member}"));
                            }
                            Ok(ActionOutcome::Preview(Preview {
                                path,
                                entry,
                                identity,
                                name,
                                content,
                                bound_revision,
                                ..
                            })) => {
                                let content = match content {
                                    PreviewContent::Text {
                                        text,
                                        truncated,
                                        skipped_before,
                                        total_segments,
                                    } => PreviewContent::Text {
                                        text,
                                        truncated,
                                        skipped_before,
                                        total_segments,
                                    },
                                    PreviewContent::Image(image) => {
                                        PreviewContent::Image(ctx.load_texture(
                                            "本地图片预览",
                                            image,
                                            egui::TextureOptions::LINEAR,
                                        ))
                                    }
                                };
                                self.preview = Some(Preview {
                                    path,
                                    entry,
                                    identity,
                                    name,
                                    content,
                                    find_query: String::new(),
                                    find_index: 0,
                                    bound_revision,
                                });
                            }
                        }
                    }
                }
                Message::LivePreview {
                    request,
                    key,
                    result,
                } if request == self.live_preview_req
                    && self.live_preview_key.as_deref() == Some(key.as_str()) =>
                {
                    self.live_preview = match result {
                        Ok(payload) => {
                            let payload = *payload;
                            let body = match payload.body {
                                LivePreviewPayloadBody::Image(img) => {
                                    LivePreviewReadyBody::Image(ctx.load_texture(
                                        format!("live_preview_{request}"),
                                        img,
                                        egui::TextureOptions::LINEAR,
                                    ))
                                }
                                LivePreviewPayloadBody::Segments {
                                    segments,
                                    truncated,
                                    skipped_before,
                                    total_segments,
                                } => LivePreviewReadyBody::Segments {
                                    segments,
                                    truncated,
                                    skipped_before,
                                    total_segments,
                                },
                                LivePreviewPayloadBody::Info(text) => {
                                    LivePreviewReadyBody::Info(text)
                                }
                            };
                            LivePreviewState::Ready(Box::new(LivePreviewReady {
                                path: payload.path,
                                name: payload.name,
                                size: payload.size,
                                modified: payload.modified,
                                source: payload.source,
                                gov: payload.gov,
                                snippet_hit: payload.snippet_hit,
                                body,
                            }))
                        }
                        Err(message) => {
                            let (path, name) = match &self.live_preview {
                                LivePreviewState::Loading { path, name } => {
                                    (path.clone(), name.clone())
                                }
                                _ => (String::new(), String::new()),
                            };
                            LivePreviewState::Error {
                                path,
                                name,
                                message,
                            }
                        }
                    };
                }
                _ => {} // An obsolete request must never overwrite newer UI state.
            }
        }
    }
    fn setup(&mut self, ctx: &egui::Context) {
        if self.saving || self.scan_cancel.is_some() {
            return;
        }
        self.start_wizard(ctx, false);
    }
    fn start_wizard(&mut self, ctx: &egui::Context, welcome: bool) {
        if let Some(settings) = &self.settings {
            self.wizard = Some(Wizard::new(settings, welcome));
            if !self.smoke_test {
                let tx = self.tx.clone();
                let ctx = ctx.clone();
                std::thread::spawn(move || {
                    send(&tx, &ctx, Message::VolumeCards(discover_volume_cards()));
                });
            }
        }
    }
    fn header(&mut self, ctx: &egui::Context) {
        let viewport_w = ctx.content_rect().width();
        let compact = viewport_w.is_finite() && viewport_w < HEADER_COMPACT_WIDTH;
        let narrow = viewport_w.is_finite() && viewport_w < HEADER_NARROW_WIDTH;
        let margin_x: i8 = if compact { 10 } else { 18 };
        egui::TopBottomPanel::top("app_header")
            .exact_height(52.0)
            .frame(
                egui::Frame::new()
                    .fill(SURFACE)
                    .inner_margin(egui::Margin::symmetric(margin_x, 8)),
            )
            .show(ctx, |ui| {
                let panel_rect = ui.max_rect();
                ui.horizontal_centered(|ui| {
                    ui.spacing_mut().item_spacing.x = if compact { 5.0 } else { 8.0 };
                    if !self.content_tab {
                        let sidebar_label = if narrow {
                            "目录"
                        } else if self.show_sidebar {
                            "收起目录"
                        } else {
                            "展开目录"
                        };
                        if ui
                            .small_button(sidebar_label)
                            .on_hover_text(if self.show_sidebar {
                                "收起左侧目录栏"
                            } else {
                                "展开左侧目录栏"
                            })
                            .clicked()
                        {
                            self.show_sidebar = !self.show_sidebar;
                        }
                    }
                    render_app_icon(
                        ui,
                        self.app_icon_tex.as_ref(),
                        if compact { 22.0 } else { 26.0 },
                    );
                    if !narrow {
                        ui.add_space(if compact { 2.0 } else { 6.0 });
                        ui.label(
                            RichText::new("寻枢")
                                .size(if compact { 15.5 } else { 17.0 })
                                .strong()
                                .color(INK),
                        );
                    }
                    ui.add_space(if narrow {
                        4.0
                    } else if compact {
                        8.0
                    } else {
                        18.0
                    });

                    // 简洁连通分段导航条（综合搜索 | 正文与公文）
                    let was_content = self.content_tab;
                    egui::Frame::new()
                        .fill(CANVAS)
                        .stroke(Stroke::new(1.0_f32, BORDER))
                        .corner_radius(8)
                        .inner_margin(egui::Margin::symmetric(3, 3))
                        .show(ui, |ui| {
                            ui.spacing_mut().item_spacing.x = 2.0;
                            let seg_w = if narrow {
                                56.0
                            } else if compact {
                                68.0
                            } else {
                                78.0
                            };
                            let seg = |ui: &mut egui::Ui, active: bool, text: &str, tip: &str| {
                                let label = if active {
                                    RichText::new(text).size(13.0).strong().color(ACCENT)
                                } else {
                                    RichText::new(text).size(13.0).color(MUTED)
                                };
                                let btn = egui::Button::new(label)
                                    .fill(if active { SOFT } else { Color32::TRANSPARENT })
                                    .stroke(Stroke::NONE)
                                    .corner_radius(6)
                                    .min_size(Vec2::new(seg_w, 26.0));
                                ui.add(btn).on_hover_text(tip).clicked()
                            };
                            if seg(
                                ui,
                                !self.content_tab,
                                if narrow { "综合" } else { "综合搜索" },
                                "文件名、压缩包与文档正文综合检索",
                            ) {
                                self.content_tab = false;
                            }
                            if seg(
                                ui,
                                self.content_tab,
                                if narrow {
                                    "正文"
                                } else if compact {
                                    "正文公文"
                                } else {
                                    "正文与公文"
                                },
                                "正文工作台与政务公文分面检索",
                            ) {
                                self.content_tab = true;
                            }
                        });
                    if was_content != self.content_tab {
                        if self.content_tab {
                            self.cancel_query();
                            self.search_due = None;
                            self.inline_content.release();
                        } else {
                            self.content.release();
                            self.focus_query = true;
                            self.schedule_search(true);
                        }
                    }

                    let can_setup = self.settings.is_some()
                        && self.scan_cancel.is_none()
                        && !self.saving;
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = if compact { 4.0 } else { 6.0 };
                        if narrow {
                            // 极窄视口（667pt–779pt）：保留「设置 / 快捷」，次要功能收纳至紧凑菜单，确保零重叠零裁切。
                            ui.menu_button(RichText::new("更多...").size(12.5), |ui| {
                                if ui
                                    .button("离线载体")
                                    .on_hover_text("登记和管理 U盘、移动硬盘、光盘等离线物理载体快照")
                                    .clicked()
                                {
                                    self.carriers.toggle(&self.data_dir);
                                    ui.close();
                                }
                                if ui
                                    .button("诊断与合规")
                                    .on_hover_text(
                                        "索引诊断、右键菜单集成与《零联网合规辅助自查与静态配置核验》",
                                    )
                                    .clicked()
                                {
                                    self.diagnostics.open(ctx, &self.data_dir);
                                    ui.close();
                                }
                                if ui
                                    .checkbox(&mut self.high_contrast, "高对比度主题")
                                    .changed()
                                {
                                    configure_visuals(ctx, self.high_contrast);
                                    ui.close();
                                }
                            });
                            if ui
                                .add_enabled(
                                    can_setup,
                                    egui::Button::new(RichText::new("设置").size(12.5)),
                                )
                                .on_hover_text("搜索范围与设置")
                                .clicked()
                            {
                                self.setup(ctx);
                            }
                            if ui
                                .button(RichText::new("快捷").size(12.5))
                                .on_hover_text("切换至双击 Ctrl 极简快捷搜索浮窗")
                                .clicked()
                            {
                                self.switch_view(ctx, View::Quick, None);
                            }
                        } else {
                            if ui
                                .toggle_value(
                                    &mut self.high_contrast,
                                    RichText::new(if compact { "对比" } else { "高对比度" })
                                        .size(12.5),
                                )
                                .on_hover_text("切换高对比度无障碍显示模式")
                                .changed()
                            {
                                configure_visuals(ctx, self.high_contrast);
                            }
                            if ui
                                .add_enabled(
                                    can_setup,
                                    egui::Button::new(
                                        RichText::new(if compact {
                                            "范围设置"
                                        } else {
                                            "搜索范围与设置"
                                        })
                                        .size(12.5),
                                    ),
                                )
                                .on_hover_text("配置收录目录、扩展名、正文与本地识别选项")
                                .clicked()
                            {
                                self.setup(ctx);
                            }
                            if ui
                                .button(
                                    RichText::new(if compact { "诊断" } else { "诊断与合规" })
                                        .size(12.5),
                                )
                                .on_hover_text(
                                    "索引诊断、右键菜单集成与《零联网合规辅助自查与静态配置核验》",
                                )
                                .clicked()
                            {
                                self.diagnostics.open(ctx, &self.data_dir);
                            }
                            if ui
                                .button(
                                    RichText::new(if compact { "载体" } else { "离线载体" })
                                        .size(12.5),
                                )
                                .on_hover_text("登记和管理 U盘、移动硬盘、光盘等离线物理载体快照")
                                .clicked()
                            {
                                self.carriers.toggle(&self.data_dir);
                            }
                            if ui
                                .button(
                                    RichText::new(if compact { "快捷" } else { "快捷搜索" })
                                        .size(12.5),
                                )
                                .on_hover_text("切换至双击 Ctrl 极简快捷搜索浮窗")
                                .clicked()
                            {
                                self.switch_view(ctx, View::Quick, None);
                            }
                        }
                    });
                });
                let margin_f = f32::from(margin_x);
                ui.painter().line_segment(
                    [
                        egui::pos2(panel_rect.left() - margin_f, panel_rect.bottom() + 8.0),
                        egui::pos2(panel_rect.right() + margin_f, panel_rect.bottom() + 8.0),
                    ],
                    Stroke::new(1.0_f32, BORDER),
                );
            });
    }
    fn footer(&mut self, ctx: &egui::Context) {
        let viewport_w = ctx.content_rect().width();
        let margin_x: i8 = if viewport_w.is_finite() && viewport_w < HEADER_COMPACT_WIDTH {
            10
        } else {
            18
        };
        egui::TopBottomPanel::bottom("status_bar")
            .exact_height(38.0)
            .frame(
                egui::Frame::new()
                    .fill(SURFACE)
                    .inner_margin(egui::Margin::symmetric(margin_x, 5)),
            )
            .show(ctx, |ui| {
                let panel_rect = ui.max_rect();
                let margin_f = f32::from(margin_x);
                ui.painter().line_segment(
                    [
                        egui::pos2(panel_rect.left() - margin_f, panel_rect.top() - 5.0),
                        egui::pos2(panel_rect.right() + margin_f, panel_rect.top() - 5.0),
                    ],
                    Stroke::new(1.0_f32, BORDER),
                );
                // 动态测量「重新加载 / 覆盖明细」真实宽度（适配 100%/125%/150% 缩放），保证右侧操作永不被硬裁切。
                let reload_w = ui
                    .painter()
                    .layout_no_wrap("重新加载".to_owned(), FontId::proportional(12.5), INK)
                    .size()
                    .x;
                let coverage_w = ui
                    .painter()
                    .layout_no_wrap("覆盖明细".to_owned(), FontId::proportional(12.5), INK)
                    .size()
                    .x;
                let actions_reserve = (reload_w + coverage_w + 52.0)
                    .max(188.0)
                    .min((panel_rect.width() * 0.48).max(120.0));
                let mut actions = panel_rect;
                actions.min.x = (actions.right() - actions_reserve).max(actions.left());
                let mut status_rect = panel_rect;
                status_rect.max.x = (actions.left() - 8.0).max(status_rect.left());
                let mut open_coverage = false;
                let mut status_ui = ui.new_child(
                    egui::UiBuilder::new()
                        .id_salt("status_details")
                        .max_rect(status_rect),
                );
                status_ui.set_clip_rect(status_rect.intersect(ui.clip_rect()));
                status_ui.horizontal_centered(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    let status_w = status_rect.width();
                    let ultra_compact = status_w < 460.0;
                    let compact = status_w < 860.0;
                    let now_unix = current_unix_secs();
                    let watch_view = evaluate_watch_status(self.watch_status.as_ref(), now_unix);
                    let model_alert = resolve_model_health_alert(
                        self.content_summary.as_ref(),
                        self.watch_status.as_ref(),
                        now_unix,
                    );

                    if ultra_compact {
                        // 超窄屏（如 667pt）：优先展示最关键告警与合并后的索引计数，配合省略号截断绝不生硬裁切。
                        if let Some((label, detail)) = &model_alert {
                            if ui
                                .add(
                                    egui::Button::new(RichText::new(*label).small().color(ERROR))
                                        .frame(false),
                                )
                                .on_hover_text(detail)
                                .clicked()
                            {
                                open_coverage = true;
                            }
                            ui.separator();
                        } else if matches!(watch_view, WatchStatusView::Fresh(ws) if ws.state == "low_disk")
                        {
                            ui.label(RichText::new("磁盘不足").small().color(ERROR));
                            ui.separator();
                        } else if let WatchStatusView::Stale(ws) = watch_view {
                            let (short_stale, detail_stale) = format_stale_watch_notice(ws);
                            if ui
                                .add(
                                    egui::Button::new(
                                        RichText::new(short_stale).small().color(MUTED),
                                    )
                                    .frame(false),
                                )
                                .on_hover_text(detail_stale)
                                .clicked()
                            {
                                open_coverage = true;
                            }
                            ui.separator();
                        }
                        let mut brief = Vec::new();
                        if let Some(index) = &self.index {
                            brief.push(format!("名称 {}", index.len()));
                        }
                        if let Some(summary) = &self.content_summary {
                            let has_gaps =
                                summary.dead_letters_total > 0 || summary.partial_documents > 0;
                            brief.push(format!(
                                "正文 {}{}",
                                summary.documents,
                                if has_gaps { "·有缺口" } else { "" }
                            ));
                        }
                        if self.is_meta_publish_recovering() {
                            brief.push("恢复发布中".into());
                        }
                        let text = if brief.is_empty() {
                            "离线本地引擎".to_owned()
                        } else {
                            brief.join(" · ")
                        };
                        let hover = self
                            .content_summary
                            .as_ref()
                            .map(format_content_coverage_summary)
                            .unwrap_or_else(|| text.clone());
                        if ui
                            .add(
                                egui::Label::new(RichText::new(text).small().color(MUTED))
                                    .truncate()
                                    .sense(egui::Sense::click()),
                            )
                            .on_hover_text(hover)
                            .clicked()
                        {
                            open_coverage = true;
                        }
                        return;
                    }

                    if !compact {
                        ui.label(RichText::new("离线本地引擎").small().color(ACCENT));
                    }
                    if let Some(index) = &self.index {
                        if !compact {
                            ui.separator();
                        }
                        let name_text = if compact {
                            format!(
                                "名称 {} 项{}",
                                index.len(),
                                if index.coverage_complete() {
                                    ""
                                } else {
                                    " · 未全"
                                }
                            )
                        } else {
                            format!(
                                "名称 {} 项 · 代次 {}{}",
                                index.len(),
                                index.generation(),
                                if index.coverage_complete() {
                                    ""
                                } else {
                                    " · 覆盖未完成"
                                },
                            )
                        };
                        ui.label(RichText::new(name_text).small().color(MUTED))
                            .on_hover_text(format!(
                                "名称代次 {} · 快照大小：{}",
                                index.generation(),
                                size_label(index.storage_bytes() as u64)
                            ));
                    }
                    if let Some(summary) = &self.content_summary {
                        ui.separator();
                        let has_gaps =
                            summary.dead_letters_total > 0 || summary.partial_documents > 0;
                        let summary_text = if compact {
                            format!(
                                "正文 {} 份{}",
                                summary.documents,
                                if has_gaps { " · 有缺口" } else { "" }
                            )
                        } else {
                            format_content_coverage_summary(summary)
                        };
                        let resp = ui
                            .add(
                                egui::Button::new(RichText::new(summary_text).small().color(
                                    if has_gaps {
                                        Color32::from_rgb(164, 96, 0)
                                    } else {
                                        ACCENT
                                    },
                                ))
                                .frame(false),
                            )
                            .on_hover_text(
                                "压缩包按一个源文件统计，搜索结果按包内文件分别列出。点击查看覆盖与异常明细。",
                            );
                        if resp.clicked() {
                            open_coverage = true;
                        }
                    }
                    if let Some((label, detail)) = &model_alert {
                        ui.separator();
                        if ui
                            .add(
                                egui::Button::new(RichText::new(*label).small().color(ERROR))
                                    .frame(false),
                            )
                            .on_hover_text(detail)
                            .clicked()
                        {
                            open_coverage = true;
                        }
                    }
                    if self.is_meta_publish_recovering() {
                        ui.separator();
                        ui.label(
                            RichText::new("正文索引正在自动恢复发布…")
                                .small()
                                .color(ACCENT),
                        );
                    }
                    match watch_view {
                        WatchStatusView::Fresh(ws) => {
                            if !ws.offline_roots.is_empty() {
                                ui.separator();
                                let badge = format_offline_root_badge(&ws.offline_roots[0]);
                                let extra = if ws.offline_roots.len() > 1 {
                                    format!(" 等 {} 处", ws.offline_roots.len())
                                } else {
                                    String::new()
                                };
                                if ui
                                    .add(
                                        egui::Button::new(
                                            RichText::new(format!("{badge}{extra}"))
                                                .small()
                                                .color(ERROR),
                                        )
                                        .frame(false),
                                    )
                                    .on_hover_text("点击查看离线目录详情")
                                    .clicked()
                                {
                                    open_coverage = true;
                                }
                            }
                            if !ws.identity_changed_roots.is_empty() {
                                ui.separator();
                                ui.label(
                                    RichText::new(format!(
                                        "待确认新介质/目录 ({})",
                                        ws.identity_changed_roots.len()
                                    ))
                                    .small()
                                    .color(ERROR),
                                );
                            }
                        }
                        WatchStatusView::Stale(ws) => {
                            let (short_stale, detail_stale) = format_stale_watch_notice(ws);
                            ui.separator();
                            ui.add(
                                egui::Label::new(
                                    RichText::new(short_stale).small().color(MUTED),
                                )
                                .truncate(),
                            )
                            .on_hover_text(detail_stale);
                        }
                        WatchStatusView::Missing => {}
                    }
                    if matches!(watch_view, WatchStatusView::Fresh(ws) if ws.state == "low_disk") {
                        ui.separator();
                        ui.add(
                            egui::Label::new(
                                RichText::new("磁盘空间不足 · 已暂缓收录")
                                    .small()
                                    .color(ERROR),
                            )
                            .truncate(),
                        );
                    } else if !compact {
                        ui.separator();
                        let defer_reason = match watch_view {
                            WatchStatusView::Fresh(ws) => ws.power_defer_reason.clone(),
                            _ => None,
                        }
                        .or_else(|| self.power_status.defer_reason());
                        let (power_text, throttled) =
                            diagnostics::power_badge_text(self.power_status);
                        let power_resp = ui.label(RichText::new(power_text).small().color(
                            if throttled {
                                Color32::from_rgb(184, 92, 0)
                            } else {
                                MUTED
                            },
                        ));
                        if let Some(reason) = defer_reason {
                            power_resp.on_hover_text(reason);
                        }
                        ui.separator();
                        let (mode_text, fast_active) = diagnostics::scan_mode_badge_text(
                            self.settings.as_ref().map(|s| s.mode),
                            self.service_state,
                        );
                        ui.add(
                            egui::Label::new(RichText::new(mode_text).small().color(
                                if fast_active { ACCENT } else { MUTED },
                            ))
                            .truncate(),
                        )
                        .on_hover_text(
                            "桌面端默认使用标准目录遍历；启用极速只读服务后可切换极速服务模式",
                        );
                    }
                });
                if open_coverage {
                    self.show_coverage_modal = true;
                }
                let mut actions_ui = ui.new_child(
                    egui::UiBuilder::new()
                        .id_salt("status_actions")
                        .max_rect(actions),
                );
                actions_ui.set_clip_rect(actions.intersect(ui.clip_rect()));
                actions_ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    if ui
                        .add_enabled(
                            !self.loading && !self.saving && self.scan_cancel.is_none(),
                            egui::Button::new("重新加载").small(),
                        )
                        .on_hover_text("加载其他窗口或命令行已保存的配置与索引")
                        .clicked()
                    {
                        self.reload(ctx, false);
                    }
                    if ui
                        .small_button("覆盖明细")
                        .on_hover_text("查看正文收录统计、需 OCR/加密/失败原因与离线根状态")
                        .clicked()
                    {
                        self.show_coverage_modal = true;
                    }
                });
            });
    }

    /// 「收录覆盖与异常明细」轻弹窗：用普通人能理解的语言展示目录、正文、需 OCR、加密、失败、离线与电源状态。
    fn coverage_modal(&mut self, ctx: &egui::Context) {
        if !self.show_coverage_modal {
            return;
        }
        let mut open = true;
        let mut goto_content_tab = false;
        let mut open_diagnostics = false;
        let mut enable_ocr = false;
        let mut trigger_rebuild = false;
        egui::Window::new("收录覆盖与异常明细")
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .default_width(560.0)
            .default_height(520.0)
            .show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .id_salt("coverage_modal_scroll")
                    .max_height((ctx.content_rect().height() - 120.0).max(260.0))
                    .show(ui, |ui| {
                        if let Some(settings) = &self.settings {
                            let mode_label = match settings.effective_content_mode() {
                                ContentScopeMode::FollowName => "跟随文件名范围",
                                ContentScopeMode::Independent => "独立管理正文范围",
                                ContentScopeMode::Disabled => "已关闭正文检索",
                            };
                            ui.label(
                                RichText::new(format!(
                                    "名称目录 {} 个 · 正文模式：{}（目录 {} 个）· OCR：{}",
                                    settings.roots.len(),
                                    mode_label,
                                    settings.content_roots.len(),
                                    if settings.ocr_enabled { "已开启" } else { "关闭" },
                                ))
                                .strong()
                                .color(INK),
                            );
                            if settings.content_enabled
                                && !settings.ocr_enabled
                                && !settings.content_roots.is_empty()
                            {
                                ui.add_space(4.0);
                                ui.horizontal_wrapped(|ui| {
                                    enable_ocr = ui
                                        .add_enabled(
                                            !self.saving,
                                            egui::Button::new("开启本地文字识别 (OCR)"),
                                        )
                                        .clicked();
                                    ui.label(
                                        RichText::new(
                                            "仅开启图片与扫描 PDF 本地文字识别，严格保留原有收录范围、排除项、语义设置与已建正文立即可用；首次识别会增加 CPU、内存与磁盘占用，电池供电自动降速。",
                                        )
                                        .small()
                                        .color(MUTED),
                                    );
                                });
                            }
                        }
                        let now_unix = current_unix_secs();
                        let watch_view = evaluate_watch_status(self.watch_status.as_ref(), now_unix);
                        if let Some((label, detail)) = resolve_model_health_alert(
                            self.content_summary.as_ref(),
                            self.watch_status.as_ref(),
                            now_unix,
                        ) {
                            ui.add_space(6.0);
                            egui::Frame::new()
                                .fill(Color32::from_rgb(255, 244, 243))
                                .stroke(Stroke::new(1.0_f32, Color32::from_rgb(228, 160, 160)))
                                .corner_radius(7)
                                .inner_margin(egui::Margin::symmetric(10, 7))
                                .show(ui, |ui| {
                                    ui.label(
                                        RichText::new(format!("本地模型状态：{label}"))
                                            .strong()
                                            .color(ERROR),
                                    );
                                    ui.label(RichText::new(detail).small().color(INK));
                                });
                        }

                        ui.add_space(6.0);
                        // 覆盖分母说明：明确统计口径，绝不把未提取正文算作完整收录
                        egui::Frame::new()
                            .fill(SOFT)
                            .stroke(Stroke::new(1.0_f32, BORDER))
                            .corner_radius(7)
                            .inner_margin(egui::Margin::symmetric(10, 7))
                            .show(ui, |ui| {
                                ui.label(
                                    RichText::new(
                                        "政务办公正文包括 Word、Excel、PPT、WPS、PDF、OFD、开放文档、RTF、TXT、CSV、TSV 和 EML 邮件。开启 OCR 后识别扫描图片。压缩包内按同一范围提取，每包计一份。代码、日志和配置文件仅搜名称。",
                                    )
                                    .small()
                                    .color(INK),
                                );
                                if let WatchStatusView::Fresh(ws) = watch_view {
                                    if let Some(stats) = &ws.last_scan_stats {
                                        ui.label(
                                            RichText::new(format!(
                                                "最近一次全量枚举：{} 份源文件（复用 {} · 重提取 {} · 格式跳过 {}）",
                                                stats.enumerated_files,
                                                stats.reused_documents,
                                                stats.reextracted_documents,
                                                stats.skipped_unsupported,
                                            ))
                                            .small()
                                            .color(MUTED),
                                        );
                                    }
                                }
                            });

                        ui.add_space(8.0);
                        // 第一组：已收录正文（完整收录 / 部分收录）
                        if let Some(summary) = &self.content_summary {
                            let (complete, accounted_total) = coverage_counts(summary);
                            let unsupported =
                                summary.unsupported_files.max(summary.unsupported_count);
                            let failed_total = summary.corrupt_count + summary.other_failed_count;
                            egui::Frame::new()
                                .fill(CANVAS)
                                .stroke(Stroke::new(1.0_f32, BORDER))
                                .corner_radius(8)
                                .inner_margin(10)
                                .show(ui, |ui| {
                                    ui.label(
                                        RichText::new("一、已收录正文（完整 / 部分）")
                                            .strong()
                                            .color(ACCENT),
                                    );
                                    ui.add_space(4.0);
                                    egui::Grid::new("coverage_indexed_grid")
                                        .num_columns(2)
                                        .spacing([20.0, 4.0])
                                        .show(ui, |ui| {
                                            ui.label("完整收录");
                                            ui.label(
                                                RichText::new(format!("{complete} 份"))
                                                    .strong()
                                                    .color(ACCENT),
                                            );
                                            ui.end_row();
                                            ui.label("部分收录（部分页 OCR 未完成/大文档截断/部分成员跳过）");
                                            ui.label(format!("{} 份", summary.partial_documents));
                                            ui.end_row();
                                            ui.label("库内已登记源文件分母合计");
                                            ui.label(format!("{accounted_total} 份"));
                                            ui.end_row();
                                            ui.label("正文发布代次");
                                            ui.label(format!(
                                                "第 {} 代 · 提取器 v{}{}",
                                                summary.generation,
                                                summary.extractor_version,
                                                if summary.meta_publish_pending {
                                                    " · 正在自动恢复发布"
                                                } else {
                                                    ""
                                                }
                                            ));
                                            ui.end_row();
                                        });
                                });

                            ui.add_space(8.0);
                            // 第三组提前建构数据，下面先展示“二、待更新”，再展示“三、未提取正文与异常隔离”
                            egui::Frame::new()
                                .fill(CANVAS)
                                .stroke(Stroke::new(1.0_f32, BORDER))
                                .corner_radius(8)
                                .inner_margin(10)
                                .show(ui, |ui| {
                                    ui.label(
                                        RichText::new("二、待更新（实时待办 / 历史待核对与重试）")
                                            .strong()
                                            .color(INK),
                                    );
                                    ui.add_space(4.0);
                                    match watch_view {
                                        WatchStatusView::Fresh(ws) => {
                                            let history_pending_label = match (
                                                ws.history_unique_pending,
                                                ws.history_pending_content,
                                            ) {
                                                (Some(u), _) => format!("{u} 份（去重估计）"),
                                                (None, Some(raw)) => format!("约 {raw} 项"),
                                                (None, None) => "0 项".to_owned(),
                                            };
                                            egui::Grid::new("coverage_pending_grid")
                                                .num_columns(2)
                                                .spacing([20.0, 4.0])
                                                .show(ui, |ui| {
                                                    ui.label("实时待办与重试");
                                                    ui.label(format!(
                                                        "待同步 {} 项 · 重试 {} 项 · 失败 {} 项{}",
                                                        ws.pending_content,
                                                        ws.retrying_content,
                                                        ws.failed_content,
                                                        if ws.paused { "（已暂停）" } else { "" }
                                                    ));
                                                    ui.end_row();
                                                    ui.label("实时待办最老等待时长");
                                                    ui.label(format_wait_age(
                                                        ws.oldest_live_pending_age_secs,
                                                    ));
                                                    ui.end_row();
                                                    ui.label("历史待核对与重试");
                                                    ui.label(format!(
                                                        "待核对 {history_pending_label} · 历史重试 {} 项",
                                                        ws.history_retrying
                                                    ));
                                                    ui.end_row();
                                                    ui.label("历史待核对最老等待时长");
                                                    ui.label(format_wait_age(
                                                        ws.oldest_history_pending_age_secs,
                                                    ));
                                                    ui.end_row();
                                                    ui.label("历史补扫细分");
                                                    ui.label(format_watch_history_breakdown(ws));
                                                    ui.end_row();
                                                });
                                            ui.add_space(3.0);
                                            ui.label(
                                                RichText::new(format_watch_history_progress(ws))
                                                    .small()
                                                    .color(MUTED),
                                            )
                                            .on_hover_text(
                                                "本轮已处理随新一轮历史补扫重置，跨轮累计单调递增，待处理为去重文件估计。",
                                            );
                                            if let Some(tp) = format_watch_minute_throughput(ws) {
                                                ui.label(RichText::new(tp).small().color(MUTED));
                                            }
                                            if ws.meta_publish_pending
                                                || ws.state == "recovering_meta"
                                            {
                                                ui.label(
                                                    RichText::new(
                                                        "后台状态：正文索引正在自动恢复发布，无需手动重建。",
                                                    )
                                                    .small()
                                                    .color(ACCENT),
                                                );
                                            }
                                            if ws.history_unreadable_batches > 0 {
                                                ui.colored_label(
                                                    ERROR,
                                                    format!(
                                                        "另有 {} 个历史清单批次暂时无法读取（不计作完整覆盖）",
                                                        ws.history_unreadable_batches
                                                    ),
                                                );
                                            }
                                            if ws.state == "low_disk" {
                                                ui.colored_label(
                                                    ERROR,
                                                    "索引盘剩余空间不足，已暂停后台建库，空间恢复后会自动继续。",
                                                );
                                            }
                                            if !ws.offline_roots.is_empty() {
                                                ui.add_space(4.0);
                                                ui.label(
                                                    RichText::new("离线目录状态").strong().color(ERROR),
                                                );
                                                for off in &ws.offline_roots {
                                                    ui.label(
                                                        RichText::new(format_offline_root_badge(off))
                                                            .color(ERROR),
                                                    );
                                                    if let Some(reason) = &off.reason {
                                                        ui.label(
                                                            RichText::new(reason)
                                                                .small()
                                                                .color(MUTED),
                                                        );
                                                    }
                                                }
                                            }
                                        }
                                        WatchStatusView::Stale(ws) => {
                                            let (_, detail_stale) = format_stale_watch_notice(ws);
                                            ui.label(RichText::new(detail_stale).small().color(ERROR));
                                        }
                                        WatchStatusView::Missing => {
                                            ui.label(
                                                RichText::new(
                                                    "未检测到实时监听快照（待更新数量未知，不伪报为 0）。",
                                                )
                                                .small()
                                                .color(MUTED),
                                            );
                                        }
                                    }
                                });

                            ui.add_space(8.0);
                            // 第三组：未提取正文与异常隔离
                            egui::Frame::new()
                                .fill(CANVAS)
                                .stroke(Stroke::new(1.0_f32, BORDER))
                                .corner_radius(8)
                                .inner_margin(10)
                                .show(ui, |ui| {
                                    ui.label(
                                        RichText::new("三、未提取正文与异常隔离（不计入完整收录）")
                                            .strong()
                                            .color(Color32::from_rgb(164, 96, 0)),
                                    );
                                    ui.add_space(4.0);
                                    egui::Grid::new("coverage_gaps_grid")
                                        .num_columns(2)
                                        .spacing([20.0, 4.0])
                                        .show(ui, |ui| {
                                            ui.label("待 OCR（图片 / 扫描 PDF）");
                                            ui.label(format!("{} 份", summary.needs_ocr_count));
                                            ui.end_row();
                                            ui.label("暂时被占用（自动退避重试中）");
                                            ui.label(format!("{} 份", summary.locked_count));
                                            ui.end_row();
                                            ui.label("加密（需密码，仅保留文件名）");
                                            ui.label(format!("{} 份", summary.encrypted_count));
                                            ui.end_row();
                                            ui.label("损坏或读取失败");
                                            ui.label(format!("{failed_total} 份"));
                                            ui.end_row();
                                            ui.label("空文本 / 无可读正文层");
                                            ui.label(format!("{} 份", summary.empty_text_count));
                                            ui.end_row();
                                            ui.label("格式不支持（仅保留文件名检索）");
                                            ui.label(format!("{unsupported} 份"));
                                            ui.end_row();
                                        });
                                });
                        } else {
                            ui.label(RichText::new("尚未建立正文索引或当前无正文摘要记录。").color(MUTED));
                            match watch_view {
                                WatchStatusView::Fresh(ws) => {
                                    ui.add_space(4.0);
                                    ui.label(format_watch_history_progress(ws));
                                    ui.label(
                                        RichText::new(format!(
                                            "实时待办 {} 项（最老等待 {}）· 历史重试 {} 项（最老等待 {}）",
                                            ws.pending_content,
                                            format_wait_age(ws.oldest_live_pending_age_secs),
                                            ws.history_retrying,
                                            format_wait_age(ws.oldest_history_pending_age_secs),
                                        ))
                                        .small()
                                        .color(MUTED),
                                    );
                                }
                                WatchStatusView::Stale(ws) => {
                                    let (_, detail_stale) = format_stale_watch_notice(ws);
                                    ui.add_space(4.0);
                                    ui.label(RichText::new(detail_stale).small().color(ERROR));
                                }
                                WatchStatusView::Missing => {
                                    ui.add_space(4.0);
                                    ui.label(
                                        RichText::new("后台监听状态：未检测到实时监听快照（状态未知/待连接）。")
                                            .small()
                                            .color(MUTED),
                                    );
                                }
                            }
                        }

                        if let Some(reason) = match watch_view {
                            WatchStatusView::Fresh(ws) => ws.power_defer_reason.clone(),
                            _ => None,
                        }
                        .or_else(|| self.power_status.defer_reason())
                        {
                            ui.add_space(6.0);
                            ui.label(
                                RichText::new(format!("电源策略说明：{reason}"))
                                    .small()
                                    .color(Color32::from_rgb(164, 96, 0)),
                            );
                        }
                    });
                ui.add_space(8.0);
                ui.separator();
                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    if ui.button("在正文页查看异常/死信清单").clicked() {
                        goto_content_tab = true;
                    }
                    if ui.button("打开诊断与合规页").clicked() {
                        open_diagnostics = true;
                    }
                    if self
                        .settings
                        .as_ref()
                        .is_some_and(|s| s.content_enabled && !s.content_roots.is_empty())
                        && ui.button("手动容错更新正文").clicked()
                    {
                        trigger_rebuild = true;
                    }
                });
            });
        self.show_coverage_modal = open;
        if enable_ocr {
            if let Some(settings) = self.settings.as_ref() {
                // 仅开启 ocr_enabled，严格保留原有范围、排除项、语义设置与旧文本可用，绝不提前释放或重设正文范围。
                let upgraded = enable_local_ocr_preserving_scope(settings);
                self.save(ctx, upgraded, SaveAction::Content);
                self.show_coverage_modal = false;
            }
        }
        if goto_content_tab {
            self.show_coverage_modal = false;
            self.content_tab = true;
        }
        if open_diagnostics {
            self.show_coverage_modal = false;
            self.diagnostics.open(ctx, &self.data_dir);
        }
        if trigger_rebuild {
            self.show_coverage_modal = false;
            self.trigger_content_rebuild(ctx);
        }
    }

    /// 统一渲染 9 种零结果状态诊断（主框、快捷框、仅正文模式共用），返回 `(trigger_rebuild, open_setup, open_coverage, jump_content)`。
    fn render_zero_result_diagnosis(
        &self,
        ui: &mut egui::Ui,
        diagnosis: &ZeroResultDiagnosis,
        content_only: bool,
        jump_kw: Option<&str>,
    ) -> (bool, bool, bool, Option<String>) {
        let mut trigger_rebuild = false;
        let mut open_setup = false;
        let mut open_coverage = false;
        let mut jump_content = None;
        match diagnosis {
            ZeroResultDiagnosis::Searching => {
                empty_state(
                    ui,
                    "正在检索中…",
                    "正在并行检索文件名与文档正文，结果返回前不会提前判定为空。",
                    true,
                );
            }
            ZeroResultDiagnosis::Indexing { detail } => {
                empty_state(
                    ui,
                    if content_only {
                        "正在后台收录正文索引…"
                    } else {
                        "文件名未命中 · 正在后台收录正文索引"
                    },
                    detail,
                    true,
                );
            }
            ZeroResultDiagnosis::MissingIndex => {
                empty_state(
                    ui,
                    if content_only {
                        "正文索引尚未建立"
                    } else {
                        "文件名未命中 · 正文索引尚未建立"
                    },
                    "已启用正文检索但尚未建立正文索引库，点击下方按钮立即在后台建库。",
                    false,
                );
                ui.vertical_centered(|ui| {
                    if ui.add(primary("立即建立正文索引")).clicked() {
                        trigger_rebuild = true;
                    }
                });
            }
            ZeroResultDiagnosis::Disabled => {
                empty_state(
                    ui,
                    if content_only {
                        "尚未开启正文全文检索"
                    } else {
                        "未找到匹配的文件名（正文检索未开启）"
                    },
                    "当前未开启正文全文检索；如需按文档内容查找，请在「搜索范围与设置」中开启。",
                    false,
                );
                ui.vertical_centered(|ui| {
                    if ui.button("打开搜索范围与设置").clicked() {
                        open_setup = true;
                    }
                });
            }
            ZeroResultDiagnosis::InvalidScope { reason } => {
                empty_state(ui, "筛选范围无匹配目录或类型交集为空", reason, false);
            }
            ZeroResultDiagnosis::UnauthorizedScope { reason } => {
                empty_state(ui, "指定路径超出当前已授权收录范围", reason, false);
                ui.vertical_centered(|ui| {
                    if ui.button("在设置中调整收录范围").clicked() {
                        open_setup = true;
                    }
                });
            }
            ZeroResultDiagnosis::OfflineRoot {
                all_offline,
                summary,
            } => {
                empty_state(
                    ui,
                    if *all_offline {
                        "已授权目录当前全部离线，暂时无法检索"
                    } else {
                        "未找到匹配结果（部分收录目录当前离线）"
                    },
                    &if *all_offline {
                        format!(
                            "{summary}。当前目录不可访问，0 命中并不代表文件不存在；重新连接后自动恢复可用。"
                        )
                    } else {
                        format!("{summary}。在线目录已检索完毕，待离线目录恢复连接后自动追平。")
                    },
                    false,
                );
                ui.vertical_centered(|ui| {
                    if ui.button("查看收录覆盖与离线详情").clicked() {
                        open_coverage = true;
                    }
                });
            }
            ZeroResultDiagnosis::PartialOrNeedsOcr { summary } => {
                empty_state(
                    ui,
                    if content_only {
                        "已收录正文中未找到匹配文档"
                    } else {
                        "未找到匹配的文件或正文（部分文件未完整收录）"
                    },
                    &format!("{summary}。点击下方查看具体受影响文件与原因。"),
                    false,
                );
                ui.vertical_centered(|ui| {
                    ui.horizontal(|ui| {
                        if ui.button("查看需 OCR / 异常明细").clicked() {
                            open_coverage = true;
                        }
                        if let Some(kw) = jump_kw.filter(|k| !k.is_empty()) {
                            if ui.button("在正文工作台打开").clicked() {
                                jump_content = Some(kw.to_owned());
                            }
                        }
                    });
                });
            }
            ZeroResultDiagnosis::TrulyEmpty { .. }
                if !content_only && self.results.as_ref().is_some_and(|r| !r.coverage_complete) =>
            {
                empty_state(
                    ui,
                    "已收录范围内暂无匹配",
                    "部分目录尚未收录或暂不可访问，结果可能不全。",
                    false,
                );
            }
            ZeroResultDiagnosis::TrulyEmpty { scope_hint } => {
                empty_state(
                    ui,
                    if content_only {
                        "未找到匹配的正文文档"
                    } else {
                        "未找到匹配的文件或正文"
                    },
                    scope_hint,
                    false,
                );
                if let Some(kw) = jump_kw.filter(|k| !k.is_empty() && content_only) {
                    ui.vertical_centered(|ui| {
                        if ui.button("在正文工作台打开").clicked() {
                            jump_content = Some(kw.to_owned());
                        }
                    });
                }
            }
        }
        (trigger_rebuild, open_setup, open_coverage, jump_content)
    }

    fn current_scope_hint(&self, plan: &query_plan::UnifiedQueryPlan) -> String {
        if let Some(reason) = plan.content_blocked_reason.as_deref() {
            return format!("{reason}；文件名索引中暂无匹配项。");
        }
        let scope_desc = match &plan.path_constraint {
            query_plan::PathConstraint::Prefixes(list) => {
                format!("已限定目录：{}", list.join(" / "))
            }
            _ => {
                let n = self.settings.as_ref().map_or(0, |s| s.roots.len());
                let c = self.content_summary.as_ref().map_or(0, |s| s.documents);
                format!("当前授权目录 {n} 个，正文索引含 {c} 个源文件。本次查询无命中。")
            }
        };
        format!("{scope_desc} 可尝试缩短关键词或切换“同文档 / 同段落”。")
    }
    fn sidebar(&mut self, ctx: &egui::Context) {
        egui::SidePanel::left("sidebar")
            .resizable(false)
            .exact_width(184.0)
            .frame(
                egui::Frame::new()
                    .fill(CANVAS)
                    .inner_margin(egui::Margin::symmetric(14, 16)),
            )
            .show(ctx, |ui| {
                let panel_rect = ui.max_rect();
                ui.horizontal(|ui| {
                    ui.label(RichText::new("已收录范围").size(12.0).strong().color(MUTED));
                    if let Some(s) = &self.settings {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.label(
                                RichText::new(s.roots.len().to_string())
                                    .size(12.0)
                                    .color(ACCENT),
                            );
                        });
                    }
                });
                ui.add_space(8.0);
                let roots = self
                    .settings
                    .as_ref()
                    .map(|s| s.roots.clone())
                    .unwrap_or_default();
                let mut toggle_ancestor: Option<String> = None;
                if roots.is_empty() {
                    ui.label(RichText::new("尚未配置目录").size(12.5).color(MUTED));
                }
                egui::ScrollArea::vertical()
                    .id_salt("sidebar_roots")
                    .max_height((ui.available_height() - 190.0).max(120.0))
                    .show(ui, |ui| {
                        for scope in &roots {
                            let name = Path::new(&scope.path)
                                .file_name()
                                .and_then(|x| x.to_str())
                                .filter(|s| !s.is_empty())
                                .unwrap_or(&scope.path);
                            let token = format_ancestor_token(&scope.path);
                            let active = self.query.contains(&token);
                            let btn = egui::Button::new(
                                RichText::new(shorten(name, 16))
                                    .size(13.0)
                                    .color(if active { ACCENT } else { INK }),
                            )
                            .fill(if active { SOFT } else { Color32::TRANSPARENT })
                            .stroke(Stroke::NONE)
                            .corner_radius(6)
                            .min_size(Vec2::new(ui.available_width(), 28.0));
                            if ui
                                .add(btn)
                                .on_hover_text(format!(
                                    "点击按目录过滤：{}\n（再次点击取消过滤）",
                                    scope.path
                                ))
                                .clicked()
                            {
                                toggle_ancestor = Some(scope.path.clone());
                            }
                            ui.add_space(2.0);
                        }
                    });
                if let Some(root_path) = toggle_ancestor {
                    let token = format_ancestor_token(&root_path);
                    if self.query.contains(&token) {
                        self.query = self
                            .query
                            .replace(&token, "")
                            .split_whitespace()
                            .collect::<Vec<_>>()
                            .join(" ");
                    } else {
                        let stripped = strip_ancestor_tokens(&self.query);
                        self.query = if stripped.is_empty() {
                            token
                        } else {
                            format!("{token} {stripped}")
                        };
                    }
                    self.query_edited();
                    self.schedule_search(true);
                }

                ui.add_space(10.0);
                if ui
                    .add_enabled(
                        !roots.is_empty()
                            && self.scan_cancel.is_none()
                            && !self.loading
                            && !self.saving,
                        egui::Button::new(RichText::new("重新扫描范围").size(12.5))
                            .min_size(Vec2::new(ui.available_width(), 30.0)),
                    )
                    .clicked()
                {
                    self.scan(ctx);
                }

                ui.add_space(14.0);
                ui.separator();
                ui.add_space(10.0);

                let nav_btn = |ui: &mut egui::Ui, label: &str, active: bool| {
                    ui.add(
                        egui::Button::new(RichText::new(label).size(12.5).color(if active {
                            ACCENT
                        } else {
                            INK
                        }))
                        .fill(if active { SOFT } else { Color32::TRANSPARENT })
                        .stroke(Stroke::NONE)
                        .corner_radius(6)
                        .min_size(Vec2::new(ui.available_width(), 28.0)),
                    )
                    .clicked()
                };
                if nav_btn(ui, "搜索历史与书签", self.show_activity) {
                    self.show_activity = true;
                    self.activity_job(ctx, None);
                }
                if nav_btn(ui, "搜索语法", self.show_help) {
                    self.show_help = !self.show_help;
                }
                if nav_btn(ui, "本地工具", self.utility.open) {
                    self.utility.open = true;
                }
                if nav_btn(ui, "应用与连接器", self.connectors.open) {
                    self.connectors.toggle();
                }

                ui.painter().line_segment(
                    [
                        egui::pos2(panel_rect.right() + 14.0, panel_rect.top() - 16.0),
                        egui::pos2(panel_rect.right() + 14.0, panel_rect.bottom() + 16.0),
                    ],
                    Stroke::new(1.0_f32, BORDER),
                );
            });
    }

    fn live_preview_panel(&mut self, ctx: &egui::Context) {
        let mut trigger_action: Option<ResultAction> = None;
        let mut step_loc: Option<bool> = None;
        let terms = extract_highlight_terms(&self.query);

        egui::SidePanel::right("live_preview")
            .resizable(true)
            .default_width(320.0)
            .min_width(260.0)
            .max_width((ctx.content_rect().width()-770.0).clamp(260.0,520.0))
            .frame(
                egui::Frame::new()
                    .fill(CANVAS)
                    .inner_margin(egui::Margin::symmetric(16, 14)),
            )
            .show(ctx, |ui| {
                let panel_rect = ui.max_rect();
                ui.painter().line_segment(
                    [
                        egui::pos2(panel_rect.left() - 16.0, panel_rect.top() - 14.0),
                        egui::pos2(panel_rect.left() - 16.0, panel_rect.bottom() + 14.0),
                    ],
                    Stroke::new(1.0_f32, BORDER),
                );

                match &self.live_preview {
                    LivePreviewState::Idle => {
                        ui.add_space(48.0);
                        ui.vertical_centered(|ui| {
                            magnifier(ui, 34.0, BORDER);
                            ui.add_space(10.0);
                            ui.label(RichText::new("实时预览栏").size(14.0).strong().color(INK));
                            ui.add_space(6.0);
                            ui.label(
                                RichText::new(
                                    "选中任意文件或正文命中，即可免打开实时预览文档全文、压缩包内容与图片缩略图。",
                                )
                                .size(12.5)
                                .color(MUTED),
                            );
                        });
                    }
                    LivePreviewState::Loading { path, name } => {
                        ui.label(RichText::new(name).size(15.0).strong().color(INK));
                        ui.label(RichText::new(path).size(12.0).color(MUTED));
                        ui.add_space(12.0);
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(RichText::new("正在抽取文档内容…").size(12.5).color(MUTED));
                        });
                    }
                    LivePreviewState::Error {
                        path,
                        name,
                        message,
                    } => {
                        ui.label(RichText::new(name).size(15.0).strong().color(INK));
                        ui.label(RichText::new(path).size(12.0).color(MUTED));
                        ui.add_space(8.0);
                        ui.colored_label(ERROR, message);
                    }
                    LivePreviewState::Ready(ready) => {
                        let is_local = ready.source == "local";
                        let is_dir = matches!(
                            self.selected,
                            Some(Selection::File(row))
                                if self
                                    .results
                                    .as_ref()
                                    .and_then(|r| r.results.get(row))
                                    .is_some_and(|h| h.is_dir)
                        );
                        let is_archive_member =
                            ready.snippet_hit.as_ref().is_some_and(|(_, hit, loc_idx)| {
                                let loc = content::hit_location_at(hit, *loc_idx);
                                content::is_archive_member_location(&hit.path, loc)
                            });
                        ui.label(RichText::new(&ready.name).size(15.0).strong().color(INK));
                        ui.add_space(4.0);
                        let ext = Path::new(&ready.path)
                            .extension()
                            .and_then(|e| e.to_str())
                            .map(str::to_ascii_lowercase)
                            .unwrap_or_default();
                        let mut meta_parts = Vec::new();
                        meta_parts.push(if is_dir {
                            "文件夹".to_owned()
                        } else {
                            document_type_label(&ext).to_owned()
                        });
                        if let Some(size) = ready.size {
                            if !is_dir {
                                meta_parts.push(size_label(size));
                            }
                        }
                        if let Some(modified) = ready.modified.filter(|m| *m > 0) {
                            meta_parts.push(format_unix_timestamp(modified));
                        }
                        ui.label(RichText::new(meta_parts.join(" · ")).size(12.0).color(MUTED));
                        ui.label(RichText::new(&ready.path).size(11.5).color(MUTED));

                        ui.add_space(8.0);
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            let open_label = if is_archive_member {
                                "打开归档包"
                            } else {
                                "打开"
                            };
                            if ui
                                .add_enabled(is_local && !self.opening, primary(open_label))
                                .on_hover_text(if is_archive_member {
                                    "使用系统默认程序打开外层归档包"
                                } else {
                                    "使用系统默认程序打开文件"
                                })
                                .clicked()
                            {
                                trigger_action = Some(ResultAction::Open);
                            }
                            if ui
                                .add_enabled(
                                    is_local && !self.opening,
                                    egui::Button::new("定位目录").small(),
                                )
                                .clicked()
                            {
                                trigger_action = Some(ResultAction::OpenParent);
                            }
                            if is_archive_member {
                                if let Some((_, hit, idx)) = ready.snippet_hit.as_ref() {
                                    let loc = content::hit_location_at(hit, *idx);
                                    if xs_content::can_export_archive_office_member(&hit.path, loc) {
                                        if ui
                                            .small_button("提取此文件")
                                            .on_hover_text("只导出选中的办公文档，不解压整个压缩包")
                                            .clicked()
                                        {
                                            self.content.start_archive_member_export(
                                                &self.data_dir,
                                                ctx,
                                                hit,
                                                loc,
                                            );
                                        }
                                    } else {
                                        ui.add_enabled(
                                            false,
                                            egui::Button::new("提取此文件").small(),
                                        )
                                        .on_disabled_hover_text(
                                            content::archive_extract_unsupported_reason(
                                                &hit.path, loc,
                                            ),
                                        );
                                    }
                                }
                                if ui
                                    .small_button("复制包内路径")
                                    .on_hover_text("复制归档内成员路径（例如 归档.7z!/附件/细则.docx）")
                                    .clicked()
                                {
                                    trigger_action = Some(ResultAction::CopyArchiveMember);
                                }
                            } else if ui.small_button("复制路径").clicked() {
                                trigger_action = Some(ResultAction::CopyPath);
                            }
                            if ui
                                .add_enabled(
                                    is_local && !is_dir && !self.opening,
                                    egui::Button::new(if is_archive_member {"查看包内文档"} else {"放大预览(Space)"}).small(),
                                )
                                .clicked()
                            {
                                trigger_action = Some(ResultAction::Preview);
                            }
                        });

                        // 政务公文精炼元数据行
                        if let Some(gov) = ready.gov.as_ref().filter(|g| !g.is_empty()) {
                            ui.add_space(8.0);
                            let mut gov_parts = Vec::new();
                            if let Some(doc_no) = &gov.doc_no {
                                gov_parts.push(doc_no.clone());
                            }
                            if let Some(issuer) = &gov.issuer {
                                gov_parts.push(issuer.clone());
                            }
                            if let Some(doc_date) = &gov.doc_date {
                                gov_parts.push(doc_date.clone());
                            }
                            let sens = match gov.sensitivity {
                                xs_content::SensitivityLevel::None => "公开",
                                xs_content::SensitivityLevel::Internal => "内部资料",
                                xs_content::SensitivityLevel::Secret => "秘密",
                                xs_content::SensitivityLevel::Confidential => "机密",
                                xs_content::SensitivityLevel::TopSecret => "绝密",
                            };
                            gov_parts.push(sens.to_owned());
                            let sensitive = gov.sensitivity.is_sensitive();
                            egui::Frame::new()
                                .fill(if sensitive {
                                    Color32::from_rgb(255, 241, 241)
                                } else {
                                    SOFT
                                })
                                .corner_radius(6)
                                .inner_margin(egui::Margin::symmetric(8, 5))
                                .show(ui, |ui| {
                                    ui.label(
                                        RichText::new(gov_parts.join(" · "))
                                            .size(12.0)
                                            .strong()
                                            .color(if sensitive { ERROR } else { ACCENT }),
                                    );
                                });
                        }

                        // 正文命中高亮摘录卡（含多处命中真实跳转按钮）
                        if let Some((loc_label, hit, loc_idx)) = &ready.snippet_hit {
                            ui.add_space(8.0);
                            egui::Frame::new()
                                .fill(SURFACE)
                                .stroke(Stroke::new(1.0_f32, BORDER))
                                .corner_radius(8)
                                .inner_margin(10)
                                .show(ui, |ui| {
                                    ui.horizontal_wrapped(|ui| {
                                        ui.label(
                                            RichText::new(format!("命中摘录 · {loc_label}"))
                                                .size(11.5)
                                                .strong()
                                                .color(ACCENT),
                                        );
                                        if let Some(warn) = hit
                                            .partial_warning
                                            .as_deref()
                                            .filter(|s| !s.trim().is_empty())
                                        {
                                            egui::Frame::new()
                                                .fill(Color32::from_rgb(255, 245, 232))
                                                .corner_radius(4)
                                                .inner_margin(egui::Margin::symmetric(5, 1))
                                                .show(ui, |ui| {
                                                    ui.label(
                                                        RichText::new("部分收录")
                                                            .size(10.5)
                                                            .color(Color32::from_rgb(164, 96, 0)),
                                                    );
                                                })
                                                .response
                                                .on_hover_text(warn);
                                        }
                                        if hit.all_locations.len() > 1 {
                                            if ui
                                                .small_button("上一处命中")
                                                .on_hover_text("Shift+F3 跳转到本文档上一处命中")
                                                .clicked()
                                            {
                                                step_loc = Some(false);
                                            }
                                            ui.label(
                                                RichText::new(format!(
                                                    "{} / {}",
                                                    loc_idx + 1,
                                                    hit.all_locations.len()
                                                ))
                                                .size(11.0)
                                                .color(MUTED),
                                            );
                                            if ui
                                                .small_button("下一处命中")
                                                .on_hover_text("F3 跳转到本文档下一处命中")
                                                .clicked()
                                            {
                                                step_loc = Some(true);
                                            }
                                        }
                                    });
                                    ui.add_space(4.0);
                                    ui.label(content::highlight_snippet_job(hit, 12.5));
                                });
                        }

                        ui.add_space(8.0);
                        ui.separator();
                        ui.add_space(6.0);

                        egui::ScrollArea::vertical()
                            .id_salt("live_preview_body_scroll")
                            .auto_shrink([false, false])
                            .show(ui, |ui| match &ready.body {
                                LivePreviewReadyBody::Image(tex) => {
                                    let max_w = ui.available_width().max(160.0);
                                    ui.add(
                                        egui::Image::new(tex)
                                            .max_size(egui::vec2(max_w, 360.0))
                                            .corner_radius(6.0)
                                            .alt_text(&ready.name),
                                    );
                                }
                                LivePreviewReadyBody::Segments {
                                    segments,
                                    truncated,
                                    skipped_before,
                                    total_segments,
                                } => {
                                    if *skipped_before > 0 {
                                        egui::Frame::new()
                                            .fill(SOFT)
                                            .corner_radius(6)
                                            .inner_margin(egui::Margin::symmetric(8, 4))
                                            .show(ui, |ui| {
                                                ui.label(
                                                    RichText::new(format!(
                                                        "已定位至命中附近（省略前 {skipped_before} 段）"
                                                    ))
                                                    .size(11.5)
                                                    .color(ACCENT),
                                                );
                                            });
                                        ui.add_space(6.0);
                                    }
                                    for (loc, text) in segments {
                                        ui.label(
                                            RichText::new(loc)
                                                .size(11.5)
                                                .strong()
                                                .color(ACCENT),
                                        );
                                        ui.add_space(2.0);
                                        ui.label(content::highlight_terms_job(text, &terms, 12.5));
                                        ui.add_space(10.0);
                                    }
                                    if *truncated {
                                        ui.label(
                                            RichText::new(format!(
                                                "正文已按预览上限截断（共 {total_segments} 段），可打开原文件或按 Space 查看更多。"
                                            ))
                                            .size(11.5)
                                            .color(MUTED),
                                        );
                                    }
                                }
                                LivePreviewReadyBody::Info(info) => {
                                    ui.label(RichText::new(info).size(12.5).color(MUTED));
                                }
                            });
                    }
                }
            });

        if let Some(forward) = step_loc {
            self.step_content_hit_location(forward);
        }
        if let Some(action) = trigger_action {
            self.result_action(ctx, action);
        }
    }
    fn content_panel(&mut self, ctx: &egui::Context) {
        let rect = ctx.content_rect();
        let compact_margin = (rect.height().is_finite() && rect.height() < 580.0)
            || (rect.width().is_finite() && rect.width() < 860.0);
        let candidate = egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(SURFACE)
                    .inner_margin(if compact_margin {
                        egui::Margin::symmetric(12, 8)
                    } else {
                        egui::Margin::symmetric(24, 18)
                    }),
            )
            .show(ctx, |ui| {
                self.settings
                    .as_ref()
                    .and_then(|settings| self.content.ui(ui, &self.data_dir, settings, self.saving))
            })
            .inner;
        if let Some(candidate) = candidate {
            self.content.release();
            self.inline_content.release();
            self.save(ctx, candidate, SaveAction::Content);
        }
    }
    fn quick_panel(&mut self, ctx: &egui::Context, ime_active: bool) {
        if self
            .explorer_paths_updated
            .is_none_or(|t| t.elapsed() >= Duration::from_secs(2))
        {
            self.refresh_explorer_paths(ctx);
        }
        let (down, up, enter, escape, ctrl_g, tab, ctrl_space) = if ime_active {
            (false, false, false, false, false, false, false)
        } else {
            ctx.input_mut(|input| {
                let ctrl_g = input.consume_key(egui::Modifiers::COMMAND, egui::Key::G);
                let ctrl_space = input.consume_key(egui::Modifiers::COMMAND, egui::Key::Space);
                let tab = input.consume_key(egui::Modifiers::NONE, egui::Key::Tab);
                let mut key = |key| input.consume_key(egui::Modifiers::NONE, key);
                (
                    key(egui::Key::ArrowDown),
                    key(egui::Key::ArrowUp),
                    key(egui::Key::Enter),
                    key(egui::Key::Escape),
                    ctrl_g,
                    tab,
                    ctrl_space,
                )
            })
        };
        if tab {
            self.quick_content_only = !self.quick_content_only;
            self.focus_query = true;
            self.schedule_search(true);
        }
        if down {
            self.navigate(true);
        } else if up {
            self.navigate(false);
        }
        if escape {
            if self.preview.is_some() {
                self.preview = None;
            } else {
                self.request_close(ctx);
            }
        }
        let mut open = false;
        let mut quick_context_action: Option<ResultAction> = None;
        let mut preview_req = ctrl_space;
        let mut quick_switch = false;
        let mut show_main = false;
        let mut trigger_content_rebuild = false;
        let mut open_setup_from_quick = false;
        let mut open_coverage_from_quick = false;
        let mut refresh_inline_content = false;
        let mut changed = false;
        let mut copy_tool: Option<(String, &'static str)> = None;
        let mut jump_content: Option<String> = None;
        let mut launch_app: Option<(String, String)> = None;
        let mut jump_explorer_dir: Option<PathBuf> = None;

        let quick_tool = omnibox_tools::evaluate_quick_tool(&self.query);
        let content_prefix = extract_content_prefix(&self.query).map(str::to_owned);
        let unified_plan = self.current_query_plan();
        let inline_plan = self.current_inline_plan();
        let content_only =
            content_prefix.is_some() || self.quick_content_only || unified_plan.content_only;
        let matched_apps: Vec<(String, String)> =
            if quick_tool.is_none() && !content_only && !self.query.trim().is_empty() {
                match_installed_apps(&self.installed_apps, &self.query, 3)
                    .into_iter()
                    .map(|app| (app.name.clone(), app.launch_target.clone()))
                    .collect()
            } else {
                Vec::new()
            };

        egui::TopBottomPanel::bottom("quick_footer")
            .exact_height(32.0)
            .frame(
                egui::Frame::new()
                    .fill(CANVAS)
                    .inner_margin(egui::Margin::symmetric(16, 6)),
            )
            .show(ctx, |ui| {
                let rect = ui.max_rect();
                ui.painter().line_segment(
                    [
                        egui::pos2(rect.left() - 16.0, rect.top() - 6.0),
                        egui::pos2(rect.right() + 16.0, rect.top() - 6.0),
                    ],
                    Stroke::new(1.0_f32, BORDER),
                );
                ui.horizontal_centered(|ui| {
                    let selected_is_archive = matches!(
                        self.selected,
                        Some(Selection::Content(idx))
                            if self.inline_content.hits.get(idx).is_some_and(|hit| {
                                content::is_archive_member_location(&hit.path, &hit.location)
                            })
                    );
                    let status = if self.searching || self.inline_content.loading {
                        "正在并行检索文件名与文档正文…"
                    } else if selected_is_archive {
                        "双击打开归档包 · 右键或预览提取单文件 · Space 预览 · Tab 仅正文 · Esc 隐藏"
                    } else {
                        "↑↓ 选择 · 双击打开文件/归档包 · 右键或预览提取单文件 · Space 预览 · Tab 仅正文 · Esc 隐藏"
                    };
                    ui.add(
                        egui::Label::new(RichText::new(status).size(11.5).color(MUTED)).truncate(),
                    )
                    .on_hover_text(status);
                });
            });

        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(SURFACE)
                    .stroke(Stroke::new(1.0_f32, BORDER))
                    .corner_radius(0)
                    .inner_margin(egui::Margin::symmetric(16, 12)),
            )
            .show(ctx, |ui| {
                // 极致极简无框顶栏：原版寻枢图标 + 18px 无框输入框 + 仅正文开关 + 主窗口
                let mut input_has_focus = false;
                ui.allocate_ui_with_layout(
                    Vec2::new(ui.available_width(), 40.0),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        render_app_icon(ui, self.app_icon_tex.as_ref(), 22.0);
                        ui.add_space(6.0);
                        let right_controls_w = 132.0;
                        let edit_w = (ui.available_width() - right_controls_w).max(200.0);
                        let edit = ui.add_sized(
                            [edit_w, 34.0],
                            egui::TextEdit::singleline(&mut self.query)
                                .id_salt("quick_query")
                                .font(FontId::proportional(18.0))
                                .frame(false)
                                .hint_text("搜索文件、压缩包与文档正文 · =计算 · rmb金额"),
                        );
                        if self.focus_query {
                            self.focus_query = false;
                            edit.request_focus();
                        }
                        input_has_focus = edit.has_focus();
                        changed = edit.changed();
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.small_button("主窗口").clicked() {
                                show_main = true;
                            }
                            let content_btn =
                                egui::Button::new(RichText::new("仅正文").size(12.0).color(
                                    if self.quick_content_only {
                                        ACCENT
                                    } else {
                                        MUTED
                                    },
                                ))
                                .fill(if self.quick_content_only {
                                    SOFT
                                } else {
                                    Color32::TRANSPARENT
                                })
                                .stroke(Stroke::new(
                                    1.0_f32,
                                    if self.quick_content_only {
                                        ACCENT
                                    } else {
                                        BORDER
                                    },
                                ))
                                .corner_radius(6);
                            if ui
                                .add(content_btn)
                                .on_hover_text("按 Tab 切换仅正文检索模式")
                                .clicked()
                            {
                                self.quick_content_only = !self.quick_content_only;
                                self.focus_query = true;
                                self.schedule_search(true);
                            }
                        });
                    },
                );

                if !input_has_focus
                    && !ime_active
                    && self.selected.is_some()
                    && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Space))
                {
                    preview_req = true;
                }

                ui.add_space(4.0);
                let sep_rect = ui.available_rect_before_wrap();
                ui.painter().line_segment(
                    [
                        egui::pos2(sep_rect.left(), sep_rect.top()),
                        egui::pos2(sep_rect.right(), sep_rect.top()),
                    ],
                    Stroke::new(1.0_f32, BORDER),
                );
                ui.add_space(8.0);

                // 即时计算器 / 大写金额卡片
                if let Some(tool) = &quick_tool {
                    if render_quick_tool_card(ui, tool) {
                        copy_tool = Some((tool.copy_value.clone(), tool.kind));
                    }
                    ui.add_space(6.0);
                }

                // 已装应用快捷启动卡片（最多 3 个）
                if !matched_apps.is_empty() {
                    if let Some(chosen) = render_app_launcher_strip(ui, &matched_apps) {
                        launch_app = Some(chosen);
                    }
                    ui.add_space(6.0);
                }

                if let Some(notice) = &self.notice {
                    ui.label(RichText::new(notice).small().color(ACCENT));
                }

                let file_count = self.visible_file_count();
                let content_count = self.visible_content_count();
                let content_enabled = self.settings.as_ref().is_some_and(|s| s.content_enabled);
                let content_status = self.content_index_status();

                if !self.query.trim().is_empty() && quick_tool.is_none() {
                    if self.render_content_status_banner(ui, &content_status, true) {
                        trigger_content_rebuild = true;
                    }
                    if !matches!(
                        content_status,
                        ContentIndexStatus::Disabled | ContentIndexStatus::Ready
                    ) {
                        ui.add_space(4.0);
                    }
                }

                if let Some(error) = self.search_error.as_ref().or(self.error.as_ref()) {
                    ui.colored_label(ERROR, format!("操作未完成：{error}"));
                }
                if quick_tool.is_some() {
                    // 置顶计算器/金额大写工具接管展示
                } else if self.loading && file_count == 0 && content_count == 0 {
                    empty_state(ui, "正在加载索引", "稍候即可搜索已收录的文件与正文。", true);
                } else if self.index.is_none() && !content_enabled {
                    empty_state(ui, "还没有可用索引", "在主窗口设置范围并扫描文件。", false);
                } else if self.query.trim().is_empty() || (content_prefix.as_deref() == Some("")) {
                    empty_state(
                        ui,
                        if content_only {
                            "输入正文关键词即时检索（含压缩包内文档）"
                        } else {
                            "输入关键词同时检索文件名、压缩包与文档正文"
                        },
                        "例：财政补贴细则 · ext:ofd · =1250*1.13 · rmb 12580.5 · Tab 切换仅正文",
                        false,
                    );
                } else if file_count == 0
                    && content_count == 0
                    && !self.searching
                    && !self.inline_content.is_busy()
                {
                    if let ContentIndexStatus::Failed(err) = &content_status {
                        empty_state(ui, "正文索引查询或建库失败", err, false);
                        ui.vertical_centered(|ui| {
                            if ui.button("重试建库").clicked() {
                                trigger_content_rebuild = true;
                            }
                        });
                    } else {
                        let scope_hint = self.current_scope_hint(&unified_plan);
                        let diagnosis = diagnose_zero_results(
                            &unified_plan,
                            &content_status,
                            self.searching,
                            self.inline_content.is_busy() && unified_plan.should_run_content,
                            self.content_summary.as_ref(),
                            self.watch_status.as_ref(),
                            current_unix_secs(),
                            self.inline_content.scope_state.as_deref(),
                            &self.inline_content.offline_roots,
                            &scope_hint,
                        );
                        let (reb, setup_req, cov_req, jump_kw) =
                            self.render_zero_result_diagnosis(ui, &diagnosis, content_only, None);
                        if reb {
                            trigger_content_rebuild = true;
                        }
                        if setup_req {
                            open_setup_from_quick = true;
                        }
                        if cov_req {
                            open_coverage_from_quick = true;
                        }
                        if let Some(kw) = jump_kw {
                            jump_content = Some(kw);
                        }
                    }
                } else {
                    let mut selected = self.selected;
                    let max_h = if self.open_explorer_paths.is_empty() {
                        ui.available_height().max(140.0)
                    } else {
                        (ui.available_height() - 62.0).max(120.0)
                    };
                    let content_jump_kw = inline_plan
                        .as_ref()
                        .map(|p| p.query.clone())
                        .or_else(|| content_prefix.clone())
                        .unwrap_or_else(|| self.query.trim().to_owned());

                    egui::ScrollArea::vertical()
                        .id_salt("quick_unified_results")
                        .max_height(max_h)
                        .show(ui, |ui| {
                            // 上方分区：文件命中（最多 5 条）
                            if file_count > 0 {
                                if let Some(results) = &self.results {
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            RichText::new("文件命中")
                                                .size(11.5)
                                                .strong()
                                                .color(MUTED),
                                        );
                                        ui.label(
                                            RichText::new(format!("{} 项", results.total))
                                                .size(11.5)
                                                .color(MUTED),
                                        );
                                    });
                                    ui.add_space(4.0);
                                    for (row, hit) in
                                        results.results.iter().take(file_count).enumerate()
                                    {
                                        let is_sel = selected == Some(Selection::File(row));
                                        let (source_badge, is_carrier) =
                                            format_source_badge(&hit.source);
                                        let row_resp = render_quick_file_row(
                                            ui,
                                            hit,
                                            &self.query,
                                            &source_badge,
                                            is_carrier,
                                            is_sel,
                                        );
                                        if row_resp.clicked() {
                                            selected = Some(Selection::File(row));
                                        }
                                        if row_resp.double_clicked() {
                                            selected = Some(Selection::File(row));
                                            open = true;
                                        }
                                        if is_sel && (down || up) {
                                            row_resp.scroll_to_me(None);
                                        }
                                    }
                                    ui.add_space(8.0);
                                }
                            }

                            // 下方分区：正文命中（含压缩包）
                            if content_count > 0
                                || (self.inline_content.loading && inline_plan.is_some())
                            {
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new(if content_only {
                                            "正文命中（仅正文模式 · 含压缩包）"
                                        } else {
                                            "正文命中（含压缩包）"
                                        })
                                        .size(11.5)
                                        .strong()
                                        .color(ACCENT),
                                    );
                                    if self.inline_content.loading {
                                        ui.spinner();
                                    } else if self.inline_content.total > 0 {
                                        ui.label(
                                            RichText::new(format!(
                                                "共 {} 篇",
                                                self.inline_content.total
                                            ))
                                            .size(11.5)
                                            .color(MUTED),
                                        );
                                    }
                                    if self.inline_content.omitted_stale > 0 {
                                        ui.label(
                                            RichText::new(format!(
                                                "· 有 {} 份文档已更新待同步或已移除",
                                                self.inline_content.omitted_stale
                                            ))
                                            .size(11.0)
                                            .color(Color32::from_rgb(164, 96, 0)),
                                        );
                                    }
                                    if self.inline_content.stale_updates_available
                                        && !self.inline_content.is_busy()
                                    {
                                        let btn = egui::Button::new(
                                            RichText::new("索引有更新 · 点击刷新")
                                                .size(11.0)
                                                .color(ACCENT),
                                        )
                                        .fill(SOFT)
                                        .stroke(Stroke::new(1.0_f32, ACCENT))
                                        .corner_radius(5);
                                        if ui.add(btn).clicked() {
                                            refresh_inline_content = true;
                                        }
                                    }
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if ui.small_button("查看全部正文").clicked() {
                                                jump_content = Some(content_jump_kw.clone());
                                            }
                                        },
                                    );
                                });
                                ui.add_space(4.0);
                                for (idx, hit) in self
                                    .inline_content
                                    .hits
                                    .iter()
                                    .take(content_count)
                                    .enumerate()
                                {
                                    let is_sel = selected == Some(Selection::Content(idx));
                                    let row_resp = render_inline_content_row(ui, hit, is_sel);
                                    if row_resp.clicked() {
                                        selected = Some(Selection::Content(idx));
                                    }
                                    if row_resp.double_clicked() {
                                        selected = Some(Selection::Content(idx));
                                        open = true;
                                    }
                                    row_resp.context_menu(|ui| {
                                        if let Some(next) = content_hit_context_actions(ui, hit) {
                                            selected = Some(Selection::Content(idx));
                                            quick_context_action = Some(next);
                                            ui.close();
                                        }
                                    });
                                    if is_sel && (down || up) {
                                        row_resp.scroll_to_me(None);
                                    }
                                    ui.add_space(3.0);
                                }
                            }
                        });
                    self.selected = selected;
                }

                // 当前打开的资源管理器目录快捷列表（紧凑一行）
                if !self.open_explorer_paths.is_empty() {
                    ui.add_space(4.0);
                    ui.separator();
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("跳转对话框").size(11.5).strong().color(MUTED));
                        egui::ScrollArea::horizontal()
                            .id_salt("quick_explorer_dirs")
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    for path in self.open_explorer_paths.iter().take(6) {
                                        let label = path
                                            .file_name()
                                            .and_then(|n| n.to_str())
                                            .filter(|s| !s.is_empty())
                                            .map(|s| shorten(s, 14))
                                            .unwrap_or_else(|| path.display().to_string());
                                        if ui
                                            .small_button(label)
                                            .on_hover_text(format!(
                                                "点击跳转文件对话框至：{}",
                                                path.display()
                                            ))
                                            .clicked()
                                        {
                                            jump_explorer_dir = Some(path.clone());
                                        }
                                    }
                                });
                            });
                    });
                }
            });

        self.preview_dialog(ctx);
        self.content.render_archive_export(ctx);

        if refresh_inline_content {
            self.capture_selection_path();
            self.inline_content.refresh_now();
        }
        if let Some(act) = quick_context_action {
            self.result_action(ctx, act);
        }

        if changed {
            self.query_edited();
            self.schedule_search(false);
        } else if ctrl_g {
            self.ensure_default_selection();
            if self.selected.is_some() {
                quick_switch = true;
            } else if let Some(first_dir) = self.open_explorer_paths.first().cloned() {
                jump_explorer_dir = Some(first_dir);
            }
        } else if enter && !self.query.trim().is_empty() {
            if let Some(tool) = &quick_tool {
                copy_tool = Some((tool.copy_value.clone(), tool.kind));
            } else {
                self.ensure_default_selection();
                if self.selected.is_some() {
                    open = true;
                } else if let Some(keyword) = &content_prefix {
                    jump_content = Some(keyword.clone());
                } else if !self.searching && !self.inline_content.loading {
                    self.schedule_search(true);
                }
            }
        }

        if trigger_content_rebuild {
            self.trigger_content_rebuild(ctx);
        } else if open_setup_from_quick {
            self.switch_view(ctx, View::Main, Some(self.query.clone()));
            self.setup(ctx);
        } else if open_coverage_from_quick {
            self.switch_view(ctx, View::Main, Some(self.query.clone()));
            self.show_coverage_modal = true;
        } else if let Some((value, kind)) = copy_tool {
            ctx.copy_text(value.clone());
            self.notice = Some(format!("已复制{kind}：{value}"));
            self.error = None;
        } else if let Some(keyword) = jump_content {
            self.jump_to_content_tab(ctx, keyword);
        } else if let Some((name, target)) = launch_app {
            self.launch_installed_app(ctx, &name, &target);
        } else if let Some(dir) = jump_explorer_dir {
            self.quick_switch_directory(ctx, &dir);
        } else if show_main {
            self.switch_view(ctx, View::Main, Some(self.query.clone()));
        } else if quick_switch {
            self.result_action(ctx, ResultAction::QuickSwitch);
        } else if preview_req {
            if let Some((path, entry)) = self.selected_preview_target() {
                if self
                    .preview
                    .as_ref()
                    .is_some_and(|p| p.matches_target(&path, entry.as_deref()))
                {
                    self.preview = None;
                } else {
                    self.result_action(ctx, ResultAction::Preview);
                }
            }
        } else if open && !changed {
            self.open_selected(ctx);
        }
    }

    fn main_panel(&mut self, ctx: &egui::Context) {
        let mut copy_tool: Option<(String, &'static str)> = None;
        let mut jump_content: Option<String> = None;
        let mut launch_app: Option<(String, String)> = None;
        let mut trigger_content_rebuild = false;
        let mut open_setup = false;
        let mut open_coverage = false;
        let mut confirm_identity_root: Option<WatchIdentityChangedRoot> = None;

        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(SURFACE)
                    .inner_margin(egui::Margin::symmetric(14, 10)),
            )
            .show(ctx, |ui| {
                let mut changed = false;
                let mut immediate = false;
                let quick_tool = omnibox_tools::evaluate_quick_tool(&self.query);
                let content_prefix = extract_content_prefix(&self.query).map(str::to_owned);
                let unified_plan = self.current_query_plan();
                let inline_plan = self.current_inline_plan();
                let content_only = content_prefix.is_some();
                let matched_apps: Vec<(String, String)> =
                    if quick_tool.is_none() && !content_only && !self.query.trim().is_empty() {
                        match_installed_apps(&self.installed_apps, &self.query, 3)
                            .into_iter()
                            .map(|app| (app.name.clone(), app.launch_target.clone()))
                            .collect()
                    } else {
                        Vec::new()
                    };

                // 顶部极简 42px 搜索框（聚焦翡翠绿 1.5px 边框、动态测宽防压盖，窄屏将统计移至下方单行提示）
                let query_id = ui.make_persistent_id("main_query");
                let is_focused = ui.ctx().memory(|m| m.has_focus(query_id));
                let frame_stroke = if is_focused {
                    Stroke::new(1.5_f32, ACCENT)
                } else {
                    Stroke::new(1.0_f32, BORDER)
                };
                let pending_dir_catalog = matches!(
                    unified_plan.path_constraint,
                    query_plan::PathConstraint::PendingIndex { .. }
                ) || self.name_dirs_building_generation.is_some();
                let stats_text = if pending_dir_catalog && !content_only {
                    "目录索引准备中…".to_owned()
                } else {
                    format_channel_stats(
                        self.searching,
                        self.inline_content.is_busy() && unified_plan.should_run_content,
                        unified_plan.should_run_content,
                        self.inline_content.has_completed(),
                        self.dupe_report.as_deref(),
                        self.results.as_ref(),
                        self.inline_content.total,
                        self.inline_content.elapsed_ms,
                        content_only,
                    )
                };
                let mut show_stats_below = false;
                egui::Frame::new()
                    .fill(if is_focused { SURFACE } else { CANVAS })
                    .stroke(frame_stroke)
                    .corner_radius(10)
                    .inner_margin(egui::Margin::symmetric(12, 8))
                    .show(ui, |ui| {
                        let box_w = ui.available_width();
                        let stats_w = if stats_text.is_empty() {
                            0.0
                        } else {
                            ui.painter()
                                .layout_no_wrap(
                                    stats_text.clone(),
                                    FontId::proportional(12.0),
                                    MUTED,
                                )
                                .size()
                                .x
                        };
                        let (edit_w, show_inline_stats) =
                            compute_search_box_layout(box_w, !self.query.is_empty(), stats_w);
                        show_stats_below = !stats_text.is_empty() && !show_inline_stats;
                        ui.allocate_ui_with_layout(
                            Vec2::new(box_w, 28.0),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                magnifier(ui, 17.0, if is_focused { ACCENT } else { MUTED });
                                ui.add_space(4.0);
                                let edit = ui.add_sized(
                                    [edit_w, 26.0],
                                    egui::TextEdit::singleline(&mut self.query)
                                        .id(query_id)
                                        .font(FontId::proportional(16.5))
                                        .hint_text("搜索文件名、压缩包或文档正文")
                                        .frame(false),
                                );
                                changed = edit.changed();
                                if self.focus_query {
                                    self.focus_query = false;
                                    edit.request_focus();
                                }
                                if edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter))
                                {
                                    if let Some(tool) = &quick_tool {
                                        copy_tool = Some((tool.copy_value.clone(), tool.kind));
                                    } else if let Some(keyword) = &content_prefix {
                                        if self.inline_content.hits.is_empty() {
                                            jump_content = Some(keyword.clone());
                                        } else {
                                            immediate = true;
                                        }
                                    } else {
                                        immediate = true;
                                    }
                                    edit.request_focus();
                                }
                                if ui.input(|i| i.modifiers.command && i.key_pressed(egui::Key::K)) {
                                    edit.request_focus();
                                }

                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if !self.query.is_empty()
                                            && ui
                                                .add(
                                                    egui::Button::new(
                                                        RichText::new("×").size(14.0).color(MUTED),
                                                    )
                                                    .fill(Color32::TRANSPARENT)
                                                    .stroke(Stroke::NONE)
                                                    .min_size(Vec2::new(22.0, 22.0)),
                                                )
                                                .on_hover_text("清空查询")
                                                .clicked()
                                        {
                                            self.query.clear();
                                            changed = true;
                                            edit.request_focus();
                                        }
                                        if show_inline_stats {
                                            ui.label(
                                                RichText::new(&stats_text).size(12.0).color(MUTED),
                                            );
                                        }
                                    },
                                );
                            },
                        );
                    });
                if show_stats_below {
                    ui.add_space(2.0);
                    ui.add(
                        egui::Label::new(RichText::new(&stats_text).size(11.5).color(MUTED))
                            .truncate(),
                    )
                    .on_hover_text(&stats_text);
                }

                if changed {
                    self.query_edited();
                }
                if immediate && !self.query.trim().is_empty() {
                    self.activity_job(ctx, Some(activity::Edit::Remember(self.query.clone())));
                }
                if changed || immediate {
                    self.schedule_search(immediate);
                }

                // 高频筛选固定在一行，较窄窗口按控件换行，不挤压结果区。
                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    ui.spacing_mut().button_padding.x = 5.0;
                    ui.spacing_mut().interact_size.y = 30.0;
                    let before = (
                        self.workspace,
                        self.filter,
                        self.sort,
                        self.match_scope,
                        self.container_scope,
                    );
                    egui::ComboBox::from_id_salt("workspace_filter")
                        .width(96.0).selected_text(self.workspace.label())
                        .show_ui(ui, |ui| {
                            for preset in WorkspacePreset::ALL {
                                ui.selectable_value(&mut self.workspace, preset, preset.label()).on_hover_text(preset.hint_syntax());
                            }
                        });
                    egui::ComboBox::from_id_salt("object_filter").width(88.0)
                        .selected_text(self.filter.label()).show_ui(ui,|ui| {
                            for filter in [Filter::All, Filter::Files, Filter::Folders] {
                                ui.selectable_value(&mut self.filter,filter,filter.label());
                            }
                        });
                    let sort_label = |s: ColumnSort| format!("{}{}", match s.column {
                        SortColumn::Name=>"名称", SortColumn::Size=>"大小", SortColumn::Modified=>"修改时间", SortColumn::Path=>"路径"
                    }, if s.descending {"↓"} else {"↑"});
                    egui::ComboBox::from_id_salt("file_order").width(102.0)
                        .selected_text(self.sort.map_or_else(||"相关度".to_owned(),sort_label))
                        .show_ui(ui,|ui| {
                            ui.selectable_value(&mut self.sort,None,"相关度");
                            for column in [SortColumn::Name, SortColumn::Size, SortColumn::Modified, SortColumn::Path] {
                                for descending in [false,true] {
                                    let sort = ColumnSort {column,descending};
                                    ui.selectable_value(&mut self.sort,Some(sort),sort_label(sort));
                                }
                            }
                        }).response.on_hover_text("文件排序，正文按相关度排列");
                    if self.settings.as_ref().is_some_and(|s|s.content_enabled) && self.filter!=Filter::Folders {
                        egui::ComboBox::from_id_salt("match_scope").width(82.0)
                            .selected_text(if self.match_scope==MatchScope::Document {"同文档"} else {"同段落"})
                            .show_ui(ui,|ui| {
                                ui.selectable_value(&mut self.match_scope,MatchScope::Document,"同文档");
                                ui.selectable_value(&mut self.match_scope,MatchScope::Segment,"同段落");
                            }).response.on_hover_text("多个正文关键词须在同一篇或同一段内出现");
                        for scope in [
                            ContainerScope::All,
                            ContainerScope::FilesOnly,
                            ContainerScope::ArchivesOnly,
                        ] {
                            ui.selectable_value(
                                &mut self.container_scope,
                                scope,
                                content::container_scope_label(scope),
                            )
                            .on_hover_text("按正文来源位置二次筛选：全部 / 仅普通文件夹内 / 仅压缩包内");
                        }
                    }
                    if before
                        != (
                            self.workspace,
                            self.filter,
                            self.sort,
                            self.match_scope,
                            self.container_scope,
                        )
                    {
                        self.name_only=false;
                        self.schedule_search(true);
                    }
                    ui.separator();
                    ui.toggle_value(&mut self.compact_results,"紧凑").on_hover_text("切换单行列表与完整路径列表");
                    if ctx.content_rect().width() >= LIVE_PREVIEW_MIN_WIDTH {
                        ui.toggle_value(&mut self.show_live_preview,"预览栏");
                    } else if ui.add_enabled(self.selected.is_some(),egui::Button::new("预览")).clicked() {
                        self.result_action(ctx,ResultAction::Preview);
                    }
                });

                // 置顶离线计算器 / 大写金额 / 已装应用
                if let Some(tool) = &quick_tool {
                    ui.add_space(8.0);
                    if render_quick_tool_card(ui, tool) {
                        copy_tool = Some((tool.copy_value.clone(), tool.kind));
                    }
                }
                if !matched_apps.is_empty() {
                    ui.add_space(8.0);
                    if let Some(chosen) = render_app_launcher_strip(ui, &matched_apps) {
                        launch_app = Some(chosen);
                    }
                }

                if self.show_help {
                    ui.add_space(8.0);
                    egui::Frame::new()
                        .fill(CANVAS)
                        .stroke(Stroke::new(1.0_f32, BORDER))
                        .corner_radius(8)
                        .inner_margin(10)
                        .show(ui, |ui| {
                            ui.label(
                                RichText::new(
                                    "例：财政补贴细则　ext:ofd;pdf　path:项目　size:>1mb　dupe:size　=1250*1.13　rmb 12580.5　c:乡村振兴",
                                )
                                .size(12.0)
                                .color(INK),
                            );
                            ui.label(
                                RichText::new(
                                    "开启正文索引后，直接输入正文词即可并行命中文档与压缩包；选中项在右侧实时预览，按 Space 放大预览，Ctrl+G 跳转对话框。",
                                )
                                .size(11.5)
                                .color(MUTED),
                            );
                        });
                }
                if !self.cjk_font {
                    ui.colored_label(ERROR, "缺少中文字体。请修复安装，或通过 --font 指定本地字体。");
                }
                if let Some(error) = self.search_error.clone() {
                    ui.add_space(6.0);
                    ui.colored_label(ERROR, format!("搜索未完成：{error}"));
                }
                if let Some(error) = self.error.clone() {
                    ui.add_space(6.0);
                    egui::Frame::new()
                        .fill(Color32::from_rgb(255, 244, 243))
                        .corner_radius(8)
                        .inner_margin(10)
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.colored_label(ERROR, "操作未完成");
                                if ui.small_button("收起").clicked() {
                                    self.error = None;
                                }
                            });
                            egui::ScrollArea::vertical()
                                .id_salt("operation_error")
                                .max_height(80.0)
                                .show(ui, |ui| {
                                    ui.label(RichText::new(error).size(12.0).color(ERROR));
                                });
                        });
                }
                if let Some(notice) = &self.notice {
                    ui.add_space(6.0);
                    ui.label(RichText::new(notice).size(12.0).color(ACCENT));
                }
                if let WatchStatusView::Fresh(ws) =
                    evaluate_watch_status(self.watch_status.as_ref(), current_unix_secs())
                {
                    if !ws.identity_changed_roots.is_empty() {
                        ui.add_space(6.0);
                        egui::Frame::new()
                            .fill(Color32::from_rgb(255, 248, 235))
                            .stroke(Stroke::new(1.0_f32, Color32::from_rgb(232, 185, 110)))
                            .corner_radius(7)
                            .inner_margin(egui::Margin::symmetric(10, 7))
                            .show(ui, |ui| {
                                for changed in &ws.identity_changed_roots {
                                    ui.horizontal_wrapped(|ui| {
                                        ui.label(
                                            RichText::new(format!(
                                                "检测到收录目录/介质身份已变更：{}（{}）",
                                                changed.path,
                                                if changed.reason.trim().is_empty() {
                                                    "卷序列号或根目录标识发生变化"
                                                } else {
                                                    changed.reason.as_str()
                                                }
                                            ))
                                            .size(12.0)
                                            .strong()
                                            .color(Color32::from_rgb(154, 80, 0)),
                                        );
                                        if ui
                                            .add_enabled(
                                                !self.saving,
                                                primary("确认收录此新目录/介质"),
                                            )
                                            .clicked()
                                        {
                                            confirm_identity_root = Some(changed.clone());
                                        }
                                    });
                                }
                            });
                    }
                }
                self.scan_panel(ui);
                let content_status = self.content_index_status();
                if !matches!(content_status,ContentIndexStatus::ReadyWithSkipped{..}) && (matches!(content_status, ContentIndexStatus::RecoveringMeta)
                    || (!self.query.trim().is_empty()
                        && quick_tool.is_none()
                        && self.dupe_report.is_none()
                        && self.workspace != WorkspacePreset::Duplicates))
                {
                    if !matches!(
                        content_status,
                        ContentIndexStatus::Disabled | ContentIndexStatus::Ready
                    ) {
                        ui.add_space(6.0);
                    }
                    if self.render_content_status_banner(ui, &content_status, false) {
                        trigger_content_rebuild = true;
                    }
                }
                ui.add_space(8.0);
                ui.separator();

                let content_hits_count = self.visible_content_count();
                let has_content_hits = content_hits_count > 0;
                let file_hits_empty = self
                    .results
                    .as_ref()
                    .is_some_and(|r| r.results.is_empty());

                if quick_tool.is_some() {
                    // 离线计算器 / 大写金额已接管展示
                } else if has_content_hits && !content_only && self.results.is_none() {
                    // 文件名索引和正文独立发布。即使名称快照缺失、查询报错或仍在加载，
                    // 已返回的正文也必须在中央区可选，不能仅在右栏显示第一条。
                    if self.loading || self.searching || self.search_due.is_some() {
                        ui.small("正在查找文件名，先显示正文结果");
                    } else if self.index.is_none() && self.settings.as_ref().is_some_and(|s| !s.roots.is_empty()) {
                        ui.small("文件名索引暂不可用，以下为正文和压缩包结果");
                    }
                    if let Some(kw) = self.result_list(ui, ctx, inline_plan.as_ref()) {
                        jump_content = Some(kw);
                    }
                } else if self.loading {
                    empty_state(ui, "正在加载索引", "索引加载在后台进行。", true);
                } else if self.index.is_none() && !has_content_hits && !self.inline_content.loading {
                    let configured = self.settings.as_ref().is_some_and(|s| !s.roots.is_empty());
                    empty_state(
                        ui,
                        if configured {
                            "准备建立你的搜索索引"
                        } else {
                            "先选择你想搜索的目录"
                        },
                        if configured {
                            "首批收录提交后即可搜索，后续范围会继续扫描。"
                        } else {
                            "明确选择本地范围，文件信息与正文索引完全保存在本机。"
                        },
                        self.scan_cancel.is_some(),
                    );
                    ui.vertical_centered(|ui| {
                        if ui
                            .add_enabled(
                                self.settings.is_some() && self.scan_cancel.is_none(),
                                primary(if configured {
                                    "开始扫描"
                                } else {
                                    "设置搜索范围"
                                }),
                            )
                            .clicked()
                        {
                            if configured {
                                self.scan(ctx)
                            } else {
                                self.setup(ctx)
                            }
                        }
                    });
                } else if let Some(report) = self.dupe_report.clone() {
                    self.render_dupe_report(ui, ctx, &report);
                } else if content_only {
                    // `c:` 显式正文模式：主窗口直接内联呈现正文与压缩包命中，并支持展开工作台
                    if let Some(kw) = &content_prefix {
                        if kw.is_empty() {
                            empty_state(
                                ui,
                                "正文直达模式",
                                "请输入正文关键词（如 c:财政补贴细则），实时呈现正文与压缩包命中。",
                                false,
                            );
                        } else if has_content_hits || self.inline_content.is_busy() {
                            if let Some(open_tab_kw) = self.render_main_inline_content_only(ui, ctx, kw) {
                                jump_content = Some(open_tab_kw);
                            }
                        } else if let ContentIndexStatus::Failed(err) = &content_status {
                            empty_state(ui, "正文索引异常", err, false);
                            ui.vertical_centered(|ui| {
                                if ui.button("重试建库").clicked() {
                                    trigger_content_rebuild = true;
                                }
                            });
                        } else {
                            let scope_hint = self.current_scope_hint(&unified_plan);
                            let diagnosis = diagnose_zero_results(
                                &unified_plan,
                                &content_status,
                                false,
                                self.inline_content.is_busy() && unified_plan.should_run_content,
                                self.content_summary.as_ref(),
                                self.watch_status.as_ref(),
                                current_unix_secs(),
                                self.inline_content.scope_state.as_deref(),
                                &self.inline_content.offline_roots,
                                &scope_hint,
                            );
                            let (reb, setup_req, cov_req, jump_kw) =
                                self.render_zero_result_diagnosis(ui, &diagnosis, true, Some(kw));
                            if reb {
                                trigger_content_rebuild = true;
                            }
                            if setup_req {
                                open_setup = true;
                            }
                            if cov_req {
                                open_coverage = true;
                            }
                            if let Some(jk) = jump_kw {
                                jump_content = Some(jk);
                            }
                        }
                    }
                } else if self.results.is_some()
                    && (!file_hits_empty
                        || self.offset > 0
                        || has_content_hits
                        || (self.inline_content.is_busy() && unified_plan.should_run_content))
                {
                    if let Some(open_tab_kw) = self.result_list(ui, ctx, inline_plan.as_ref()) {
                        jump_content = Some(open_tab_kw);
                    }
                } else if let Some(result) = &self.results {
                    let complete = result.complete;
                    let coverage_complete = result.coverage_complete;
                    if !coverage_complete {
                        empty_state(ui, "已收录的文件名中暂无匹配", "部分目录尚未收录或暂不可访问，结果可能不全。", false);
                    } else if !complete {
                        empty_state(
                            ui,
                            "查询尚未完成",
                            "已到达本次查询时间预算，尚未找到匹配项。可继续查询或缩小条件。",
                            false,
                        );
                    } else if self.query.trim().is_empty() && unified_plan.scope_block_reason().is_none() {
                        empty_state(
                            ui,
                            "当前索引暂无文件记录",
                            "请点击左侧「重新扫描范围」或在设置中核对收录目录。",
                            false,
                        );
                    } else if let ContentIndexStatus::Failed(err) = &content_status {
                        empty_state(ui, "文件名未命中 · 正文索引异常", err, false);
                        ui.vertical_centered(|ui| {
                            if ui.button("重试建库").clicked() {
                                trigger_content_rebuild = true;
                            }
                        });
                    } else {
                        let scope_hint = self.current_scope_hint(&unified_plan);
                        let diagnosis = diagnose_zero_results(
                            &unified_plan,
                            &content_status,
                            self.searching,
                            self.inline_content.is_busy() && unified_plan.should_run_content,
                            self.content_summary.as_ref(),
                            self.watch_status.as_ref(),
                            current_unix_secs(),
                            self.inline_content.scope_state.as_deref(),
                            &self.inline_content.offline_roots,
                            &scope_hint,
                        );
                        let (reb, setup_req, cov_req, jump_kw) =
                            self.render_zero_result_diagnosis(ui, &diagnosis, false, None);
                        if reb {
                            trigger_content_rebuild = true;
                        }
                        if setup_req {
                            open_setup = true;
                        }
                        if cov_req {
                            open_coverage = true;
                        }
                        if let Some(jk) = jump_kw {
                            jump_content = Some(jk);
                        }
                    }
                    ui.vertical_centered(|ui| {
                        if !complete && coverage_complete
                            && self.budget_ms < 60_000
                            && ui.button("继续完整查询").clicked()
                        {
                            self.budget_ms = (self.budget_ms * 4).min(60_000);
                            self.run_search(ctx);
                        }
                        if self.offset > 0 && ui.button("返回第一页").clicked() {
                            self.offset = 0;
                            self.file_page_input = 1;
                            self.preserve_selection_path = None;
                            self.preserve_existing_on_search = false;
                            self.run_search(ctx);
                        }
                    });
                } else if self.searching || self.inline_content.is_busy() {
                    empty_state(ui, "正在搜索", "输入新关键词可立即取消旧查询。", true);
                } else if let query_plan::PathConstraint::PendingIndex { reason } =
                    &unified_plan.path_constraint
                {
                    empty_state(ui, "正在准备目录索引…", reason, true);
                } else if !self.query.trim().is_empty() && self.search_due.is_none() {
                    empty_state(ui, "暂时没有可显示的结果", "请检查上方提示或重新查询。", false);
                    ui.vertical_centered(|ui| {
                        if ui.button("重新查询").clicked() {
                            self.schedule_search(true);
                        }
                    });
                }
            });

        if trigger_content_rebuild {
            self.trigger_content_rebuild(ctx);
        }
        if let Some(changed_root) = confirm_identity_root {
            self.confirm_identity_changed_root(ctx, &changed_root);
        }
        if open_setup {
            self.setup(ctx);
        }
        if open_coverage {
            self.show_coverage_modal = true;
        }
        if let Some((value, kind)) = copy_tool {
            ctx.copy_text(value.clone());
            self.notice = Some(format!("已复制{kind}：{value}"));
            self.error = None;
        }
        if let Some(keyword) = jump_content {
            self.jump_to_content_tab(ctx, keyword);
        }
        if let Some((name, target)) = launch_app {
            self.launch_installed_app(ctx, &name, &target);
        }
    }

    fn render_dupe_report(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, report: &DupeReport) {
        ui.add_space(8.0);
        let strategy_label = match report.strategy {
            DupeStrategy::Name => "按文件名候选分组 (dupe:name · 未校验内容)",
            DupeStrategy::Size => "按文件大小候选分组 (dupe:size · 未校验内容)",
            DupeStrategy::SizeAndSha256 => "按内容 SHA-256 精确查重 (dupe:size;sha256)",
        };
        let is_verified_sha256 = report.strategy == DupeStrategy::SizeAndSha256;
        let mut switch_query: Option<&'static str> = None;
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new(strategy_label).strong().color(INK));
            ui.separator();
            ui.label(
                RichText::new(dupe_summary_label(
                    report.strategy,
                    report.groups.len(),
                    report.total_duplicate_files,
                    report.total_reclaimable_bytes,
                ))
                .small()
                .strong()
                .color(if is_verified_sha256 {
                    ACCENT
                } else {
                    Color32::from_rgb(164, 96, 0)
                }),
            );
            if report.skipped_unreadable > 0 {
                ui.label(
                    RichText::new(format!(
                        "跳过不可读/离线/云占位 {} 项",
                        report.skipped_unreadable
                    ))
                    .small()
                    .color(MUTED),
                );
            }
        });
        if !is_verified_sha256 {
            ui.add_space(4.0);
            egui::Frame::new()
                .fill(Color32::from_rgb(255, 249, 236))
                .stroke(Stroke::new(1.0_f32, Color32::from_rgb(232, 200, 134)))
                .corner_radius(7)
                .inner_margin(egui::Margin::symmetric(10, 6))
                .show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new(
                                "提示：当前仅按大小/名称快速聚合候选，同大小文件的实际内容可能完全不同，请先校验 SHA-256 再清理。",
                            )
                            .size(12.0)
                            .color(Color32::from_rgb(154, 92, 0)),
                        );
                        if ui
                            .add(primary("执行 SHA-256 内容确认"))
                            .on_hover_text("计算候选文件内容的 SHA-256 摘要，确认真正字节一致的物理重复副本")
                            .clicked()
                        {
                            switch_query = Some("dupe:size;sha256");
                        }
                    });
                });
        }
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("切换查重策略：").small().color(MUTED));
            if ui.small_button("按大小候选 (dupe:size)").clicked() {
                switch_query = Some("dupe:size");
            }
            if ui.small_button("按文件名候选 (dupe:name)").clicked() {
                switch_query = Some("dupe:name");
            }
            if ui
                .small_button("按内容 SHA-256 确认 (dupe:size;sha256)")
                .clicked()
            {
                switch_query = Some("dupe:size;sha256");
            }
        });
        ui.add_space(6.0);
        if report.groups.is_empty() {
            empty_state(
                ui,
                "未发现重复文件",
                "当前查询范围内的文件在所选查重策略下均唯一。",
                false,
            );
        } else {
            let mut copy_path: Option<String> = None;
            let mut open_local: Option<PathBuf> = None;
            egui::ScrollArea::vertical()
                .id_salt("dupe_groups_scroll")
                .show(ui, |ui| {
                    for (idx, group) in report.groups.iter().take(120).enumerate() {
                        egui::Frame::new()
                            .fill(BACKGROUND)
                            .stroke(Stroke::new(1.0_f32, BORDER))
                            .corner_radius(8)
                            .inner_margin(10)
                            .show(ui, |ui| {
                                ui.horizontal_wrapped(|ui| {
                                    ui.strong(format!(
                                        "第 {} 组 · {} 个{} · 单文件 {}",
                                        idx + 1,
                                        group.files.len(),
                                        if is_verified_sha256 {
                                            "已确认重复文件"
                                        } else {
                                            "候选文件"
                                        },
                                        size_label(group.size)
                                    ));
                                    ui.label(
                                        RichText::new(dupe_group_size_label(
                                            report.strategy,
                                            group.reclaimable_bytes,
                                        ))
                                        .small()
                                        .color(
                                            if is_verified_sha256 {
                                                ACCENT
                                            } else {
                                                Color32::from_rgb(164, 96, 0)
                                            },
                                        ),
                                    );
                                });
                                ui.add_space(4.0);
                                for file in &group.files {
                                    let (source_label, is_carrier) =
                                        format_source_badge(&file.source);
                                    ui.horizontal_wrapped(|ui| {
                                        ui.label(RichText::new(&file.path).small().color(INK));
                                        if is_carrier || file.source != "local" {
                                            ui.label(
                                                RichText::new(source_label).small().color(ACCENT),
                                            );
                                        }
                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| {
                                                if ui.small_button("复制路径").clicked() {
                                                    copy_path = Some(file.path.clone());
                                                }
                                                if file.source == "local"
                                                    && ui.small_button("所在文件夹").clicked()
                                                {
                                                    if let Some(parent) =
                                                        Path::new(&file.path).parent()
                                                    {
                                                        open_local = Some(parent.to_path_buf());
                                                    }
                                                }
                                            },
                                        );
                                    });
                                }
                            });
                        ui.add_space(6.0);
                    }
                });
            if let Some(path) = copy_path {
                ctx.copy_text(path);
                self.notice = Some("已复制文件路径".into());
            }
            if let Some(dir) = open_local {
                if let Err(err) = xs_platform::validate_local_path(&dir, false)
                    .map_err(anyhow::Error::from)
                    .and_then(|_| open_path(&dir))
                {
                    self.error = Some(format!("打开所在文件夹失败：{err:#}"));
                }
            }
        }
        if let Some(q) = switch_query {
            self.workspace = WorkspacePreset::Duplicates;
            self.query = q.to_owned();
            self.query_edited();
            self.schedule_search(true);
        }
    }
    fn scan_panel(&mut self, ui: &mut egui::Ui) {
        if let Some(cancel) = self.scan_cancel.clone() {
            ui.add_space(12.0);
            egui::Frame::new()
                .fill(SOFT)
                .corner_radius(8)
                .inner_margin(12)
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        let elapsed = self.scan_started.map_or(0.0, |t| t.elapsed().as_secs_f32());
                        ui.label(
                            RichText::new(if cancel.load(Ordering::Relaxed) {
                                "正在取消扫描…".to_owned()
                            } else {
                                format!("扫描中 · {elapsed:.1} 秒")
                            })
                            .color(ACCENT)
                            .strong(),
                        );
                        if let Some(progress) = &self.scan_progress {
                            ui.label(
                                RichText::new(format!(
                                    "已访问 {} · 已收录 {} · 错误 {}",
                                    progress.visited, progress.indexed, progress.errors
                                ))
                                .size(12.0),
                            );
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui
                                .add_enabled(
                                    !cancel.load(Ordering::Relaxed),
                                    egui::Button::new("取消"),
                                )
                                .clicked()
                            {
                                cancel.store(true, Ordering::Relaxed);
                                self.emit_desktop(&RendererMessage::CancelScan);
                            }
                        });
                    });
                    if let Some(path) = self
                        .scan_progress
                        .as_ref()
                        .and_then(|p| p.current_path.as_ref())
                    {
                        ui.label(RichText::new(shorten(path, 110)).size(12.0).color(MUTED))
                            .on_hover_text(path);
                    }
                });
        }
    }
    fn render_main_inline_content_only(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        keyword: &str,
    ) -> Option<String> {
        let mut jump_tab = None;
        let mut action = None;
        let mut refresh_inline = false;
        let content_count = self.visible_content_count();
        ui.add_space(6.0);
        let narrow_header = ui.available_width() < 520.0;
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(if narrow_header {
                    "正文命中"
                } else {
                    "正文与压缩包命中（直达模式）"
                })
                .size(12.5)
                .strong()
                .color(ACCENT),
            );
            if self.inline_content.loading {
                ui.label(RichText::new("查询中…").size(12.0).color(MUTED));
            } else {
                ui.label(
                    RichText::new(format!("共 {} 篇", self.inline_content.total))
                        .size(12.0)
                        .color(MUTED),
                );
            }
            if self.inline_content.omitted_stale > 0 {
                ui.label(
                    RichText::new(format!(
                        "· 有 {} 份文档已更新待同步或已移除",
                        self.inline_content.omitted_stale
                    ))
                    .size(11.0)
                    .color(Color32::from_rgb(164, 96, 0)),
                )
                .on_hover_text("已隐藏磁盘修订变化或已移除的旧索引条目，后台同步完成后点击刷新即可查看最新结果");
            }
            if self.inline_content.stale_updates_available && !self.inline_content.is_busy() {
                let btn = egui::Button::new(
                    RichText::new("索引有更新 · 点击刷新")
                        .size(11.0)
                        .color(ACCENT),
                )
                .fill(SOFT)
                .stroke(Stroke::new(1.0_f32, ACCENT))
                .corner_radius(5);
                if ui
                    .add(btn)
                    .on_hover_text("后台有新索引代次发布；宽查询与补扫期间暂停自动全扫，点击即可立即刷新")
                    .clicked()
                {
                    refresh_inline = true;
                }
            }
            let total_shown = self.inline_content.total.max(content_count);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let btn_label = if narrow_header {
                    format!("展开全部 ({total_shown})")
                } else {
                    format!("在正文工作台展开全部 {total_shown} 篇")
                };
                if ui
                    .small_button(btn_label)
                    .on_hover_text(format!("在正文工作台展开全部 {total_shown} 篇"))
                    .clicked()
                {
                    jump_tab = Some(keyword.to_owned());
                }
            });
        });
        if refresh_inline {
            self.capture_selection_path();
            self.inline_content.refresh_now();
        }
        ui.add_space(6.0);
        let mut selected = self.selected;
        egui::ScrollArea::vertical()
            .id_salt("main_content_only_results")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for (idx, hit) in self
                    .inline_content
                    .hits
                    .iter()
                    .take(content_count)
                    .enumerate()
                {
                    let is_sel = selected == Some(Selection::Content(idx));
                    let resp = render_inline_content_row(ui, hit, is_sel);
                    if resp.clicked() {
                        selected = Some(Selection::Content(idx));
                    }
                    if resp.double_clicked() {
                        selected = Some(Selection::Content(idx));
                        action = Some(ResultAction::Open);
                    }
                    resp.context_menu(|ui| {
                        if let Some(next) = content_hit_context_actions(ui, hit) {
                            selected = Some(Selection::Content(idx));
                            action = Some(next);
                            ui.close();
                        }
                    });
                    ui.add_space(4.0);
                }
            });
        if selected != self.selected {
            self.selected = selected;
            self.live_preview_loc_idx = 0;
        }
        self.handle_main_list_keys(ui, ctx, &mut action);
        if let Some(action) = action {
            self.result_action(ctx, action);
        }
        jump_tab
    }

    fn handle_main_list_keys(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        action: &mut Option<ResultAction>,
    ) {
        if self.wizard.is_none()
            && self.selected.is_some()
            && ui
                .ctx()
                .input(|i| i.modifiers.command && i.key_pressed(egui::Key::G))
        {
            self.result_action(ctx, ResultAction::QuickSwitch);
        }
        if self.wizard.is_none() && !ui.ctx().wants_keyboard_input() {
            let (f3_next, f3_prev) = ui.input_mut(|i| {
                let prev = i.consume_key(egui::Modifiers::SHIFT, egui::Key::F3);
                let next = !prev && i.consume_key(egui::Modifiers::NONE, egui::Key::F3);
                (next, prev)
            });
            if f3_next || f3_prev {
                self.step_content_hit_location(f3_next);
            }
            if ui.input(|i| i.key_pressed(egui::Key::ArrowDown)) {
                self.navigate(true);
            }
            if ui.input(|i| i.key_pressed(egui::Key::ArrowUp)) {
                self.navigate(false);
            }
            if ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                *action = Some(ResultAction::Open);
            }
            if self.selected.is_some()
                && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Space))
            {
                if let Some((path, entry)) = self.selected_preview_target() {
                    if self
                        .preview
                        .as_ref()
                        .is_some_and(|p| p.matches_target(&path, entry.as_deref()))
                    {
                        self.preview = None;
                    } else {
                        *action = Some(ResultAction::Preview);
                    }
                }
            }
        }
    }

    fn result_list(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        inline_plan: Option<&InlineContentPlan>,
    ) -> Option<String> {
        let response = self.results.as_ref();
        let total = response.map_or(0, |r| r.total);
        let complete = response.is_some_and(|r| r.complete);
        let coverage_complete = response.is_some_and(|r| r.coverage_complete);
        let items = response.map_or(&[][..], |r| r.results.as_slice());
        let count = items.len();
        let content_count = self.visible_content_count();
        let show_content_section = self.offset == 0
            && !self.name_only
            && (content_count > 0 || (self.inline_content.loading && inline_plan.is_some()));
        let row_height = if self.compact_results { 28.0 } else { 51.0 };
        let mut jump_tab = None;
        let mut action = None;
        let mut selected = self.selected;
        #[cfg(windows)]
        let mut dragged = None;

        // 实际可用矩形已扣除底部状态栏和中央区边距。分页与列表使用互不相交的布局矩形。
        let area = ui.available_rect_before_wrap();
        let show_pager = count > 0 || self.offset > 0;
        let (list_rect, pager_rect) =
            split_results_area(area, show_pager, ui.spacing().interact_size.y);
        let mut lists = ui.new_child(
            egui::UiBuilder::new()
                .id_salt("result_sections")
                .max_rect(list_rect),
        );
        lists.set_clip_rect(list_rect.intersect(ui.clip_rect()));
        {
            let ui = &mut lists;

            if count == 0 && self.offset > 0 {
                ui.label(if self.searching {
                    "正在核对本页文件…"
                } else if complete {
                    "本页已无文件，可返回上一页。"
                } else {
                    "本页尚未核对完，可以继续查询或返回上一页。"
                });
            }
            if count > 0 {
                ui.add_space(6.0);
                let header_w = ui.available_width();
                let compact_hdr = header_w < 500.0;
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = if compact_hdr { 5.0 } else { 8.0 };
                    ui.label(
                        RichText::new(if response.is_some_and(|r| r.relaxed) {
                            if compact_hdr {
                                "文件名·容错"
                            } else {
                                "文件名 · 容错匹配"
                            }
                        } else {
                            "文件名"
                        })
                        .size(12.0)
                        .strong()
                        .color(MUTED),
                    );
                    if inline_plan.is_some() && self.inline_content.total > 0 {
                        if self.offset == 0
                            && ui.selectable_label(self.name_only, "只看名称").clicked()
                        {
                            self.name_only = !self.name_only;
                            if self.name_only && matches!(selected, Some(Selection::Content(_))) {
                                selected = Some(Selection::File(0));
                            }
                        }
                        let content_btn_text = if compact_hdr {
                            format!("正文 {}", self.inline_content.total)
                        } else {
                            format!("正文与压缩包 {} 篇", self.inline_content.total)
                        };
                        if ui
                            .small_button(content_btn_text)
                            .on_hover_text(format!(
                                "在正文工作台查看全部正文与压缩包命中（共 {} 篇）",
                                self.inline_content.total
                            ))
                            .clicked()
                        {
                            jump_tab = inline_plan.map(|p| p.query.clone());
                        }
                    }
                    if header_w >= 380.0 {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.label(
                                RichText::new(if compact_hdr {
                                    "大小"
                                } else {
                                    "大小 · 来源"
                                })
                                .size(11.5)
                                .color(MUTED),
                            );
                        });
                    }
                });
                ui.add_space(4.0);
                let remaining = ui.available_height().max(0.0);
                let (file_list_height, _) = compute_split_file_and_content_heights(
                    remaining,
                    show_content_section,
                    count,
                    row_height,
                );
                let original_spacing = ui.spacing().item_spacing.y;
                ui.spacing_mut().item_spacing.y = 2.0;
                let mut scroll = egui::ScrollArea::vertical()
                    .id_salt(("results", self.offset, self.compact_results))
                    .min_scrolled_height(0.0)
                    .max_height(file_list_height)
                    .auto_shrink([false, show_content_section]);
                if let Some(Selection::File(row)) = selected.filter(|_| {
                    ui.input(|i| {
                        i.key_pressed(egui::Key::ArrowDown) || i.key_pressed(egui::Key::ArrowUp)
                    })
                }) {
                    let adjacent = if ui.input(|i| i.key_pressed(egui::Key::ArrowDown)) {
                        row + 1
                    } else {
                        row.saturating_sub(1)
                    };
                    scroll = scroll.vertical_scroll_offset(
                        ((row_height + 2.0) * adjacent as f32 - file_list_height * 0.5).max(0.0),
                    );
                }
                scroll.show_rows(ui, row_height, count, |ui, rows| {
                    for row in rows {
                        let hit = &items[row];
                        #[cfg(windows)]
                        let can_drag = hit.source == "local" && !hit.is_dir && !self.opening;
                        #[cfg(not(windows))]
                        let can_drag = false;
                        let (rect, response) = ui.allocate_exact_size(
                            Vec2::new(ui.available_width(), row_height),
                            if can_drag {
                                egui::Sense::click_and_drag()
                            } else {
                                egui::Sense::click()
                            },
                        );
                        #[cfg(windows)]
                        if can_drag && response.drag_started_by(egui::PointerButton::Primary) {
                            dragged = Some(row);
                            selected = Some(Selection::File(row));
                        }
                        if response.clicked() {
                            selected = Some(Selection::File(row));
                        }
                        let chosen = selected == Some(Selection::File(row));
                        response.widget_info(|| {
                            egui::WidgetInfo::selected(
                                egui::WidgetType::SelectableLabel,
                                true,
                                chosen,
                                format!("{}，{}", hit.name, hit.path),
                            )
                        });
                        if response.double_clicked() {
                            selected = Some(Selection::File(row));
                            if hit.source == "local" {
                                action = Some(ResultAction::Open);
                            }
                        }
                        response.context_menu(|ui| {
                            ui.add_enabled_ui(!self.opening, |ui| {
                                if let Some(next) = result_actions(ui, hit, true) {
                                    selected = Some(Selection::File(row));
                                    action = Some(next);
                                    ui.close();
                                }
                            });
                        });
                        ui.painter().rect_filled(
                            rect.shrink2(Vec2::new(0.0, 1.5)),
                            7.0,
                            if chosen {
                                SOFT
                            } else if response.hovered() {
                                CANVAS
                            } else {
                                SURFACE
                            },
                        );
                        if !chosen {
                            ui.painter().line_segment(
                                [
                                    egui::pos2(rect.left() + 48.0, rect.bottom() - 0.5),
                                    egui::pos2(rect.right() - 8.0, rect.bottom() - 0.5),
                                ],
                                Stroke::new(1.0_f32, Color32::from_rgb(240, 243, 242)),
                            );
                        }
                        let icon = egui::Rect::from_min_size(
                            rect.min + Vec2::new(5.0, (row_height - 20.0) * 0.5),
                            Vec2::new(34.0, 20.0),
                        );
                        let ext_badge = if hit.is_dir {
                            "目录".to_owned()
                        } else {
                            Path::new(&hit.name)
                                .extension()
                                .and_then(|e| e.to_str())
                                .filter(|e| !e.is_empty() && e.len() <= 4)
                                .map(|e| e.to_ascii_uppercase())
                                .unwrap_or_else(|| "文件".to_owned())
                        };
                        ui.painter().rect_filled(
                            icon,
                            6.0,
                            if hit.is_dir {
                                Color32::from_rgb(237, 242, 248)
                            } else {
                                Color32::from_rgb(236, 245, 242)
                            },
                        );
                        ui.painter().text(
                            icon.center(),
                            egui::Align2::CENTER_CENTER,
                            ext_badge,
                            FontId::proportional(10.0),
                            if hit.is_dir {
                                Color32::from_rgb(64, 92, 134)
                            } else {
                                ACCENT
                            },
                        );
                        let (source_badge, is_carrier) = format_source_badge(&hit.source);
                        let right_reserve = if is_carrier { 220.0 } else { 155.0 };
                        let text_left = rect.left() + 48.0;
                        let whole = (rect.width() - right_reserve).max(90.0);
                        let two_cols = self.compact_results && whole > 360.0;
                        let text_width = if two_cols { whole * 0.61 } else { whole };
                        let text_clip = egui::Rect::from_min_size(
                            egui::pos2(text_left, rect.top()),
                            Vec2::new(text_width, rect.height()),
                        );
                        let painter = ui
                            .painter()
                            .with_clip_rect(text_clip.intersect(ui.clip_rect()));
                        painter.galley(
                            egui::pos2(
                                text_left,
                                rect.top() + if self.compact_results { 4.0 } else { 6.0 },
                            ),
                            painter.layout_job(name_highlight(
                                if hit.name.is_empty() {
                                    &hit.path
                                } else {
                                    &hit.name
                                },
                                &self.query,
                            )),
                            INK,
                        );
                        if !self.compact_results || two_cols {
                            let mut clip = text_clip;
                            if two_cols {
                                clip.min.x = clip.max.x + 6.0;
                                clip.max.x = text_left + whole;
                            }
                            ui.painter()
                                .with_clip_rect(clip.intersect(ui.clip_rect()))
                                .text(
                                    egui::pos2(
                                        clip.left(),
                                        rect.top() + if two_cols { 6.0 } else { 27.0 },
                                    ),
                                    egui::Align2::LEFT_TOP,
                                    &hit.path,
                                    FontId::proportional(12.0),
                                    MUTED,
                                );
                        }
                        let size = if hit.is_dir {
                            "文件夹".into()
                        } else {
                            size_label(hit.size)
                        };
                        ui.painter().text(
                            egui::pos2(
                                rect.right() - 8.0,
                                rect.top() + if self.compact_results { 6.0 } else { 8.0 },
                            ),
                            egui::Align2::RIGHT_TOP,
                            if self.compact_results && is_carrier {
                                source_badge.clone()
                            } else {
                                size
                            },
                            FontId::proportional(12.0),
                            MUTED,
                        );
                        if !self.compact_results {
                            ui.painter().text(
                                egui::pos2(rect.right() - 8.0, rect.top() + 27.0),
                                egui::Align2::RIGHT_TOP,
                                &source_badge,
                                FontId::proportional(11.0),
                                if hit.source == "local" { MUTED } else { ACCENT },
                            );
                        }
                        response.on_hover_text(&hit.path);
                    }
                });
                ui.spacing_mut().item_spacing.y = original_spacing;
            }

            if show_content_section {
                let mut refresh_inline = false;
                if count > 0 {
                    ui.add_space(6.0);
                    ui.separator();
                }
                ui.add_space(4.0);
                let jump_kw = inline_plan
                    .map(|p| p.query.clone())
                    .unwrap_or_else(|| self.query.trim().to_owned());
                let compact_content_hdr = ui.available_width() < 520.0;
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    ui.label(
                        RichText::new(if compact_content_hdr {
                            "正文命中"
                        } else {
                            "正文与压缩包命中"
                        })
                        .size(12.5)
                        .strong()
                        .color(ACCENT),
                    );
                    if self.inline_content.loading {
                        ui.label(RichText::new("查询中…").size(12.0).color(MUTED));
                    } else if self.inline_content.total > 0 {
                        ui.label(
                            RichText::new(format!("共 {} 篇", self.inline_content.total))
                                .size(12.0)
                                .color(MUTED),
                        );
                    }
                    if self.inline_content.stale_updates_available
                        && !self.inline_content.is_busy()
                    {
                        let btn = egui::Button::new(
                            RichText::new("索引有更新 · 点击刷新")
                                .size(11.0)
                                .color(ACCENT),
                        )
                        .fill(SOFT)
                        .stroke(Stroke::new(1.0_f32, ACCENT))
                        .corner_radius(5);
                        if ui
                            .add(btn)
                            .on_hover_text(
                                "后台有新索引代次发布；宽查询与补扫期间暂停自动全扫，点击即可立即刷新",
                            )
                            .clicked()
                        {
                            refresh_inline = true;
                        }
                    }
                    let total_shown = self.inline_content.total.max(content_count);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let btn_text = if compact_content_hdr {
                            format!("展开全部 ({total_shown})")
                        } else {
                            format!("在正文工作台展开全部 {total_shown} 篇")
                        };
                        if ui
                            .small_button(btn_text)
                            .on_hover_text(format!("在正文工作台展开全部 {total_shown} 篇"))
                            .clicked()
                        {
                            jump_tab = Some(jump_kw.clone());
                        }
                    });
                });
                if self.inline_content.omitted_stale > 0 {
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!(
                                "有 {} 份文档已更新待同步或已移除",
                                self.inline_content.omitted_stale
                            ))
                            .size(11.0)
                            .color(Color32::from_rgb(164, 96, 0)),
                        )
                        .truncate(),
                    )
                    .on_hover_text("已隐藏磁盘修订变化或已移除的旧索引条目，后台同步完成后点击刷新即可查看最新结果");
                }
                ui.add_space(3.0);
                egui::ScrollArea::vertical()
                    .id_salt("main_inline_content_hits")
                    .min_scrolled_height(0.0)
                    .max_height(ui.available_height().max(0.0))
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        for (idx, hit) in self
                            .inline_content
                            .hits
                            .iter()
                            .take(content_count)
                            .enumerate()
                        {
                            let is_sel = selected == Some(Selection::Content(idx));
                            let resp = render_inline_content_row(ui, hit, is_sel);
                            if resp.clicked() {
                                selected = Some(Selection::Content(idx));
                            }
                            if resp.double_clicked() {
                                selected = Some(Selection::Content(idx));
                                action = Some(ResultAction::Open);
                            }
                            resp.context_menu(|ui| {
                                if let Some(next) = content_hit_context_actions(ui, hit) {
                                    selected = Some(Selection::Content(idx));
                                    action = Some(next);
                                    ui.close();
                                }
                            });
                            ui.add_space(3.0);
                        }
                    });
                if refresh_inline {
                    self.capture_selection_path();
                    self.inline_content.refresh_now();
                }
            }
        }
        ui.advance_cursor_after_rect(area);
        if selected != self.selected {
            self.selected = selected;
            self.preserve_selection_path = None;
            self.live_preview_loc_idx = 0;
        }
        self.handle_main_list_keys(ui, ctx, &mut action);

        if show_pager {
            // 分页单独占用底部区域，补齐清晰的页码跳转输入，窄宽自动紧凑排布不裁切。
            let (current_page, page_count) =
                compute_file_page_bounds(total.max(self.offset + 1), self.offset, PAGE_SIZE);
            self.file_page_input = self.file_page_input.clamp(1, page_count);
            let compact_pager = pager_rect.width() < 540.0;
            let mut next_offset: Option<usize> = None;

            let mut pager = ui.new_child(
                egui::UiBuilder::new()
                    .id_salt("file_pager")
                    .max_rect(pager_rect),
            );
            pager.set_clip_rect(pager_rect.intersect(ui.clip_rect()));
            pager.painter().hline(
                pager_rect.x_range(),
                pager_rect.top() + 1.0,
                Stroke::new(1.0_f32, BORDER),
            );
            pager.horizontal_centered(|ui| {
                ui.spacing_mut().item_spacing.x = if compact_pager { 5.0 } else { 8.0 };
                if ui
                    .add_enabled(
                        self.offset > 0 && !self.searching,
                        egui::Button::new(if compact_pager { "上页" } else { "上一页" }).small(),
                    )
                    .on_hover_text("查看上一页文件名结果")
                    .clicked()
                {
                    next_offset = Some(self.offset.saturating_sub(PAGE_SIZE));
                }
                let page_summary = if count == 0 {
                    format!("第 {current_page} 页")
                } else if compact_pager {
                    format!("{current_page}/{page_count}页")
                } else {
                    format!(
                        "第 {current_page} / {page_count} 页 · 文件名 {}–{} 项",
                        self.offset + 1,
                        self.offset + count
                    )
                };
                ui.label(RichText::new(page_summary).small().color(MUTED))
                    .on_hover_text(if count == 0 {
                        format!("第 {current_page} 页暂无结果")
                    } else {
                        format!(
                            "第 {current_page} / {page_count} 页（第 {}–{} 项，共 {total} 项）",
                            self.offset + 1,
                            self.offset + count
                        )
                    });
                if ui
                    .add_enabled(
                        count > 0
                            && self.offset + count < total
                            && self.offset + PAGE_SIZE <= MAX_FILE_OFFSET
                            && !self.searching,
                        egui::Button::new(if compact_pager { "下页" } else { "下一页" }).small(),
                    )
                    .on_hover_text("查看下一页文件名结果")
                    .clicked()
                {
                    next_offset = Some(self.offset + PAGE_SIZE);
                }
                if page_count > 1 {
                    ui.add_enabled_ui(!self.searching, |ui| {
                        if !compact_pager {
                            ui.label(RichText::new("跳至").small().color(MUTED));
                        }
                        let drag_resp = ui
                            .add(
                                egui::DragValue::new(&mut self.file_page_input)
                                    .range(1..=page_count)
                                    .speed(0.2),
                            )
                            .on_hover_text(format!(
                                "输入目标页码（1–{page_count}）并回车或点击跳转"
                            ));
                        let submit_enter =
                            drag_resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                        if submit_enter || ui.small_button("跳转").clicked() {
                            let target =
                                target_offset_for_page(self.file_page_input, page_count, PAGE_SIZE);
                            if target != self.offset {
                                next_offset = Some(target);
                            }
                        }
                    });
                }
                if !complete
                    && (coverage_complete || self.offset > 0)
                    && self.budget_ms < 60_000
                    && ui
                        .small_button(if compact_pager {
                            "继续查询"
                        } else {
                            "继续完整查询"
                        })
                        .on_hover_text("扩大本次查询的时间预算，重新检索当前索引")
                        .clicked()
                {
                    self.budget_ms = (self.budget_ms * 4).min(60_000);
                    self.preserve_selection_path = None;
                    self.preserve_existing_on_search = false;
                    self.run_search(ctx);
                }
                if !complete || !coverage_complete {
                    let status = if !coverage_complete {
                        "索引尚未覆盖全部收录范围"
                    } else if self.searching {
                        "正在补全排序与计数"
                    } else {
                        "查询已达时间预算"
                    };
                    let short = if !coverage_complete {
                        "覆盖未完成"
                    } else {
                        "查询未完成"
                    };
                    ui.add(
                        egui::Label::new(
                            RichText::new(if ui.available_width() < 180.0 {
                                short
                            } else {
                                status
                            })
                            .small()
                            .color(MUTED),
                        )
                        .truncate(),
                    )
                    .on_hover_text(status);
                }
            });
            if let Some(target_offset) = next_offset {
                self.preserve_selection_path = None;
                self.preserve_existing_on_search = false;
                self.offset = target_offset;
                self.file_page_input = compute_file_page_bounds(total, target_offset, PAGE_SIZE).0;
                self.run_search(ctx);
            }
        }

        #[cfg(windows)]
        if let Some(row) = dragged {
            self.drag_result(row);
            return jump_tab;
        }
        if let Some(action) = action {
            self.result_action(ctx, action);
        }
        jump_tab
    }

    fn preview_dialog(&mut self, ctx: &egui::Context) {
        let Some(preview) = &mut self.preview else {
            return;
        };
        let mut open = true;
        if !ctx.wants_keyboard_input()
            && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Space))
        {
            open = false;
        }
        egui::Window::new("快速预览 (Space 关闭 · F3/Shift+F3 查找)")
            .open(&mut open)
            .default_size([580.0, 420.0])
            .show(ctx, |ui| {
                ui.strong(&preview.name);
                let subtitle = match &preview.entry {
                    Some(entry) => format!("{}!/{entry}", preview.path),
                    None => preview.path.clone(),
                };
                ui.label(RichText::new(subtitle).small().color(MUTED));
                match &preview.content {
                    PreviewContent::Text {
                        text,
                        truncated,
                        skipped_before,
                        total_segments,
                    } => {
                        if *skipped_before > 0 {
                            ui.label(
                                RichText::new(format!(
                                    "已定位至命中附近（省略前 {skipped_before} 段）"
                                ))
                                .small()
                                .color(ACCENT),
                            );
                        }
                        if *truncated {
                            ui.label(
                                RichText::new(format!(
                                    "正文已按预览上限截断（共 {total_segments} 段），可打开原文件查看完整内容。"
                                ))
                                .small()
                                .color(MUTED),
                            );
                        }
                        let find_id = egui::Id::new("preview_find_box");
                        if ctx.input(|i| i.modifiers.command && i.key_pressed(egui::Key::F)) {
                            ctx.memory_mut(|m| m.request_focus(find_id));
                        }
                        let (f3_next, f3_prev) = ctx.input_mut(|i| {
                            let prev = i.consume_key(egui::Modifiers::SHIFT, egui::Key::F3);
                            let next = !prev && i.consume_key(egui::Modifiers::NONE, egui::Key::F3);
                            (next, prev)
                        });
                        let needle = preview.find_query.trim().to_lowercase();
                        let matched_lines: Vec<usize> = if needle.is_empty() {
                            Vec::new()
                        } else {
                            text.lines()
                                .enumerate()
                                .filter(|(_, line)| line.to_lowercase().contains(&needle))
                                .map(|(idx, _)| idx)
                                .collect()
                        };
                        if !matched_lines.is_empty() {
                            preview.find_index %= matched_lines.len();
                            if f3_prev {
                                preview.find_index = if preview.find_index == 0 {
                                    matched_lines.len() - 1
                                } else {
                                    preview.find_index - 1
                                };
                            } else if f3_next {
                                preview.find_index = (preview.find_index + 1) % matched_lines.len();
                            }
                        } else {
                            preview.find_index = 0;
                        }
                        ui.horizontal_wrapped(|ui| {
                            let resp = ui.add(
                                egui::TextEdit::singleline(&mut preview.find_query)
                                    .id(find_id)
                                    .desired_width(220.0)
                                    .hint_text("页内查找 (Ctrl+F · F3/Shift+F3)"),
                            );
                            if resp.changed() {
                                preview.find_index = 0;
                            }
                            if !needle.is_empty() {
                                let summary = if matched_lines.is_empty() {
                                    "0 处匹配".to_owned()
                                } else {
                                    format!(
                                        "第 {} / {} 行",
                                        preview.find_index + 1,
                                        matched_lines.len()
                                    )
                                };
                                ui.label(RichText::new(summary).small().color(MUTED));
                                if !matched_lines.is_empty() {
                                    if ui.small_button("上一处 (Shift+F3)").clicked() {
                                        preview.find_index = if preview.find_index == 0 {
                                            matched_lines.len() - 1
                                        } else {
                                            preview.find_index - 1
                                        };
                                    }
                                    if ui.small_button("下一处 (F3)").clicked() {
                                        preview.find_index =
                                            (preview.find_index + 1) % matched_lines.len();
                                    }
                                }
                            }
                        });
                        ui.separator();
                        let active_line = matched_lines.get(preview.find_index).copied();
                        egui::ScrollArea::both().show(ui, |ui| {
                            if needle.is_empty() {
                                ui.monospace(text);
                            } else {
                                for (idx, line) in text.lines().enumerate() {
                                    let is_active = active_line == Some(idx);
                                    let is_hit = line.to_lowercase().contains(&needle);
                                    let rich = if is_active {
                                        RichText::new(line).monospace().strong().color(ACCENT)
                                    } else if is_hit {
                                        RichText::new(line).monospace().color(INK)
                                    } else {
                                        RichText::new(line).monospace().color(MUTED)
                                    };
                                    let label = ui.label(rich);
                                    if is_active {
                                        label.scroll_to_me(Some(egui::Align::Center));
                                    }
                                }
                            }
                        });
                    }
                    PreviewContent::Image(image) => {
                        ui.add(
                            egui::Image::new(image)
                                .max_size(egui::vec2(620.0, 440.0))
                                .alt_text(&preview.name),
                        );
                    }
                }
            });
        if !open {
            self.preview = None;
        }
    }
    fn wizard(&mut self, ctx: &egui::Context) {
        let Some(mut wizard) = self.wizard.take() else {
            return;
        };
        wizard.read_estimate();
        let mut defer = false;
        let mut apply = false;
        let mut estimate = false;
        let mut cancel_estimate = false;
        let mut advance_next = false;

        // 严格按当前视口尺寸自适配：保证 1243x830 / 1366x768 / 1920x1080（100%/125%/150% 缩放）下
        // 顶栏标题与底栏主操作按钮 100% 可见不被裁切，中间区域流畅滚动。
        let screen = ctx.content_rect();
        let (max_w, max_h, body_max_h) = wizard_viewport_bounds(screen.width(), screen.height());
        let inner_w = (max_w - 44.0).max(460.0);

        if !self.saving && !ctx.wants_keyboard_input() {
            let (pressed_esc, pressed_enter) = ctx.input_mut(|i| {
                (
                    i.consume_key(egui::Modifiers::NONE, egui::Key::Escape),
                    i.consume_key(egui::Modifiers::NONE, egui::Key::Enter),
                )
            });
            if pressed_esc {
                defer = true;
            } else if pressed_enter {
                match wizard.stage {
                    WizardStage::Welcome => {
                        if wizard.roots.is_empty() {
                            wizard.select_common_dirs();
                        }
                        wizard.stage = WizardStage::Scope;
                    }
                    WizardStage::Scope => advance_next = true,
                    WizardStage::Review => apply = true,
                }
            }
        }

        let modal = egui::Modal::new(egui::Id::new("scope_setup"))
            .backdrop_color(Color32::from_black_alpha(105))
            .frame(
                egui::Frame::new()
                    .fill(Color32::WHITE)
                    .corner_radius(14)
                    .inner_margin(22)
                    .stroke(Stroke::new(1.0_f32, BORDER)),
            )
            .show(ctx, |ui| {
                ui.set_width(inner_w);
                ui.set_max_height((max_h - 44.0).max(360.0));

                // === 第一段：固定页头（不滚动）===
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(match wizard.stage {
                            WizardStage::Welcome => "欢迎使用寻枢",
                            WizardStage::Scope => "选择搜索范围与正文设置",
                            WizardStage::Review => "确认范围并开始收录",
                        })
                        .size(21.0)
                        .strong()
                        .color(INK),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .add_enabled(!self.saving, egui::Button::new("关闭").small())
                            .clicked()
                        {
                            defer = true;
                        }
                    });
                });
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    let step_label = |ui: &mut egui::Ui, active: bool, text: &str| {
                        ui.label(
                            RichText::new(text)
                                .small()
                                .strong()
                                .color(if active { ACCENT } else { MUTED }),
                        );
                    };
                    step_label(ui, wizard.stage == WizardStage::Welcome, "1 开始使用");
                    ui.label(RichText::new("/").small().color(MUTED));
                    step_label(ui, wizard.stage == WizardStage::Scope, "2 范围与正文策略");
                    ui.label(RichText::new("/").small().color(MUTED));
                    step_label(ui, wizard.stage == WizardStage::Review, "3 确认并扫描");
                });
                ui.add_space(8.0);
                ui.separator();
                ui.add_space(8.0);

                // === 第二段：中间可滚动内容区（按视口高度自适应，绝不撑破窗口）===
                let err_reserve = if wizard.error.is_some() { 52.0 } else { 0.0 };
                let scroll_h = (body_max_h - err_reserve).max(160.0);
                egui::ScrollArea::vertical()
                    .id_salt("wizard_body_scroll")
                    .max_height(scroll_h)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.set_width((inner_w - 14.0).max(420.0));
                        ui.add_enabled_ui(!self.saving, |ui| match wizard.stage {
                            WizardStage::Welcome => {
                                ui.label("选择需要检索的本地磁盘或目录。确认后寻枢会自动完成文件名与正文建库及持续更新，所有处理均在本地完成，不上传任何数据。");
                                ui.add_space(14.0);
                                egui::Frame::new()
                                    .fill(SOFT)
                                    .corner_radius(10)
                                    .inner_margin(14)
                                    .show(ui, |ui| {
                                        ui.label(
                                            RichText::new("选择搜索范围（推荐流程）")
                                                .strong()
                                                .color(ACCENT),
                                        );
                                        ui.add_space(6.0);
                                        ui.label(
                                            RichText::new("下一步可一键切换「常用目录（桌面/文档/下载）」「所有本地固定盘」「自选目录」，并自由选择正文跟随、独立管理或关闭，以及是否启用图片/扫描 PDF 文字识别 (OCR)。")
                                                .small()
                                                .color(MUTED),
                                        );
                                        ui.add_space(10.0);
                                        ui.horizontal_wrapped(|ui| {
                                            if ui.add(primary("选择磁盘与目录")).clicked() {
                                                if wizard.roots.is_empty() {
                                                    wizard.select_common_dirs();
                                                }
                                                wizard.stage = WizardStage::Scope;
                                                wizard.error = None;
                                            }
                                            if ui.button("一键使用常用目录直达确认").clicked() {
                                                wizard.select_common_dirs();
                                                if wizard.roots.is_empty() {
                                                    wizard.stage = WizardStage::Scope;
                                                } else {
                                                    wizard.stage = WizardStage::Review;
                                                    wizard.error = None;
                                                }
                                            }
                                        });
                                    });
                                ui.add_space(12.0);
                                ui.label(
                                    RichText::new("离线运行 · 不私自扩大收录范围 · 随时可在主界面重新调整。")
                                        .small()
                                        .color(MUTED),
                                );
                            }
                            WizardStage::Scope => {
                                // 三大快捷模式按钮
                                ui.label(RichText::new("1. 快捷选择收录范围").strong().color(INK));
                                ui.add_space(6.0);
                                ui.horizontal_wrapped(|ui| {
                                    if ui
                                        .button("常用目录（桌面/文档/下载）")
                                        .on_hover_text("快速收录桌面、文档与下载三个常用目录")
                                        .clicked()
                                    {
                                        wizard.custom_mode_active = false;
                                        wizard.select_common_dirs();
                                    }
                                    if ui
                                        .button("所有本地固定盘")
                                        .on_hover_text("勾选本机全部可用本地固定磁盘（跳过网络与云占位）")
                                        .clicked()
                                    {
                                        wizard.custom_mode_active = false;
                                        wizard.select_all_fixed_volumes();
                                    }
                                    if ui
                                        .selectable_label(wizard.custom_mode_active, "自选目录")
                                        .on_hover_text("在下方保留当前已选并追加目录，或点击「清空重选」从零自选")
                                        .clicked()
                                    {
                                        wizard.custom_mode_active = true;
                                        wizard.focus_custom_path = true;
                                    }
                                    if !wizard.roots.is_empty()
                                        && ui
                                            .button("清空重选")
                                            .on_hover_text("清空当前全部候选目录，重新手动自选")
                                            .clicked()
                                    {
                                        wizard.roots.clear();
                                        wizard.custom_mode_active = true;
                                        wizard.focus_custom_path = true;
                                        wizard.error = None;
                                    }
                                });
                                if wizard.custom_mode_active {
                                    ui.add_space(6.0);
                                    egui::Frame::new()
                                        .fill(SOFT)
                                        .stroke(Stroke::new(1.0_f32, BORDER))
                                        .corner_radius(6)
                                        .inner_margin(egui::Margin::symmetric(10, 6))
                                        .show(ui, |ui| {
                                            ui.horizontal_wrapped(|ui| {
                                                let hint = if wizard.roots.is_empty() {
                                                    "自选目录模式：当前候选目录 0 个，请在下方浏览或输入要收录的目录。".to_owned()
                                                } else {
                                                    format!(
                                                        "自选目录模式：当前已保留 {} 个候选目录，下方新增将追加到列表；如需仅收录新选目录，请先点「清空重选」。",
                                                        wizard.roots.len()
                                                    )
                                                };
                                                ui.label(
                                                    RichText::new(hint).small().color(ACCENT),
                                                );
                                                if !wizard.roots.is_empty()
                                                    && ui.small_button("清空重选").clicked()
                                                {
                                                    wizard.roots.clear();
                                                    wizard.focus_custom_path = true;
                                                    wizard.error = None;
                                                }
                                            });
                                        });
                                }
                                ui.add_space(8.0);

                                // 本地磁盘勾选列表
                                let mut volume_toggles: Vec<(String, bool)> = Vec::new();
                                egui::Frame::new()
                                    .fill(SOFT)
                                    .corner_radius(8)
                                    .inner_margin(10)
                                    .show(ui, |ui| match &wizard.volumes {
                                        Some(Ok(volumes)) if volumes.is_empty() => {
                                            ui.label("未发现固定本地卷，可在下方手动添加目录。");
                                        }
                                        Some(Ok(volumes)) => {
                                            for VolumeCard { volume, capacity } in volumes {
                                                let mut checked = wizard.has_root(&volume.root);
                                                ui.horizontal_wrapped(|ui| {
                                                    let checkbox = ui.add_enabled(
                                                        volume.standard_supported,
                                                        egui::Checkbox::new(
                                                            &mut checked,
                                                            RichText::new(&volume.root).strong(),
                                                        ),
                                                    );
                                                    if checkbox.changed() {
                                                        volume_toggles
                                                            .push((volume.root.clone(), checked));
                                                    }
                                                    ui.label(
                                                        RichText::new(if volume.filesystem.is_empty() {
                                                            "文件系统未知"
                                                        } else {
                                                            &volume.filesystem
                                                        })
                                                        .small()
                                                        .color(MUTED),
                                                    );
                                                    ui.label(
                                                        RichText::new(
                                                            capacity.map_or_else(
                                                                || "容量未知".into(),
                                                                size_label,
                                                            ),
                                                        )
                                                        .small()
                                                        .color(MUTED),
                                                    );
                                                    let speed = if volume.mft_supported {
                                                        "NTFS · 标准遍历（免提权）"
                                                    } else if volume.standard_supported {
                                                        "标准目录遍历"
                                                    } else {
                                                        "暂不可用"
                                                    };
                                                    ui.label(
                                                        RichText::new(speed).small().color(
                                                            if volume.mft_supported {
                                                                ACCENT
                                                            } else {
                                                                MUTED
                                                            },
                                                        ),
                                                    );
                                                });
                                            }
                                        }
                                        Some(Err(error)) => {
                                            ui.colored_label(
                                                ERROR,
                                                format!("无法读取本地磁盘能力：{error}"),
                                            );
                                        }
                                        None => {
                                            ui.label("正在探测本地磁盘…");
                                        }
                                    });
                                for (path, selected) in volume_toggles {
                                    wizard.toggle_volume(&path, selected);
                                    wizard.error = None;
                                }

                                ui.add_space(10.0);
                                ui.label(
                                    RichText::new("2. 收录文件类型与排除项（一键应用到全部已选目录）")
                                        .strong()
                                        .color(INK),
                                );
                                ui.add_space(4.0);
                                ui.horizontal_wrapped(|ui| {
                                    for policy in TypePolicy::ALL {
                                        if ui
                                            .selectable_label(
                                                wizard.global_policy == policy,
                                                policy.label(),
                                            )
                                            .clicked()
                                        {
                                            wizard.global_policy = policy;
                                            wizard.apply_global_policy();
                                        }
                                    }
                                });
                                if wizard.global_policy == TypePolicy::Custom {
                                    ui.add_space(4.0);
                                    if ui
                                        .add(
                                            egui::TextEdit::singleline(&mut wizard.global_custom)
                                                .hint_text("全局自定义后缀，逗号分隔，例如 pdf, docx, rs, zip")
                                                .desired_width(f32::INFINITY),
                                        )
                                        .changed()
                                    {
                                        wizard.apply_global_policy();
                                    }
                                }
                                ui.horizontal_wrapped(|ui| {
                                    if ui
                                        .checkbox(
                                            &mut wizard.global_smart_excludes,
                                            "智能跳过系统缓存、临时与构建目录（推荐）",
                                        )
                                        .changed()
                                    {
                                        wizard.apply_global_policy();
                                    }
                                    if !wizard.roots.is_empty()
                                        && ui.small_button("同步到下方全部目录").clicked()
                                    {
                                        wizard.apply_global_policy();
                                    }
                                });

                                ui.add_space(10.0);
                                ui.horizontal_wrapped(|ui| {
                                    ui.label(
                                        RichText::new(format!(
                                            "3. 已选候选目录清单（当前 {} 个，下方添加将追加到本列表）",
                                            wizard.roots.len()
                                        ))
                                        .strong()
                                        .color(INK),
                                    );
                                    if !wizard.roots.is_empty()
                                        && ui.small_button("清空重选").clicked()
                                    {
                                        wizard.roots.clear();
                                        wizard.custom_mode_active = true;
                                        wizard.focus_custom_path = true;
                                        wizard.error = None;
                                    }
                                });
                                ui.add_space(4.0);
                                ui.horizontal(|ui| {
                                    let edit = ui.add_sized(
                                        [(inner_w - 175.0).max(180.0), 30.0],
                                        egui::TextEdit::singleline(&mut wizard.draft_path)
                                            .hint_text(if cfg!(windows) {
                                                r"例如 C:\Users\你的用户名\Documents"
                                            } else {
                                                "例如 /home/你的用户名/Documents"
                                            }),
                                    );
                                    if wizard.focus_custom_path {
                                        wizard.focus_custom_path = false;
                                        edit.request_focus();
                                    }
                                    if ui
                                        .add_enabled(
                                            !self.picking_folder,
                                            egui::Button::new(if self.picking_folder {
                                                "选择中…"
                                            } else {
                                                "浏览…"
                                            }),
                                        )
                                        .clicked()
                                    {
                                        self.picking_folder = true;
                                        let tx = self.tx.clone();
                                        let ctx = ctx.clone();
                                        std::thread::spawn(move || {
                                            send(&tx, &ctx, Message::PickedFolder(pick_local_folder()));
                                        });
                                    }
                                    if ui.button("添加目录").clicked()
                                        && !wizard.draft_path.trim().is_empty()
                                    {
                                        let path = wizard.draft_path.trim().to_owned();
                                        if !wizard.has_root(&path) {
                                            wizard.roots.push(EditableScope {
                                                path,
                                                policy: wizard.global_policy,
                                                custom: wizard.global_custom.clone(),
                                                smart_excludes: wizard.global_smart_excludes,
                                            });
                                        }
                                        wizard.draft_path.clear();
                                        wizard.error = None;
                                    }
                                });
                                ui.add_space(8.0);
                                let mut remove = None;
                                if wizard.roots.is_empty() {
                                    ui.label(
                                        RichText::new("尚未添加目录。请点击上方快捷模式或手动添加本地目录。")
                                            .color(MUTED),
                                    );
                                }
                                for (n, root) in wizard.roots.iter_mut().enumerate() {
                                    ui.push_id(n, |ui| {
                                        egui::Frame::new()
                                            .fill(BACKGROUND)
                                            .stroke(Stroke::new(1.0_f32, BORDER))
                                            .corner_radius(8)
                                            .inner_margin(10)
                                            .show(ui, |ui| {
                                                ui.horizontal(|ui| {
                                                    ui.add_sized(
                                                        [(inner_w - 115.0).max(200.0), 26.0],
                                                        egui::TextEdit::singleline(&mut root.path),
                                                    );
                                                    if ui.small_button("移除").clicked() {
                                                        remove = Some(n);
                                                    }
                                                });
                                                ui.add_space(5.0);
                                                ui.horizontal_wrapped(|ui| {
                                                    egui::ComboBox::from_id_salt("type_policy")
                                                        .selected_text(root.policy.label())
                                                        .width(150.0)
                                                        .show_ui(ui, |ui| {
                                                            for policy in TypePolicy::ALL {
                                                                ui.selectable_value(
                                                                    &mut root.policy,
                                                                    policy,
                                                                    policy.label(),
                                                                );
                                                            }
                                                        });
                                                    ui.checkbox(
                                                        &mut root.smart_excludes,
                                                        "跳过缓存与工具目录",
                                                    );
                                                });
                                                if root.policy == TypePolicy::Custom {
                                                    ui.add_space(4.0);
                                                    ui.add(
                                                        egui::TextEdit::singleline(&mut root.custom)
                                                            .hint_text("后缀用逗号分隔，例如 pdf, docx, rs")
                                                            .desired_width(f32::INFINITY),
                                                    );
                                                }
                                                if root.policy == TypePolicy::Directories {
                                                    ui.label(
                                                        RichText::new("只收录目录，不收录普通文件。")
                                                            .small()
                                                            .color(ACCENT),
                                                    );
                                                }
                                            });
                                        ui.add_space(6.0);
                                    });
                                }
                                if let Some(n) = remove {
                                    wizard.roots.remove(n);
                                }

                                // 三态正文范围模式 + OCR 可选开关
                                ui.add_space(8.0);
                                egui::Frame::new()
                                    .fill(SOFT)
                                    .stroke(Stroke::new(1.0_f32, BORDER))
                                    .corner_radius(8)
                                    .inner_margin(10)
                                    .show(ui, |ui| {
                                        ui.label(
                                            RichText::new("4. 文档正文与压缩包全文检索模式")
                                                .strong()
                                                .color(ACCENT),
                                        );
                                        ui.add_space(4.0);
                                        ui.radio_value(
                                            &mut wizard.content_mode,
                                            ContentScopeMode::FollowName,
                                            "跟随文件名范围（推荐）— 完整同步目录、扩展名白名单与排除项，绝不私自扩大",
                                        );
                                        ui.radio_value(
                                            &mut wizard.content_mode,
                                            ContentScopeMode::Independent,
                                            "独立管理正文范围 — 保持原有独立正文目录，不自动合并文件名目录",
                                        );
                                        ui.radio_value(
                                            &mut wizard.content_mode,
                                            ContentScopeMode::Disabled,
                                            "关闭正文检索 — 仅索引并搜索文件名",
                                        );
                                        if cfg!(target_vendor = "win7") {
                                            ui.small("Win7 兼容版支持可复制文字的办公文档，暂不支持扫描件 OCR 和语义检索。");
                                        } else if wizard.content_mode != ContentScopeMode::Disabled {
                                            ui.add_space(6.0);
                                            ui.checkbox(
                                                &mut wizard.ocr_enabled,
                                                "本地识别图片与 PDF 扫描页（PaddleOCR）",
                                            );
                                            ui.small("优先读取文档文字。首次识别会增加 CPU 与磁盘用量，文件不会上传。");
                                        }
                                    });
                            }
                            WizardStage::Review => {
                                ui.label(
                                    RichText::new(format!(
                                        "配置确认汇总：共 {} 个最终收录目录（不私自扩大到其他磁盘或网络路径）",
                                        wizard.roots.len()
                                    ))
                                    .strong()
                                    .color(INK),
                                );
                                ui.add_space(6.0);
                                let smart_excl_count =
                                    wizard.roots.iter().filter(|r| r.smart_excludes).count();
                                let ocr_short = if wizard.content_mode == ContentScopeMode::Disabled
                                {
                                    "未启用（正文检索已关闭）"
                                } else if wizard.ocr_enabled {
                                    "已开启"
                                } else {
                                    "关闭"
                                };
                                egui::Frame::new()
                                    .fill(SOFT)
                                    .stroke(Stroke::new(1.0_f32, BORDER))
                                    .corner_radius(7)
                                    .inner_margin(egui::Margin::symmetric(10, 7))
                                    .show(ui, |ui| {
                                        ui.label(
                                            RichText::new(format!(
                                                "最终目录：{} 个 · 默认后缀策略：{} · 智能排除：{}/{} 个目录启用 · OCR：{}",
                                                wizard.roots.len(),
                                                wizard.global_policy.label(),
                                                smart_excl_count,
                                                wizard.roots.len(),
                                                ocr_short
                                            ))
                                            .small()
                                            .strong()
                                            .color(ACCENT),
                                        );
                                    });
                                ui.add_space(8.0);
                                for root in &wizard.roots {
                                    egui::Frame::new()
                                        .fill(BACKGROUND)
                                        .stroke(Stroke::new(1.0_f32, BORDER))
                                        .corner_radius(7)
                                        .inner_margin(8)
                                        .show(ui, |ui| {
                                            ui.label(RichText::new(&root.path).color(INK));
                                            ui.label(
                                                RichText::new(format!(
                                                    "{} · {}",
                                                    root.policy.label(),
                                                    if root.smart_excludes {
                                                        "跳过缓存与工具目录"
                                                    } else {
                                                        "包含工具与缓存目录"
                                                    }
                                                ))
                                                .small()
                                                .color(MUTED),
                                            );
                                            if root.policy == TypePolicy::Custom {
                                                ui.label(
                                                    RichText::new(&root.custom)
                                                        .small()
                                                        .color(MUTED),
                                                );
                                            }
                                        });
                                    ui.add_space(5.0);
                                }
                                ui.add_space(6.0);
                                let content_desc = match wizard.content_mode {
                                    ContentScopeMode::FollowName => {
                                        "跟随文件名范围（自动同步路径、类型与排除项，后台自动容错建库）"
                                    }
                                    ContentScopeMode::Independent => {
                                        "独立管理正文范围（保持原有独立正文目录不变）"
                                    }
                                    ContentScopeMode::Disabled => "关闭正文检索（仅搜索文件名）",
                                };
                                ui.label(
                                    RichText::new(format!("正文检索模式：{content_desc}"))
                                        .color(ACCENT),
                                );
                                if wizard.content_mode != ContentScopeMode::Disabled {
                                    ui.label(
                                        RichText::new(format!(
                                            "图片与扫描 PDF 文字识别 (OCR)：{}",
                                            if wizard.ocr_enabled {
                                                "开启（仅补充识别缺文字页，不损失已提取文本）"
                                            } else {
                                                "关闭（扫描件与图片将在状态明细中标明“需 OCR”）"
                                            }
                                        ))
                                        .small()
                                        .color(MUTED),
                                    );
                                }
                                ui.add_space(8.0);
                                ui.label("确认后文件名先可用，正文按后台低干扰策略逐步发布并自动刷新当前查询；不会覆盖您原有的速度偏好。");
                                ui.add_space(6.0);
                                ui.horizontal_wrapped(|ui| {
                                    if matches!(wizard.estimate, Some(WizardEstimate::Running(_))) {
                                        ui.spinner();
                                        ui.label("正在估算所选目录…");
                                        cancel_estimate = ui.button("取消估算").clicked();
                                    } else {
                                        estimate = ui.button("试扫并估算").clicked();
                                        ui.label(
                                            RichText::new("只检查文件信息，不保存范围或索引。")
                                                .small()
                                                .color(MUTED),
                                        );
                                    }
                                });
                                if let Some(WizardEstimate::Ready(result)) = &wizard.estimate {
                                    use scope_estimate::Estimate;
                                    let label = match result {
                                        Ok(Estimate::Measured {
                                            visited,
                                            indexed,
                                            elapsed,
                                        }) => format!(
                                            "试扫检查 {visited} 项，预计收录 {indexed} 项。遍历耗时 {} ms。",
                                            elapsed.as_millis()
                                        ),
                                        Ok(Estimate::Limited { visited, indexed }) => format!(
                                            "达到试扫上限，已检查 {visited} 项、符合范围 {indexed} 项。总量未知。"
                                        ),
                                        Ok(Estimate::Incomplete { visited, indexed }) => format!(
                                            "部分位置不可读，已检查 {visited} 项、符合范围 {indexed} 项。"
                                        ),
                                        Ok(Estimate::Cancelled) => "估算已取消。".into(),
                                        Err(error) => format!("无法估算：{error}"),
                                    };
                                    ui.label(RichText::new(label).small().color(MUTED));
                                }
                                ui.add_space(6.0);
                                ui.label(
                                    RichText::new(format!(
                                        "配置与索引保存到：{}",
                                        self.data_dir.display()
                                    ))
                                    .small()
                                    .color(MUTED),
                                );
                            }
                        });
                    });

                if let Some(error) = &wizard.error {
                    ui.add_space(6.0);
                    egui::ScrollArea::vertical()
                        .max_height(46.0)
                        .id_salt("wizard_error")
                        .show(ui, |ui| {
                            ui.colored_label(ERROR, error);
                        });
                }

                // === 第三段：固定底栏（永远锚定可见，支持键盘 Enter/Esc）===
                ui.add_space(10.0);
                ui.separator();
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(
                            !self.saving,
                            egui::Button::new(
                                if self
                                    .settings
                                    .as_ref()
                                    .is_some_and(|s| s.setup_state == SetupState::Completed)
                                {
                                    "取消修改 (Esc)"
                                } else {
                                    "跳过 / 稍后设置 (Esc)"
                                },
                            ),
                        )
                        .clicked()
                    {
                        defer = true;
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if self.saving {
                            ui.spinner();
                            ui.label("正在校验并保存…");
                        } else {
                            match wizard.stage {
                                WizardStage::Scope => {
                                    if ui.add(primary("下一步 (Enter)")).clicked() {
                                        advance_next = true;
                                    }
                                    if ui.button("上一步").clicked() {
                                        wizard.stage = WizardStage::Welcome;
                                    }
                                }
                                WizardStage::Review => {
                                    if ui.add(primary("保存并开始扫描 (Enter)")).clicked() {
                                        apply = true;
                                    }
                                    if ui.button("返回修改").clicked() {
                                        wizard.stage = WizardStage::Scope;
                                    }
                                }
                                WizardStage::Welcome => {
                                    if ui.add(primary("下一步 (Enter)")).clicked() {
                                        if wizard.roots.is_empty() {
                                            wizard.select_common_dirs();
                                        }
                                        wizard.stage = WizardStage::Scope;
                                    }
                                }
                            }
                        }
                    });
                });
            });
        if advance_next {
            if let Some(previous) = &self.settings {
                match wizard.candidate(previous) {
                    Ok(_) => {
                        wizard.stage = WizardStage::Review;
                        wizard.error = None;
                    }
                    Err(e) => wizard.error = Some(format!("{e:#}")),
                }
            }
        }
        if modal.should_close() && !self.saving {
            defer = true;
        }
        if wizard.stage != WizardStage::Review || apply || defer || cancel_estimate {
            wizard.estimate = None;
        } else if estimate {
            if let Some(result) = self
                .settings
                .as_ref()
                .map(|settings| wizard.candidate(settings))
            {
                match result {
                    Ok(settings) => {
                        wizard.start_estimate(settings, self.data_dir.clone(), ctx.clone())
                    }
                    Err(error) => wizard.error = Some(format!("{error:#}")),
                }
            }
        }
        let candidate = if apply {
            self.settings.as_ref().map(|s| wizard.candidate(s))
        } else {
            None
        };
        self.wizard = Some(wizard);
        if defer {
            self.defer(ctx);
        } else if let Some(candidate) = candidate {
            match candidate {
                Ok(settings) => self.save(ctx, settings, SaveAction::Apply),
                Err(e) => {
                    if let Some(w) = self.wizard.as_mut() {
                        w.error = Some(format!("{e:#}"));
                    }
                }
            }
        }
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let minimized = ctx.input(|i| i.viewport().minimized.unwrap_or(false));
        self.monitor_demand
            .minimized
            .store(minimized, Ordering::Relaxed);
        self.messages(ctx);
        self.desktop_messages(ctx);
        if minimized
            && !self.smoke_test
            && self.screenshot_out.is_none()
            && !self.close_after_save
            && !self.close_after_content
        {
            // 最小化期间不构建整棵界面，也不调度 15s 空转重绘与后台探测；恢复窗口或后台授权变更会主动唤醒。
            return;
        }
        // 窗口从最小化恢复后，补执行最小化期间推迟的外部变更重载。
        if self.deferred_external_reload {
            self.deferred_external_reload = false;
            self.reload_internal(ctx, false, true);
        }
        let now_bulk = is_watch_bulk_sync(self.watch_status.as_ref(), current_unix_secs());
        if self.last_bulk_sync && !now_bulk {
            // 批量补扫刚结束（bulk_sync: true -> false）：为静止等待刷新的查询自动刷新一次。
            if !self.content_tab
                && self.inline_content.stale_updates_available
                && !self.query.trim().is_empty()
                && !self.inline_content.is_busy()
            {
                self.capture_selection_path();
                self.inline_content.refresh_now();
            }
        }
        self.last_bulk_sync = now_bulk;
        self.execute_pending_auto_refresh();
        if self.search_due.is_some_and(|due| Instant::now() >= due) && !self.loading {
            self.run_search(ctx);
        }
        self.ensure_name_dirs_if_needed(ctx);
        self.content.update(
            &self.data_dir,
            ctx,
            self.view == View::Main && self.content_tab,
            now_bulk,
        );
        if ui_trace_file().is_some() {
            if let Some((generation, hits_count)) = self.content.take_fresh_paint_trace() {
                let trace_key = UiPaintKey {
                    generation,
                    hits_count,
                    query: None,
                };
                if self.last_traced_content_key != Some(trace_key) {
                    self.pending_content_paint_trace = Some(trace_key);
                }
            }
        }
        // 写入完成后由后台轮询读取并发布新版本。
        self.content.take_build_finished();
        if self.inline_content.poll(&self.data_dir, ctx) {
            self.reconcile_selection_and_previews_after_content_update();
            if ui_trace_file().is_some() && self.inline_content.error.is_none() {
                let trace_key = UiPaintKey {
                    generation: self.inline_content.last_generation,
                    hits_count: self.inline_content.total,
                    query: self.query_search_stamp,
                };
                if self.last_traced_content_key != Some(trace_key) {
                    self.pending_content_paint_trace = Some(trace_key);
                }
            }
        }
        if self.select_first && self.selected.is_none() {
            self.ensure_default_selection();
        }
        self.sync_live_preview(ctx);
        if self.is_meta_publish_recovering() {
            ctx.request_repaint_after(Duration::from_millis(500));
        }
        if self.system_status_updated.elapsed() >= IDLE_REPAINT_INTERVAL {
            self.refresh_system_status(ctx);
        }
        #[cfg(windows)]
        if let Some(deadline) = self.focus_native_until {
            if Instant::now() >= deadline
                || self
                    .native_window
                    .is_none_or(desktop::windows::focus_from_gesture)
            {
                self.focus_native_until = None;
            } else {
                ctx.request_repaint_after(Duration::from_millis(32));
            }
        }
        let ime_active = self.ime_active_this_frame(ctx);
        match self.view {
            View::Main => {
                self.header(ctx);
                self.content.render_archive_export(ctx);
                self.footer(ctx);
                if self.content_tab {
                    self.content_panel(ctx);
                } else {
                    if self.show_sidebar {
                        self.sidebar(ctx);
                    }
                    if is_live_preview_panel_visible(
                        self.show_live_preview,
                        ctx.content_rect().width(),
                    ) {
                        self.live_preview_panel(ctx);
                    }
                    self.main_panel(ctx);
                    self.activity_panel(ctx);
                    self.preview_dialog(ctx);
                    self.connectors.show(ctx);
                }
                if self.carriers.show(ctx, &self.data_dir) {
                    self.reload(ctx, false);
                }
                self.wizard(ctx);
                self.coverage_modal(ctx);
                self.utility.show(ctx, &self.data_dir);
                let can_rebuild = !self.loading
                    && !self.saving
                    && self.scan_cancel.is_none()
                    && self.wizard.is_none()
                    && self.settings.as_ref().is_some_and(|s| !s.roots.is_empty());
                if self.diagnostics.show(
                    ctx,
                    &self.data_dir,
                    self.settings.as_ref(),
                    self.index.as_ref().map(|index| index.generation()),
                    self.scan_progress.as_ref(),
                    can_rebuild,
                ) {
                    self.scan(ctx);
                }
            }
            View::Quick => self.quick_panel(ctx, ime_active),
        }

        // UI 帧构建计时为本进程启动后的毫秒。查询 ID 和调度时间均为匿名且只在本进程内可配对。
        if let Some(trace_path) = ui_trace_file() {
            if let Some(trace_key) = self.pending_name_paint_trace.take() {
                append_ui_first_paint_trace_to(trace_path, "name", trace_key);
                self.last_traced_name_key = Some(trace_key);
            }
            if let Some(trace_key) = self.pending_content_paint_trace.take() {
                append_ui_first_paint_trace_to(trace_path, "content", trace_key);
                self.last_traced_content_key = Some(trace_key);
            }
        }

        // 原生 GPU 帧缓冲截图导出（`--screenshot-out <PATH>`）
        if let Some(out_path) = self.screenshot_out.clone() {
            if !self.screenshot_saved {
                let captured = ctx.input(|input| {
                    input.events.iter().find_map(|event| match event {
                        egui::Event::Screenshot { image, .. } => Some(image.clone()),
                        _ => None,
                    })
                });
                if let Some(image) = captured {
                    if let Some(parent) = out_path.parent().filter(|p| !p.as_os_str().is_empty()) {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    if let Err(err) = image::save_buffer(
                        &out_path,
                        image.as_raw(),
                        image.width() as u32,
                        image.height() as u32,
                        image::ColorType::Rgba8,
                    ) {
                        eprintln!("XS_UI_SCREENSHOT_ERROR: {err}");
                    } else {
                        eprintln!(
                            "XS_UI_SCREENSHOT_OK: {} ({}x{})",
                            out_path.display(),
                            image.width(),
                            image.height()
                        );
                    }
                    self.screenshot_saved = true;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                } else if !self.screenshot_requested {
                    let preview_loading =
                        matches!(self.live_preview, LivePreviewState::Loading { .. });
                    let ready_to_shoot = !self.loading
                        && !self.searching
                        && !self.inline_content.is_busy()
                        && !preview_loading;
                    let min_delay_met = self.started.elapsed() >= self.screenshot_delay;
                    let hard_deadline_met = self.started.elapsed()
                        >= self.screenshot_delay + Duration::from_millis(2500);
                    if (min_delay_met && ready_to_shoot) || hard_deadline_met {
                        self.screenshot_requested = true;
                        self.screenshot_requested_at = Some(Instant::now());
                        ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(
                            egui::UserData::default(),
                        ));
                    }
                    ctx.request_repaint_after(Duration::from_millis(50));
                } else if self
                    .screenshot_requested_at
                    .is_some_and(|t| t.elapsed() >= Duration::from_secs(4))
                {
                    eprintln!("XS_UI_SCREENSHOT_TIMEOUT: 未收到帧缓冲截图事件");
                    self.screenshot_saved = true;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                } else {
                    ctx.request_repaint_after(Duration::from_millis(50));
                }
            }
        }

        if self.loading
            || self.searching
            || self.name_dirs_building_generation.is_some()
            || self.inline_content.is_busy()
            || self.content.is_rebuilding()
            || matches!(self.live_preview, LivePreviewState::Loading { .. })
            || self.scan_cancel.is_some()
            || self.saving
            || self.search_due.is_some()
            || self.pending_auto_refresh_due.is_some()
            || self.smoke_test
            || (self.screenshot_out.is_some() && !self.screenshot_saved)
        {
            // 加载、查询和预览工作线程在状态变化时主动唤醒 UI。
            // 没有防抖截止时间时降低兜底轮询频率，尤其避免长时间补扫中的连续整帧绘制。
            // 索引加载完成自带唤醒。加载时已到期的名称请求不能导致每 8ms 空转重绘。
            let name_due = self.search_due.filter(|_| !self.loading);
            let due = name_due
                .into_iter()
                .chain(self.pending_auto_refresh_due)
                .min();
            let delay = due.map_or(Duration::from_millis(250), |due| {
                due.saturating_duration_since(Instant::now())
                    .clamp(Duration::from_millis(8), Duration::from_millis(250))
            });
            ctx.request_repaint_after(delay);
        } else if !ctx.input(|i| i.viewport().minimized.unwrap_or(false)) {
            // 宿主命令、用户输入与索引发布均立即唤醒，静止态放宽至 15s 兜底重绘以压低空载 CPU。
            ctx.request_repaint_after(IDLE_REPAINT_INTERVAL);
        }
        if self.smoke_test && !self.smoke_exit_requested {
            if self.content_tab && self.content.first_preview().is_some() {
                let first = self.content_smoke_since.get_or_insert_with(Instant::now);
                if first.elapsed() >= Duration::from_millis(120) {
                    self.smoke_exit_requested = true;
                    eprintln!("XS_UI_CONTENT_SMOKE_OK cjk_font={}", self.cjk_font);
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            } else if self.started.elapsed()
                >= Duration::from_secs(if self.content_tab { 15 } else { 5 })
            {
                self.smoke_exit_requested = true;
                if self.content_tab {
                    eprintln!(
                        "XS_UI_CONTENT_SMOKE_FAILED: {}",
                        self.content.error().unwrap_or("没有已验证的正文预览")
                    );
                } else {
                    eprintln!("XS_UI_SMOKE_OK: native window rendered");
                }
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
        if ctx.input(|i| i.viewport().close_requested()) {
            if !self.screenshot_saved
                && (self.content.building()
                    || needs_defer_on_close(self.settings.as_ref(), self.wizard.is_some()))
            {
                self.request_close(ctx);
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            } else if !self.close_notified {
                self.close_notified = true;
                self.emit_desktop(&RendererMessage::Closing);
            }
        }
        if self.close_after_save && !self.saving && self.wizard.is_none() {
            self.close_after_save = false;
            self.request_close(ctx);
        }
        if self.close_after_content && !self.content.building() {
            self.close_after_content = false;
            self.request_close(ctx);
        }
    }
}
impl Drop for App {
    fn drop(&mut self) {
        self.monitor_stop.store(true, Ordering::Relaxed);
        self.cancel_query();
        if let Some(cancel) = self.scan_cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
    }
}

fn needs_defer_on_close(settings: Option<&Settings>, wizard_open: bool) -> bool {
    wizard_open && settings.is_some_and(|s| s.setup_state != SetupState::Completed)
}

fn read_font(mut file: std::fs::File) -> Result<Vec<u8>> {
    const LIMIT: u64 = 64 * 1024 * 1024;
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file() && metadata.len() <= LIMIT,
        "字体必须是小于 64 MiB 的本地常规文件。"
    );
    let mut bytes = Vec::new();
    (&mut file).take(LIMIT + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 <= LIMIT, "字体超过大小限制。");
    let face =
        ttf_parser::Face::parse(&bytes, 0).map_err(|_| anyhow::anyhow!("无法识别字体格式"))?;
    ensure!(
        face.glyph_index('寻').is_some() && face.glyph_index('枢').is_some(),
        "字体缺少简体中文字符"
    );
    Ok(bytes)
}
fn read_requested_font(path: &Path) -> Result<Vec<u8>> {
    let file = xs_platform::open_local_read(path)
        .context("--font 只允许安全的本机字体文件，禁止网络路径和符号链接")?;
    read_font(file)
}

fn configure_ui(ctx: &egui::Context, requested_font: Option<Vec<u8>>) -> bool {
    let candidates = [
        "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/truetype/noto/NotoSansSC-Regular.ttf",
        "/usr/share/fonts/truetype/wqy/wqy-microhei.ttc",
        "C:\\Windows\\Fonts\\msyh.ttc",
        "C:\\Windows\\Fonts\\simhei.ttf",
        "/System/Library/Fonts/PingFang.ttc",
    ];
    // These fixed OS font locations are trusted application resources. Any
    // user-provided --font has already passed the strict local descriptor guard.
    let font = requested_font.or_else(|| {
        candidates
            .iter()
            .find_map(|path| read_font(std::fs::File::open(path).ok()?).ok())
    });
    let cjk_font = font.is_some();
    if let Some(bytes) = font {
        let mut fonts = egui::FontDefinitions::default();
        fonts
            .font_data
            .insert("local-cjk".into(), egui::FontData::from_owned(bytes).into());
        fonts
            .families
            .get_mut(&egui::FontFamily::Proportional)
            .unwrap()
            .insert(0, "local-cjk".into());
        fonts
            .families
            .get_mut(&egui::FontFamily::Monospace)
            .unwrap()
            .push("local-cjk".into());
        ctx.set_fonts(fonts);
    }
    ctx.set_theme(egui::Theme::Light);
    let mut style = (*ctx.style_of(egui::Theme::Light)).clone();
    style.spacing.item_spacing = Vec2::new(8.0, 6.0);
    style.spacing.button_padding = Vec2::new(11.0, 6.0);
    style
        .text_styles
        .insert(egui::TextStyle::Body, FontId::proportional(13.5));
    style
        .text_styles
        .insert(egui::TextStyle::Button, FontId::proportional(13.0));
    style
        .text_styles
        .insert(egui::TextStyle::Small, FontId::proportional(12.0));
    ctx.set_style_of(egui::Theme::Light, style);
    configure_visuals(ctx, false);
    cjk_font
}

fn configure_visuals(ctx: &egui::Context, high_contrast: bool) {
    let mut visuals = egui::Visuals::light();
    let edge = if high_contrast {
        Color32::BLACK
    } else {
        ACCENT
    };
    let border = if high_contrast {
        Color32::BLACK
    } else {
        BORDER
    };
    let stroke = if high_contrast { 2.0_f32 } else { 1.0_f32 };
    visuals.override_text_color = Some(if high_contrast { Color32::BLACK } else { INK });
    visuals.panel_fill = SURFACE;
    visuals.window_fill = SURFACE;
    visuals.window_stroke = Stroke::new(stroke, border);
    visuals.selection.bg_fill = SOFT;
    visuals.selection.stroke = Stroke::new(stroke, edge);
    visuals.widgets.inactive.bg_fill = CANVAS;
    visuals.widgets.inactive.weak_bg_fill = Color32::TRANSPARENT;
    visuals.widgets.inactive.bg_stroke = Stroke::new(stroke, border);
    visuals.widgets.hovered.bg_fill = SOFT;
    visuals.widgets.hovered.weak_bg_fill = SOFT;
    visuals.widgets.hovered.bg_stroke = Stroke::new(stroke, edge);
    visuals.widgets.active.bg_fill = SOFT;
    visuals.widgets.active.weak_bg_fill = SOFT;
    visuals.widgets.active.bg_stroke = Stroke::new(stroke, edge);
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(stroke, border);
    ctx.set_visuals_of(egui::Theme::Light, visuals);
}
fn primary(text: &str) -> egui::Button<'_> {
    egui::Button::new(RichText::new(text).color(Color32::WHITE))
        .fill(ACCENT)
        .corner_radius(7)
}
fn magnifier(ui: &mut egui::Ui, size: f32, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(size), egui::Sense::hover());
    let center = rect.min + Vec2::splat(size * 0.4);
    let radius = size * 0.27;
    let stroke = Stroke::new((size * 0.055).max(1.4), color);
    ui.painter().circle_stroke(center, radius, stroke);
    ui.painter().line_segment(
        [
            center + Vec2::splat(radius * std::f32::consts::FRAC_1_SQRT_2),
            rect.min + Vec2::splat(size * 0.88),
        ],
        stroke,
    );
}
fn empty_state(ui: &mut egui::Ui, title: &str, detail: &str, spinner: bool) {
    ui.add_space(45.0);
    ui.vertical_centered(|ui| {
        if spinner {
            ui.spinner();
        } else {
            magnifier(ui, 48.0, Color32::from_rgb(155, 178, 185));
        }
        ui.add_space(13.0);
        ui.label(RichText::new(title).size(19.0).strong().color(INK));
        ui.add_space(9.0);
        ui.label(RichText::new(detail).size(13.0).color(MUTED));
        ui.add_space(18.0);
    });
}
fn shorten(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_owned()
    } else {
        format!(
            "{}…",
            text.chars().take(max.saturating_sub(1)).collect::<String>()
        )
    }
}
fn size_label(size: u64) -> String {
    if size < 1024 {
        format!("{size} B")
    } else if size < 1024 * 1024 {
        format!("{:.1} KB", size as f64 / 1024.0)
    } else if size < 1024 * 1024 * 1024 {
        format!("{:.1} MB", size as f64 / (1024.0 * 1024.0))
    } else {
        format!("{:.1} GB", size as f64 / (1024.0 * 1024.0 * 1024.0))
    }
}
fn result_actions(ui: &mut egui::Ui, hit: &xs_core::SearchHit, menu: bool) -> Option<ResultAction> {
    let local = hit.source == "local";
    let mut action = None;
    for (candidate, label, enabled) in [
        (ResultAction::Open, "打开", local),
        (ResultAction::OpenParent, "所在文件夹", local),
        (ResultAction::CopyPath, "复制路径", true),
        (ResultAction::Preview, "预览 (Space)", local && !hit.is_dir),
        (ResultAction::QuickSwitch, "跳转对话框 (Ctrl+G)", local),
    ] {
        let button = if menu || !matches!(candidate, ResultAction::Open) {
            egui::Button::new(label)
        } else {
            primary(label)
        };
        if ui.add_enabled(enabled, button).clicked() {
            action = Some(candidate);
        }
    }
    action
}

enum PreviewFormat {
    Text { ext: String },
    Image(image::ImageFormat),
    RichDocument(String),
    MetadataOnly,
}

fn preview_format(path: &Path) -> PreviewFormat {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    match ext.as_str() {
        "txt" | "csv" | "tsv" => PreviewFormat::Text { ext },
        "png" => PreviewFormat::Image(image::ImageFormat::Png),
        "jpg" | "jpeg" => PreviewFormat::Image(image::ImageFormat::Jpeg),
        _ if xs_content::supports_extension(&ext, false) => PreviewFormat::RichDocument(ext),
        _ => PreviewFormat::MetadataOnly,
    }
}

fn document_type_label(ext: &str) -> &'static str {
    match ext {
        "ofd" => "国标版式公文 (OFD)",
        "pdf" => "便携式版式文档 (PDF)",
        "docx" | "doc" | "wps" | "odt" => "文字处理公文文档",
        "xlsx" | "xls" | "xlsm" | "xlsb" | "xlt" | "xltm" | "xltx" | "et" | "ett" | "ods"
        | "ots" | "csv" | "tsv" => "电子表格与数据表",
        "pptx" | "ppt" | "pptm" | "pps" | "ppsx" | "ppsm" | "pot" | "potx" | "potm" | "dps"
        | "dpt" | "odp" | "otp" => "演示文稿",
        "rtf" => "富文本文档 (RTF)",
        "eml" => "电子邮件归档 (EML)",
        "epub" => "电子书文档 (EPUB)",
        "mht" | "mhtml" => "网页归档 (MHT)",
        "zip" | "7z" | "rar" | "tar" | "gz" | "tgz" | "cab" | "iso" => "压缩归档包",
        "png" | "jpg" | "jpeg" | "webp" | "bmp" | "tif" | "tiff" => "扫描件/图片",
        _ => "本地文件",
    }
}

/// 渲染原版寻枢图标（圆角 PNG 纹理）；极端解码失败时回退细圆点，绝不回退粗糙方块文字。
fn render_app_icon(ui: &mut egui::Ui, tex: Option<&egui::TextureHandle>, size: f32) {
    if let Some(tex) = tex {
        ui.add(
            egui::Image::new(tex)
                .fit_to_exact_size(Vec2::splat(size))
                .corner_radius((size * 0.22).round()),
        );
    } else {
        let (rect, _) = ui.allocate_exact_size(Vec2::splat(size), egui::Sense::hover());
        ui.painter()
            .circle_filled(rect.center(), size * 0.42, ACCENT);
    }
}

/// 快捷搜索浮窗中的两行高密度文件命中行。
fn render_quick_file_row(
    ui: &mut egui::Ui,
    hit: &xs_core::SearchHit,
    query: &str,
    source_badge: &str,
    is_carrier: bool,
    selected: bool,
) -> egui::Response {
    let (rect, response) =
        ui.allocate_exact_size(Vec2::new(ui.available_width(), 46.0), egui::Sense::click());
    ui.painter().rect_filled(
        rect.shrink2(Vec2::new(0.0, 1.0)),
        7.0,
        if selected {
            SOFT
        } else if response.hovered() {
            CANVAS
        } else {
            SURFACE
        },
    );
    if selected {
        ui.painter().rect_stroke(
            rect.shrink2(Vec2::new(0.5, 1.5)),
            7.0,
            Stroke::new(1.0_f32, ACCENT),
            egui::StrokeKind::Inside,
        );
    }
    let meta = if is_carrier {
        format!(
            "{} · {}",
            if hit.is_dir {
                "文件夹".into()
            } else {
                size_label(hit.size)
            },
            source_badge
        )
    } else if hit.is_dir {
        "文件夹".to_owned()
    } else {
        size_label(hit.size)
    };
    let right_reserve = if is_carrier { 170.0 } else { 96.0 };
    let text_left = rect.left() + 10.0;
    let clip = egui::Rect::from_min_size(
        egui::pos2(text_left, rect.top()),
        Vec2::new((rect.width() - right_reserve).max(100.0), rect.height()),
    );
    let painter = ui.painter().with_clip_rect(clip.intersect(ui.clip_rect()));
    painter.galley(
        egui::pos2(text_left, rect.top() + 7.0),
        painter.layout_job(name_highlight(&hit.name, query)),
        INK,
    );
    painter.text(
        egui::pos2(text_left, rect.top() + 26.0),
        egui::Align2::LEFT_TOP,
        &hit.path,
        FontId::proportional(11.5),
        MUTED,
    );
    ui.painter().text(
        egui::pos2(rect.right() - 10.0, rect.top() + 14.0),
        egui::Align2::RIGHT_TOP,
        meta,
        FontId::proportional(11.5),
        if is_carrier { ACCENT } else { MUTED },
    );
    response.on_hover_text(&hit.path)
}

/// 融合正文命中行的右键上下文菜单：归档成员诚实区分「打开归档包」与「复制包内路径」，DOCX 辅助部件按原文档处理。
fn content_hit_context_actions(
    ui: &mut egui::Ui,
    hit: &xs_content::ContentHit,
) -> Option<ResultAction> {
    let is_archive = content::is_archive_member_location(&hit.path, &hit.location);
    let mut chosen = None;
    if ui
        .button(if is_archive {
            "打开归档包"
        } else {
            "打开"
        })
        .clicked()
    {
        chosen = Some(ResultAction::Open);
    }
    if ui.button("所在文件夹").clicked() {
        chosen = Some(ResultAction::OpenParent);
    }
    if is_archive {
        if xs_content::can_export_archive_office_member(&hit.path, &hit.location) {
            if ui
                .button("提取此文件")
                .on_hover_text("仅提取选中的办公文档，不解压整个归档包")
                .clicked()
            {
                chosen = Some(ResultAction::ExtractArchiveMember);
            }
        } else {
            ui.add_enabled(false, egui::Button::new("提取此文件"))
                .on_disabled_hover_text(content::archive_extract_unsupported_reason(
                    &hit.path,
                    &hit.location,
                ));
        }
        if ui.button("复制包内路径").clicked() {
            chosen = Some(ResultAction::CopyArchiveMember);
        }
    } else if ui.button("复制路径").clicked() {
        chosen = Some(ResultAction::CopyPath);
    }
    if ui.button("放大预览 (Space)").clicked() {
        chosen = Some(ResultAction::Preview);
    }
    chosen
}

/// 提取融合正文命中的同名文件区分元信息：父目录名、简明修改时间与命中来源标签。
#[derive(Clone, Debug, PartialEq, Eq)]
struct InlineHitMeta {
    parent_dir: String,
    modified_text: String,
    source_label: &'static str,
}

fn format_inline_hit_meta(
    path: &str,
    location: &xs_content::Location,
    modified: i64,
) -> InlineHitMeta {
    let p = Path::new(path);
    let parent_dir = p
        .parent()
        .and_then(|dir| {
            dir.file_name()
                .and_then(|n| n.to_str())
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .or_else(|| {
                    let s = dir.to_string_lossy();
                    (!s.is_empty()).then(|| s.into_owned())
                })
        })
        .unwrap_or_default();
    let modified_text = format_unix_timestamp(modified);
    let source_label = content::hit_source_label(path, location);
    InlineHitMeta {
        parent_dir,
        modified_text,
        source_label,
    }
}

/// 快捷搜索与主窗口共享的融合正文命中行（紧凑单行截断头部：文件名 + 来源 + 部分收录 + 涉密/文号 + 位置元信息 + 2 行暖黄高亮摘录）。
fn render_inline_content_row(
    ui: &mut egui::Ui,
    hit: &xs_content::ContentHit,
    selected: bool,
) -> egui::Response {
    let name = content::result_title(hit);
    let loc = content::format_hit_location(&hit.path, &hit.location);
    let meta = format_inline_hit_meta(&hit.path, &hit.location, hit.revision().modified.seconds);
    let is_archive = content::is_archive_member_location(&hit.path, &hit.location);
    let doc_no = hit.gov.as_ref().and_then(|g| g.doc_no.as_deref());
    let sensitive = hit
        .gov
        .as_ref()
        .is_some_and(|g| g.sensitivity.is_sensitive());
    let partial_warn = hit
        .partial_warning
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let fill = if selected {
        SOFT
    } else if sensitive {
        Color32::from_rgb(255, 245, 245)
    } else {
        CANVAS
    };
    let stroke = if selected {
        Stroke::new(1.0_f32, ACCENT)
    } else {
        Stroke::new(1.0_f32, BORDER)
    };
    let inner = egui::Frame::new()
        .fill(fill)
        .stroke(stroke)
        .corner_radius(7)
        .inner_margin(egui::Margin::symmetric(9, 5))
        .show(ui, |ui| {
            let row_w = ui.available_width().max(120.0);
            ui.set_width(row_w);
            // 头部收紧为严格单行截断，防止折成多行挤占 1040×700 下第二条卡片的可视空间。
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 5.0;
                let title_max_w = (row_w * 0.52).max(160.0);
                ui.scope(|ui| {
                    ui.set_max_width(title_max_w);
                    ui.add(
                        egui::Label::new(RichText::new(name).size(13.0).strong().color(INK))
                            .truncate(),
                    );
                });
                egui::Frame::new()
                    .fill(SOFT)
                    .corner_radius(4)
                    .inner_margin(egui::Margin::symmetric(4, 1))
                    .show(ui, |ui| {
                        ui.label(RichText::new(meta.source_label).size(10.5).color(ACCENT));
                    });
                if let Some(warn) = partial_warn {
                    egui::Frame::new()
                        .fill(Color32::from_rgb(255, 245, 232))
                        .corner_radius(4)
                        .inner_margin(egui::Margin::symmetric(4, 1))
                        .show(ui, |ui| {
                            ui.label(
                                RichText::new("部分收录")
                                    .size(10.5)
                                    .color(Color32::from_rgb(164, 96, 0)),
                            );
                        })
                        .response
                        .on_hover_text(warn);
                }
                if sensitive {
                    ui.label(RichText::new("涉密").size(10.5).strong().color(ERROR));
                }
                if let Some(no) = doc_no {
                    ui.label(RichText::new(no).size(11.0).strong().color(ACCENT));
                }
                let mut tail_parts: Vec<&str> = Vec::with_capacity(3);
                if !meta.parent_dir.is_empty() {
                    tail_parts.push(&meta.parent_dir);
                }
                if !meta.modified_text.is_empty() {
                    tail_parts.push(&meta.modified_text);
                }
                tail_parts.push(&loc);
                let tail_text = tail_parts.join(" · ");
                ui.add(
                    egui::Label::new(RichText::new(tail_text).size(11.0).color(MUTED)).truncate(),
                );
            });
            ui.add_space(2.0);
            // 中央列表只显示最多 2 行摘要，避免换行很多的源码或表格挤掉其余结果。
            let mut snippet = content::highlight_snippet_job(hit, 12.0);
            snippet.wrap.max_rows = 2;
            ui.label(snippet);
        });
    let mut hover_lines = vec![hit.path.clone()];
    if is_archive {
        hover_lines.push("双击打开归档包 · 右键或预览提取单文件".to_owned());
    }
    if let Some(warn) = partial_warn {
        hover_lines.push(format!("部分收录：{warn}"));
    }
    inner
        .response
        .interact(egui::Sense::click())
        .on_hover_text(hover_lines.join("\n"))
}

fn resolve_default_selection(items: &[Selection], current: Option<Selection>) -> Option<Selection> {
    if items.is_empty() {
        return None;
    }
    if let Some(sel) = current {
        if items.contains(&sel) {
            return Some(sel);
        }
    }
    Some(items[0])
}

fn next_unified_selection(
    items: &[Selection],
    current: Option<Selection>,
    down: bool,
) -> Option<Selection> {
    if items.is_empty() {
        return None;
    }
    let idx = current.and_then(|sel| items.iter().position(|item| *item == sel));
    let next_idx = if down {
        idx.map_or(0, |i| (i + 1).min(items.len() - 1))
    } else {
        idx.unwrap_or(0).saturating_sub(1)
    };
    Some(items[next_idx])
}

fn format_ancestor_token(path: &str) -> String {
    if path.chars().any(char::is_whitespace) {
        format!("ancestor:\"{path}\"")
    } else {
        format!("ancestor:{path}")
    }
}

fn strip_ancestor_tokens(query: &str) -> String {
    let mut out = Vec::new();
    let mut chars = query.chars().peekable();
    while let Some(&c) = chars.peek() {
        if c.is_whitespace() {
            chars.next();
            continue;
        }
        let mut token = String::new();
        let mut in_quotes = false;
        for ch in chars.by_ref() {
            if ch == '"' {
                in_quotes = !in_quotes;
                token.push(ch);
            } else if ch.is_whitespace() && !in_quotes {
                break;
            } else {
                token.push(ch);
            }
        }
        if !token.to_ascii_lowercase().starts_with("ancestor:") {
            out.push(token);
        }
    }
    out.join(" ")
}

/// 跨平台识别本地绝对路径（Windows 盘符路径 `C:\...` / `C:/...` 或 Unix `/...`）。
fn looks_like_absolute_path(path: &str) -> bool {
    let p = path.trim();
    if p.is_empty() {
        return false;
    }
    let bytes = p.as_bytes();
    let is_win_drive = bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/');
    is_win_drive || Path::new(p).is_absolute()
}

/// 剥离仅文件名引擎理解的前缀过滤词，提取适合送入 `content-serve` 的纯正文查询语句（委托给 `query_plan` 单一事实源）。
fn sanitize_content_query(raw: &str) -> String {
    query_plan::build_unified_query_plan(&query_plan::QueryPlanInput {
        raw_query: raw,
        filter: Filter::All,
        workspace: WorkspacePreset::All,
        smart_mode: false,
        content_enabled: true,
        quick_view: false,
        quick_content_only: false,
        match_scope: MatchScope::Document,
        name_roots: &[],
        content_roots: &[],
        enforce_authorized_roots: false,
    })
    .clean_content_query
}

/// 统一计算快捷搜索与主搜索框的双通道正文融合计划（测试用快捷入口，底层完全复用 `query_plan`）。
#[cfg(test)]
fn plan_inline_content_search(
    raw_query: &str,
    content_enabled: bool,
    quick_view: bool,
    quick_content_only: bool,
    workspace_is_dupe: bool,
) -> Option<InlineContentPlan> {
    let plan = query_plan::build_unified_query_plan(&query_plan::QueryPlanInput {
        raw_query,
        filter: Filter::All,
        workspace: if workspace_is_dupe {
            WorkspacePreset::Duplicates
        } else {
            WorkspacePreset::All
        },
        smart_mode: true,
        content_enabled,
        quick_view,
        quick_content_only,
        match_scope: MatchScope::Document,
        name_roots: &[],
        content_roots: &[],
        enforce_authorized_roots: false,
    });
    if !plan.should_run_content {
        return None;
    }
    Some(InlineContentPlan {
        query: plan.clean_content_query.clone(),
        content_only: plan.content_only,
        limit: plan.content_limit,
        path_prefixes: plan.content_path_prefixes(),
        ext_filter: plan.ext_filter,
        file_filter: plan.file_filter,
    })
}

/// 格式化搜索框右侧的真实分通道耗时统计：
/// - 严禁拿文件名毫秒数冒充总耗时；
/// - 正文仍在查询中时绝不显示“正文 0”，而是明确展示 `正文检索中…`；
/// - 双通道均完成时分别展示：`文件 2 (0.3 ms) · 正文 5 (4.2 ms)`；
/// - 仅正文模式：`正文 5 篇 (4.2 ms)`。
#[allow(clippy::too_many_arguments)]
fn format_channel_stats(
    file_searching: bool,
    content_loading: bool,
    content_active: bool,
    content_completed: bool,
    dupe_report: Option<&DupeReport>,
    file_results: Option<&SearchResponse>,
    content_total: usize,
    content_elapsed_ms: Option<f64>,
    content_only: bool,
) -> String {
    if let Some(report) = dupe_report {
        return if report.strategy == DupeStrategy::SizeAndSha256 {
            format!("{} 组已确认重复", report.groups.len())
        } else {
            format!("{} 组候选（未校验内容）", report.groups.len())
        };
    }
    if content_only {
        if content_loading {
            return "正文检索中…".to_owned();
        }
        if !content_completed {
            return String::new();
        }
        return match content_elapsed_ms {
            Some(ms) => format!("正文 {content_total} 篇 ({ms:.1} ms)"),
            None => format!("正文 {content_total} 篇"),
        };
    }
    if file_searching && file_results.is_none() {
        return if content_loading {
            "文件与正文检索中…".to_owned()
        } else {
            "文件检索中…".to_owned()
        };
    }
    let file_part = file_results.map(|r| {
        let prefix = if r.complete { "" } else { "≥" };
        format!("文件 {prefix}{} ({:.1} ms)", r.total, r.elapsed_ms)
    });
    let content_part = if content_loading {
        Some("正文检索中…".to_owned())
    } else if (content_active && content_completed) || content_total > 0 {
        Some(match content_elapsed_ms {
            Some(ms) => format!("正文 {content_total} ({ms:.1} ms)"),
            None => format!("正文 {content_total}"),
        })
    } else {
        None
    };

    match (file_part, content_part) {
        (Some(f), Some(c)) => format!("{f} · {c}"),
        (Some(f), None) => f,
        (None, Some(c)) => c,
        (None, None) => String::new(),
    }
}

/// 查重总览容量措辞：严格区分「仅按大小/名称候选，未校验内容」与「SHA-256 已确认物理重复」。
fn dupe_summary_label(
    strategy: DupeStrategy,
    group_count: usize,
    file_count: usize,
    bytes: u64,
) -> String {
    match strategy {
        DupeStrategy::SizeAndSha256 => format!(
            "SHA-256 已确认物理重复 · 共 {} 组 · {} 个文件 · 可释放 {}",
            group_count,
            file_count,
            size_label(bytes)
        ),
        DupeStrategy::Size => format!(
            "潜在重复候选（仅按大小分组，未校验内容，预计上限约 {}）· 共 {} 组 · {} 个候选",
            size_label(bytes),
            group_count,
            file_count
        ),
        DupeStrategy::Name => format!(
            "潜在重复候选（仅按名称分组，未校验内容，预计上限约 {}）· 共 {} 组 · {} 个候选",
            size_label(bytes),
            group_count,
            file_count
        ),
    }
}

/// 查重单组容量标签。
fn dupe_group_size_label(strategy: DupeStrategy, bytes: u64) -> String {
    match strategy {
        DupeStrategy::SizeAndSha256 => format!("SHA-256 已确认 · 可释放 {}", size_label(bytes)),
        DupeStrategy::Size | DupeStrategy::Name => {
            format!("候选空间上限约 {}（未校验内容）", size_label(bytes))
        }
    }
}

/// 从搜索框提取用于右侧实时预览栏正文暖黄高亮的纯关键词列表。
fn extract_highlight_terms(raw_query: &str) -> Vec<String> {
    let base = extract_content_prefix(raw_query).unwrap_or(raw_query);
    let clean = sanitize_content_query(base);
    let mut terms = Vec::new();
    for raw_tok in clean.split_whitespace() {
        let tok = raw_tok.trim_matches(|c| matches!(c, '"' | '<' | '>' | '(' | ')' | '!'));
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

fn format_unix_timestamp(secs: i64) -> String {
    if secs <= 0 {
        return String::new();
    }
    xs_platform::compliance::format_datetime(secs)
        .get(..16)
        .unwrap_or_default()
        .to_owned()
}

fn current_explorer_paths() -> Vec<PathBuf> {
    #[cfg(windows)]
    {
        desktop::windows::list_open_explorer_paths()
    }
    #[cfg(not(windows))]
    {
        Vec::new()
    }
}

/// 解析 `hit.source`，将离线物理载体格式化为清晰的中文徽章（如 `离线载体: 3号政务U盘`）。
fn format_source_badge(source: &str) -> (String, bool) {
    if source == "local" {
        return ("本地".into(), false);
    }
    if let Some(badge) = xs_core::format_carrier_badge(source) {
        let label = badge
            .strip_prefix("[离线载体] ")
            .map(|rest| format!("离线载体: {rest}"))
            .unwrap_or(badge);
        return (label, true);
    }
    ("离线目录".into(), false)
}

/// 提取统一搜索框中的 `c:` 正文跳转前缀（兼容大小写与中文冒号）。
fn extract_content_prefix(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    trimmed
        .strip_prefix("c:")
        .or_else(|| trimmed.strip_prefix("C:"))
        .or_else(|| trimmed.strip_prefix("c："))
        .or_else(|| trimmed.strip_prefix("C："))
        .map(str::trim)
}

/// 模糊与拼音首字母匹配已安装应用（优先精确/前缀/子串，其次英文首字母与中文拼音首字母，再其次有序子序列）。
fn match_installed_apps<'a>(
    apps: &'a [xs_platform::apps::AppEntry],
    raw_query: &str,
    limit: usize,
) -> Vec<&'a xs_platform::apps::AppEntry> {
    let needle = raw_query.trim().to_lowercase();
    if needle.is_empty()
        || needle.contains(':')
        || needle.starts_with('=')
        || needle.starts_with("rmb ")
        || needle.starts_with("calc ")
        || needle.starts_with("大写 ")
        || needle.starts_with("金额 ")
    {
        return Vec::new();
    }
    let needle_chars: Vec<char> = needle.chars().collect();
    let mut scored: Vec<(u8, usize, &'a xs_platform::apps::AppEntry)> = apps
        .iter()
        .filter_map(|app| {
            let lower = app.name.to_lowercase();
            let tier = if lower == needle {
                0
            } else if lower.starts_with(&needle) {
                1
            } else if lower.contains(&needle) {
                2
            } else {
                let ascii_initials = ascii_word_initials(&lower);
                let pinyin = xs_query::pinyin_initials(&app.name).unwrap_or_default();
                if (!ascii_initials.is_empty() && ascii_initials.starts_with(&needle))
                    || (!pinyin.is_empty() && pinyin.starts_with(&needle))
                {
                    3
                } else if (!ascii_initials.is_empty() && ascii_initials.contains(&needle))
                    || (!pinyin.is_empty() && pinyin.contains(&needle))
                {
                    4
                } else if needle_chars.len() >= 2
                    && (is_subsequence(&lower, &needle_chars)
                        || (!pinyin.is_empty() && is_subsequence(&pinyin, &needle_chars)))
                {
                    5
                } else {
                    return None;
                }
            };
            Some((tier, app.name.len(), app))
        })
        .collect();
    scored.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.name.cmp(&b.2.name))
    });
    scored
        .into_iter()
        .take(limit)
        .map(|(_, _, app)| app)
        .collect()
}

fn ascii_word_initials(lower: &str) -> String {
    let mut out = String::new();
    let mut prev_sep = true;
    for ch in lower.chars() {
        if ch.is_ascii_alphanumeric() {
            if prev_sep {
                out.push(ch);
            }
            prev_sep = false;
        } else {
            prev_sep = true;
        }
    }
    out
}

fn is_subsequence(haystack: &str, needle: &[char]) -> bool {
    let mut idx = 0usize;
    for ch in haystack.chars() {
        if ch == needle[idx] {
            idx += 1;
            if idx == needle.len() {
                return true;
            }
        }
    }
    false
}

/// 渲染统一搜索框置顶离线工具卡片（计算器 / 政务大写金额），点击返回 `true` 立即复制。
fn render_quick_tool_card(ui: &mut egui::Ui, tool: &omnibox_tools::QuickToolResult) -> bool {
    let mut clicked = false;
    let resp = egui::Frame::new()
        .fill(SOFT)
        .stroke(Stroke::new(1.0_f32, ACCENT))
        .corner_radius(8)
        .inner_margin(10)
        .show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                egui::Frame::new()
                    .fill(ACCENT)
                    .corner_radius(4)
                    .inner_margin(egui::Margin::symmetric(6, 2))
                    .show(ui, |ui| {
                        ui.label(RichText::new(tool.kind).small().color(Color32::WHITE));
                    });
                ui.label(RichText::new(&tool.title).size(17.0).strong().color(INK));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.add(primary("复制结果")).clicked() {
                        clicked = true;
                    }
                });
            });
            ui.label(RichText::new(&tool.subtitle).small().color(MUTED));
        })
        .response;
    clicked || resp.interact(egui::Sense::click()).clicked()
}

/// 渲染统一搜索框顶部最多 3 个已装应用快捷启动卡片。
fn render_app_launcher_strip(
    ui: &mut egui::Ui,
    apps: &[(String, String)],
) -> Option<(String, String)> {
    let mut launch = None;
    egui::Frame::new()
        .fill(BACKGROUND)
        .stroke(Stroke::new(1.0_f32, BORDER))
        .corner_radius(8)
        .inner_margin(8)
        .show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("应用直达").small().strong().color(MUTED));
                for (name, target) in apps {
                    if ui
                        .button(RichText::new(format!("🚀 {}", shorten(name, 20))).color(INK))
                        .on_hover_text(format!("安全启动本地应用：{target}"))
                        .clicked()
                    {
                        launch = Some((name.clone(), target.clone()));
                    }
                }
            });
        });
    launch
}

#[cfg(windows)]
fn authorize_drag(dir: &Path, index: &Index, hit: &xs_core::SearchHit) -> Result<PathBuf> {
    ensure!(hit.source == "local" && !hit.is_dir, "仅支持拖放本地文件");
    ensure!(
        index.record_revision(hit.id)?.is_some(),
        "请重新扫描后拖放此文件"
    );
    let store = xs_core::persistence::Store::open_read_only(dir.join("index"))?;
    ensure!(
        store.current_generation()? == Some(index.generation()),
        "索引代次已更新，请重新拖动"
    );
    operations::authorize_indexed_open(dir, index, hit.id)
}

fn execute_result_action(
    dir: &Path,
    index: &Index,
    hit: &xs_core::SearchHit,
    action: ResultAction,
    focus_terms: &[String],
    cancel: &AtomicBool,
) -> Result<ActionOutcome> {
    if matches!(
        action,
        ResultAction::CopyPath | ResultAction::CopyArchiveMember
    ) && hit.source != "local"
    {
        operations::validate_index_scope(index, &operations::load_settings(dir)?)?;
        return Ok(ActionOutcome::CopyPath(hit.path.clone()));
    }
    let path = operations::authorize_indexed_open(dir, index, hit.id)?;
    match action {
        ResultAction::Open => {
            open_path(&path)?;
            Ok(ActionOutcome::Opened)
        }
        ResultAction::OpenParent => {
            let parent = path.parent().context("没有上一级文件夹")?;
            let settings = operations::load_settings(dir)?;
            operations::validate_index_scope(index, &settings)?;
            ensure!(
                settings.allows_filename(parent, true)?,
                "上一级文件夹超出当前授权范围"
            );
            xs_platform::validate_local_path(parent, false)?;
            open_path(parent)?;
            Ok(ActionOutcome::Opened)
        }
        ResultAction::CopyPath | ResultAction::CopyArchiveMember => {
            Ok(ActionOutcome::CopyPath(path.to_string_lossy().into_owned()))
        }
        ResultAction::ExtractArchiveMember => {
            bail!("仅归档内办公文档支持单文件提取");
        }
        ResultAction::Preview => read_preview(dir, index, hit, &path, focus_terms, cancel),
        ResultAction::QuickSwitch => {
            let target_dir = if hit.is_dir {
                path.as_path()
            } else {
                path.parent().context("该文件没有上级目录")?
            };
            #[cfg(windows)]
            {
                if desktop::windows::jump_active_file_dialog(target_dir)? {
                    return Ok(ActionOutcome::Opened);
                }
                anyhow::bail!("未检测到处于前台的 Windows 打开/保存文件对话框");
            }
            #[cfg(not(windows))]
            {
                let _ = target_dir;
                anyhow::bail!("对话框快速跳转仅支持 Windows 文件对话框");
            }
        }
    }
}

fn execute_content_hit_action(
    dir: &Path,
    hit: &xs_content::ContentHit,
    focus_location: &xs_content::Location,
    action: ResultAction,
    focus_terms: &[String],
    cancel: &AtomicBool,
) -> Result<ActionOutcome> {
    let path = PathBuf::from(&hit.path);
    let settings = operations::load_settings(dir)?;
    ensure!(
        settings.allows_content(&path, false)? || settings.allows_filename(&path, false)?,
        "该文档已超出当前授权范围，请重新核验目录设置"
    );
    xs_platform::validate_local_path(&path, false)?;
    match action {
        ResultAction::Open => {
            open_path(&path)?;
            Ok(ActionOutcome::Opened)
        }
        ResultAction::OpenParent => {
            let parent = path.parent().context("没有上一级文件夹")?;
            xs_platform::validate_local_path(parent, false)?;
            open_path(parent)?;
            Ok(ActionOutcome::Opened)
        }
        ResultAction::CopyPath => Ok(ActionOutcome::CopyPath(hit.path.clone())),
        ResultAction::CopyArchiveMember => {
            if let Some(member) =
                content::format_archive_member_copy_path(&hit.path, focus_location)
            {
                Ok(ActionOutcome::CopyArchiveMember(member))
            } else {
                Ok(ActionOutcome::CopyPath(hit.path.clone()))
            }
        }
        ResultAction::ExtractArchiveMember => {
            bail!("请通过主界面提取弹窗执行归档成员提取");
        }
        ResultAction::Preview => {
            let expected_rev = *hit.revision();
            if let Some(msg) = content::describe_revision_mismatch(&path, expected_rev) {
                bail!("{msg}");
            }
            let outcome = read_universal_modal_preview(
                &path,
                None,
                Some(expected_rev),
                focus_terms,
                Some(focus_location),
                cancel,
            )?;
            if let Some(msg) = content::describe_revision_mismatch(&path, expected_rev) {
                bail!("{msg}");
            }
            Ok(outcome)
        }
        ResultAction::QuickSwitch => {
            let target_dir = path.parent().context("该文件没有上级目录")?;
            #[cfg(windows)]
            {
                if desktop::windows::jump_active_file_dialog(target_dir)? {
                    return Ok(ActionOutcome::Opened);
                }
                anyhow::bail!("未检测到处于前台的 Windows 打开/保存文件对话框");
            }
            #[cfg(not(windows))]
            {
                let _ = target_dir;
                anyhow::bail!("对话框快速跳转仅支持 Windows 文件对话框");
            }
        }
    }
}

/// 后台为右侧实时预览栏加载文件命中内容（图片直出缩略图，其余格式与压缩包围绕命中词调用 `xs_content::preview_file_around`）。
fn load_live_preview_for_file(
    hit: &xs_core::SearchHit,
    focus_terms: &[String],
    cancel: &AtomicBool,
) -> Result<LivePreviewPayload> {
    if hit.source != "local" {
        let (badge, _) = format_source_badge(&hit.source);
        return Ok(LivePreviewPayload {
            path: hit.path.clone(),
            name: hit.name.clone(),
            size: Some(hit.size),
            modified: Some(hit.modified),
            source: hit.source.clone(),
            gov: None,
            snippet_hit: None,
            body: LivePreviewPayloadBody::Info(format!(
                "{badge}\n\n此条目来自离线物理载体或离线快照，插入对应物理介质后可访问原文件。"
            )),
        });
    }
    if std::fs::symlink_metadata(&hit.path).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
    {
        anyhow::bail!("文件可能已移动、删除或所在磁盘已断开，请确认路径。");
    }
    if hit.is_dir {
        let count = std::fs::read_dir(&hit.path)
            .ok()
            .map(|iter| iter.take(1000).count());
        let info = match count {
            Some(n) if n >= 1000 => "本地文件夹（包含超过 1,000 个直接子项）。".into(),
            Some(n) => format!("本地文件夹（包含 {n} 个直接子项）。"),
            None => "本地文件夹。点击上方「打开」或在资源管理器中浏览。".into(),
        };
        return Ok(LivePreviewPayload {
            path: hit.path.clone(),
            name: hit.name.clone(),
            size: None,
            modified: Some(hit.modified),
            source: hit.source.clone(),
            gov: None,
            snippet_hit: None,
            body: LivePreviewPayloadBody::Info(info),
        });
    }
    let path = Path::new(&hit.path);
    let body = load_live_preview_body(path, &hit.path, focus_terms, None, cancel)?;
    Ok(LivePreviewPayload {
        path: hit.path.clone(),
        name: hit.name.clone(),
        size: Some(hit.size),
        modified: Some(hit.modified),
        source: hit.source.clone(),
        gov: None,
        snippet_hit: None,
        body,
    })
}

/// 预览正文来自原文件。无关文档推进索引代次时，沿用相同范围、修订和位置的正文。
fn build_content_live_preview_key(
    query: &str,
    scope_token: &str,
    hit: &xs_content::ContentHit,
    loc_idx: usize,
    loc_label: &str,
    terms_sig: &str,
) -> String {
    let rev_fp = content::revision_fingerprint(hit.revision());
    format!(
        "content:q={query}|s={scope_token}|p={}|r={rev_fp}|i={loc_idx}|l={loc_label}|t={terms_sig}",
        hit.path
    )
}

fn same_content_preview_hit(shown: &xs_content::ContentHit, hit: &xs_content::ContentHit) -> bool {
    shown.snippet == hit.snippet
        && shown.highlights.len() == hit.highlights.len()
        && shown
            .highlights
            .iter()
            .zip(&hit.highlights)
            .all(|(a, b)| a.start == b.start && a.end == b.end)
        && shown.all_locations.len() == hit.all_locations.len()
        && shown.gov == hit.gov
}

/// 后台为右侧实时预览栏加载融合正文命中内容（附带公文元数据、聚焦命中位置与上下文摘录）。
/// 读取磁盘文件前后严格校验 `FileRevision::at_path` 是否等于 `hit.revision()`：
/// 若文件已修改、替换或删除，严禁把旧 `hit.snippet` 与新正文混拼展示！
fn load_live_preview_for_content(
    hit: &xs_content::ContentHit,
    loc_idx: usize,
    focus_terms: &[String],
    cancel: &AtomicBool,
) -> Result<LivePreviewPayload> {
    let path = Path::new(&hit.path);
    let name = content::result_title(hit).to_owned();
    let expected_rev = *hit.revision();
    let stale_payload = |name: String, message: &str| LivePreviewPayload {
        path: hit.path.clone(),
        name,
        size: None,
        modified: None,
        source: "local".into(),
        gov: None,
        snippet_hit: None,
        body: LivePreviewPayloadBody::Info(message.to_owned()),
    };
    if let Some(msg) = content::describe_revision_mismatch(path, expected_rev) {
        return Ok(stale_payload(name, msg));
    }
    let meta = std::fs::metadata(path).ok();
    let size = meta.as_ref().map(|m| m.len());
    let modified = meta
        .as_ref()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64);
    let active_loc = content::hit_location_at(hit, loc_idx);
    let body = load_live_preview_body(path, &hit.path, focus_terms, Some(active_loc), cancel)?;
    // 读取后再复核一次修订，杜绝读取期间文件被修改导致“旧摘录+新正文”混拼
    if let Some(msg) = content::describe_revision_mismatch(path, expected_rev) {
        return Ok(stale_payload(name, msg));
    }
    let loc_label = content::format_hit_location(&hit.path, active_loc);
    Ok(LivePreviewPayload {
        path: hit.path.clone(),
        name,
        size,
        modified,
        source: "local".into(),
        gov: hit.gov.clone(),
        snippet_hit: Some((loc_label, hit.clone(), loc_idx)),
        body,
    })
}

fn load_live_preview_body(
    path: &Path,
    path_str: &str,
    focus_terms: &[String],
    focus_location: Option<&xs_content::Location>,
    cancel: &AtomicBool,
) -> Result<LivePreviewPayloadBody> {
    ensure!(!cancel.load(Ordering::Acquire), "预览已取消");
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    match preview_format(path) {
        PreviewFormat::Image(format) => {
            let file = xs_platform::open_local_read(path)?;
            let mut bytes = Vec::new();
            const MAX_IMG: u64 = 8 * 1024 * 1024;
            file.take(MAX_IMG + 1).read_to_end(&mut bytes)?;
            ensure!(!cancel.load(Ordering::Acquire), "预览已取消");
            if bytes.len() as u64 > MAX_IMG {
                return Ok(LivePreviewPayloadBody::Info(
                    "图片超过 8 MiB 预览限制，请点击「打开」使用系统看图软件查看。".into(),
                ));
            }
            let mut limits = image::Limits::default();
            limits.max_image_width = Some(2048);
            limits.max_image_height = Some(2048);
            limits.max_alloc = Some(32 * 1024 * 1024);
            let mut reader = image::ImageReader::with_format(std::io::Cursor::new(bytes), format);
            reader.limits(limits);
            let rgba = reader.decode()?.into_rgba8();
            let size = [rgba.width() as usize, rgba.height() as usize];
            Ok(LivePreviewPayloadBody::Image(
                egui::ColorImage::from_rgba_unmultiplied(size, rgba.as_raw()),
            ))
        }
        PreviewFormat::Text { .. } | PreviewFormat::RichDocument(_) => {
            match xs_content::preview_file_around(path, 5000, focus_terms, focus_location, cancel) {
                Ok(excerpt) if !excerpt.segments.is_empty() => {
                    let segments: Vec<(String, String)> = excerpt
                        .segments
                        .into_iter()
                        .map(|(loc, text)| (content::format_hit_location(path_str, &loc), text))
                        .collect();
                    Ok(LivePreviewPayloadBody::Segments {
                        segments,
                        truncated: excerpt.truncated,
                        skipped_before: excerpt.skipped_before,
                        total_segments: excerpt.total_segments,
                    })
                }
                Ok(_) => Ok(LivePreviewPayloadBody::Info(
                    "未抽取到可读文本层（可能为空白文档或纯扫描件）。可点击「打开」查看原文件。"
                        .into(),
                )),
                Err(err) => Ok(LivePreviewPayloadBody::Info(format!(
                    "快速正文抽取未完成：{err:#}\n可按回车或点击「打开」使用系统默认程序查看。"
                ))),
            }
        }
        PreviewFormat::MetadataOnly => {
            if matches!(ext.as_str(), "webp" | "bmp" | "tif" | "tiff" | "gif") {
                Ok(LivePreviewPayloadBody::Info(format!(
                    "{}（.{}）：请点击「打开」调用系统看图软件浏览原图。",
                    document_type_label(&ext),
                    ext
                )))
            } else {
                Ok(LivePreviewPayloadBody::Info(format!(
                    "格式：{}（{}）。该二进制格式不支持正文文本预览，可按回车或点击「打开」查看。",
                    document_type_label(&ext),
                    if ext.is_empty() {
                        "无扩展名".to_owned()
                    } else {
                        format!(".{ext}")
                    }
                )))
            }
        }
    }
}

fn read_universal_modal_preview(
    path: &Path,
    size_hint: Option<u64>,
    bound_revision: Option<FileRevision>,
    focus_terms: &[String],
    focus_location: Option<&xs_content::Location>,
    cancel: &AtomicBool,
) -> Result<ActionOutcome> {
    ensure!(!cancel.load(Ordering::Acquire), "预览已取消");
    let bound_revision = bound_revision.or_else(|| FileRevision::at_path(path).ok());
    let path_str = path.to_string_lossy().into_owned();
    let archive_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(&path_str)
        .to_owned();
    let entry = focus_location.and_then(|loc| content::archive_member_entry_path(&path_str, loc));
    let identity = match focus_location {
        Some(loc) => content::location_identity(&path_str, loc),
        None => content::normalize_path_identity(&path_str),
    };
    let name = match &entry {
        Some(member_entry) => {
            let member_name = member_entry
                .rsplit(['/', '\\'])
                .next()
                .filter(|s| !s.is_empty())
                .unwrap_or(member_entry.as_str());
            format!("{member_name}（归档：{archive_name}）")
        }
        None => archive_name,
    };
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    match preview_format(path) {
        PreviewFormat::Image(format) => {
            let file = xs_platform::open_local_read(path)?;
            let mut bytes = Vec::new();
            const MAX_IMG: u64 = 8 * 1024 * 1024;
            file.take(MAX_IMG + 1).read_to_end(&mut bytes)?;
            ensure!(!cancel.load(Ordering::Acquire), "预览已取消");
            ensure!(bytes.len() as u64 <= MAX_IMG, "图片超过 8 MiB 预览限制");
            let mut limits = image::Limits::default();
            limits.max_image_width = Some(2048);
            limits.max_image_height = Some(2048);
            limits.max_alloc = Some(32 * 1024 * 1024);
            let mut reader = image::ImageReader::with_format(std::io::Cursor::new(bytes), format);
            reader.limits(limits);
            let rgba = reader.decode()?.into_rgba8();
            let size = [rgba.width() as usize, rgba.height() as usize];
            Ok(ActionOutcome::Preview(Preview {
                path: path_str,
                entry,
                identity,
                name,
                content: PreviewContent::Image(egui::ColorImage::from_rgba_unmultiplied(
                    size,
                    rgba.as_raw(),
                )),
                find_query: String::new(),
                find_index: 0,
                bound_revision,
            }))
        }
        PreviewFormat::Text { ext: ref fmt_ext } | PreviewFormat::RichDocument(ref fmt_ext) => {
            let excerpt =
                xs_content::preview_file_around(path, 24_000, focus_terms, focus_location, cancel)?;
            let size_text = size_hint
                .or_else(|| std::fs::metadata(path).ok().map(|m| m.len()))
                .map(size_label)
                .unwrap_or_else(|| "未知".into());
            let mut text = format!(
                "【全文预览】{}\n类型：{} · 大小：{}\n{}\n\n",
                name,
                document_type_label(fmt_ext),
                size_text,
                "─".repeat(48)
            );
            if excerpt.segments.is_empty() {
                text.push_str("该文档未抽取到可读文本层（可能为纯扫描件或空白文档）。");
            } else {
                for (loc, chunk) in excerpt.segments {
                    text.push_str(&format!(
                        "[{}]\n{}\n\n",
                        content::format_hit_location(&path_str, &loc),
                        chunk.trim()
                    ));
                }
            }
            Ok(ActionOutcome::Preview(Preview {
                path: path_str,
                entry,
                identity,
                name,
                content: PreviewContent::Text {
                    text,
                    truncated: excerpt.truncated,
                    skipped_before: excerpt.skipped_before,
                    total_segments: excerpt.total_segments,
                },
                find_query: String::new(),
                find_index: 0,
                bound_revision,
            }))
        }
        PreviewFormat::MetadataOnly => {
            let summary = format!(
                "文件名称：{name}\n文件类型：{}\n本地路径：{path_str}\n\n提示：该二进制格式暂不提供纯文本内容预览，请按回车调用系统默认程序打开。",
                document_type_label(&ext)
            );
            Ok(ActionOutcome::Preview(Preview {
                path: path_str,
                entry,
                identity,
                name,
                content: PreviewContent::Text {
                    text: summary,
                    truncated: false,
                    skipped_before: 0,
                    total_segments: 0,
                },
                find_query: String::new(),
                find_index: 0,
                bound_revision,
            }))
        }
    }
}

fn read_preview(
    dir: &Path,
    index: &Index,
    hit: &xs_core::SearchHit,
    path: &Path,
    focus_terms: &[String],
    cancel: &AtomicBool,
) -> Result<ActionOutcome> {
    ensure!(!hit.is_dir, "文件夹不支持预览");
    let expected = index
        .record_revision(hit.id)?
        .context("此索引缺少文件版本，请重新扫描后预览")?;
    let file = xs_platform::open_local_read(path)?;
    ensure!(
        xs_platform::FileRevision::from_file(&file)? == expected,
        "文件在预览前已发生变化"
    );
    let outcome = read_universal_modal_preview(
        path,
        Some(hit.size),
        Some(expected),
        focus_terms,
        None,
        cancel,
    )?;
    ensure!(
        xs_platform::FileRevision::from_file(&file)? == expected,
        "文件在预览过程中已发生变化"
    );
    operations::authorize_indexed_open(dir, index, hit.id)?;
    Ok(outcome)
}

fn name_highlight(name: &str, query: &str) -> egui::text::LayoutJob {
    let query = query.trim();
    let match_span = (!query.is_empty()
        && !query.contains([':', '<', '>', '!', '|', '"', '*', '?']))
    .then(|| name.to_ascii_lowercase().find(&query.to_ascii_lowercase()))
    .flatten()
    .map(|start| (start, start + query.len()));
    let style = egui::TextFormat::simple(FontId::proportional(15.0), INK);
    let mut job = egui::text::LayoutJob::default();
    if let Some((start, end)) = match_span {
        job.append(&name[..start], 0.0, style.clone());
        job.append(
            &name[start..end],
            0.0,
            egui::TextFormat {
                background: SOFT,
                color: ACCENT,
                ..style.clone()
            },
        );
        job.append(&name[end..], 0.0, style);
    } else {
        job.append(name, 0.0, style);
    }
    job
}

fn pick_local_folder() -> Option<String> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let script = "Add-Type -AssemblyName System.Windows.Forms; $d = New-Object System.Windows.Forms.FolderBrowserDialog; if ($d.ShowDialog() -eq 'OK') { [Console]::Write($d.SelectedPath) }";
        let output = std::process::Command::new("powershell")
            .args(["-NoProfile", "-STA", "-Command", script])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .ok()?;
        let path = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        (!path.is_empty()).then_some(path)
    }
    #[cfg(target_os = "linux")]
    {
        for (cmd, args) in [
            ("zenity", &["--file-selection", "--directory"][..]),
            ("kdialog", &["--getexistingdirectory", "."][..]),
        ] {
            if let Ok(output) = std::process::Command::new(cmd).args(args).output() {
                if output.status.success() {
                    let path = String::from_utf8_lossy(&output.stdout).trim().to_owned();
                    if !path.is_empty() {
                        return Some(path);
                    }
                }
            }
        }
        None
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        None
    }
}

pub(crate) fn apply_smart_mode(query: &str, smart_mode: bool) -> String {
    let trimmed = query.trim();
    if !smart_mode
        || trimmed.is_empty()
        || trimmed.chars().count() < 2
        || trimmed.contains([
            ':', '|', '!', '<', '>', '(', ')', '*', '?', '"', '/', '\\', ' ',
        ])
    {
        return trimmed.to_owned();
    }
    if trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        format!("smart:{trimmed}")
    } else {
        trimmed.to_owned()
    }
}

pub(crate) fn open_path(path: &Path) -> Result<()> {
    // No shell interpreter or shell quoting. The validated absolute path is one
    // OS argument; offline catalog records never reach this function.
    #[cfg(target_os = "linux")]
    let child = std::process::Command::new("xdg-open").arg(path).spawn()?;
    #[cfg(windows)]
    return desktop::windows::open_local_path(path);
    #[cfg(target_os = "macos")]
    let child = std::process::Command::new("open").arg(path).spawn()?;
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = path;
        bail!("当前系统无法从寻枢打开文件");
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let status = child.wait_with_output()?.status;
        ensure!(status.success(), "系统文件打开程序返回错误：{status}");
        Ok(())
    }
}
fn view_geometry(view: View) -> (&'static str, Vec2, Vec2) {
    match view {
        View::Main => (
            "寻枢 · 本地文件与正文搜索",
            Vec2::new(1240.0, 800.0),
            Vec2::new(840.0, 580.0),
        ),
        View::Quick => (
            "寻枢 · 快捷搜索",
            Vec2::new(680.0, 520.0),
            Vec2::new(480.0, 320.0),
        ),
    }
}

#[cfg(windows)]
#[derive(Debug)]
struct GraphicsInitError(String);

#[cfg(windows)]
impl std::fmt::Display for GraphicsInitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "无法初始化图形显示：{}。请检查兼容显示组件是否完整。", self.0)
    }
}

#[cfg(windows)]
impl std::error::Error for GraphicsInitError {}

fn run_renderer(mut args: Args) -> Result<()> {
    let queries = if args.mode == DesktopMode::Renderer {
        match desktop::receive(&mut std::io::stdin().lock())? {
            Some(HostMessage::Boot { view, mut queries }) => {
                args.view = view;
                for query in &mut queries {
                    desktop::limit_query(query);
                }
                queries
            }
            _ => bail!("寻枢界面没有收到宿主的启动消息"),
        }
    } else {
        let mut queries = [String::new(), String::new()];
        queries[args.view.index()] = std::mem::take(&mut args.query);
        queries
    };
    let font = args
        .font
        .as_deref()
        .map(read_requested_font)
        .transpose()?
        .or_else(|| {
            let executable = xs_runtime::application_exe().ok()?;
            let bundled = executable
                .parent()?
                .join("resources/fonts/NotoSansSC-Regular.otf");
            read_requested_font(&bundled).ok()
        });
    let (title, default_size, minimum) = view_geometry(args.view);
    let size = args
        .window_size
        .map(|(w, h)| Vec2::new(w, h))
        .unwrap_or(default_size);
    let quick = args.view == View::Quick;
    let effective_min = Vec2::new(minimum.x.min(size.x), minimum.y.min(size.y));
    let mut viewport = egui::ViewportBuilder::default()
        .with_title(title)
        .with_inner_size(size)
        .with_min_inner_size(effective_min)
        .with_decorations(!quick)
        .with_active(true)
        .with_window_level(if quick {
            egui::WindowLevel::AlwaysOnTop
        } else {
            egui::WindowLevel::Normal
        });
    if let Some(icon) = load_viewport_icon() {
        viewport = viewport.with_icon(icon);
    }
    let options = eframe::NativeOptions {
        viewport,
        centered: quick,
        renderer: eframe::Renderer::Glow,
        ..Default::default()
    };
    let result = eframe::run_native(
        "寻枢",
        options,
        Box::new(move |cc| Ok(Box::new(App::new(cc, args, queries, font)))),
    );
    result.map_err(|e| {
        #[cfg(windows)]
        if matches!(&e, eframe::Error::Glutin(_) | eframe::Error::NoGlutinConfigs(..) | eframe::Error::OpenGL(_)) {
            return GraphicsInitError(e.to_string()).into();
        }
        anyhow::anyhow!("无法显示寻枢原生窗口：{e}")
    })
}

fn main() -> Result<()> {
    if ui_trace_file().is_some() {
        // 显式建立时钟原点，避免第一条绘制事件被记录为进程的第 0 毫秒。
        xs_platform::monotonic_ms();
    }
    xs_runtime::enforce_offline().context("无法启用寻枢的离线运行约束")?;
    let args = Args::parse()?;
    let mode = args.mode;
    #[cfg(windows)]
    if mode == DesktopMode::ExitBackground {
        return desktop::windows::exit_background(&args.data_dir);
    }
    #[cfg(windows)]
    if !args.smoke_test && matches!(mode, DesktopMode::Default | DesktopMode::Background) {
        let result = desktop::windows::run(
            args.data_dir,
            args.font,
            args.query,
            args.view,
            mode == DesktopMode::Background,
        );
        if let Err(error) = &result {
            desktop::windows::show_error(&format!("{error:#}"));
        }
        return result;
    }
    #[cfg(not(windows))]
    ensure!(
        mode != DesktopMode::Background,
        "当前平台不支持寻枢托盘常驻模式，请直接打开窗口"
    );
    let result = run_renderer(args);
    #[cfg(windows)]
    if let Err(error) = &result {
        // 新进程重建事件循环，避免同线程第二次创建 winit 事件循环失败。
        // 托盘保留查询和工作进程，独立窗口则原样传递启动参数。软件进程不再递归重试。
        if error.is::<GraphicsInitError>() {
            if let Some(binary) = desktop::windows::software_renderer(&std::env::current_exe()?) {
                if mode == DesktopMode::Renderer {
                    std::process::exit(desktop::windows::RETRY_SOFTWARE);
                }
                let status = desktop::windows::software_command(&binary)
                    .args(std::env::args_os().skip(1))
                    .status()
                    .context("无法启动兼容显示组件")?;
                ensure!(status.success(), "兼容显示组件启动失败，请检查安装是否完整");
                return Ok(());
            }
        }
    }
    if mode == DesktopMode::Renderer {
        if let Err(error) = &result {
            let mut message = format!("{error:#}");
            desktop::limit_query(&mut message);
            let _ = desktop::send(
                &mut std::io::stdout().lock(),
                &RendererMessage::Failure(message),
            );
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn drag_refuses_outdated_generations_and_replaced_files() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("documents");
        let data = fixture.path().join("profile");
        std::fs::create_dir(&root).unwrap();
        let file = root.join("synthetic-drag.txt");
        std::fs::write(&file, b"first revision").unwrap();
        let settings = Settings {
            roots: vec![Scope::new(root.to_str().unwrap())],
            ..Default::default()
        };
        operations::save_settings(&data, &settings).unwrap();
        let cancel = AtomicBool::new(false);
        operations::rebuild(&data, &cancel, |_| {}).unwrap();
        let first = operations::load_index(&data).unwrap();
        let matches = first
            .search("synthetic-drag", &SearchOptions::default(), None)
            .unwrap();
        let hit = &matches.results[0];
        assert_eq!(authorize_drag(&data, &first, hit).unwrap(), file);

        operations::rebuild(&data, &cancel, |_| {}).unwrap();
        assert!(authorize_drag(&data, &first, hit).is_err());
        let current = operations::load_index(&data).unwrap();
        let matches = current
            .search("synthetic-drag", &SearchOptions::default(), None)
            .unwrap();
        let hit = &matches.results[0];
        std::fs::write(&file, b"a longer replacement").unwrap();
        assert!(authorize_drag(&data, &current, hit).is_err());
    }

    #[test]
    fn stale_queries_cannot_replace_new_query_or_scope() {
        let mut gate = SearchGate::default();
        let a = gate.next();
        let epoch = gate.epoch;
        let b = gate.next();
        assert!(!gate.accepts(a, epoch));
        assert!(gate.accepts(b, epoch));
        gate.invalidate_index();
        assert!(!gate.accepts(b, epoch));
        let c = gate.next();
        assert!(gate.accepts(c, gate.epoch));
    }
    #[test]
    fn explicit_empty_policy_never_means_all_files() {
        assert_eq!(TypePolicy::All.extensions("").unwrap(), None);
        assert_eq!(
            TypePolicy::Directories.extensions("").unwrap(),
            Some(Vec::new())
        );
        assert!(TypePolicy::Custom.extensions(" , ").is_err());
        assert_eq!(
            TypePolicy::Custom.extensions(".PDF, rs；").unwrap(),
            Some(vec!["pdf".into(), "rs".into()])
        );
        let original = Scope {
            path: "/synthetic/root".into(),
            extensions: Some(Vec::new()),
            smart_excludes: true,
        };
        assert_eq!(
            EditableScope::from(&original).into_scope().unwrap(),
            original
        );
    }
    #[test]
    fn closing_setup_defers_only_unfinished_onboarding() {
        let mut settings = Settings::default();
        assert!(needs_defer_on_close(Some(&settings), true));
        assert!(!needs_defer_on_close(Some(&settings), false));
        settings.defer_setup();
        assert!(needs_defer_on_close(Some(&settings), true));
        settings.complete_setup();
        assert!(!needs_defer_on_close(Some(&settings), true));
        assert!(!needs_defer_on_close(None, true));
    }
    #[test]
    fn custom_fonts_reject_remote_or_relative_paths() {
        for path in [
            r"\\server\share\font.ttf",
            "//server/share/font.ttf",
            "https://example.test/font.ttf",
            "relative-font.ttf",
        ] {
            assert!(
                read_requested_font(Path::new(path)).is_err(),
                "must reject {path}"
            );
        }
    }
    #[test]
    fn filters_group_user_or_expression() {
        assert_eq!(Filter::Files.query("cat | dog"), "file: <cat | dog>");
        assert_eq!(Filter::Folders.query(""), "folder:");
        assert_eq!(Filter::All.query("ext:pdf"), "ext:pdf");
    }
    #[test]
    fn archives_policy_and_global_wizard_controls_apply_cleanly() {
        let archives = TypePolicy::Archives.extensions("").unwrap().unwrap();
        assert!(archives.contains(&"zip".to_owned()));
        assert!(archives.contains(&"7z".to_owned()));
        let mut wizard = Wizard::new(&Settings::default(), false);
        wizard.global_policy = TypePolicy::Documents;
        wizard.toggle_volume("/synthetic/disk_d", true);
        assert!(wizard.has_root("/synthetic/disk_d"));
        assert_eq!(wizard.roots[0].policy, TypePolicy::Documents);
        wizard.global_policy = TypePolicy::Code;
        wizard.global_smart_excludes = false;
        wizard.apply_global_policy();
        assert_eq!(wizard.roots[0].policy, TypePolicy::Code);
        assert!(!wizard.roots[0].smart_excludes);
        wizard.toggle_volume("/synthetic/disk_d", false);
        assert!(wizard.roots.is_empty());
    }
    #[test]
    fn smart_mode_wraps_plain_ascii_without_touching_explicit_syntax() {
        assert_eq!(apply_smart_mode("xssj", true), "smart:xssj");
        assert_eq!(apply_smart_mode("xssj", false), "xssj");
        assert_eq!(apply_smart_mode("ext:pdf", true), "ext:pdf");
        assert_eq!(
            apply_smart_mode("budget | meeting", true),
            "budget | meeting"
        );
        assert_eq!(apply_smart_mode("寻枢", true), "寻枢");
    }

    #[test]
    fn workspace_presets_generate_valid_xs_query_filters() {
        let gov = xs_query::Query::parse(&WorkspacePreset::GovDocs.apply("")).unwrap();
        assert!(gov.matches(&xs_query::EntryRef {
            name: "通知.ofd",
            path: r"D:\公文\通知.ofd",
            size: 100,
            modified: 0,
            is_dir: false,
            source: "local",
        }));
        assert!(gov.matches(&xs_query::EntryRef {
            name: "请示.wps",
            path: r"D:\公文\请示.wps",
            size: 100,
            modified: 0,
            is_dir: false,
            source: "local",
        }));
        assert!(!gov.matches(&xs_query::EntryRef {
            name: "数据.xlsx",
            path: r"D:\数据.xlsx",
            size: 100,
            modified: 0,
            is_dir: false,
            source: "local",
        }));

        let sheet = xs_query::Query::parse(&WorkspacePreset::Spreadsheets.apply("预算")).unwrap();
        assert!(sheet.matches(&xs_query::EntryRef {
            name: "2026预算.et",
            path: r"D:\2026预算.et",
            size: 100,
            modified: 0,
            is_dir: false,
            source: "local",
        }));

        let slides = xs_query::Query::parse(&WorkspacePreset::Presentations.apply("会议")).unwrap();
        for name in [
            "会议.ppt",
            "会议.pptx",
            "会议.ppsx",
            "会议.dps",
            "会议.pptm",
            "会议.xlsx",
        ] {
            assert_eq!(
                slides.matches(&xs_query::EntryRef {
                    name,
                    path: name,
                    size: 100,
                    modified: 0,
                    is_dir: false,
                    source: "local"
                }),
                !name.ends_with(".xlsx")
            );
        }
        let dupe = xs_query::Query::parse(&WorkspacePreset::Duplicates.apply("")).unwrap();
        assert_eq!(dupe.dupe_mode(), Some(xs_query::DupeMode::Size));
        let explicit_dupe =
            xs_query::Query::parse(&WorkspacePreset::Duplicates.apply("dupe:size;sha256")).unwrap();
        assert_eq!(
            explicit_dupe.dupe_mode(),
            Some(xs_query::DupeMode::SizeAndSha256)
        );
    }

    #[test]
    fn omnibox_helpers_match_apps_content_prefix_and_carrier_badges() {
        assert_eq!(extract_content_prefix("c:乡村振兴"), Some("乡村振兴"));
        assert_eq!(extract_content_prefix("C： 财政资金 "), Some("财政资金"));
        assert_eq!(extract_content_prefix("ext:pdf"), None);

        let apps = vec![
            xs_platform::apps::AppEntry {
                name: "Visual Studio Code".into(),
                launch_target: r"C:\Apps\Code.lnk".into(),
                source: "start_menu".into(),
            },
            xs_platform::apps::AppEntry {
                name: "记事本".into(),
                launch_target: r"C:\Windows\notepad.exe".into(),
                source: "start_menu".into(),
            },
            xs_platform::apps::AppEntry {
                name: "WPS 文字".into(),
                launch_target: r"C:\Apps\wps.lnk".into(),
                source: "start_menu".into(),
            },
        ];
        assert_eq!(
            match_installed_apps(&apps, "vsc", 3)[0].name,
            "Visual Studio Code"
        );
        assert_eq!(match_installed_apps(&apps, "jsb", 3)[0].name, "记事本");
        assert_eq!(match_installed_apps(&apps, "wps", 3)[0].name, "WPS 文字");
        assert!(match_installed_apps(&apps, "=1250*1.13", 3).is_empty());
        assert!(match_installed_apps(&apps, "c:乡村振兴", 3).is_empty());

        assert_eq!(format_source_badge("local"), ("本地".into(), false));
        assert_eq!(
            format_source_badge("carrier:c-123456:3号政务U盘"),
            ("离线载体: 3号政务U盘".into(), true)
        );

        assert!(matches!(
            preview_format(Path::new("公文.ofd")),
            PreviewFormat::RichDocument(ref e) if e == "ofd"
        ));
        assert!(matches!(
            preview_format(Path::new("报销明细.csv")),
            PreviewFormat::Text { ref ext } if ext == "csv"
        ));
        assert!(matches!(
            preview_format(Path::new("存档.bin")),
            PreviewFormat::MetadataOnly
        ));
        // 压缩包与全格式均应走 RichDocument 通道
        assert!(matches!(
            preview_format(Path::new("报送包.7z")),
            PreviewFormat::RichDocument(ref e) if e == "7z"
        ));
        assert!(matches!(
            preview_format(Path::new("归档.tar")),
            PreviewFormat::RichDocument(ref e) if e == "tar"
        ));
    }

    #[test]
    fn embedded_app_icon_decodes_to_non_empty_rgba() {
        assert!(APP_ICON_PNG.starts_with(&[0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1A, b'\n']));
        let (rgba, w, h) = decode_app_icon_rgba().expect("应能解码原版 xunshu.png");
        assert!(w >= 32 && h >= 32);
        assert_eq!(rgba.len(), (w * h * 4) as usize);
        let icon = load_viewport_icon().expect("应生成有效 Viewport IconData");
        assert_eq!(icon.width, w);
        assert_eq!(icon.height, h);
    }

    #[test]
    fn inline_content_routing_covers_parallel_quick_tab_and_prefixes() {
        // 未开启正文时始终不触发
        assert_eq!(
            plan_inline_content_search("财政补贴细则", false, false, false, false),
            None
        );
        // 离线计算与大写金额不触发
        assert_eq!(
            plan_inline_content_search("=1250*1.13", true, true, false, false),
            None
        );
        assert_eq!(
            plan_inline_content_search("rmb 12580.5", true, false, false, false),
            None
        );
        // 查重模式不触发
        assert_eq!(
            plan_inline_content_search("dupe:size", true, false, false, false),
            None
        );
        assert_eq!(
            plan_inline_content_search("预算报告", true, false, false, true),
            None
        );
        // 单 ASCII 字母不触发常规融合（防噪音），单汉字可直接触发并行融合正文查询！
        assert_eq!(
            plan_inline_content_search("a", true, false, false, false),
            None
        );
        assert_eq!(
            plan_inline_content_search("帆", true, false, false, false),
            Some(InlineContentPlan {
                query: "帆".into(),
                content_only: false,
                limit: MAIN_INLINE_CONTENT_LIMIT,
                path_prefixes: None,
                ext_filter: None,
                file_filter: None,
            })
        );
        assert_eq!(
            plan_inline_content_search("财政补贴", true, false, false, false),
            Some(InlineContentPlan {
                query: "财政补贴".into(),
                content_only: false,
                limit: MAIN_INLINE_CONTENT_LIMIT,
                path_prefixes: None,
                ext_filter: None,
                file_filter: None,
            })
        );
        // Quick 视图常规并行融合限 5 条
        assert_eq!(
            plan_inline_content_search("财政补贴", true, true, false, false),
            Some(InlineContentPlan {
                query: "财政补贴".into(),
                content_only: false,
                limit: QUICK_CONTENT_LIMIT,
                path_prefixes: None,
                ext_filter: None,
                file_filter: None,
            })
        );
        // Quick 视图按 Tab 切换仅正文模式，允许单字并取最多 10 条
        assert_eq!(
            plan_inline_content_search("财", true, true, true, false),
            Some(InlineContentPlan {
                query: "财".into(),
                content_only: true,
                limit: QUICK_CONTENT_ONLY_LIMIT,
                path_prefixes: None,
                ext_filter: None,
                file_filter: None,
            })
        );
        // 显式 `c:` 前缀直达仅正文模式（最多 10 条）
        assert_eq!(
            plan_inline_content_search("c:乡村振兴", true, false, false, false),
            Some(InlineContentPlan {
                query: "乡村振兴".into(),
                content_only: true,
                limit: QUICK_CONTENT_ONLY_LIMIT,
                path_prefixes: None,
                ext_filter: None,
                file_filter: None,
            })
        );
        // 侧栏目录过滤 `ancestor:`（带引号/含空格与无引号）与 `ext:` 同步提取到 path_prefixes 和 ext_filter
        assert_eq!(
            plan_inline_content_search(
                r#"ancestor:"D:\项目\财务 2026" 云帆台账"#,
                true,
                false,
                false,
                false
            ),
            Some(InlineContentPlan {
                query: "云帆台账".into(),
                content_only: false,
                limit: MAIN_INLINE_CONTENT_LIMIT,
                path_prefixes: Some(vec![r"D:\项目\财务 2026".into()]),
                ext_filter: None,
                file_filter: None,
            })
        );
        assert_eq!(
            plan_inline_content_search(r#"ancestor:D:\项目\财务 报告"#, true, false, false, false),
            Some(InlineContentPlan {
                query: "报告".into(),
                content_only: false,
                limit: MAIN_INLINE_CONTENT_LIMIT,
                path_prefixes: Some(vec![r"D:\项目\财务".into()]),
                ext_filter: None,
                file_filter: None,
            })
        );
        assert_eq!(
            plan_inline_content_search("ext:pdf;ofd 预算", true, false, false, false),
            Some(InlineContentPlan {
                query: "预算".into(),
                content_only: false,
                limit: MAIN_INLINE_CONTENT_LIMIT,
                path_prefixes: None,
                ext_filter: Some(vec!["ofd".into(), "pdf".into()]),
                file_filter: None,
            })
        );
        assert_eq!(
            plan_inline_content_search(
                r#"path:"D:\项目\财务" ext:docx;pdf 云帆台账"#,
                true,
                false,
                false,
                false
            ),
            Some(InlineContentPlan {
                query: "云帆台账".into(),
                content_only: false,
                limit: MAIN_INLINE_CONTENT_LIMIT,
                path_prefixes: Some(vec![r"D:\项目\财务".into()]),
                ext_filter: Some(vec!["docx".into(), "pdf".into()]),
                file_filter: None,
            })
        );
        // 单汉字 + ancestor 目录过滤 + size:/dm: 组合同样完整透传 file_filter
        assert_eq!(
            plan_inline_content_search(
                r#"ancestor:"D:\项目\财务" size:>1GB dm:2099-12-01 帆"#,
                true,
                false,
                false,
                false
            ),
            Some(InlineContentPlan {
                query: "帆".into(),
                content_only: false,
                limit: MAIN_INLINE_CONTENT_LIMIT,
                path_prefixes: Some(vec![r"D:\项目\财务".into()]),
                ext_filter: None,
                file_filter: Some("size:>1GB dm:2099-12-01".into()),
            })
        );
    }

    #[test]
    fn cli_args_folder_flag_maps_to_quoted_ancestor_query() {
        let base = if cfg!(windows) {
            r"C:\Temp\xs-data"
        } else {
            "/tmp/xs-data"
        };
        let folder = r"D:\项目\财务 2026";
        let args = Args::parse_from(["--data-dir", base, "--folder", folder]).unwrap();
        assert_eq!(args.query, r#"ancestor:"D:\项目\财务 2026" "#);

        // 同时传 --folder 和 --query 时合并保留
        let args_both = Args::parse_from([
            "--data-dir",
            base,
            "--folder",
            r"D:\项目\财务",
            "--query",
            "云帆台账",
        ])
        .unwrap();
        assert_eq!(args_both.query, r#"ancestor:"D:\项目\财务" 云帆台账"#);
    }

    #[test]
    fn content_index_status_distinguishes_all_states_and_uses_single_snapshot_counts() {
        assert_eq!(
            classify_content_status(false, false, false, false, None, None, None, None),
            ContentIndexStatus::Disabled
        );
        assert_eq!(
            classify_content_status(true, false, true, false, None, None, None, None),
            ContentIndexStatus::Building
        );
        assert_eq!(
            classify_content_status(true, true, false, true, None, None, None, None),
            ContentIndexStatus::RecoveringMeta
        );
        assert_eq!(
            classify_content_status(true, false, false, false, None, None, None, None),
            ContentIndexStatus::Missing
        );
        assert_eq!(
            classify_content_status(true, true, false, false, Some("磁盘已满"), None, None, None),
            ContentIndexStatus::Failed("磁盘已满".into())
        );
        // 单一快照事实源：即便历史 build_summary 是 9 份，最新 content_summary 为 12 篇时必须显示 12 篇，消除 12 vs 9 矛盾
        let latest_summary = ContentStatusSummary {
            documents: 12,
            encrypted_count: 1,
            corrupt_count: 1,
            unsupported_files: 1,
            unsupported_count: 1,
            ..Default::default()
        };
        assert_eq!(
            classify_content_status(
                true,
                true,
                false,
                false,
                None,
                None,
                Some(&latest_summary),
                Some((9, 0, 3, true))
            ),
            ContentIndexStatus::ReadyWithSkipped {
                documents: 12,
                failed: 2
            }
        );
        assert_eq!(
            classify_content_status(
                true,
                true,
                false,
                false,
                None,
                None,
                None,
                Some((100, 0, 0, true))
            ),
            ContentIndexStatus::Ready
        );
    }

    #[test]
    fn search_stats_and_dupe_copy_are_clear_and_honest() {
        let fake_resp = SearchResponse {
            relaxed: false,
            generation: 1,
            results: Vec::new(),
            total: 2,
            complete: true,
            total_relation: "exact".into(),
            candidate_count: 2,
            candidate_count_exact: true,
            examined: 2,
            elapsed_ms: 0.3,
            index_entries: 10,
            coverage_complete: true,
        };
        // 正文仍在查询中：绝不能提前显示“正文 0”！
        assert_eq!(
            format_channel_stats(
                false,
                true,
                true,
                false,
                None,
                Some(&fake_resp),
                0,
                None,
                false
            ),
            "文件 2 (0.3 ms) · 正文检索中…"
        );
        // 双通道均返回：分别独立展示文件耗时与正文耗时
        assert_eq!(
            format_channel_stats(
                false,
                false,
                true,
                true,
                None,
                Some(&fake_resp),
                5,
                Some(4.2),
                false
            ),
            "文件 2 (0.3 ms) · 正文 5 (4.2 ms)"
        );
        // 仅正文模式：展示正文独立耗时
        assert_eq!(
            format_channel_stats(
                false,
                false,
                true,
                true,
                None,
                Some(&fake_resp),
                5,
                Some(4.2),
                true
            ),
            "正文 5 篇 (4.2 ms)"
        );
        // 仅文件检索未触发正文时
        assert_eq!(
            format_channel_stats(
                false,
                false,
                false,
                false,
                None,
                Some(&fake_resp),
                0,
                None,
                false
            ),
            "文件 2 (0.3 ms)"
        );

        // 非 SHA-256 查重绝不宣称“可释放”或“可省”
        let size_summary = dupe_summary_label(DupeStrategy::Size, 2, 5, 4 * 1024 * 1024);
        assert!(size_summary.contains("潜在重复候选"));
        assert!(size_summary.contains("未校验内容"));
        assert!(!size_summary.contains("可释放"));
        assert!(!size_summary.contains("可省"));

        let name_group = dupe_group_size_label(DupeStrategy::Name, 1024);
        assert!(name_group.contains("未校验内容"));
        assert!(!name_group.contains("可释放"));

        // SHA-256 查重才允许标注“已确认物理重复 · 可释放”
        let sha_summary = dupe_summary_label(DupeStrategy::SizeAndSha256, 2, 5, 4 * 1024 * 1024);
        assert!(sha_summary.contains("SHA-256 已确认物理重复"));
        assert!(sha_summary.contains("可释放"));
    }

    #[test]
    fn live_preview_cancellation_aborts_immediately() {
        let dir =
            std::env::temp_dir().join(format!("xunshu_ui_preview_cancel_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let file = dir.join("sample.txt");
        std::fs::write(&file, "第一段\n第二段 云帆台账 关键条款\n第三段").unwrap();
        let cancel = AtomicBool::new(true);
        let err = load_live_preview_body(
            &file,
            &file.to_string_lossy(),
            &["云帆台账".into()],
            None,
            &cancel,
        );
        assert!(err.is_err(), "已取消的预览任务应立即中止");

        let active = AtomicBool::new(false);
        let body = load_live_preview_body(
            &file,
            &file.to_string_lossy(),
            &["云帆台账".into()],
            None,
            &active,
        )
        .unwrap();
        assert!(matches!(body, LivePreviewPayloadBody::Segments { .. }));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn screenshot_and_select_first_cli_args_parse_and_force_standalone() {
        let base = if cfg!(windows) {
            r"C:\Temp\xs-data"
        } else {
            "/tmp/xs-data"
        };
        let args = Args::parse_from([
            "--data-dir",
            base,
            "--quick",
            "--query",
            "财政补贴",
            "--screenshot-out",
            "out.png",
            "--screenshot-delay-ms",
            "900",
            "--select-first",
        ])
        .unwrap();
        assert_eq!(args.view, View::Quick);
        assert_eq!(args.mode, DesktopMode::Standalone);
        assert_eq!(args.query, "财政补贴");
        assert_eq!(args.screenshot_out, Some(PathBuf::from("out.png")));
        assert_eq!(args.screenshot_delay_ms, 900);
        assert!(args.select_first);

        // 默认 delay 为 1500ms
        let args_default =
            Args::parse_from(["--data-dir", base, "--screenshot-out", "a.png"]).unwrap();
        assert_eq!(
            args_default.screenshot_delay_ms,
            DEFAULT_SCREENSHOT_DELAY_MS
        );
        assert_eq!(args_default.mode, DesktopMode::Standalone);
        assert!(!args_default.select_first);
    }

    #[test]
    fn wizard_sync_content_enables_and_mirrors_roots_by_default_for_new_users() {
        let initial = Settings::default();
        let mut wizard = Wizard::new(&initial, true);
        assert!(wizard.ocr_enabled);
        let mut previous = initial.clone();
        previous.setup_state = SetupState::Completed;
        previous.ocr_enabled = false;
        assert!(!Wizard::new(&previous, false).ocr_enabled);
        assert_eq!(
            wizard.content_mode,
            ContentScopeMode::FollowName,
            "新用户首次向导应默认选择「跟随文件名范围」"
        );
        let root = if cfg!(windows) {
            r"C:\Docs"
        } else {
            "/tmp/docs"
        };
        wizard.global_policy = TypePolicy::PdfAndWord;
        wizard.global_smart_excludes = false;
        wizard.toggle_volume(root, true);
        let candidate = wizard.candidate(&initial).unwrap();
        assert!(candidate.content_enabled);
        assert_eq!(candidate.content_mode, Some(ContentScopeMode::FollowName));
        assert_eq!(
            candidate.content_roots, candidate.roots,
            "跟随模式必须完整镜像扩展名白名单与 smart_excludes"
        );

        // 保留既有 SpeedMode 不被覆盖
        let mut fast_prev = candidate.clone();
        fast_prev.mode = xs_platform::SpeedMode::FastService;
        let wizard_fast = Wizard::new(&fast_prev, false);
        let saved_fast = wizard_fast.candidate(&fast_prev).unwrap();
        assert_eq!(saved_fast.mode, xs_platform::SpeedMode::FastService);

        // 独立模式绝不合并文件名根
        let root_b = if cfg!(windows) {
            r"C:\ContentOnly"
        } else {
            "/tmp/content_only"
        };
        let mut ind_prev = fast_prev.clone();
        ind_prev.content_mode = Some(ContentScopeMode::Independent);
        ind_prev.content_roots = vec![Scope::new(root_b)];
        let wizard_ind = Wizard::new(&ind_prev, false);
        assert_eq!(wizard_ind.content_mode, ContentScopeMode::Independent);
        let saved_ind = wizard_ind.candidate(&ind_prev).unwrap();
        assert_eq!(saved_ind.content_roots.len(), 1);
        assert_eq!(saved_ind.content_roots[0].path, root_b);

        // 若已完成引导且用户主动关闭正文，再次打开向导尊重用户选择不强行勾选
        let mut completed_no_content = candidate;
        completed_no_content.set_content_mode(ContentScopeMode::Disabled);
        let wizard_again = Wizard::new(&completed_no_content, false);
        assert_eq!(wizard_again.content_mode, ContentScopeMode::Disabled);
    }

    #[test]
    fn wizard_viewport_bounds_prevent_clipping_across_resolutions() {
        for (w, h) in [
            (1243.0, 830.0),
            (1366.0, 768.0),
            (1920.0, 1080.0),
            (910.0, 512.0),
        ] {
            let (max_w, max_h, body_h) = wizard_viewport_bounds(w, h);
            assert!(max_w <= w - 16.0 || w < 560.0);
            assert!(max_h <= h - 16.0 || h < 440.0);
            assert!(body_h >= 200.0 && body_h < max_h);
        }
    }

    #[test]
    fn name_publications_coalesce_while_busy_but_user_input_prioritizes_refresh() {
        let start = Instant::now();
        let later = start + Duration::from_secs(2);
        assert!(!publication_is_due(
            Some(start),
            later,
            name_publication_interval(true, false),
            false,
        ));
        assert!(publication_is_due(
            Some(start),
            later,
            name_publication_interval(true, true),
            false,
        ));
        assert!(publication_is_due(
            Some(start),
            later,
            name_publication_interval(false, false),
            false,
        ));
        assert!(publication_is_due(
            Some(start),
            start,
            name_publication_interval(true, false),
            true,
        ));
    }

    #[test]
    fn content_summary_refresh_is_coalesced_independently_of_publications() {
        let start = Instant::now();
        assert!(content_summary_refresh_due(None, start, true, true, false));
        for second in 1..30 {
            let now = start + Duration::from_secs(second);
            assert!(!content_summary_refresh_due(
                Some(start),
                now,
                true,
                true,
                false,
            ));
        }
        let end = start + Duration::from_secs(30);
        assert!(content_summary_refresh_due(
            Some(start),
            end,
            true,
            true,
            false,
        ));
        assert!(!content_summary_refresh_due(
            Some(start),
            end,
            true,
            false,
            false,
        ));
        let after_tick = start + Duration::from_secs(3);
        assert!(content_summary_refresh_due(
            Some(start),
            after_tick,
            false,
            true,
            false,
        ));
        assert!(content_summary_refresh_due(
            Some(start),
            start,
            true,
            false,
            true,
        ));
    }

    #[test]
    fn content_publication_change_detection_triggers_on_generation_or_time_or_rev() {
        let tmp = tempfile::tempdir().unwrap();
        let meta = tmp.path().join("content.meta.json");
        std::fs::write(
            &meta,
            r#"{"generation":1,"updated_at":100,"scope_token":"abc"}"#,
        )
        .unwrap();
        let rev1 = FileRevision::at_path(&meta).unwrap();

        // 无变化不触发
        assert!(!content_publication_changed(
            Some(&rev1),
            1,
            100,
            "abc",
            Some(&rev1),
            1,
            100,
            "abc",
        ));
        // generation 递增触发
        assert!(content_publication_changed(
            Some(&rev1),
            1,
            100,
            "abc",
            Some(&rev1),
            2,
            100,
            "abc",
        ));
        // updated_at 变化触发
        assert!(content_publication_changed(
            Some(&rev1),
            1,
            100,
            "abc",
            Some(&rev1),
            1,
            105,
            "abc",
        ));
        // scope_token 变化触发
        assert!(content_publication_changed(
            Some(&rev1),
            1,
            100,
            "abc",
            Some(&rev1),
            1,
            100,
            "def",
        ));
        // 从无到有（首次建库完成）触发
        assert!(content_publication_changed(
            None,
            0,
            0,
            "",
            Some(&rev1),
            1,
            100,
            "abc",
        ));
    }

    #[test]
    fn inline_hit_meta_distinguishes_same_filename_in_different_parent_dirs() {
        let meta_a = format_inline_hit_meta(
            r"D:\测试\财务\对照清册.txt",
            &xs_content::Location::Text { line: 1 },
            57600,
        );
        let meta_b = format_inline_hit_meta(
            r"D:\测试\财务2\对照清册.txt",
            &xs_content::Location::Text { line: 1 },
            57600,
        );
        assert_eq!(meta_a.modified_text, "1970-01-02 00:00");
        assert_eq!(meta_a.parent_dir, "财务");
        assert_eq!(meta_b.parent_dir, "财务2");
        assert_ne!(meta_a.parent_dir, meta_b.parent_dir);
        assert_eq!(meta_a.source_label, "正文");
    }

    #[test]
    fn zero_result_diagnosis_distinguishes_all_nine_states() {
        let roots = vec![r"D:\测试".to_owned()];
        let plain_plan = query_plan::build_unified_query_plan(&query_plan::QueryPlanInput {
            raw_query: "蓝鲸新材料",
            filter: Filter::All,
            workspace: WorkspacePreset::All,
            smart_mode: true,
            content_enabled: true,
            quick_view: false,
            quick_content_only: false,
            match_scope: MatchScope::Document,
            name_roots: &roots,
            content_roots: &roots,
            enforce_authorized_roots: true,
        });

        let now = 1_760_000_050_u64;
        // 1. Disabled
        assert!(matches!(
            diagnose_zero_results(
                &plain_plan,
                &ContentIndexStatus::Disabled,
                false,
                false,
                None,
                None,
                now,
                None,
                &[],
                "hint"
            ),
            ZeroResultDiagnosis::Disabled
        ));
        // 2. MissingIndex
        assert!(matches!(
            diagnose_zero_results(
                &plain_plan,
                &ContentIndexStatus::Missing,
                false,
                false,
                None,
                None,
                now,
                None,
                &[],
                "hint"
            ),
            ZeroResultDiagnosis::MissingIndex
        ));
        // 3. Indexing (Building & meta_publish_pending)
        assert!(matches!(
            diagnose_zero_results(
                &plain_plan,
                &ContentIndexStatus::Building,
                false,
                false,
                None,
                None,
                now,
                None,
                &[],
                "hint"
            ),
            ZeroResultDiagnosis::Indexing { .. }
        ));
        // 4. Searching
        assert!(matches!(
            diagnose_zero_results(
                &plain_plan,
                &ContentIndexStatus::Ready,
                false,
                true,
                None,
                None,
                now,
                None,
                &[],
                "hint"
            ),
            ZeroResultDiagnosis::Searching
        ));
        // 5. InvalidScope
        let invalid_plan = query_plan::build_unified_query_plan(&query_plan::QueryPlanInput {
            raw_query: "path:绝不存在的目录 云帆台账",
            filter: Filter::All,
            workspace: WorkspacePreset::All,
            smart_mode: true,
            content_enabled: true,
            quick_view: false,
            quick_content_only: false,
            match_scope: MatchScope::Document,
            name_roots: &roots,
            content_roots: &roots,
            enforce_authorized_roots: true,
        });
        assert!(matches!(
            diagnose_zero_results(
                &invalid_plan,
                &ContentIndexStatus::Ready,
                false,
                false,
                None,
                None,
                now,
                None,
                &[],
                "hint"
            ),
            ZeroResultDiagnosis::InvalidScope { .. }
        ));
        // 6. UnauthorizedScope
        let unauth_plan = query_plan::build_unified_query_plan(&query_plan::QueryPlanInput {
            raw_query: r"ancestor:E:\越权 云帆台账",
            filter: Filter::All,
            workspace: WorkspacePreset::All,
            smart_mode: true,
            content_enabled: true,
            quick_view: false,
            quick_content_only: false,
            match_scope: MatchScope::Document,
            name_roots: &roots,
            content_roots: &roots,
            enforce_authorized_roots: true,
        });
        assert!(matches!(
            diagnose_zero_results(
                &unauth_plan,
                &ContentIndexStatus::Ready,
                false,
                false,
                None,
                None,
                now,
                None,
                &[],
                "hint"
            ),
            ZeroResultDiagnosis::UnauthorizedScope { .. }
        ));
        // 7. PartialOrNeedsOcr
        let summary = ContentStatusSummary {
            documents: 9,
            needs_ocr_count: 2,
            encrypted_count: 1,
            corrupt_count: 1,
            ..Default::default()
        };
        assert!(matches!(
            diagnose_zero_results(
                &plain_plan,
                &ContentIndexStatus::Ready,
                false,
                false,
                Some(&summary),
                None,
                now,
                None,
                &[],
                "hint"
            ),
            ZeroResultDiagnosis::PartialOrNeedsOcr { .. }
        ));
        // 8. OfflineRoot (新鲜快照与 scope_state=all_offline)
        let ws = WatchStatusSnapshot {
            state: "offline".into(),
            updated_at: now - 10,
            offline_roots: vec![WatchOfflineRoot {
                path: r"D:\B".into(),
                label: Some("B".into()),
                last_online_unix: Some(1_700_000_000),
                reason: None,
            }],
            ..Default::default()
        };
        assert!(matches!(
            diagnose_zero_results(
                &plain_plan,
                &ContentIndexStatus::Ready,
                false,
                false,
                None,
                Some(&ws),
                now,
                Some("all_offline"),
                &[r"D:\B".to_owned()],
                "hint"
            ),
            ZeroResultDiagnosis::OfflineRoot {
                all_offline: true,
                ..
            }
        ));
        // 9. TrulyEmpty
        let clean_summary = ContentStatusSummary {
            documents: 9,
            ..Default::default()
        };
        assert!(matches!(
            diagnose_zero_results(
                &plain_plan,
                &ContentIndexStatus::Ready,
                false,
                false,
                Some(&clean_summary),
                None,
                now,
                Some("online"),
                &[],
                "已查全部"
            ),
            ZeroResultDiagnosis::TrulyEmpty { .. }
        ));
    }

    #[test]
    fn partial_archives_are_counted_once_in_coverage() {
        let summary = ContentStatusSummary {
            documents: 3,
            partial_documents: 1,
            dead_letters_total: 2,
            encrypted_count: 2,
            ..Default::default()
        };
        assert_eq!(coverage_counts(&summary), (2, 5));
        assert_eq!(
            format_content_coverage_summary(&summary),
            "正文索引 · 3 个源文件 · 2 份加密需密码、1 份部分收录"
        );
    }

    #[test]
    fn cli_window_size_and_open_wizard_args_parse_correctly() {
        let base = if cfg!(windows) {
            r"C:\Temp\xs-data"
        } else {
            "/tmp/xs-data"
        };
        let args = Args::parse_from([
            "--data-dir",
            base,
            "--window-size",
            "1243x830",
            "--open-wizard",
        ])
        .unwrap();
        assert_eq!(args.window_size, Some((1243.0, 830.0)));
        assert!(args.open_wizard);
        assert_eq!(args.mode, DesktopMode::Standalone);

        let args_upper =
            Args::parse_from(["--data-dir", base, "--window-size", "1366X768"]).unwrap();
        assert_eq!(args_upper.window_size, Some((1366.0, 768.0)));
        assert!(Args::parse_from(["--data-dir", base, "--window-size", "bad"]).is_err());
        assert!(Args::parse_from(["--data-dir", base, "--window-size", "100x100"]).is_err());
    }

    #[test]
    fn watch_status_shared_protocol_roundtrip_and_staleness_detection() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(load_watch_status_tolerant(tmp.path()), None);
        assert_eq!(
            evaluate_watch_status(None, 1_760_000_100),
            WatchStatusView::Missing
        );

        // 真实使用 xs_platform::write_watch_status_atomic 序列化并用 xs_platform::load_watch_status_tolerant 加载
        #[allow(clippy::needless_update)]
        let snapshot = WatchStatusSnapshot {
            schema_version: xs_platform::WATCH_STATUS_SCHEMA_VERSION,
            pid: 9001,
            state: "recovering_meta".into(),
            paused: false,
            updated_at: 1_760_000_100,
            pending_content: 5,
            history_pending_content: Some(12345),
            history_processed_content: 5,
            history_round_processed: 42,
            history_cumulative_processed: 1280,
            history_unique_pending: Some(320),
            history_unreadable_batches: 0,
            history_discovered_new: 18,
            history_confirmed_unchanged: 1200,
            history_actually_updated: 24,
            history_retrying: 3,
            oldest_live_pending_age_secs: Some(12),
            oldest_history_pending_age_secs: Some(185),
            minute_processed: 95,
            minute_updated: 14,
            minute_unchanged: 80,
            minute_failed: 1,
            retrying_content: 2,
            failed_content: 1,
            meta_publish_pending: true,
            offline_roots: vec![WatchOfflineRoot {
                path: r"E:\Archive".into(),
                label: Some("外置盘".into()),
                last_online_unix: Some(1_760_000_000),
                reason: Some("设备已断开".into()),
            }],
            identity_changed_roots: vec![WatchIdentityChangedRoot {
                path: r"F:\Docs".into(),
                detected_at: 1_760_000_080,
                reason: "卷序列号变化".into(),
            }],
            power_policy: "battery_light".into(),
            power_defer_reason: Some("省电模式".into()),
            last_content_generation: Some(12),
            last_content_synced_at: Some(1_760_000_090),
            last_scan_stats: Some(xs_platform::WatchScanStats {
                enumerated_files: 25,
                reused_documents: 10,
                reextracted_documents: 2,
                skipped_unsupported: 1,
                recorded_at_unix: 1_760_000_095,
            }),
            model_health: Some("degraded".into()),
            model_degraded_reason: Some("语义模型校验未通过，已自动回退关键词检索".into()),
            ..Default::default()
        };
        xs_platform::write_watch_status_atomic(tmp.path(), &snapshot).unwrap();
        let loaded = load_watch_status_tolerant(tmp.path()).unwrap();
        assert_eq!(loaded, snapshot);
        assert_eq!(loaded.pending_content, 5);
        assert_eq!(loaded.retrying_content, 2);
        assert_eq!(loaded.failed_content, 1);
        assert!(loaded.meta_publish_pending);
        assert_eq!(loaded.identity_changed_roots.len(), 1);
        assert!(format_offline_root_badge(&loaded.offline_roots[0]).contains("外置盘"));

        // 过期判定：≤ 90s 为 Fresh，> 90s 为 Stale（绝不当作 0 队列或已完成）
        assert_eq!(
            evaluate_watch_status(Some(&loaded), 1_760_000_190),
            WatchStatusView::Fresh(&loaded)
        );
        assert_eq!(
            evaluate_watch_status(Some(&loaded), 1_760_000_191),
            WatchStatusView::Stale(&loaded)
        );

        // 历史首次扫描 16 项在当前索引更新到 25 项时必须动态消歧，杜绝同屏矛盾
        let scan_note = LastScanNotice {
            finished_at_unix: 1_760_000_000,
            indexed: 16,
            elapsed_secs: 0.4,
            skipped: 2,
            durability_warning: None,
        };
        let rendered = scan_note.format_for_current(Some(25));
        assert!(rendered.contains("16 项"));
        assert!(rendered.contains("25 项"));

        // 坏 JSON 返回 None
        std::fs::write(tmp.path().join(WATCH_STATUS_FILE), "not valid json").unwrap();
        assert_eq!(load_watch_status_tolerant(tmp.path()), None);
    }

    #[test]
    fn live_preview_rejects_stale_snippet_mixing_when_disk_revision_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let doc = tmp.path().join("纪要.txt");
        std::fs::write(&doc, "第一版正文：包含待查关键字蓝鲸计划").unwrap();
        let rev1 = FileRevision::at_path(&doc).unwrap();
        let loc = xs_content::Location::Text { line: 1 };
        let hit_json = serde_json::json!({
            "path": doc.to_string_lossy(),
            "location": loc,
            "snippet": "第一版正文：包含待查关键字蓝鲸计划",
            "highlights": [{ "start": 0, "end": 6 }],
            "score": 1.0,
            "hit_count": 1,
            "all_locations": [loc],
            "gov": null,
            "revision": rev1,
        });
        let hit: xs_content::ContentHit = serde_json::from_value(hit_json).unwrap();
        let cancel = AtomicBool::new(false);

        // 1. 磁盘文件未改动：正常附带 snippet_hit 与正文
        let ok_payload =
            load_live_preview_for_content(&hit, 0, &["蓝鲸计划".into()], &cancel).unwrap();
        assert!(ok_payload.snippet_hit.is_some());
        assert!(matches!(
            ok_payload.body,
            LivePreviewPayloadBody::Segments { .. }
        ));

        // 2. 修改磁盘文件（已删除关键字）：绝不可把旧 hit.snippet 与新正文混拼！
        std::fs::write(&doc, "第二版正文：已彻底改写为全新内容且长度变化").unwrap();
        let stale_payload =
            load_live_preview_for_content(&hit, 0, &["蓝鲸计划".into()], &cancel).unwrap();
        assert!(
            stale_payload.snippet_hit.is_none(),
            "修订不匹配时严禁保留过期 snippet_hit"
        );
        match stale_payload.body {
            LivePreviewPayloadBody::Info(msg) => {
                assert!(msg.contains("原文件已变更"), "实际提示：{msg}");
                assert!(msg.contains("原文件已修改（待更新）"), "实际提示：{msg}");
                assert!(!msg.contains("蓝鲸计划"));
            }
            _ => panic!("修订不匹配时不得展示混拼的新正文"),
        }

        // 2b. 删除原文件后必须明确区分显示“原文件已移除”
        std::fs::remove_file(&doc).unwrap();
        let removed_payload =
            load_live_preview_for_content(&hit, 0, &["蓝鲸计划".into()], &cancel).unwrap();
        assert!(removed_payload.snippet_hit.is_none());
        match removed_payload.body {
            LivePreviewPayloadBody::Info(msg) => {
                assert!(msg.contains("原文件已移除"), "实际提示：{msg}");
                assert!(!msg.contains("原文件已修改（待更新）"), "实际提示：{msg}");
            }
            _ => panic!("原文件移除时不得展示过期正文"),
        }

        // 3. 预览复用仍绑定查询、范围、文件修订、定位。
        let k1 = build_content_live_preview_key("蓝鲸", "tok1", &hit, 0, "第 1 行", "蓝鲸");
        let k2 = build_content_live_preview_key("蓝鲸", "tok1", &hit, 1, "第 2 行", "蓝鲸");
        let k3 = build_content_live_preview_key("蓝鲸", "tok2", &hit, 0, "第 1 行", "蓝鲸");
        assert_ne!(k1, k2);
        assert_ne!(k1, k3);
        assert!(k1.contains(&content::revision_fingerprint(hit.revision())));
    }

    #[test]
    fn bulk_publication_spacing_preserves_first_load_and_forced_refresh() {
        let now = Instant::now();
        let interval = Duration::from_secs(8);
        assert!(publication_is_due(None, now, interval, false));
        assert!(!publication_is_due(
            Some(now),
            now + Duration::from_secs(7),
            interval,
            false
        ));
        assert!(publication_is_due(
            Some(now),
            now + interval,
            interval,
            false
        ));
        assert!(publication_is_due(Some(now), now, interval, true));
    }

    #[test]
    fn unrelated_content_publication_keeps_preview_and_coalesces_query() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        let mut app = test_app(tmp.path());
        app.settings = Some(Settings::default());
        app.selected = Some(Selection::Content(0));
        app.live_preview_key = Some("仍选择当前文件".into());
        let sample = tmp.path().join("文档.txt");
        std::fs::write(&sample, "蓝鲸").unwrap();
        app.preview.as_mut().unwrap().bound_revision =
            Some(FileRevision::at_path(&sample).unwrap());
        let publication = |generation, scope: &str| ContentPublication {
            present: true,
            generation,
            scope_token: scope.into(),
            settings_scope: None,
            summary: None,
            dirs: None,
        };
        app.apply_content_publication(&ctx, publication(3, "tok"));
        assert_eq!(app.live_preview_key.as_deref(), Some("仍选择当前文件"));
        assert!(app.preview.is_some());
        assert!(app.pending_auto_refresh_due.is_some());

        app.pending_auto_refresh_due = None;
        app.apply_content_publication(&ctx, publication(3, "tok"));
        assert!(app.pending_auto_refresh_due.is_none());

        app.apply_content_publication(&ctx, publication(4, "new-scope"));
        assert!(app.live_preview_key.is_none());
        assert!(app.preview.is_none());
    }

    fn test_app(dir: &Path) -> App {
        let (tx, rx) = mpsc::channel();
        App {
            data_dir: dir.to_path_buf(),
            tx,
            rx,
            settings: None,
            persisted: false,
            index: None,
            loading: false,
            load_request: 0,
            load_active: false,
            pending_reload: None,
            query: "蓝鲸".into(),
            filter: Filter::All,
            workspace: WorkspacePreset::All,
            smart_mode: true,
            offset: 0,
            file_page_input: 1,
            sort: None,
            budget_ms: 2500,
            search_due: None,
            gate: SearchGate::default(),
            search_cancel: None,
            searching: false,
            results: None,
            dupe_report: None,
            selected: None,
            search_error: None,
            inline_content: content::InlineContentSearch::default(),
            quick_content_only: false,
            match_scope: MatchScope::Document,
            container_scope: ContainerScope::All,
            content_meta_present: false,
            pending_content_publication: None,
            last_content_generation: 2,
            last_content_scope_token: "tok".into(),
            content_summary: None,
            name_dirs: None,
            name_dirs_generation: None,
            name_dirs_building_generation: None,
            content_dirs: None,
            query_plan_cache: QueryPlanCache::default(),
            watch_status: None,
            last_bulk_sync: false,
            deferred_external_reload: false,
            pending_auto_refresh_due: None,
            preserve_selection_path: None,
            preserve_existing_on_search: false,
            pending_name_paint_trace: None,
            pending_content_paint_trace: None,
            last_traced_name_key: None,
            last_traced_content_key: None,
            query_search_stamp: None,
            last_scan_notice: None,
            show_coverage_modal: false,
            open_wizard_on_load: false,
            app_icon_tex: None,
            show_live_preview: true,
            show_sidebar: true,
            compact_results: true,
            name_only: false,
            live_preview_req: 1,
            live_preview_key: None, // 模拟 key 已为空但 live_preview 仍残留 Ready 旧摘录！
            live_preview_cancel: None,
            live_preview_loc_idx: 0,
            live_preview: LivePreviewState::Ready(Box::new(LivePreviewReady {
                path: r"D:\测试\旧文档.txt".into(),
                name: "旧文档.txt".into(),
                size: Some(128),
                modified: None,
                source: "local".into(),
                gov: None,
                snippet_hit: None,
                body: LivePreviewReadyBody::Info("旧摘录残留".into()),
            })),
            modal_preview_cancel: None,
            screenshot_out: None,
            screenshot_delay: Duration::from_secs(1),
            screenshot_requested: false,
            screenshot_requested_at: None,
            screenshot_saved: false,
            select_first: false,
            scan_request: 0,
            scan_cancel: None,
            scan_progress: None,
            scan_started: None,
            saving: false,
            opening: false,
            picking_folder: false,
            preview: Some(Preview {
                path: r"D:\测试\旧文档.txt".into(),
                entry: None,
                identity: content::normalize_path_identity(r"D:\测试\旧文档.txt"),
                name: "旧文档.txt".into(),
                content: PreviewContent::Text {
                    text: "旧弹窗正文".into(),
                    truncated: false,
                    skipped_before: 0,
                    total_segments: 1,
                },
                find_query: String::new(),
                find_index: 0,
                bound_revision: None,
            }),
            high_contrast: false,
            wizard: None,
            notice: None,
            error: None,
            show_help: false,
            started: Instant::now(),
            smoke_test: true,
            smoke_exit_requested: false,
            close_after_save: false,
            cjk_font: true,
            view: View::Main,
            view_queries: [String::new(), String::new()],
            view_filters: [Filter::All; 2],
            view_positions: [None; 2],
            desktop_commands: None,
            close_notified: false,
            focus_query: false,
            ime_composing: false,
            monitor_stop: Arc::new(AtomicBool::new(true)),
            monitor_demand: Arc::new(ProfileMonitorDemand::default()),
            directory_demand: Arc::new(AtomicBool::new(false)),
            activity: activity::Activity::default(),
            activity_busy: false,
            show_activity: false,
            utility: utility::Pane::default(),
            diagnostics: diagnostics::Pane::default(),
            connectors: connectors_ui::ConnectorsPane::default(),
            carriers: carriers_ui::CarriersPane::default(),
            installed_apps: Vec::new(),
            open_explorer_paths: Vec::new(),
            explorer_busy: false,
            system_busy: false,
            explorer_paths_updated: None,
            power_status: PowerStatus::default(),
            service_state: ServiceState::NotInstalled,
            system_status_updated: Instant::now(),
            content_tab: false,
            content: content::Pane::default(),
            close_after_content: false,
            initial_content_query: None,
            content_smoke_since: None,
            #[cfg(windows)]
            native_window: None,
            #[cfg(windows)]
            focus_native_until: None,
        }
    }

    #[test]
    fn main_panel_paints_archive_hits_without_filename_snapshot() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("sample.zip");
        std::fs::write(&path, b"fixture").unwrap();
        let ctx = egui::Context::default();
        let mut app = test_app(tmp.path());
        app.settings = Some(Settings {
            roots: vec![Scope::new(tmp.path().to_str().unwrap())],
            content_roots: vec![Scope::new(tmp.path().to_str().unwrap())],
            content_enabled: true,
            ..Default::default()
        });
        app.preview = None;
        app.query = "party".into();
        app.inline_content.query = app.query.clone();
        app.inline_content.total = 798;
        app.inline_content.hits = (1..=2)
            .map(|n| {
                let location = xs_content::Location::ArchiveEntry {
                    entry: format!("src/party_member_{n}.py"),
                    inner: Box::new(xs_content::Location::Text { line: 76 }),
                };
                serde_json::from_value(serde_json::json!({
                    "path": path, "location": location, "score": 1.0, "snippet": "party",
                    "highlights": [], "revision": FileRevision::at_path(&path).unwrap()
                }))
                .unwrap()
            })
            .collect();
        app.ensure_default_selection();
        assert_eq!(app.selected, Some(Selection::Content(0)));
        for state in 0..4 {
            app.loading = state == 1;
            app.searching = state == 2;
            app.search_error = (state == 3).then(|| "文件名查询失败".into());
            app.show_live_preview = state % 2 == 0;
            let output = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(880.0, 700.0),
                    )),
                    ..Default::default()
                },
                |ctx| app.main_panel(ctx),
            );
            // 只绘制中央面板，不能把右栏或统计数字误认成结果。
            for n in 1..=2 {
                let expected = format!("party_member_{n}.py");
                assert!(
                    output.shapes.iter().any(|s| {
                        matches!(&s.shape, egui::Shape::Text(t)
                        if t.galley.text()==expected && s.clip_rect.contains(t.pos))
                    }),
                    "状态 {state} 的中央区未绘制 {expected}"
                );
            }
        }
    }

    #[test]
    fn pagination_always_stays_inside_the_central_panel() {
        for (w, h) in [
            (540.0, 75.0),
            (616.0, 150.0),
            (736.0, 530.0),
            (1030.0, 650.0),
        ] {
            let area = egui::Rect::from_min_size(egui::pos2(190.0, 240.0), Vec2::new(w, h));
            let (list, bar) = split_results_area(area, true, 28.0);
            assert!(bar.height() >= 40.0 && list.bottom() < bar.top());
            assert_eq!(bar.bottom(), area.bottom());
            assert_eq!(split_results_area(area, false, 28.0).0, area);
        }
    }

    #[test]
    fn directory_tables_only_requested_for_path_queries() {
        let tmp = tempfile::tempdir().unwrap();
        let mut app = test_app(tmp.path());
        for (q, expected) in [
            ("林海峰", false),
            ("PATH:档案 通知", true),
            ("ancestor:公文 甲", true),
            ("2027管综", false),
        ] {
            app.query = q.into();
            app.current_query_plan();
            assert_eq!(app.directory_demand.load(Ordering::Relaxed), expected);
        }
    }
    #[test]
    fn large_directory_snapshot_frames_reuse_plan() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        let mut app = test_app(tmp.path());
        app.preview = None;
        app.reset_live_preview();
        app.settings = Some(Settings {
            roots: vec![Scope::new(tmp.path().to_string_lossy().to_string())],
            ..Default::default()
        });
        let dirs = (0..100_000)
            .map(|n| {
                tmp.path()
                    .join(format!("归档{n}"))
                    .to_string_lossy()
                    .to_string()
            })
            .collect();
        app.name_dirs = Some(Arc::new(query_plan::DirectoryCatalog::new(dirs)));
        let mut times = Vec::new();
        for n in 0..210 {
            if n % 10 == 0 {
                app.query = format!("蓝鲸{n}");
            }
            let start = Instant::now();
            let before = app.current_query_plan();
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1280.0, 840.0),
                )),
                ..Default::default()
            };
            let output = ctx.run(raw, |ctx| app.main_panel(ctx));
            assert!(!output.shapes.is_empty());
            assert!(Arc::ptr_eq(&before, &app.current_query_plan()));
            if n >= 10 {
                times.push(start.elapsed().as_micros());
            }
        }
        times.sort();
        println!(
            "目录 100000，主窗口 200 帧，布局耗时微秒 P50={} P95={} P99={}",
            times[99], times[189], times[197]
        );
    }

    #[test]
    fn sync_live_preview_resets_idle_on_one_to_zero_even_when_key_already_cleared() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        let mut app = test_app(tmp.path());
        // 1→0 结果回包后：放大预览弹窗自动关闭，右侧实时预览无条件归回 Idle！
        app.reconcile_selection_and_previews_after_content_update();
        assert!(app.preview.is_none(), "结果归零后过期放大预览弹窗必须关闭");
        assert!(matches!(app.live_preview, LivePreviewState::Idle));

        // 即便手动置入残留 Ready 且 key == None，sync_live_preview 也必须无条件清空回 Idle！
        app.live_preview = LivePreviewState::Ready(Box::new(LivePreviewReady {
            path: r"D:\测试\旧文档.txt".into(),
            name: "旧文档.txt".into(),
            size: Some(128),
            modified: None,
            source: "local".into(),
            gov: None,
            snippet_hit: None,
            body: LivePreviewReadyBody::Info("旧摘录残留".into()),
        }));
        app.live_preview_key = None;
        app.sync_live_preview(&ctx);
        assert!(
            matches!(app.live_preview, LivePreviewState::Idle),
            "target == None 且 key 已为 None 时也必须清空残留的 Ready 预览"
        );
    }

    #[test]
    fn unified_archive_location_and_highlight_terms_format_cleanly() {
        let loc = xs_content::Location::ArchiveEntry {
            entry: "细则.docx".into(),
            inner: Box::new(xs_content::Location::Paragraph { number: 2 }),
        };
        assert_eq!(
            content::format_hit_location(r"D:\政务\报送包.7z", &loc),
            "报送包.7z › 细则.docx · 第 2 段"
        );
        let terms = extract_highlight_terms(r#"ancestor:D:\公文 "财政补贴" ext:ofd AND 细则"#);
        assert_eq!(terms, vec!["财政补贴".to_owned(), "细则".to_owned()]);
        let job = content::highlight_terms_job("本条财政补贴细则自发布日起施行", &terms, 13.0);
        assert!(job.sections.len() >= 3);
    }

    #[test]
    fn default_selection_and_unified_navigation_span_files_and_content() {
        // 文件与正文并存：默认选中首条文件，↑/↓ 无缝跨区移动到正文命中
        let items = vec![
            Selection::File(0),
            Selection::File(1),
            Selection::Content(0),
            Selection::Content(1),
        ];
        assert_eq!(
            resolve_default_selection(&items, None),
            Some(Selection::File(0))
        );
        assert_eq!(
            next_unified_selection(&items, Some(Selection::File(1)), true),
            Some(Selection::Content(0))
        );
        assert_eq!(
            next_unified_selection(&items, Some(Selection::Content(0)), false),
            Some(Selection::File(1))
        );
        // 文件为空、仅正文命中时自动选中首条正文
        let content_only_items = vec![Selection::Content(0), Selection::Content(1)];
        assert_eq!(
            resolve_default_selection(&content_only_items, Some(Selection::File(0))),
            Some(Selection::Content(0))
        );
        assert_eq!(
            resolve_default_selection(&[], Some(Selection::File(0))),
            None
        );
    }

    #[test]
    fn stale_watch_status_resets_bulk_sync_and_formats_utc8_without_timezone_name() {
        let now = 1_760_000_200_u64;
        let syncing = WatchStatusSnapshot {
            state: "syncing".into(),
            updated_at: now - 10,
            history_round_processed: 35,
            history_cumulative_processed: 980,
            history_unique_pending: Some(140),
            ..Default::default()
        };
        assert!(is_watch_bulk_sync(Some(&syncing), now));
        // 超过 90 秒后即使 state 仍停在 syncing，bulk_sync 必须立刻复位为 false
        assert!(!is_watch_bulk_sync(
            Some(&syncing),
            syncing.updated_at + WATCH_STATUS_STALE_SECS + 1
        ));
        assert!(!is_watch_bulk_sync(None, now));

        let progress = format_watch_history_progress(&syncing);
        assert!(progress.contains("本轮已处理 35 项"));
        assert!(progress.contains("跨轮累计已处理 980 项"));
        assert!(progress.contains("140 份（去重文件估计）"));

        let (short_stale, detail_stale) = format_stale_watch_notice(&syncing);
        let expected_utc8 = xs_platform::compliance::format_datetime(syncing.updated_at as i64);
        assert!(detail_stale.contains(&expected_utc8));
        assert!(short_stale.contains(&format_hh_mm(syncing.updated_at as i64)));
        for forbidden_tz in ["UTC", "CST", "GMT", "+08", "Asia/Shanghai"] {
            assert!(!short_stale.contains(forbidden_tz));
            assert!(!detail_stale.contains(forbidden_tz));
        }
    }

    #[test]
    fn model_health_alert_and_ocr_upgrade_preserve_existing_scope_and_text() {
        let now = 1_760_000_200_u64;
        let summary = ContentStatusSummary {
            model_health: "degraded".into(),
            model_degraded_reason: Some("OCR 识别模型缺失，已跳过纯图片识别".into()),
            ..Default::default()
        };
        let alert = resolve_model_health_alert(Some(&summary), None, now).unwrap();
        assert_eq!(alert.0, "模型降级");
        assert!(alert.1.contains("OCR 识别模型缺失"));

        let ws = WatchStatusSnapshot {
            updated_at: now - 5,
            model_health: Some("unavailable".into()),
            model_degraded_reason: Some("向量模型损坏".into()),
            ..Default::default()
        };
        let ws_alert = resolve_model_health_alert(None, Some(&ws), now).unwrap();
        assert_eq!(ws_alert.0, "模型不可用");
        assert!(ws_alert.1.contains("向量模型损坏"));

        // 旧用户一键开启本地 OCR：严禁重设范围、排除项、扩展名与语义配置
        let mut scope = Scope::new(r"D:\公文库");
        scope.extensions = Some(vec!["pdf".into(), "docx".into()]);
        scope.smart_excludes = false;
        let orig = Settings {
            roots: vec![scope.clone()],
            content_roots: vec![scope.clone()],
            content_enabled: true,
            content_mode: Some(ContentScopeMode::Independent),
            ocr_enabled: false,
            semantic_enabled: true,
            ..Default::default()
        };
        let upgraded = enable_local_ocr_preserving_scope(&orig);
        assert!(upgraded.ocr_enabled);
        assert_eq!(upgraded.roots, orig.roots);
        assert_eq!(upgraded.content_roots, orig.content_roots);
        assert_eq!(upgraded.content_mode, orig.content_mode);
        assert_eq!(upgraded.semantic_enabled, orig.semantic_enabled);
        assert_eq!(upgraded.content_enabled, orig.content_enabled);
        assert!(is_only_ocr_enabled_upgrade(Some(&orig), &upgraded));
        assert!(!is_only_ocr_enabled_upgrade(Some(&upgraded), &upgraded));
    }

    #[test]
    fn path_query_sets_pending_until_name_dirs_built_without_empty_impossible_flash() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_string_lossy().into_owned();
        let finance = tmp.path().join("财务");
        std::fs::create_dir_all(&finance).unwrap();
        let mut app = test_app(tmp.path());
        app.settings = Some(Settings {
            roots: vec![Scope::new(root.clone())],
            content_roots: vec![Scope::new(root.clone())],
            content_enabled: true,
            ..Default::default()
        });
        app.query = "path:财务 预算".into();
        app.name_dirs = None;
        // 尚无内存目录表时必须返回 PendingIndex，绝不闪烁 EmptyImpossible 假 0 结果
        let plan_before = app.current_query_plan();
        assert!(matches!(
            plan_before.path_constraint,
            query_plan::PathConstraint::PendingIndex { .. }
        ));
        app.schedule_search_internal(true, false);
        assert!(
            app.results.is_none(),
            "PendingIndex 等待建表阶段不得写入假 total=0 快照"
        );

        // 后台基于内存索引建好目录表后，立刻解析出精确前缀
        app.name_dirs = Some(Arc::new(query_plan::DirectoryCatalog::new(vec![
            root,
            finance.to_string_lossy().into_owned(),
        ])));
        app.query_plan_cache.clear();
        let plan_after = app.current_query_plan();
        assert!(matches!(
            plan_after.path_constraint,
            query_plan::PathConstraint::Prefixes(_)
        ));
    }

    #[test]
    fn silent_reload_preserves_offset_without_selection_and_search_clears_dangling_preserve() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        let mut app = test_app(tmp.path());
        let settings = Settings::default();
        app.settings = Some(settings.clone());
        app.offset = 400;
        app.file_page_input = 3;
        app.selected = None;
        app.preserve_selection_path = None;
        app.load_request = 7;
        app.load_active = true;
        app.results = Some(SearchResponse {
            relaxed: false,
            generation: 1,
            results: Vec::new(),
            total: 1000,
            complete: true,
            total_relation: "exact".into(),
            candidate_count: 1000,
            candidate_count_exact: true,
            examined: 1000,
            elapsed_ms: 1.0,
            index_entries: 1000,
            coverage_complete: true,
        });

        // 静默换代刷新即便无选中项也必须保留当前页码与已有结果
        let _ = app.tx.send(Message::Loaded {
            request: 7,
            silent: true,
            result: Ok(Loaded {
                settings,
                persisted: true,
                index: None,
                name_dirs: None,
                notice: None,
                offer_setup: false,
            }),
        });
        app.messages(&ctx);
        assert_eq!(app.offset, 400);
        assert_eq!(app.file_page_input, 3);
        assert!(app.results.is_some());

        // Message::Search 回包后必须闭环清理悬空的 preserve_selection_path
        app.preserve_selection_path = Some((false, r"D:\已删除\不存在.txt".into()));
        let req = app.gate.next();
        let epoch = app.gate.epoch;
        let _ = app.tx.send(Message::Search {
            request: req,
            epoch,
            result: Ok(SearchResponse {
                relaxed: false,
                generation: 2,
                results: Vec::new(),
                total: 0,
                complete: true,
                total_relation: "exact".into(),
                candidate_count: 0,
                candidate_count_exact: true,
                examined: 0,
                elapsed_ms: 0.5,
                index_entries: 0,
                coverage_complete: true,
            }),
        });
        app.messages(&ctx);
        assert!(
            app.preserve_selection_path.is_none(),
            "Message::Search 返回后必须闭环清理悬空 preserve_selection_path"
        );
    }

    #[test]
    fn sync_live_preview_cancels_inflight_and_resets_idle_when_hidden_or_narrow() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        let mut app = test_app(tmp.path());

        // 1. 用户关闭预览开关时取消在途任务并复位 Idle
        let cancel_a = Arc::new(AtomicBool::new(false));
        app.show_live_preview = false;
        app.live_preview_cancel = Some(cancel_a.clone());
        app.live_preview_key = Some("in-flight".into());
        app.live_preview = LivePreviewState::Loading {
            path: r"D:\测试\文档.docx".into(),
            name: "文档.docx".into(),
        };
        app.sync_live_preview(&ctx);
        assert!(cancel_a.load(Ordering::Acquire));
        assert!(matches!(app.live_preview, LivePreviewState::Idle));
        assert!(app.live_preview_key.is_none());

        // 2. 窄屏（< 1030pt）隐藏右侧预览面板时同样取消在途任务并复位 Idle
        let cancel_b = Arc::new(AtomicBool::new(false));
        app.show_live_preview = true;
        app.live_preview_cancel = Some(cancel_b.clone());
        app.live_preview_key = Some("narrow-flight".into());
        app.live_preview = LivePreviewState::Loading {
            path: r"D:\测试\文档.docx".into(),
            name: "文档.docx".into(),
        };
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(911.0, 512.0),
                )),
                ..Default::default()
            },
            |ctx| app.sync_live_preview(ctx),
        );
        assert!(cancel_b.load(Ordering::Acquire));
        assert!(matches!(app.live_preview, LivePreviewState::Idle));
        assert!(!is_live_preview_panel_visible(true, 911.0));
        assert!(is_live_preview_panel_visible(true, 1030.0));
    }

    #[test]
    fn preview_modal_distinguishes_same_zip_members_for_space_toggle_and_reconcile() {
        let tmp = tempfile::tempdir().unwrap();
        let zip_path = tmp.path().join("材料.zip");
        std::fs::write(&zip_path, b"zip-fixture").unwrap();
        let rev = FileRevision::at_path(&zip_path).unwrap();
        let zip_str = zip_path.to_string_lossy().into_owned();

        let loc_a = xs_content::Location::ArchiveEntry {
            entry: "附件/甲.docx".into(),
            inner: Box::new(xs_content::Location::Paragraph { number: 1 }),
        };
        let loc_b = xs_content::Location::ArchiveEntry {
            entry: "附件/乙.docx".into(),
            inner: Box::new(xs_content::Location::Paragraph { number: 2 }),
        };
        let hit_b: xs_content::ContentHit = serde_json::from_value(serde_json::json!({
            "path": zip_str,
            "location": loc_b,
            "score": 1.0,
            "snippet": "乙正文",
            "highlights": [],
            "revision": rev
        }))
        .unwrap();

        let modal_a = Preview::<egui::TextureHandle> {
            path: zip_str.clone(),
            entry: Some("附件/甲.docx".into()),
            identity: content::location_identity(&zip_str, &loc_a),
            name: "甲.docx（归档：材料.zip）".into(),
            content: PreviewContent::Text {
                text: "甲内容".into(),
                truncated: false,
                skipped_before: 0,
                total_segments: 1,
            },
            find_query: String::new(),
            find_index: 0,
            bound_revision: Some(rev),
        };
        // 同 ZIP 成员 A 与成员 B 按 (path, entry) 精确区分，按 Space 不会误关
        assert!(modal_a.matches_target(&zip_str, Some("附件/甲.docx")));
        assert!(!modal_a.matches_target(&zip_str, Some("附件/乙.docx")));
        assert!(!modal_a.matches_target(&zip_str, None));

        // 结果中仅剩同 ZIP 的成员 B（成员 A 已消失）时，弹窗 A 必须自动关闭
        let mut app = test_app(tmp.path());
        app.settings = Some(Settings {
            roots: vec![Scope::new(tmp.path().to_string_lossy().into_owned())],
            content_roots: vec![Scope::new(tmp.path().to_string_lossy().into_owned())],
            content_enabled: true,
            ..Default::default()
        });
        app.query = "乙正文".into();
        app.inline_content.hits = vec![hit_b];
        app.inline_content.total = 1;
        app.selected = Some(Selection::Content(0));
        app.preview = Some(modal_a);
        app.reconcile_selection_and_previews_after_content_update();
        assert!(
            app.preview.is_none(),
            "同 ZIP 中另一成员仍在结果内时，已消失成员的弹窗必须关闭"
        );
    }

    #[test]
    fn responsive_search_box_pager_and_multi_viewport_rendering_never_collide() {
        // 1. 搜索框宽/窄统计文案防压盖
        let (w_narrow, inline_narrow) = compute_search_box_layout(480.0, true, 220.0);
        assert!(!inline_narrow);
        assert!(w_narrow >= 400.0);
        let (w_edge, inline_edge) = compute_search_box_layout(619.0, true, 160.0);
        assert!(!inline_edge);
        assert!(w_edge >= 500.0);
        let (w_wide, inline_wide) = compute_search_box_layout(760.0, true, 220.0);
        assert!(inline_wide);
        assert!(w_wide >= 260.0);
        assert!(w_wide + 26.0 + 28.0 + 220.0 + 16.0 <= 760.5);

        // 2. 分页页码边界与跳转计算
        assert_eq!(compute_file_page_bounds(0, 0, 200), (1, 1));
        assert_eq!(compute_file_page_bounds(450, 200, 200), (2, 3));
        assert_eq!(compute_file_page_bounds(50_000, 0, 200), (1, 51));
        assert_eq!(target_offset_for_page(0, 51, 200), 0);
        assert_eq!(target_offset_for_page(3, 51, 200), 400);
        assert_eq!(target_offset_for_page(999, 51, 200), MAX_FILE_OFFSET);

        // 3. 多分辨率 × 100%/125%/150% 逻辑视口实渲染冒烟检查
        let tmp = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        let mut app = test_app(tmp.path());
        app.preview = None;
        app.settings = Some(Settings {
            roots: vec![Scope::new(tmp.path().to_string_lossy().into_owned())],
            content_roots: vec![Scope::new(tmp.path().to_string_lossy().into_owned())],
            content_enabled: true,
            ..Default::default()
        });
        for (w, h) in [
            (667.0, 440.0),
            (800.0, 528.0),
            (829.0, 553.0),
            (911.0, 512.0),
            (994.0, 664.0),
            (1093.0, 614.0),
            (1243.0, 830.0),
            (1366.0, 768.0),
            (1920.0, 1080.0),
        ] {
            let output = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(w, h),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    app.header(ctx);
                    app.footer(ctx);
                    app.main_panel(ctx);
                },
            );
            assert!(
                !output.shapes.is_empty(),
                "逻辑视口 {w}x{h} 应稳定渲染全部主框架元素"
            );
        }
    }

    #[test]
    fn stage0_ui_first_paint_trace_writes_anonymous_jsonl_only() {
        let tmp = tempfile::tempdir().unwrap();
        let trace_file = tmp.path().join("ui-trace.jsonl");
        let query = Some(UiSearchStamp {
            id: 42,
            scheduled_mono_ms: xs_platform::monotonic_ms(),
        });
        append_ui_first_paint_trace_to(
            &trace_file,
            "name",
            UiPaintKey {
                generation: 7,
                hits_count: 3,
                query,
            },
        );
        append_ui_first_paint_trace_to(
            &trace_file,
            "content",
            UiPaintKey {
                generation: 11,
                hits_count: 2,
                query,
            },
        );

        let body = std::fs::read_to_string(&trace_file).unwrap();
        let lines: Vec<&str> = body.lines().collect();
        assert_eq!(lines.len(), 2);

        let first: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(lines[0]).unwrap();
        let second: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(lines[1]).unwrap();
        let expected_keys: std::collections::BTreeSet<&str> = [
            "stage",
            "channel",
            "generation",
            "hits_count",
            "mono_ms",
            "query_id",
            "scheduled_mono_ms",
        ]
        .into_iter()
        .collect();
        let keys_1: std::collections::BTreeSet<&str> = first.keys().map(String::as_str).collect();
        let keys_2: std::collections::BTreeSet<&str> = second.keys().map(String::as_str).collect();
        assert_eq!(keys_1, expected_keys);
        assert_eq!(keys_2, expected_keys);
        assert_eq!(first["stage"], "ui_first_paint");
        assert_eq!(first["channel"], "name");
        assert_eq!(first["generation"], 7);
        assert_eq!(first["hits_count"], 3);
        assert_eq!(second["stage"], "ui_first_paint");
        assert_eq!(second["channel"], "content");
        assert_eq!(second["generation"], 11);
        assert_eq!(second["hits_count"], 2);
        assert_eq!(first["query_id"], 42);
        assert_eq!(first["query_id"], second["query_id"]);
        assert_eq!(first["scheduled_mono_ms"], second["scheduled_mono_ms"]);
        assert!(first["mono_ms"].as_u64().unwrap() >= first["scheduled_mono_ms"].as_u64().unwrap());
        assert!(second["mono_ms"].as_u64().unwrap() >= first["mono_ms"].as_u64().unwrap());
    }

    #[test]
    fn split_height_guarantees_content_floor_at_1040x700_and_renders_two_cards() {
        // 1. 纯数学边界验证：当 remaining >= 320pt 时，正文 ScrollArea 稳定 >= 190pt，且文件区受 0.48 与 (shared - 200).max(100) 约束
        for remaining in [320.0_f32, 360.0, 400.0, 444.0, 520.0] {
            let shared = (remaining - CONTENT_SECTION_HEADER_OVERHEAD).max(0.0);
            let upper = (shared * 0.48).min((shared - 200.0).max(100.0));
            for row_h in [28.0_f32, 51.0] {
                let (file_h, content_h) =
                    compute_split_file_and_content_heights(remaining, true, 50, row_h);
                assert!(
                    file_h <= upper + 1e-3,
                    "remaining={remaining} row_h={row_h}: file_h={file_h} 超出上限 {upper}"
                );
                assert!(
                    content_h >= MIN_CONTENT_SCROLL_HEIGHT_STANDARD - 1e-3,
                    "remaining={remaining} row_h={row_h}: content_h={content_h} 低于保底 190pt"
                );
            }
        }
        // 不展示正文区时，文件列表占用全部高度
        let (full_file_h, zero_content_h) =
            compute_split_file_and_content_heights(444.0, false, 50, 28.0);
        assert_eq!(full_file_h, 444.0);
        assert_eq!(zero_content_h, 0.0);

        // 2. 真实 1040×700 视口渲染验证（顶栏 + 底栏 + 右侧预览栏 + 20 条文件命中 + 4 条正文归档命中）
        let tmp = tempfile::tempdir().unwrap();
        let archive = tmp.path().join("材料.zip");
        std::fs::write(&archive, b"fixture").unwrap();
        let rev = FileRevision::at_path(&archive).unwrap();

        let ctx = egui::Context::default();
        let mut app = test_app(tmp.path());
        app.settings = Some(Settings {
            roots: vec![Scope::new(tmp.path().to_str().unwrap())],
            content_roots: vec![Scope::new(tmp.path().to_str().unwrap())],
            content_enabled: true,
            ..Default::default()
        });
        app.preview = None;
        app.show_sidebar = false;
        app.show_live_preview = true;
        app.compact_results = true;
        app.query = "party".into();
        app.results = Some(SearchResponse {
            relaxed: false,
            generation: 1,
            results: (1..=20)
                .map(|i| xs_core::SearchHit {
                    id: i,
                    name: format!("party_file_{i}.txt"),
                    path: tmp
                        .path()
                        .join(format!("party_file_{i}.txt"))
                        .to_string_lossy()
                        .into_owned(),
                    size: 1024,
                    modified: 1_760_000_000,
                    is_dir: false,
                    source: "local".into(),
                    score: 1,
                })
                .collect(),
            total: 420,
            complete: true,
            total_relation: "exact".into(),
            candidate_count: 420,
            candidate_count_exact: true,
            examined: 420,
            elapsed_ms: 0.4,
            index_entries: 1000,
            coverage_complete: true,
        });
        app.inline_content.query = app.query.clone();
        app.inline_content.total = 1280;
        app.inline_content.omitted_stale = 2;
        app.inline_content.stale_updates_available = true;
        app.inline_content.hits = (1..=4)
            .map(|n| {
                let location = xs_content::Location::ArchiveEntry {
                    entry: format!("dir/party_card_{n}.docx"),
                    inner: Box::new(xs_content::Location::Paragraph { number: n }),
                };
                serde_json::from_value(serde_json::json!({
                    "path": archive,
                    "location": location,
                    "score": 1.0,
                    "snippet": format!("正文摘录第 {n} 条：party 汇总说明与核对记录"),
                    "highlights": [],
                    "partial_warning": if n == 1 { Some("部分页待 OCR") } else { None },
                    "revision": rev
                }))
                .unwrap()
            })
            .collect();
        let output = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1040.0, 700.0),
                )),
                ..Default::default()
            },
            |ctx| {
                app.header(ctx);
                app.footer(ctx);
                app.live_preview_panel(ctx);
                app.main_panel(ctx);
            },
        );
        // 至少前 2 条正文摘要卡片标题必须在 1040×700 的可见裁剪区域内完整绘制
        for n in 1..=2 {
            let expected = format!("party_card_{n}.docx");
            assert!(
                output.shapes.iter().any(|s| {
                    matches!(&s.shape, egui::Shape::Text(t)
                        if t.galley.text() == expected && s.clip_rect.contains(t.pos))
                }),
                "1040×700 下正文区未完整绘制第 {n} 条卡片：{expected}"
            );
        }
    }

    #[test]
    fn minimized_monitor_guard_and_deferred_external_reload_work() {
        // 最小化守卫：最小化且非首次且授权未变时必须跳过 watch_status 读盘与唤醒
        assert!(should_skip_monitor_work_while_minimized(true, false, false));
        // 首次启动、窗口可见或发生授权范围变化时不得跳过
        assert!(!should_skip_monitor_work_while_minimized(true, true, false));
        assert!(!should_skip_monitor_work_while_minimized(
            false, false, false
        ));
        assert!(!should_skip_monitor_work_while_minimized(true, false, true));
        // 可见静止无条件重绘间隔已放宽至 15 秒
        assert_eq!(IDLE_REPAINT_INTERVAL, Duration::from_secs(15));

        // 最小化时收到 ExternalChange 必须推迟后台大索引重载，授权撤销仍立刻清缓存
        let tmp = tempfile::tempdir().unwrap();
        let mut app = test_app(tmp.path());
        app.smoke_test = false;
        app.monitor_demand.minimized.store(true, Ordering::Relaxed);
        app.tx
            .send(Message::ExternalChange(Some(Vec::new())))
            .unwrap();
        app.messages(&egui::Context::default());
        assert!(
            app.deferred_external_reload,
            "最小化期间收到的 ExternalChange 应推迟重载至窗口恢复"
        );
        assert!(!app.load_active, "最小化期间不得立刻触发后台重读大索引");
        assert!(
            app.results.is_none() && app.index.is_none(),
            "授权撤销时仍必须立即清空内存缓存"
        );
    }

    #[test]
    fn watch_status_r27_wait_age_breakdown_and_throughput_format_clearly() {
        assert_eq!(format_wait_age(None), "无积压");
        assert_eq!(format_wait_age(Some(0)), "不足 1 秒");
        assert_eq!(format_wait_age(Some(42)), "42 秒");
        assert_eq!(format_wait_age(Some(120)), "2 分钟");
        assert_eq!(format_wait_age(Some(185)), "3 分 5 秒");
        assert_eq!(format_wait_age(Some(3660)), "1 小时 1 分");

        let ws = WatchStatusSnapshot {
            history_discovered_new: 12,
            history_confirmed_unchanged: 500,
            history_actually_updated: 9,
            history_retrying: 4,
            minute_processed: 60,
            minute_updated: 8,
            minute_unchanged: 51,
            minute_failed: 1,
            ..Default::default()
        };
        let bd = format_watch_history_breakdown(&ws);
        assert!(bd.contains("新发现 12"));
        assert!(bd.contains("确认未变 500"));
        assert!(bd.contains("实际已更新 9"));
        assert!(bd.contains("历史重试 4"));

        let tp = format_watch_minute_throughput(&ws).unwrap();
        assert!(tp.contains("已处理 60"));
        assert!(tp.contains("更新 8"));
        assert!(tp.contains("未变 51"));
        assert!(tp.contains("失败 1"));
        assert_eq!(
            format_watch_minute_throughput(&WatchStatusSnapshot::default()),
            None
        );

        // 容器范围标签与非 ZIP 归档灰置原因说明验证
        assert_eq!(content::container_scope_label(ContainerScope::All), "全部");
        assert_eq!(
            content::container_scope_label(ContainerScope::FilesOnly),
            "文件夹内"
        );
        assert_eq!(
            content::container_scope_label(ContainerScope::ArchivesOnly),
            "压缩包内"
        );
        let loc_7z = xs_content::Location::ArchiveEntry {
            entry: "细则.docx".into(),
            inner: Box::new(xs_content::Location::Paragraph { number: 1 }),
        };
        assert!(
            content::archive_extract_unsupported_reason(r"D:\报送\材料.7z", &loc_7z)
                .contains("非 ZIP")
        );
    }
}
