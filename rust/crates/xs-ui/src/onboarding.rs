//! 一次性桌面引导与内存中的示例搜索。

use std::{
    io::ErrorKind,
    path::Path,
    sync::mpsc::{self, Receiver, TryRecvError},
};

use eframe::egui::{self, Color32, RichText};
use xs_core::{
    index::{FileRecord, IndexBuilder},
    Index, SearchOptions,
};

use crate::{filename_query, primary, Filter, ACCENT, BACKGROUND, BORDER, INK, MUTED, SOFT};

const MARKER: &str = "quick-start-v1.seen";
const EXAMPLE: &str = "动议 2026 pdf";
const SAMPLE: [&str; 4] = [
    "2026 年项目动议.pdf",
    "2025 年项目动议.pdf",
    "2026 年项目动议.jpg",
    "2026 年会议纪要.pdf",
];

#[derive(Default)]
enum Automatic {
    #[default]
    Unchecked,
    Checking(Receiver<anyhow::Result<bool>>),
    Done,
}

#[derive(Default)]
pub(crate) struct Guide {
    automatic: Automatic,
    open: bool,
    demo: Option<Demo>,
}

#[derive(PartialEq, Eq)]
pub(crate) enum Action {
    None,
    ChooseFolders,
    FocusSearch,
}

fn claim(profile: &Path) -> anyhow::Result<bool> {
    let path = profile.join(MARKER);
    match xs_platform::atomic_write_local(&path, b"1\n", false) {
        Ok(_) => Ok(true),
        Err(xs_platform::PlatformError::Io { source, .. })
            if source.kind() == ErrorKind::AlreadyExists =>
        {
            Ok(false)
        }
        Err(error) => {
            // 有些文件系统的原子发布将目标已存在报告为路径冲突。
            if xs_platform::open_local_read(&path).is_ok() {
                Ok(false)
            } else {
                Err(error.into())
            }
        }
    }
}

struct Demo {
    index: Index,
    query: String,
    filter: Filter,
    selected: Option<String>,
    focus: bool,
}

impl Demo {
    fn new() -> anyhow::Result<Self> {
        let mut builder = IndexBuilder::default();
        for name in SAMPLE {
            builder.add(FileRecord {
                path: if cfg!(windows) {
                    format!(r"C:\寻枢示例\{name}")
                } else {
                    format!("/寻枢示例/{name}")
                },
                size: 0,
                modified: 0,
                is_dir: false,
                source: "sample".into(),
            })?;
        }
        Ok(Self {
            index: builder.finish(1)?,
            query: EXAMPLE.into(),
            filter: Filter::All,
            selected: None,
            focus: true,
        })
    }

    fn show(&mut self, ui: &mut egui::Ui) {
        ui.label(RichText::new("用示例文件练习").strong().color(INK));
        ui.label(
            RichText::new("在这里可以试关键词、类型和文件查看。")
                .small()
                .color(MUTED),
        );
        let edit = ui.add(
            egui::TextEdit::singleline(&mut self.query)
                .id_salt("first_run_example_query")
                .char_limit(120)
                .desired_width(f32::INFINITY),
        );
        if std::mem::take(&mut self.focus) {
            edit.request_focus();
        }
        if edit.changed() {
            self.selected = None;
        }
        ui.horizontal_wrapped(|ui| {
            for filter in [Filter::All, Filter::Documents, Filter::Pictures] {
                if ui
                    .selectable_value(&mut self.filter, filter, filter.label())
                    .changed()
                {
                    self.selected = None;
                }
            }
            if ui.small_button("填入示例查询").clicked() {
                self.query = EXAMPLE.into();
                self.filter = Filter::All;
                self.selected = None;
                edit.request_focus();
            }
        });
        let query = self.filter.query(&filename_query(&self.query, true));
        match self.index.search(&query, &SearchOptions::default(), None) {
            Ok(response) if response.results.is_empty() => {
                ui.label("示例文件中没有匹配项。可缩短关键词或切回全部类型。");
            }
            Ok(response) => {
                for hit in response.results {
                    ui.horizontal(|ui| {
                        ui.label(&hit.name);
                        if ui.small_button("查看示例").clicked() {
                            self.selected = Some(hit.name);
                        }
                    });
                }
            }
            Err(_) => {
                ui.label("请检查示例查询的语法。");
            }
        }
        if let Some(name) = &self.selected {
            egui::Frame::new()
                .fill(SOFT)
                .corner_radius(8)
                .inner_margin(10)
                .show(ui, |ui| {
                    ui.label(RichText::new(name).strong());
                    ui.label("这是寻枢内置的练习条目。正式搜索中，可以查看文件位置和可用操作。");
                });
        }
    }
}

