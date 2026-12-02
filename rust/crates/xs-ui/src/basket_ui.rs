//! 在工作台与快捷搜索之间保留同一个材料汇编篮。

use anyhow::{ensure, Result};
use eframe::egui::{self, RichText};
use std::{
    path::{Path, PathBuf},
    sync::mpsc,
};
use xs_content::basket::{self, Item};

enum Request {
    Export { destination: PathBuf, archive: bool },
    CopySnippets,
}

enum Completed {
    Export(String),
    Snippets(String),
}

#[derive(Default)]
pub(crate) struct Basket {
    open: bool,
    items: Vec<Item>,
    destination: String,
    status: Option<Result<String, String>>,
    active: Option<mpsc::Receiver<Result<Completed, String>>>,
}

impl Basket {
    pub(crate) fn button(&mut self, ui: &mut egui::Ui) {
        if ui
            .small_button(format!("汇编篮 {}", self.items.len()))
            .on_hover_text("Ctrl+B 加入当前文件")
            .clicked()
        {
            self.open = !self.open;
        }
    }

    pub(crate) fn is_open(&self) -> bool {
        self.open
    }

    pub(crate) fn close(&mut self) {
        self.open = false;
    }

    pub(crate) fn add(&mut self, item: Result<Item>) {
        self.open = true;
        let result = item.and_then(|item| {
            if let Some(known) = self
                .items
                .iter_mut()
                .find(|known| known.path() == item.path())
            {
                if item.has_snippet() || !known.has_snippet() {
                    *known = item;
                }
                return Ok("已在汇编篮中");
            }
            ensure!(
                self.items.len() < basket::MAX_ITEMS,
                "汇编篮最多存放 {} 份材料",
                basket::MAX_ITEMS
            );
            self.items.push(item);
            Ok("已加入汇编篮")
        });
        self.status = Some(
            result
                .map(str::to_owned)
                .map_err(|error| format!("{error:#}")),
        );
    }

    pub(crate) fn show(&mut self, ctx: &egui::Context, profile: &Path) {
        if let Some(worker) = &self.active {
            let result = match worker.try_recv() {
                Ok(result) => Some(result),
                Err(mpsc::TryRecvError::Disconnected) => Some(Err("汇编工作已中断".into())),
                Err(mpsc::TryRecvError::Empty) => None,
            };
            if let Some(result) = result {
                self.active = None;
                self.status = Some(result.map(|completed| match completed {
                    Completed::Export(message) => message,
                    Completed::Snippets(text) => {
                        ctx.copy_text(text);
                        "已合并正文命中片段并复制到剪贴板".into()
                    }
                }));
                self.open = true;
            }
        }
        if !self.open {
            return;
        }
        let mut remove = None;
        let mut move_row = None;
        let mut request = None;
        let idle = self.active.is_none();
        egui::Window::new("材料汇编篮")
            .open(&mut self.open)
            .default_width(460.0)
            .show(ctx, |ui| {
                ui.label("Ctrl+B 收集搜索结果，导出时按列表顺序编号。");
                if self.items.is_empty() {
                    ui.label(RichText::new("汇编篮为空").color(crate::MUTED));
                }
                egui::ScrollArea::vertical()
                    .max_height(190.0)
                    .show(ui, |ui| {
                        for (row, item) in self.items.iter().enumerate() {
                            ui.push_id(row, |ui| {
                                ui.horizontal(|ui| {
                                    ui.add_enabled_ui(idle, |ui| {
                                        if ui
                                            .add_enabled(row > 0, egui::Button::new("上移").small())
                                            .clicked()
                                        {
                                            move_row = Some(row);
                                        }
                                        if ui.small_button("移除").clicked() {
                                            remove = Some(row);
                                        }
                                    });
                                    let name = item
                                        .path()
                                        .file_name()
                                        .unwrap_or_default()
                                        .to_string_lossy();
                                    ui.add(
                                        egui::Label::new(format!("{:02}  {name}", row + 1))
                                            .truncate(),
                                    )
                                    .on_hover_text(item.path().display().to_string());
                                })
                            });
                        }
                    });
                ui.add_enabled_ui(idle && !self.items.is_empty(), |ui| {
                    ui.label("输出路径");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.destination)
                            .desired_width(f32::INFINITY)
                            .hint_text("输入新的本机文件夹或 ZIP 的完整路径"),
                    );
                    let destination = self.destination.trim();
                    let zip_name = Path::new(destination)
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("zip"));
                    ui.horizontal_wrapped(|ui| {
                        if ui
                            .add_enabled(!destination.is_empty(), egui::Button::new("生成编号副本"))
                            .clicked()
                        {
                            request = Some(Request::Export {
                                destination: destination.into(),
                                archive: false,
                            });
                        }
                        if ui
                            .add_enabled(zip_name, egui::Button::new("生成 ZIP"))
                            .clicked()
                        {
                            request = Some(Request::Export {
                                destination: destination.into(),
                                archive: true,
                            });
                        }
                        if ui
                            .add_enabled(
                                self.items.iter().any(Item::has_snippet),
                                egui::Button::new("合并正文片段"),
                            )
                            .clicked()
                        {
                            request = Some(Request::CopySnippets);
                        }
                    });
                });
                if !idle {
                    ui.spinner();
                }
                if let Some(status) = &self.status {
                    match status {
                        Ok(message) => {
                            ui.label(message);
                        }
                        Err(message) => {
                            ui.colored_label(crate::ERROR, message);
                        }
                    }
                }
            });
        if let Some(row) = remove {
            self.items.remove(row);
        }
        if let Some(row) = move_row {
            self.items.swap(row, row - 1);
        }
        if let Some(request) = request {
            let (send, receive) = mpsc::channel();
            let items = self.items.clone();
            let profile = profile.to_path_buf();
            let ctx = ctx.clone();
            self.status = None;
            self.active = Some(receive);
            std::thread::spawn(move || {
                let result = match request {
                    Request::CopySnippets => {
                        basket::merge_snippets(&profile, &items).map(Completed::Snippets)
                    }
                    Request::Export {
                        destination,
                        archive,
                    } => basket::export(&profile, &items, &destination, archive).map(|outcome| {
                        let status = outcome
                            .warning()
                            .map_or_else(String::new, |warning| format!("\n{warning}"));
                        Completed::Export(format!("已生成 {}{status}", destination.display()))
                    }),
                };
                let _ = send.send(result.map_err(|error| format!("{error:#}")));
                ctx.request_repaint();
            });
        }
    }
}
