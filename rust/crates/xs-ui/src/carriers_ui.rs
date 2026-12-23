//! 政务离线物理载体库管理界面（U盘、移动硬盘、光盘、归档介质）。
//!
//! 登记后仅读取元信息生成独立快照并同步合入主索引，拔出物理介质后仍可秒搜并展示载体编号徽章。

use crate::{size_label, ACCENT, BACKGROUND, BORDER, ERROR, INK, MUTED, SOFT};
use eframe::egui::{self, Color32, RichText, Stroke};
use std::{
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver, TryRecvError},
    thread,
};
use xs_core::{
    list_carriers, register_carrier_from_dir, remove_carrier, CarrierKind, CarrierManifest,
};

type CarrierTaskResult = Result<(String, Vec<CarrierManifest>), String>;

pub(crate) struct CarriersPane {
    pub(crate) open: bool,
    loaded: bool,
    carriers: Vec<CarrierManifest>,
    label: String,
    kind: CarrierKind,
    root_dir: String,
    notes: String,
    pending: Option<Receiver<CarrierTaskResult>>,
    notice: Option<String>,
    error: Option<String>,
}

impl Default for CarriersPane {
    fn default() -> Self {
        Self {
            open: false,
            loaded: false,
            carriers: Vec::new(),
            label: String::new(),
            kind: CarrierKind::UsbDrive,
            root_dir: String::new(),
            notes: String::new(),
            pending: None,
            notice: None,
            error: None,
        }
    }
}

impl CarriersPane {
    pub(crate) fn toggle(&mut self, dir: &Path) {
        self.open = !self.open;
        if self.open && !self.loaded {
            self.reload_list(dir);
        }
    }

    fn reload_list(&mut self, dir: &Path) {
        match list_carriers(dir) {
            Ok(list) => {
                self.carriers = list;
                self.loaded = true;
                self.error = None;
            }
            Err(err) => {
                self.error = Some(format!("读取离线载体清单失败：{err:#}"));
            }
        }
    }

