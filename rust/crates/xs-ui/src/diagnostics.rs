//! 索引状态面板。检查与导出均调用同一个本地脱敏诊断入口。

use crate::utility;
use eframe::egui;
use serde_json::Value;
use std::{
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver, TryRecvError},
    time::{Duration, SystemTime},
};
use xs_core::persistence::Store;
use xs_platform::{check_filename_scope, FileRevision, FilenameCoverage, ScanProgress, Settings};

enum Task {
    Read,
    Export(PathBuf),
    Feedback,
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

enum Exported {
    None,
    Doctor,
    Feedback(PathBuf),
}

type Outcome = Result<(Snapshot, Exported), &'static str>;

pub(crate) enum Action {
    None,
    Rebuild,
    Configure,
    Compliance,
}

#[derive(Default)]
pub(crate) struct Pane {
    open: bool,
    destination: String,
    probe_path: String,
    focus_probe: bool,
    probe_result: Option<String>,
    pending: Option<Receiver<Outcome>>,
    snapshot: Option<Snapshot>,
    notice: Option<&'static str>,
    error: Option<&'static str>,
    feedback: Option<PathBuf>,
}

impl Pane {
    pub(crate) fn open(&mut self, ctx: &egui::Context, dir: &Path) {
        if !self.open && self.pending.is_none() {
            self.start(ctx, dir, Task::Read);
        }
        self.open = true;
    }

    pub(crate) fn open_probe(&mut self, ctx: &egui::Context, dir: &Path) {
        self.open(ctx, dir);
        self.focus_probe = true;
    }

    fn start(&mut self, ctx: &egui::Context, dir: &Path, task: Task) {
        self.notice = None;
        self.error = None;
        self.feedback = None;
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        let dir = dir.to_path_buf();
        std::thread::spawn(move || {
            let export = !matches!(&task, Task::Read);
            let feedback = matches!(&task, Task::Feedback);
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
                .and_then(|snapshot| {
                    let exported = if feedback {
                        Exported::Feedback(
                            crate::runtime_log::export(&dir, snapshot.report.clone())
                                .map_err(|_| "反馈文件无法保存，请检查磁盘空间和目录权限。")?,
                        )
                    } else if export {
                        Exported::Doctor
                    } else {
                        Exported::None
                    };
                    Ok((snapshot, exported))
                });
            let _ = tx.send(result);
            ctx.request_repaint();
        });
        self.pending = Some(rx);
    }