impl Guide {
    pub(crate) fn auto_offer(&mut self, ctx: &egui::Context, profile: &Path) -> bool {
        match &self.automatic {
            Automatic::Unchecked => {
                let (tx, rx) = mpsc::channel();
                let profile = profile.to_path_buf();
                let ctx = ctx.clone();
                std::thread::spawn(move || {
                    let _ = tx.send(claim(&profile));
                    ctx.request_repaint();
                });
                self.automatic = Automatic::Checking(rx);
            }
            Automatic::Checking(rx) => match rx.try_recv() {
                Ok(Ok(show)) => {
                    self.automatic = Automatic::Done;
                    self.open |= show;
                }
                Ok(Err(_)) | Err(TryRecvError::Disconnected) => {
                    self.automatic = Automatic::Done;
                    self.open = true;
                    return true;
                }
                Err(TryRecvError::Empty) => {}
            },
            Automatic::Done => {}
        }
        false
    }

    pub(crate) fn reopen(&mut self) {
        self.open = true;
        self.demo = None;
    }

    pub(crate) fn is_open(&self) -> bool {
        self.open
    }

    pub(crate) fn show(
        &mut self,
        ctx: &egui::Context,
        configured: bool,
        native_hotkey: bool,
    ) -> Action {
        if !self.open {
            return Action::None;
        }
        let mut action = Action::None;
        let mut close = false;
        let width = (ctx.content_rect().width() - 70.0).clamp(250.0, 510.0);
        let height = (ctx.content_rect().height() - 120.0).clamp(110.0, 410.0);
        let modal = egui::Modal::new(egui::Id::new("quick_start_v1"))
            .frame(
                egui::Frame::new()
                    .fill(Color32::WHITE)
                    .corner_radius(14)
                    .inner_margin(22)
                    .stroke(egui::Stroke::new(1.0_f32, BORDER)),
            )
            .show(ctx, |ui| {
                ui.set_width(width);
                ui.heading(if configured {
                    "快速上手"
                } else {
                    "欢迎使用寻枢"
                });
                egui::ScrollArea::vertical()
                    .max_height(height)
                    .show(ui, |ui| {
                        if let Some(demo) = &mut self.demo {
                            demo.show(ui);
                        } else {
                            ui.label("输入关键词找文件，空格可以叠加搜索条件。");
                            ui.label(RichText::new(EXAMPLE).color(ACCENT).strong());
                            ui.add_space(10.0);
                            egui::Frame::new()
                                .fill(BACKGROUND)
                                .corner_radius(8)
                                .inner_margin(10)
                                .show(ui, |ui| {
                                    ui.label(if native_hotkey {
                                        "双击 Ctrl · 打开快捷搜索"
                                    } else {
                                        "点击「快捷搜索」· 打开快捷窗"
                                    });
                                    ui.label("快捷窗 · 方向键选择，Enter 打开，Esc 退出快捷窗");
                                    ui.label("主窗口 · Ctrl+K 回到搜索框");
                                });
                            if ui.button("试搜示例").clicked() {
                                self.demo = Demo::new().ok();
                            }
                        }
                    });
                ui.add_space(8.0);
                ui.horizontal_wrapped(|ui| {
                    if configured {
                        if ui.add(primary("开始搜索")).clicked() {
                            action = Action::FocusSearch;
                        }
                    } else if ui.add(primary("选择搜索目录")).clicked() {
                        action = Action::ChooseFolders;
                    }
                    close = ui.button("跳过").clicked();
                });
            });
        if close || modal.should_close() || action != Action::None {
            self.open = false;
            self.demo = None;
            if action == Action::None {
                return Action::FocusSearch;
            }
        }
        action
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn automatic_offer_is_persisted_without_changing_settings() {
        let profile = tempfile::tempdir().unwrap();
        let settings = profile.path().join("settings.json");
        xs_platform::atomic_write_local(&settings, b"fixture", false).unwrap();
        assert!(claim(profile.path()).unwrap());
        assert!(!claim(profile.path()).unwrap());
        assert_eq!(std::fs::read(settings).unwrap(), b"fixture");
    }

    #[test]
    fn demo_returns_one_pdf() {
        let demo = Demo::new().unwrap();
        let query = filename_query(EXAMPLE, true);
        let result = demo
            .index
            .search(&query, &SearchOptions::default(), None)
            .unwrap();
        assert_eq!(result.results.len(), 1);
        assert_eq!(result.results[0].name, SAMPLE[0]);
    }
}