    /// 渲染离线物理载体管理窗体；若登记或移除了载体，返回 `true` 通知主界面刷新主索引。
    pub(crate) fn show(&mut self, ctx: &egui::Context, dir: &Path) -> bool {
        let mut index_changed = false;
        if let Some(rx) = &self.pending {
            match rx.try_recv() {
                Ok(Ok((msg, carriers))) => {
                    self.pending = None;
                    self.carriers = carriers;
                    self.loaded = true;
                    self.notice = Some(msg);
                    self.error = None;
                    index_changed = true;
                }
                Ok(Err(err)) => {
                    self.pending = None;
                    self.error = Some(err);
                }
                Err(TryRecvError::Disconnected) => {
                    self.pending = None;
                    self.error = Some("离线载体操作任务异常退出".into());
                }
                Err(TryRecvError::Empty) => {}
            }
        }
        if !self.open {
            return index_changed;
        }

        let mut open = self.open;
        let mut do_register = false;
        let mut remove_id: Option<(String, String)> = None;
        let mut do_refresh = false;

        egui::Window::new("离线物理载体库（U盘 / 移动硬盘 / 光盘）")
            .open(&mut open)
            .default_size([600.0, 480.0])
            .vscroll(true)
            .show(ctx, |ui| {
                ui.label(
                    RichText::new("为涉密/归档 U盘、光盘、移动硬盘建立离线目录快照。介质拔出后，主搜索框依然可秒搜并标注载体编号。")
                        .small()
                        .color(MUTED),
                );
                ui.add_space(8.0);

                egui::Frame::new()
                    .fill(BACKGROUND)
                    .stroke(Stroke::new(1.0_f32, BORDER))
                    .corner_radius(8)
                    .inner_margin(12)
                    .show(ui, |ui| {
                        ui.label(RichText::new("登记新物理载体").strong().color(INK));
                        ui.add_space(4.0);
                        ui.horizontal_wrapped(|ui| {
                            ui.label("载体编号/标签：");
                            ui.add(
                                egui::TextEdit::singleline(&mut self.label)
                                    .desired_width(180.0)
                                    .hint_text("如：3号政务U盘"),
                            );
                            ui.label("类型：");
                            egui::ComboBox::from_id_salt("carrier_kind")
                                .selected_text(self.kind.display_name())
                                .show_ui(ui, |ui| {
                                    for kind in [
                                        CarrierKind::UsbDrive,
                                        CarrierKind::ExternalHdd,
                                        CarrierKind::OpticalDisc,
                                        CarrierKind::ArchiveMedia,
                                    ] {
                                        ui.selectable_value(
                                            &mut self.kind,
                                            kind,
                                            kind.display_name(),
                                        );
                                    }
                                });
                        });
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            ui.label("介质目录路径：");
                            ui.add(
                                egui::TextEdit::singleline(&mut self.root_dir)
                                    .desired_width(f32::INFINITY)
                                    .hint_text(r"如：E:\ 或 D:\归档光盘镜像"),
                            );
                        });
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            ui.label("保管备注：");
                            ui.add(
                                egui::TextEdit::singleline(&mut self.notes)
                                    .desired_width(f32::INFINITY)
                                    .hint_text("可选，如：机要室 2026 年度归档"),
                            );
                        });
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            let busy = self.pending.is_some();
                            if ui
                                .add_enabled(
                                    !busy
                                        && !self.label.trim().is_empty()
                                        && !self.root_dir.trim().is_empty(),
                                    egui::Button::new("只读扫描并登记载体"),
                                )
                                .clicked()
                            {
                                do_register = true;
                            }
                            if ui
                                .add_enabled(!busy, egui::Button::new("刷新清单"))
                                .clicked()
                            {
                                do_refresh = true;
                            }
                            if busy {
                                ui.spinner();
                                ui.label("正在只读扫描并同步至主索引…");
                            }
                        });
                    });

                if let Some(error) = &self.error {
                    ui.colored_label(ERROR, error);
                }
                if let Some(notice) = &self.notice {
                    ui.label(RichText::new(notice).small().color(ACCENT));
                }

                ui.separator();
                ui.label(
                    RichText::new(format!("已登记离线载体（{} 个）", self.carriers.len()))
                        .strong(),
                );
                if self.carriers.is_empty() {
                    ui.label(RichText::new("当前尚未登记任何离线物理载体。").small().color(MUTED));
                } else {
                    for carrier in &self.carriers {
                        egui::Frame::new()
                            .fill(Color32::WHITE)
                            .stroke(Stroke::new(1.0_f32, BORDER))
                            .corner_radius(8)
                            .inner_margin(10)
                            .show(ui, |ui| {
                                ui.horizontal_wrapped(|ui| {
                                    egui::Frame::new()
                                        .fill(SOFT)
                                        .corner_radius(4)
                                        .inner_margin(egui::Margin::symmetric(6, 2))
                                        .show(ui, |ui| {
                                            ui.label(
                                                RichText::new(carrier.kind.display_name())
                                                    .small()
                                                    .color(ACCENT),
                                            );
                                        });
                                    ui.strong(&carrier.label);
                                    ui.label(
                                        RichText::new(format!(
                                            "{} 个文件 · {} · 识别公文 {} 份",
                                            carrier.file_count,
                                            size_label(carrier.total_bytes),
                                            carrier.doc_summaries.len()
                                        ))
                                        .small()
                                        .color(MUTED),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if ui
                                                .add_enabled(
                                                    self.pending.is_none(),
                                                    egui::Button::new("移除载体").small(),
                                                )
                                                .clicked()
                                            {
                                                remove_id = Some((
                                                    carrier.id.clone(),
                                                    carrier.label.clone(),
                                                ));
                                            }
                                        },
                                    );
                                });
                                if !carrier.notes.trim().is_empty() {
                                    ui.label(
                                        RichText::new(format!("备注：{}", carrier.notes))
                                            .small()
                                            .color(MUTED),
                                    );
                                }
                            });
                        ui.add_space(4.0);
                    }
                }
            });

        self.open = open;
        if do_refresh {
            self.reload_list(dir);
        }
        if do_register {
            let root = PathBuf::from(self.root_dir.trim());
            if !root.is_absolute() {
                self.error = Some("载体目录路径必须为本地绝对路径。".into());
            } else {
                let data_dir = dir.to_path_buf();
                let label = self.label.trim().to_owned();
                let kind = self.kind;
                let notes = self.notes.trim().to_owned();
                let ctx = ctx.clone();
                let (tx, rx) = mpsc::channel();
                thread::spawn(move || {
                    let result = (|| -> anyhow::Result<(String, Vec<CarrierManifest>)> {
                        let manifest = register_carrier_from_dir(
                            &data_dir, &label, kind, &root, &notes, None,
                        )?;
                        let all = list_carriers(&data_dir)?;
                        Ok((
                            format!(
                                "已登记离线载体「{}」（{} 个文件，{}）并同步至主索引。",
                                manifest.label,
                                manifest.file_count,
                                size_label(manifest.total_bytes)
                            ),
                            all,
                        ))
                    })()
                    .map_err(|e| format!("{e:#}"));
                    let _ = tx.send(result);
                    ctx.request_repaint();
                });
                self.pending = Some(rx);
                self.label.clear();
                self.root_dir.clear();
                self.notes.clear();
                self.error = None;
                self.notice = None;
            }
        }
        if let Some((id, label)) = remove_id {
            let data_dir = dir.to_path_buf();
            let ctx = ctx.clone();
            let (tx, rx) = mpsc::channel();
            thread::spawn(move || {
                let result = (|| -> anyhow::Result<(String, Vec<CarrierManifest>)> {
                    remove_carrier(&data_dir, &id)?;
                    let all = list_carriers(&data_dir)?;
                    Ok((format!("已移除离线载体「{label}」及其主索引记录。"), all))
                })()
                .map_err(|e| format!("{e:#}"));
                let _ = tx.send(result);
                ctx.request_repaint();
            });
            self.pending = Some(rx);
            self.error = None;
            self.notice = None;
        }
        index_changed
    }
}
