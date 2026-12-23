//! 索引状态、系统集成与零联网合规自检中心。
//!
//! 检查与导出均调用同一个本地脱敏诊断入口；系统集成部分提供资源管理器右键菜单
//! 免提权注册/移除、纯本地《零联网合规自检报告》生成/复制/导出，以及电源与只读极速服务状态监控。

use crate::{utility, ACCENT, BACKGROUND, BORDER, ERROR, INK, MUTED, SOFT};
use eframe::egui::{self, Color32, RichText, Stroke};
use serde_json::Value;
use std::{
    io::Write,
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver, TryRecvError},
    time::{Duration, SystemTime},
};
use xs_core::persistence::Store;
use xs_platform::{
    ComplianceReport, FileRevision, PowerStatus, ScanProgress, ServiceState, Settings, SpeedMode,
};

enum Task {
    Read,
    Export(PathBuf),
}

struct Snapshot {
    report: Value,
    publication_age: Option<Duration>,
}

impl Snapshot {
    fn read(dir: &Path, report: Value) -> Result<Self, &'static str> {
        if report["schema"].as_u64() != Some(1) || report["network"].as_bool() != Some(false) {
            return Err("诊断格式与当前界面不兼容，请修复安装后重试。");
        }
        let publication_age = report["index"]["generation"]
            .as_u64()
            .and_then(|generation| publication_age(dir, generation));
        Ok(Self {
            report,
            publication_age,
        })
    }
}

fn publication_age(dir: &Path, generation: u64) -> Option<Duration> {
    let store = Store::open_read_only(dir.join("index")).ok()?;
    let pointer = store.directory().join("CURRENT.json");
    let before = FileRevision::at_path(&pointer).ok()?;
    if store.current_generation().ok().flatten() != Some(generation)
        || before != FileRevision::at_path(&pointer).ok()?
    {
        return None;
    }
    let seconds = u64::try_from(before.modified.seconds).ok()?;
    let modified =
        SystemTime::UNIX_EPOCH.checked_add(Duration::new(seconds, before.modified.nanoseconds))?;
    SystemTime::now().duration_since(modified).ok()
}

type Outcome = Result<(Snapshot, bool), &'static str>;
type ComplianceOutcome = Result<(ComplianceReport, String), String>;

/// 格式化系统电源状态徽章文案，返回 `(文本, 是否处于省电退让状态)`。
pub(crate) fn power_badge_text(power: PowerStatus) -> (String, bool) {
    if power.is_critical_battery() {
        let pct = power.battery_percent.unwrap_or(0);
        (format!("极低电量 {pct}% · 省电退让"), true)
    } else if power.should_throttle() {
        match (power.on_ac_power, power.battery_percent, power.power_saver) {
            (false, Some(pct), true) => (format!("电池 {pct}% · 省电模式"), true),
            (false, Some(pct), false) => (format!("电池供电 {pct}% · 低功耗退让"), true),
            (false, None, _) => ("电池供电 · 低功耗退让".into(), true),
            (true, Some(pct), true) => (format!("交流供电 {pct}% · 省电模式"), true),
            (true, None, true) => ("系统省电模式 · 低功耗退让".into(), true),
            (true, Some(pct), false) => (format!("低电量 {pct}% · 低功耗退让"), true),
            (true, None, false) => ("交流供电 · 全速".into(), false),
        }
    } else if let Some(pct) = power.battery_percent {
        (format!("交流供电 {pct}% · 全速"), false)
    } else {
        ("交流供电 · 全速".into(), false)
    }
}

/// 格式化只读极速索引服务状态徽章文案，返回 `(文本, 是否运行中)`。
pub(crate) fn service_badge_text(state: ServiceState) -> (&'static str, bool) {
    match state {
        ServiceState::Running => ("极速只读服务：运行中", true),
        ServiceState::Stopped => ("极速只读服务：已停止", false),
        ServiceState::NotInstalled => ("极速只读服务：未安装", false),
        ServiceState::Unavailable => ("极速只读服务：不可用", false),
    }
}

