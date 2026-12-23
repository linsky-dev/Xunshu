//! 本地应用启动器与只读连接器（Chrome/Edge 书签、本地 Git 仓库）统一面板。
use eframe::egui::{self, RichText};
use std::path::Path;
use xs_content::connectors::{self, ConnectorItem};
use xs_platform::apps::{self, AppEntry};

use crate::{ACCENT, ERROR, MUTED};

#[derive(Default)]
pub(crate) struct ConnectorsPane {
    pub(crate) open: bool,
    filter: String,
    apps_loaded: bool,
    apps: Vec<AppEntry>,
    bookmarks_path: String,
    bookmarks: Vec<ConnectorItem>,
    git_dir: String,
    git_repos: Vec<ConnectorItem>,
    notice: Option<String>,
    error: Option<String>,
}

impl ConnectorsPane {
    pub(crate) fn toggle(&mut self) {
        self.open = !self.open;
        if self.open && !self.apps_loaded {
            self.apps = apps::discover_installed_apps();
            self.apps_loaded = true;
        }
    }

    pub(crate) fn show(&mut self, ctx: &egui::Context) {
        if !self.open {
            return;
        }
        let mut open = self.open;
        egui::Window::new("应用启动器与本地连接器")
            .open(&mut open)
            .default_size([560.0, 440.0])
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label("过滤：");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.filter)
                            .desired_width(280.0)
                            .hint_text("输入应用名、书签标题或仓库名"),
                    );
                    if ui.button("刷新本机应用").clicked() {
                        self.apps = apps::discover_installed_apps();
                        self.apps_loaded = true;
                    }
                });
                if let Some(error) = &self.error {
                    ui.colored_label(ERROR, error);
                }
                if let Some(notice) = &self.notice {
                    ui.label(RichText::new(notice).small().color(ACCENT));
                }
                ui.separator();
                ui.label(
                    RichText::new(format!("本机应用（已发现 {} 个）", self.apps.len())).strong(),
                );
                let matched_apps = apps::match_apps(&self.apps, &self.filter, 12);
                egui::ScrollArea::vertical()
                    .id_salt("apps_list")
                    .max_height(120.0)
                    .show(ui, |ui| {
                        if matched_apps.is_empty() {
                            ui.label(RichText::new("未匹配到本机应用。").small().color(MUTED));
                        }
                        let mut launch_app: Option<String> = None;
                        for app in matched_apps {
                            ui.horizontal(|ui| {
                                if ui.small_button("启动").clicked() {
                                    launch_app = Some(app.launch_target.clone());
                                }
                                ui.strong(&app.name);
                                ui.label(RichText::new(&app.launch_target).small().color(MUTED));
                            });
                        }
                        if let Some(target) = launch_app {
                            if let Err(err) = launch_app_entry(&target) {
                                self.error = Some(format!("启动应用失败：{err:#}"));
                            } else {
                                self.notice = Some(format!("已启动：{target}"));
                            }
                        }
                    });
                ui.separator();
                ui.label(RichText::new("Chrome / Edge 本地书签连接器（只读离线）").strong());
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.bookmarks_path)
                            .desired_width(340.0)
                            .hint_text("输入本地 Bookmarks JSON 文件绝对路径"),
                    );
                    if ui.button("载入书签").clicked() {
                        self.error = None;
                        self.notice = None;
                        match connectors::load_chrome_bookmarks(Path::new(
                            self.bookmarks_path.trim(),
                        )) {
                            Ok(items) => {
                                self.notice =
                                    Some(format!("已离线载入 {} 条浏览器书签。", items.len()));
                                self.bookmarks = items;
                            }
                            Err(err) => self.error = Some(format!("书签载入失败：{err:#}")),
                        }
                    }
                });
                let needle = self.filter.trim().to_lowercase();
                egui::ScrollArea::vertical()
                    .id_salt("bookmarks_list")
                    .max_height(95.0)
                    .show(ui, |ui| {
                        for item in self
                            .bookmarks
                            .iter()
                            .filter(|item| {
                                needle.is_empty()
                                    || item.title.to_lowercase().contains(&needle)
                                    || item.uri.to_lowercase().contains(&needle)
                            })
                            .take(20)
                        {
                            ui.horizontal_wrapped(|ui| {
                                if ui.small_button("打开").clicked() {
                                    ctx.open_url(egui::OpenUrl::new_tab(&item.uri));
                                }
                                ui.strong(&item.title);
                                ui.label(RichText::new(&item.snippet).small().color(MUTED));
                            });
                        }
                    });
                ui.separator();
                ui.label(RichText::new("本地 Git 仓库连接器（只读离线）").strong());
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.git_dir)
                            .desired_width(340.0)
                            .hint_text("输入本地 Git 仓库目录绝对路径"),
                    );
                    if ui.button("探测仓库").clicked() {
                        self.error = None;
                        self.notice = None;
                        match connectors::inspect_local_git_repo(Path::new(self.git_dir.trim())) {
                            Ok(Some(repo)) => {
                                self.notice = Some(format!("已发现仓库：{}", repo.title));
                                self.git_repos.retain(|r| r.uri != repo.uri);
                                self.git_repos.insert(0, repo);
                            }
                            Ok(None) => self.error = Some("该目录未包含 .git 仓库。".into()),
                            Err(err) => self.error = Some(format!("探测失败：{err:#}")),
                        }
                    }
                });
                let mut open_repo: Option<String> = None;
                for repo in &self.git_repos {
                    if needle.is_empty() || repo.title.to_lowercase().contains(&needle) {
                        ui.horizontal_wrapped(|ui| {
                            if ui.small_button("打开目录").clicked() {
                                open_repo = Some(repo.uri.clone());
                            }
                            ui.strong(&repo.title);
                            ui.label(RichText::new(&repo.snippet).small().color(MUTED));
                        });
                    }
                }
                if let Some(uri) = open_repo {
                    if let Err(err) = crate::open_path(Path::new(&uri)) {
                        self.error = Some(format!("打开仓库目录失败：{err:#}"));
                    }
                }
            });
        self.open = open;
    }
}

/// 直接启动本机应用：Linux 解析 .desktop Exec 并直接 spawn，Windows 通过外壳打开 .lnk/.exe。
pub(crate) fn launch_app_entry(target: &str) -> anyhow::Result<()> {
    #[cfg(target_os = "linux")]
    {
        let args = apps::parse_desktop_exec(target)
            .map_err(|e| anyhow::anyhow!("无法解析本机应用启动命令：{e}"))?;
        let mut cmd = std::process::Command::new(&args[0]);
        cmd.args(&args[1..]);
        cmd.spawn()?;
        Ok(())
    }
    #[cfg(not(target_os = "linux"))]
    {
        crate::open_path(Path::new(target))
    }
}