    /// 交给工作台执行显式请求，复用现有的授权入口。
    pub(crate) fn show(
        &mut self,
        ctx: &egui::Context,
        dir: &Path,
        settings: Option<&Settings>,
        current_generation: Option<u64>,
        progress: Option<&ScanProgress>,
        can_rebuild: bool,
    ) -> Action {
        if let Some(receiver) = &self.pending {
            match receiver.try_recv() {
                Ok(Ok((snapshot, exported))) => {
                    self.pending = None;
                    self.snapshot = Some(snapshot);
                    match exported {
                        Exported::None => {}
                        Exported::Doctor => self.notice = Some("脱敏报告已导出为新文件。"),
                        Exported::Feedback(path) => self.feedback = Some(path),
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
        if !self.open {
            return Action::None;
        }
        let mut open = true;
        let mut task = None;
        let mut action = Action::None;
        egui::Window::new("索引状态与诊断")
            .open(&mut open)
            .default_width(500.0)
            .vscroll(true)
            .show(ctx, |ui| {
                ui.label(egui::RichText::new("为什么搜不到").strong());
                let path = ui.add(
                    egui::TextEdit::singleline(&mut self.probe_path)
                        .desired_width(f32::INFINITY)
                        .hint_text("粘贴要排查的本地文件完整路径"),
                );
                if std::mem::take(&mut self.focus_probe) {
                    path.request_focus();
                    path.scroll_to_me(Some(egui::Align::Min));
                }
                if path.changed() {
                    self.probe_result = None;
                }
                ui.horizontal_wrapped(|ui| {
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
                            dir,
                        ));
                    }
                    if ui
                        .add_enabled(settings.is_some(), egui::Button::new("搜索范围与设置"))
                        .clicked()
                    {
                        action = Action::Configure;
                    }
                });
                if let Some(result) = &self.probe_result {
                    ui.label(result);
                }
                ui.separator();
                if let Some(snapshot) = &self.snapshot {
                    show_report(ui, snapshot, current_generation);
                    if self.pending.is_some() || self.error.is_some() {
                        ui.label("此处仍显示上次完成检查时的状态。");
                    }
                }
                if ui.button("本地保密巡检").clicked() {
                    action = Action::Compliance;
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
                    if ui
                        .add_enabled(can_rebuild, egui::Button::new("重新扫描已授权范围"))
                        .clicked()
                    {
                        action = Action::Rebuild;
                    }
                });
                ui.separator();
                ui.label("反馈文件保存在本机，包含脱敏诊断及最近运行事件，可查看后自行分享。");
                if ui
                    .add_enabled(
                        self.pending.is_none(),
                        egui::Button::new("一键生成问题反馈"),
                    )
                    .clicked()
                {
                    task = Some(Task::Feedback);
                }
                if let Some(path) = &self.feedback {
                    ui.label(format!("反馈已生成：{}", path.display()));
                    if ui.small_button("复制反馈文件路径").clicked() {
                        ui.ctx().copy_text(path.display().to_string());
                    }
                }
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
            });
        self.open = open;
        if let Some(task) = task {
            self.start(ctx, dir, task);
        }
        action
    }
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
    ui.label(format!("寻枢 {}", env!("CARGO_PKG_VERSION")));
    ui.label(egui::RichText::new("纯本地零联网自检").strong());
    let offline = &report["offline"];
    let verified = offline["outbound"] == "blocked";
    ui.label(match (offline["mechanism"].as_str(), verified) {
        (Some("windows_firewall"), true) => "出站阻断已核验 · Windows 防火墙",
        (Some("linux_seccomp"), true) => "出站阻断已核验 · Linux 内核过滤器",
        _ => "出站阻断未核验",
    });
    if offline["ip_listener"] == "not_configured" && offline["mcp_transport"] == "stdio" {
        ui.label("应用未配置 IP 监听端口 · MCP 使用标准输入输出");
    }
    if let Some(checksums) = offline["model_resources"]["sha256"].as_object() {
        ui.collapsing("本地模型资源已校验 · SHA-256", |ui| {
            for (name, digest) in checksums {
                ui.label(name);
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(digest.as_str().unwrap_or_default()).monospace(),
                    )
                    .wrap(),
                );
            }
        });
    } else {
        ui.label("模型资源未通过校验或未安装");
    }
    ui.separator();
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
            "已发布快照覆盖完整"
        } else {
            "已发布快照覆盖不完整"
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
fn diagnose_missing_path(path: &Path, settings: Option<&Settings>, data_dir: &Path) -> String {
    if !path.is_absolute() {
        return "路径不是绝对路径，请输入完整本地路径。".into();
    }
    let Some(settings) = settings else {
        return "尚未加载索引范围设置，请先完成首次范围向导。".into();
    };
    match check_filename_scope(settings, path, &[data_dir.to_path_buf()]) {
        Ok(FilenameCoverage::OutsideScope) => {
            "该路径不在文件名索引的收录范围内。请在“搜索范围与设置”中核对父目录。".into()
        }
        Ok(FilenameCoverage::ExplicitExclusion) => {
            "该路径位于寻枢的数据目录，扫描时会跳过。".into()
        }
        Ok(FilenameCoverage::SmartExclusion) => {
            "该路径命中了收录范围的智能排除规则，例如版本库或缓存目录。可在“搜索范围与设置”中核对。"
                .into()
        }
        Ok(FilenameCoverage::Missing) => "文件或目录目前不存在，可能已删除或移动。".into(),
        Ok(FilenameCoverage::OtherMount) => {
            "该路径所在文件系统与收录根目录不同，扫描不会跨卷或跨挂载点。".into()
        }
        Ok(FilenameCoverage::UnsupportedEntry) => {
            "该条目不是普通文件或文件夹，扫描时会跳过。".into()
        }
        Ok(FilenameCoverage::ExtensionExcluded) => {
            let extension = path.extension().and_then(|ext| ext.to_str());
            match extension {
                Some(ext) => format!(
                    "扩展名 .{ext} 受到该范围的收录类型限制。请核对扩展名白名单或“仅文件夹”设置。"
                ),
                None => "该文件没有扩展名，当前范围限制了文件类型。请选择“所有文件类型”才能收录。"
                    .into(),
            }
        }
        Ok(FilenameCoverage::Eligible(entry)) => {
            const CLOUD_PLACEHOLDER: u32 = 0x0000_1000 | 0x0004_0000 | 0x0040_0000;
            if entry
                .attributes
                .is_some_and(|flags| flags & CLOUD_PLACEHOLDER != 0)
            {
                return "当前文件符合名称收录条件。云盘占位文件需先在本机下载，才能收录正文。"
                    .into();
            }
            "当前路径符合文件名收录条件。若结果中缺失，请核对搜索界面的类别和关键词，并检查索引代次或重新扫描。".into()
        }
        Err(error) => format!("无法核对该路径：{error}"),
    }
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
    fn missing_path_diagnosis_uses_the_same_scope_and_exclusions_as_the_scanner() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("docs");
        let nested = root.join("nested");
        let data = root.join("profile");
        let smart = root.join(".git");
        for dir in [&nested, &data, &smart] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let settings = Settings {
            roots: vec![
                xs_platform::Scope {
                    extensions: Some(vec!["pdf".into()]),
                    ..xs_platform::Scope::new(root.to_str().unwrap())
                },
                xs_platform::Scope::new(nested.to_str().unwrap()),
            ],
            ..Settings::default()
        };
        for (name, expected) in [
            ("nested/notes.TXT", "符合文件名收录条件"),
            ("nested/README", "符合文件名收录条件"),
            ("note.txt", "扩展名 .txt"),
            ("README", "没有扩展名"),
            (".git/object.pdf", "智能排除规则"),
            ("profile/data.pdf", "寻枢的数据目录"),
            ("missing.txt", "目前不存在"),
            ("../outside.pdf", "无法核对该路径"),
        ] {
            let path = root.join(name);
            if !name.starts_with("missing") && !name.starts_with("..") {
                std::fs::write(&path, b"synthetic").unwrap();
            }
            let result = diagnose_missing_path(&path, Some(&settings), &data);
            assert!(result.contains(expected), "{name}: {result}");
        }
        assert!(
            diagnose_missing_path(&nested, Some(&settings), &data).contains("符合文件名收录条件")
        );
        assert!(
            diagnose_missing_path(&fixture.path().join("outside.pdf"), Some(&settings), &data)
                .contains("不在文件名索引")
        );
    }
}