/// 格式化当前实际生效的扫描模式徽章文案，返回 `(文本, 是否处于极速服务模式)`。
pub(crate) fn scan_mode_badge_text(
    mode: Option<SpeedMode>,
    service: ServiceState,
) -> (&'static str, bool) {
    match mode.unwrap_or(SpeedMode::Standard) {
        SpeedMode::Standard => ("扫描模式：标准遍历", false),
        SpeedMode::FastService if service == ServiceState::Running => {
            ("扫描模式：极速只读服务", true)
        }
        SpeedMode::FastService => ("扫描模式：标准遍历（极速服务未就绪）", false),
        SpeedMode::OnDemandElevated => ("扫描模式：按需提权", false),
    }
}

#[derive(Default)]
pub(crate) struct Pane {
    open: bool,
    destination: String,
    probe_path: String,
    probe_result: Option<Vec<String>>,
    pending: Option<Receiver<Outcome>>,
    snapshot: Option<Snapshot>,
    notice: Option<&'static str>,
    error: Option<&'static str>,
    // 系统集成与零联网合规中心状态
    context_menu_registered: bool,
    power_status: PowerStatus,
    service_state: Option<ServiceState>,
    integration_notice: Option<String>,
    integration_error: Option<String>,
    compliance_pending: Option<Receiver<ComplianceOutcome>>,
    compliance_report: Option<(ComplianceReport, String)>,
    compliance_save_path: String,
}

impl Pane {
    pub(crate) fn open(&mut self, ctx: &egui::Context, dir: &Path) {
        if !self.open && self.pending.is_none() {
            self.start(ctx, dir, Task::Read);
        }
        self.refresh_system_status(dir);
        self.open = true;
    }

    fn refresh_system_status(&mut self, dir: &Path) {
        self.context_menu_registered = xs_platform::is_explorer_context_menu_registered();
        self.power_status = xs_platform::query_power_status();
        self.service_state = Some(xs_platform::service_status());
        if self.compliance_save_path.trim().is_empty() {
            self.compliance_save_path = dir
                .join("xunshu-compliance-report.md")
                .to_string_lossy()
                .into_owned();
        }
    }

    fn start(&mut self, ctx: &egui::Context, dir: &Path, task: Task) {
        self.notice = None;
        self.error = None;
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        let dir = dir.to_path_buf();
        std::thread::spawn(move || {
            let export = matches!(&task, Task::Export(_));
            let mut args = vec!["doctor".into(), "--json".into()];
            if let Task::Export(path) = task {
                args.extend(["--export".into(), path.to_string_lossy().into_owned()]);
            }
            let result = utility::run(dir.clone(), &args)
                // 底层错误可能带配置路径。诊断界面只显示固定状态和建议。
                .map_err(|_| {
                    if export {
                        "导出失败，请确认目标是可写的本地新文件，且路径尚未被占用。"
                    } else {
                        "无法读取本机诊断，请重试或修复安装。"
                    }
                })
                .and_then(|report| Snapshot::read(&dir, report))
                .map(|snapshot| (snapshot, export));
            let _ = tx.send(result);
            ctx.request_repaint();
        });
        self.pending = Some(rx);
    }

