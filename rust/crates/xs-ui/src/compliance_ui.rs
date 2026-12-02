//! 显式查看巡检结果与导出本地台账，扫描和哈希在后台线程完成。

use eframe::egui;
use std::{
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, TryRecvError},
        Arc,
    },
};
use xs_content::compliance::{self, Criteria, Report, Scope};

type Response = Result<(Report, bool), String>;

#[derive(Default)]
pub(crate) struct Pane {
    criteria: Option<Criteria>,
    path: String,
    report: Option<Report>,
    pending: Option<(Arc<AtomicBool>, Receiver<Response>)>,
    outcome: Option<String>,
}

impl Pane {
    pub(crate) fn open(&mut self, ctx: &egui::Context, dir: &Path, scope: Scope) {
        if self.criteria.is_none_or(|criteria| criteria.scope != scope) {
            self.start(ctx, dir, Criteria::new(scope), None);
        }
    }

    fn stop(&mut self) {
        if let Some((stop, _)) = self.pending.take() {
            stop.store(true, Ordering::Release);
        }
    }

    fn start(
        &mut self,
        ctx: &egui::Context,
        dir: &Path,
        criteria: Criteria,
        path: Option<PathBuf>,
    ) {
        self.stop();
        self.criteria = Some(criteria);
        self.outcome = None;
        self.report = None;
        let stop = Arc::new(AtomicBool::new(false));
        let signal = Arc::clone(&stop);
        let (tx, rx) = mpsc::channel();
        let dir = dir.to_owned();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let reply = compliance::scan(&dir, criteria, path.as_deref(), &signal)
                .map(|report| (report, path.is_some()))
                .map_err(|error| format!("{error:#}"));
            let _ = tx.send(reply);
            ctx.request_repaint();
        });
        self.pending = Some((stop, rx));
    }

    pub(crate) fn show(&mut self, ctx: &egui::Context, dir: &Path) {
        let Some(criteria) = self.criteria else {
            return;
        };
        if let Some((_, rx)) = &self.pending {
            match rx.try_recv() {
                Ok(Ok((report, exported))) => {
                    self.pending = None;
                    if exported {
                        self.outcome = Some(format!(
                            "已导出 {} 项，{} 项无法取得 SHA-256。",
                            report.exported, report.omitted_unhashed
                        ));
                    }
                    self.report = Some(report);
                }
                Ok(Err(error)) => {
                    self.pending = None;
                    self.outcome = Some(error);
                }
                Err(TryRecvError::Disconnected) => {
                    self.pending = None;
                    self.outcome = Some("巡检已中断，请重试。".into());
                }
                Err(TryRecvError::Empty) => {}
            }
        }
        let mut open = true;
        let mut next = None;
        egui::Window::new("本地保密巡检")
            .open(&mut open)
            .default_width(520.0)
            .show(ctx, |ui| {
                ui.horizontal_wrapped(|ui| {
                    for (scope, label) in
                        [(Scope::Secret, "密级标记"), (Scope::Sensitive, "敏感信息")]
                    {
                        if ui
                            .selectable_label(criteria.scope == scope, label)
                            .clicked()
                        {
                            next = Some((Criteria::new(scope), None));
                        }
                    }
                });
                ui.label("巡检当前已授权并完成收录的正文。命中表示需要人工核对。");
                if self.pending.is_some() {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        if ui.button("取消巡检").clicked() {
                            self.stop();
                            self.outcome = Some("巡检已取消。".into());
                        }
                    });
                }
                if let Some(message) = &self.outcome {
                    ui.label(message);
                }
                if let Some(report) = &self.report {
                    ui.label(format!(
                        "{} 项命中 · {} 项已变化或不可读取",
                        report.matched, report.omitted_stale
                    ));
                    if !report.coverage_complete {
                        ui.label("正文覆盖尚未确认完整，巡检仅代表当前快照。");
                    }
                    egui::ScrollArea::vertical()
                        .max_height(220.0)
                        .show(ui, |ui| {
                            for hit in &report.hits {
                                ui.label(egui::RichText::new(&hit.path).strong());
                                ui.label(hit.rules.join(" · "));
                                ui.separator();
                            }
                        });
                    ui.horizontal(|ui| {
                        if ui
                            .add_enabled(criteria.offset > 0, egui::Button::new("上一页"))
                            .clicked()
                        {
                            next = Some((
                                Criteria {
                                    offset: criteria.offset.saturating_sub(criteria.limit),
                                    ..criteria
                                },
                                None,
                            ));
                        }
                        if ui
                            .add_enabled(
                                criteria.offset + criteria.limit < report.matched,
                                egui::Button::new("下一页"),
                            )
                            .clicked()
                        {
                            next = Some((
                                Criteria {
                                    offset: criteria.offset + criteria.limit,
                                    ..criteria
                                },
                                None,
                            ));
                        }
                    });
                }
                ui.separator();
                ui.add(
                    egui::TextEdit::singleline(&mut self.path)
                        .desired_width(f32::INFINITY)
                        .hint_text("输入新的本地台账绝对路径（.csv 或 .md）"),
                );
                if ui
                    .add_enabled(
                        self.pending.is_none()
                            && self.report.is_some()
                            && !self.path.trim().is_empty(),
                        egui::Button::new("导出保密台账"),
                    )
                    .clicked()
                {
                    let path = PathBuf::from(self.path.trim());
                    if path.is_absolute() {
                        next = Some((criteria, Some(path)));
                    } else {
                        self.outcome = Some("请输入新的本地绝对路径。".into());
                    }
                }
                ui.label("台账包含文件路径和规则编号，在本机保管。");
            });
        if !open {
            self.stop();
            *self = Self::default();
        } else if let Some((criteria, path)) = next {
            self.start(ctx, dir, criteria, path);
        }
    }
}