    fn start_compliance_report(&mut self, ctx: &egui::Context, dir: &Path) {
        if self.compliance_pending.is_some() {
            return;
        }
        self.integration_notice = None;
        self.integration_error = None;
        let data_dir = dir.to_path_buf();
        let ctx = ctx.clone();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let result = (|| -> anyhow::Result<(ComplianceReport, String)> {
                let exe = xs_runtime::application_exe()?;
                let exe_dir = exe
                    .parent()
                    .ok_or_else(|| anyhow::anyhow!("无法定位程序所在目录"))?;
                let report = xs_platform::generate_compliance_report(exe_dir, &data_dir)?;
                let markdown = xs_platform::render_compliance_markdown(&report);
                Ok((report, markdown))
            })()
            .map_err(|error| format!("{error:#}"));
            let _ = tx.send(result);
            ctx.request_repaint();
        });
        self.compliance_pending = Some(rx);
    }

    /// 返回用户显式触发的重建请求，调用方继续使用既有扫描授权入口。
    pub(crate) fn show(
        &mut self,
        ctx: &egui::Context,
        dir: &Path,
        settings: Option<&Settings>,
        current_generation: Option<u64>,
        progress: Option<&ScanProgress>,
        can_rebuild: bool,
    ) -> bool {
        if let Some(receiver) = &self.pending {
            match receiver.try_recv() {
                Ok(Ok((snapshot, exported))) => {
                    self.pending = None;
                    self.snapshot = Some(snapshot);
                    if exported {
                        self.notice = Some("脱敏报告已导出为新文件。");
                    }
                }
                Ok(Err(error)) => {
                    self.pending = None;
                    self.error = Some(error);
                }
                Err(TryRecvError::Disconnected) => {
                    self.pending = None;
                    self.error = Some("本机诊断已中断，请重试。");
                }
                Err(TryRecvError::Empty) => {}
            }
        }
        if let Some(receiver) = &self.compliance_pending {
            match receiver.try_recv() {
                Ok(Ok(report)) => {
                    self.compliance_pending = None;
                    self.compliance_report = Some(report);
                    self.integration_notice =
                        Some("已生成《寻枢纯本地零联网合规自检报告》，可一键复制或保存。".into());
                }
                Ok(Err(error)) => {
                    self.compliance_pending = None;
                    self.integration_error = Some(format!("生成合规报告失败：{error}"));
                }
                Err(TryRecvError::Disconnected) => {
                    self.compliance_pending = None;
                    self.integration_error = Some("合规自检任务异常中断，请重试。".into());
                }
                Err(TryRecvError::Empty) => {}
            }
        }
        if !self.open {
            return false;
        }
        let mut open = true;
        let mut task = None;
        let mut rebuild = false;
        let mut run_compliance = false;
        let mut copy_compliance = false;
        let mut save_compliance = false;

        egui::Window::new("索引状态、系统集成与合规中心")
            .open(&mut open)
            .default_width(580.0)
            .default_height(560.0)
            .vscroll(true)
            .show(ctx, |ui| {
                // 1. 电源与只读极速服务实时状态徽章
                egui::Frame::new()
                    .fill(BACKGROUND)
                    .stroke(Stroke::new(1.0_f32, BORDER))
                    .corner_radius(8)
                    .inner_margin(12)
                    .show(ui, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(RichText::new("本机运行环境").strong().color(INK));
                            let (power_text, throttled) = power_badge_text(self.power_status);
                            status_pill(
                                ui,
                                &power_text,
                                if throttled {
                                    Color32::from_rgb(255, 245, 232)
                                } else {
                                    SOFT
                                },
                                if throttled {
                                    Color32::from_rgb(184, 92, 0)
                                } else {
                                    ACCENT
                                },
                            );
                            let svc_state = self
                                .service_state
                                .unwrap_or(ServiceState::Unavailable);
                            let (mode_text, fast_active) =
                                scan_mode_badge_text(settings.map(|s| s.mode), svc_state);
                            status_pill(
                                ui,
                                mode_text,
                                if fast_active { SOFT } else { Color32::WHITE },
                                if fast_active { ACCENT } else { MUTED },
                            );
                            let (svc_text, running) = service_badge_text(svc_state);
                            status_pill(
                                ui,
                                svc_text,
                                if running { SOFT } else { Color32::WHITE },
                                if running { ACCENT } else { MUTED },
                            );
                            if ui.small_button("刷新状态").clicked() {
                                self.refresh_system_status(dir);
                            }
                        });
                    });

                ui.add_space(10.0);

                // 2. 资源管理器右键菜单集成（HKCU 免提权）
                ui.label(RichText::new("Windows 资源管理器右键菜单（当前用户免提权）").strong());
                ui.horizontal_wrapped(|ui| {
                    let menu_label = if self.context_menu_registered {
                        "已注册“使用寻枢搜索此目录”"
                    } else {
                        "尚未注册右键菜单"
                    };
                    status_pill(
                        ui,
                        menu_label,
                        if self.context_menu_registered {
                            SOFT
                        } else {
                            BACKGROUND
                        },
                        if self.context_menu_registered {
                            ACCENT
                        } else {
                            MUTED
                        },
                    );
                    if ui.button("注册右键菜单").clicked() {
                        self.integration_error = None;
                        self.integration_notice = None;
                        match xs_runtime::application_exe()
                            .map_err(|e| anyhow::anyhow!("无法定位寻枢程序路径：{e}"))
                            .and_then(|exe| {
                                xs_platform::register_explorer_context_menu(&exe)
                                    .map_err(|e| anyhow::anyhow!("{e}"))
                            }) {
                            Ok(()) => {
                                self.context_menu_registered =
                                    xs_platform::is_explorer_context_menu_registered();
                                self.integration_notice =
                                    Some("已注册资源管理器右键菜单（仅写入 HKCU，免提权且可一键移除）。".into());
                            }
                            Err(err) => {
                                self.integration_error = Some(format!("注册右键菜单失败：{err:#}"));
                            }
                        }
                    }
                    if ui.button("移除右键菜单").clicked() {
                        self.integration_error = None;
                        self.integration_notice = None;
                        match xs_platform::unregister_explorer_context_menu() {
                            Ok(()) => {
                                self.context_menu_registered =
                                    xs_platform::is_explorer_context_menu_registered();
                                self.integration_notice =
                                    Some("已干净移除资源管理器右键菜单注册表项。".into());
                            }
                            Err(err) => {
                                self.integration_error = Some(format!("移除右键菜单失败：{err}"));
                            }
                        }
                    }
                });

                ui.add_space(10.0);

                // 3. 一键生成/复制/保存《零联网合规辅助自查报告》
                ui.label(
                    RichText::new("零联网合规辅助自查（静态配置与本地环境核验）").strong(),
                );
                ui.label(
                    RichText::new(
                        "仅采集本机目录边界、防火墙出站规则与核心程序 SHA-256 供辅助自查，不替代全场景抓包或外部合规审计。",
                    )
                    .small()
                    .color(MUTED),
                );
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .add_enabled(
                            self.compliance_pending.is_none(),
                            egui::Button::new("一键生成《辅助自查与静态配置核验报告》"),
                        )
                        .clicked()
                    {
                        run_compliance = true;
                    }
                    if self.compliance_pending.is_some() {
                        ui.spinner();
                        ui.label("正在只读采集本机二进制 SHA-256 与防火墙静态配置…");
                    }
                    if let Some((report, _)) = &self.compliance_report {
                        let passed = report.zero_network_verified;
                        status_pill(
                            ui,
                            if passed {
                                "静态配置核验：未发现异常（辅助自查）"
                            } else {
                                "存在待确认项"
                            },
                            if passed {
                                SOFT
                            } else {
                                Color32::from_rgb(255, 241, 241)
                            },
                            if passed { ACCENT } else { ERROR },
                        );
                    }
                });
                if let Some((report, _)) = &self.compliance_report {
                    ui.label(
                        RichText::new(format!(
                            "平台：{}/{} · 防火墙：{} · 已采集核心二进制哈希 {} 个 · 数据目录边界：{}",
                            report.os,
                            report.arch,
                            report.firewall_check.status_summary,
                            report.binaries.len(),
                            if report.data_dir_boundary.is_local_valid {
                                "本机目录有效"
                            } else {
                                "存在异常"
                            }
                        ))
                        .small()
                        .color(MUTED),
                    );
                    ui.horizontal(|ui| {
                        if ui.button("复制合规报告 (Markdown)").clicked() {
                            copy_compliance = true;
                        }
                        if ui.button("保存合规报告 (.md)").clicked() {
                            save_compliance = true;
                        }
                    });
                    ui.add(
                        egui::TextEdit::singleline(&mut self.compliance_save_path)
                            .desired_width(f32::INFINITY)
                            .hint_text("输入合规报告保存的本地绝对路径 (.md)"),
                    );
                }
                if let Some(err) = &self.integration_error {
                    ui.colored_label(ERROR, err);
                }
                if let Some(msg) = &self.integration_notice {
                    ui.label(RichText::new(msg).small().color(ACCENT));
                }

                ui.separator();

                // 4. 索引脱敏诊断状态
                if let Some(snapshot) = &self.snapshot {
                    show_report(ui, snapshot, current_generation);
                    if self.pending.is_some() || self.error.is_some() {
                        ui.label("此处仍显示上次完成检查时的状态。");
                    }
                }
                if let Some(progress) = progress {
                    ui.label(format!(
                        "当前扫描已检查 {} 项，已收录 {} 项，错误 {} 项。",
                        progress.visited, progress.indexed, progress.errors
                    ));
                }
                if self.pending.is_some() {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label("正在读取本机诊断…");
                    });
                }
                if let Some(error) = self.error {
                    ui.colored_label(crate::ERROR, error);
                }
                if let Some(notice) = self.notice {
                    ui.label(notice);
                }
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .add_enabled(self.pending.is_none(), egui::Button::new("刷新诊断"))
                        .clicked()
                    {
                        task = Some(Task::Read);
                    }
                    rebuild = ui
                        .add_enabled(can_rebuild, egui::Button::new("重新扫描已授权范围"))
                        .clicked();
                });
                ui.separator();
                ui.label(
                    "导出会重新检查索引。报告仅含版本、状态和统计数字，省略路径、查询和正文。",
                );
                ui.add(
                    egui::TextEdit::singleline(&mut self.destination)
                        .desired_width(f32::INFINITY)
                        .hint_text("输入新诊断文件的本地绝对路径"),
                );
                if ui
                    .add_enabled(
                        self.pending.is_none() && !self.destination.trim().is_empty(),
                        egui::Button::new("导出脱敏报告"),
                    )
                    .clicked()
                {
                    let path = PathBuf::from(self.destination.trim());
                    if path.is_absolute() {
                        task = Some(Task::Export(path));
                    } else {
                        self.notice = None;
                        self.error = Some("请输入新诊断文件的本地绝对路径。");
                    }
                }
                ui.separator();
                ui.label("为什么搜不到？输入任意本地文件路径，即时排查范围、过滤策略与云盘占位符原因：");
                ui.add(
                    egui::TextEdit::singleline(&mut self.probe_path)
                        .desired_width(f32::INFINITY)
                        .hint_text("输入需要排查的本地文件绝对路径"),
                );
                if ui
                    .add_enabled(
                        !self.probe_path.trim().is_empty(),
                        egui::Button::new("排查路径"),
                    )
                    .clicked()
                {
                    self.probe_result = Some(diagnose_missing_path(
                        Path::new(self.probe_path.trim()),
                        settings,
                    ));
                }
                if let Some(lines) = &self.probe_result {
                    for line in lines {
                        ui.label(line);
                    }
                }
            });
        self.open = open;
        if let Some(task) = task {
            self.start(ctx, dir, task);
        }
        if run_compliance {
            self.start_compliance_report(ctx, dir);
        }
        if copy_compliance {
            if let Some((_, md)) = &self.compliance_report {
                ctx.copy_text(md.clone());
                self.integration_notice =
                    Some("已复制《寻枢纯本地零联网合规自检报告》(Markdown) 到剪贴板。".into());
                self.integration_error = None;
            }
        }
        if save_compliance {
            if let Some((_, md)) = &self.compliance_report {
                let target = PathBuf::from(self.compliance_save_path.trim());
                if !target.is_absolute() {
                    self.integration_error = Some("请输入合规报告的本地绝对路径。".into());
                } else {
                    match save_markdown_local(&target, md) {
                        Ok(()) => {
                            self.integration_error = None;
                            self.integration_notice =
                                Some(format!("已保存合规自检报告至：{}", target.display()));
                        }
                        Err(err) => {
                            self.integration_error = Some(format!("保存合规报告失败：{err:#}"));
                        }
                    }
                }
            }
        }
        rebuild
    }
}

fn save_markdown_local(target: &Path, markdown: &str) -> anyhow::Result<()> {
    xs_platform::validate_local_path(target, true)?;
    xs_platform::write_local_replace(target, |file| file.write_all(markdown.as_bytes()))?;
    Ok(())
}

fn status_pill(ui: &mut egui::Ui, text: &str, fill: Color32, color: Color32) {
    egui::Frame::new()
        .fill(fill)
        .stroke(Stroke::new(1.0_f32, BORDER))
        .corner_radius(5)
        .inner_margin(egui::Margin::symmetric(6, 2))
        .show(ui, |ui| ui.label(RichText::new(text).small().color(color)));
}

fn status(value: &Value) -> &'static str {
    match value.as_str() {
        Some("readable" | "local_accessible") => "可读",
        Some("missing") => "未创建",
        Some("scope_mismatch") => "索引范围已变化，请重新扫描",
        Some("scope_unverified") => "索引范围未验证",
        Some("invalid_configuration") => "设置无效",
        Some("invalid_local_path") => "本地路径无效",
        Some("invalid_snapshot") => "索引无法校验",
        Some("access_denied") => "访问被拒绝",
        Some("runtime_unverified") => "需通过桌面操作验证",
        Some("unsupported") => "当前不可用",
        _ => "无法访问",
    }
}

fn show_report(ui: &mut egui::Ui, snapshot: &Snapshot, current_generation: Option<u64>) {
    let report = &snapshot.report;
    let index = &report["index"];
    let settings = &report["settings"];
    ui.label(format!("寻枢 {} · 离线", env!("CARGO_PKG_VERSION")));
    for (name, value) in [
        ("设置", &settings["state"]),
        ("数据目录", &report["disk"]["data_directory"]),
        ("索引", &index["state"]),
        ("快捷键", &report["hotkey"]["state"]),
        ("提权服务", &report["privileged_service"]["state"]),
    ] {
        ui.label(format!("{name}　{}", status(value)));
    }
    if let Some(mode) = settings["requested_mode"].as_str() {
        ui.label(format!(
            "配置采集模式　{}",
            match mode {
                "standard" => "标准扫描",
                "on_demand_elevated" => "按需提权采集",
                "fast_service" => "提权服务采集",
                _ => "未知模式",
            }
        ));
    }
    let roots = &settings["configured_roots"];
    if let (Some(accessible), Some(denied), Some(unavailable)) = (
        roots["accessible"].as_u64(),
        roots["denied"].as_u64(),
        roots["unavailable"].as_u64(),
    ) {
        ui.label(format!(
            "已配置范围　{accessible} 个可访问，{denied} 个权限不足，{unavailable} 个不可用"
        ));
    }
    if let (Some(generation), Some(entries), Some(bytes), Some(complete)) = (
        index["generation"].as_u64(),
        index["entries"].as_u64(),
        index["snapshot_bytes"].as_u64(),
        index["coverage_complete"].as_bool(),
    ) {
        let coverage = if complete {
            "扫描覆盖完整"
        } else {
            "扫描覆盖未完成"
        };
        ui.label(format!("代次 {generation} · {entries} 项 · {coverage}"));
        ui.label(format!("索引快照占用磁盘 {}", crate::size_label(bytes)));
        if current_generation.is_some_and(|current| current != generation) {
            ui.label("当前索引已换代，请刷新诊断。");
        } else if let Some(age) = snapshot.publication_age {
            ui.label(format!("检查时距离索引发布 {} 秒", age.as_secs()));
        }
        ui.label("索引发布时间与文件变更可搜时延分别测量。进程树内存由性能验收测量。");
    }
}

/// 面向用户的“为什么搜不到？”路径诊断器，按范围、类型策略、智能排除与文件存在性逐项排查。
pub(crate) fn diagnose_missing_path(path: &Path, settings: Option<&Settings>) -> Vec<String> {
    let mut findings = Vec::new();
    if !path.is_absolute() {
        findings.push("路径不是绝对路径，请输入完整本地路径。".into());
        return findings;
    }
    if let Err(err) = xs_platform::validate_local_path(path, false) {
        findings.push(format!("本地路径安全检查提示：{err}"));
    }
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                findings.push("该条目是符号链接：为避免死循环，默认扫描会跳过符号链接。".into());
            }
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                const CLOUD_MASK: u32 = 0x0000_1000 | 0x0004_0000 | 0x0040_0000;
                if meta.file_attributes() & CLOUD_MASK != 0 {
                    findings.push("该文件是未下载到本地的云盘占位符：正文索引会主动跳过以防止误触发自动下载。".into());
                }
            }
        }
        Err(err) => {
            findings.push(format!("文件系统无法访问该路径：{err}"));
        }
    }
    let Some(settings) = settings else {
        findings.push("尚未加载索引范围设置，请先完成首次范围向导。".into());
        return findings;
    };
    if settings.roots.is_empty() {
        findings.push("当前尚未配置任何扫描磁盘或目录。".into());
        return findings;
    }
    let matched_scope = settings.roots.iter().find(|scope| {
        let root = Path::new(&scope.path);
        path.starts_with(root)
    });
    match matched_scope {
        None => findings.push("该路径不在任何已勾选的扫描磁盘或目录范围内，请在“搜索范围与设置”中添加其所在磁盘或父目录。".into()),
        Some(scope) => {
            findings.push(format!("已命中扫描范围：{}", scope.path));
            if let Some(allowed) = &scope.extensions {
                let ext = path
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(str::to_ascii_lowercase)
                    .unwrap_or_default();
                if allowed.is_empty() {
                    findings.push("该范围当前设置为“仅文件夹”，不会收录普通文件。".into());
                } else if !ext.is_empty() && !allowed.iter().any(|item| item == &ext) {
                    findings.push(format!(
                        "扩展名 .{ext} 不在该范围的收录文件类型白名单中，请切换为“所有文件类型”或补充该后缀。"
                    ));
                }
            }
        }
    }
    if findings.len() == 1 {
        findings.push(
            "范围与策略检查均已通过：若仍搜不到，请点击“重新扫描已授权范围”刷新索引代次。".into(),
        );
    }
    findings
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn rejects_other_protocols_and_never_echoes_unknown_state() {
        let dir = Path::new("unused");
        assert!(Snapshot::read(dir, json!({"schema":2,"network":false})).is_err());
        assert!(Snapshot::read(dir, json!({"schema":1,"network":true})).is_err());
        assert!(Snapshot::read(dir, json!({"schema":1,"network":false})).is_ok());
        assert_eq!(status(&json!("private-path-marker")), "无法访问");
        assert_eq!(status(&json!("access_denied")), "访问被拒绝");
    }

    #[test]
    fn missing_path_diagnoser_identifies_scope_and_extension_mismatch() {
        let mut settings = Settings::default();
        let (root_path, outside_path, wrong_ext_path) = if cfg!(windows) {
            (
                r"C:\synthetic\docs",
                r"C:\synthetic\other\a.pdf",
                r"C:\synthetic\docs\note.txt",
            )
        } else {
            (
                "/synthetic/docs",
                "/synthetic/other/a.pdf",
                "/synthetic/docs/note.txt",
            )
        };
        settings.roots.push(xs_platform::Scope {
            path: root_path.into(),
            extensions: Some(vec!["pdf".into()]),
            smart_excludes: true,
        });
        let outside = diagnose_missing_path(Path::new(outside_path), Some(&settings));
        assert!(outside.iter().any(|line| line.contains("不在任何已勾选")));
        let wrong_ext = diagnose_missing_path(Path::new(wrong_ext_path), Some(&settings));
        assert!(wrong_ext.iter().any(|line| line.contains(".txt")));
    }

    #[test]
    fn power_and_service_badges_reflect_runtime_states() {
        let ac = PowerStatus {
            on_ac_power: true,
            battery_percent: Some(95),
            power_saver: false,
        };
        let (text, throttled) = power_badge_text(ac);
        assert!(!throttled);
        assert!(text.contains("交流供电"));

        let batt = PowerStatus {
            on_ac_power: false,
            battery_percent: Some(12),
            power_saver: true,
        };
        let (text, throttled) = power_badge_text(batt);
        assert!(throttled);
        assert!(text.contains("极低电量"));

        assert!(service_badge_text(ServiceState::Running).1);
        assert!(!service_badge_text(ServiceState::NotInstalled).1);

        assert_eq!(
            scan_mode_badge_text(Some(SpeedMode::Standard), ServiceState::NotInstalled),
            ("扫描模式：标准遍历", false)
        );
        assert_eq!(
            scan_mode_badge_text(Some(SpeedMode::FastService), ServiceState::Running),
            ("扫描模式：极速只读服务", true)
        );
        assert_eq!(
            scan_mode_badge_text(Some(SpeedMode::FastService), ServiceState::Stopped),
            ("扫描模式：标准遍历（极速服务未就绪）", false)
        );
    }
}
