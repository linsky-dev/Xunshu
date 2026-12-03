//! 快捷搜索窗口。

use super::*;

impl App {
    fn dismiss_quick(&mut self, ctx: &egui::Context) {
        #[cfg(windows)]
        if self.desktop_commands.is_some() {
            self.emit_desktop(&RendererMessage::RequestQuickPark);
            return;
        }
        self.request_close(ctx);
    }

    pub(super) fn quick_panel(
        &mut self,
        ctx: &egui::Context,
        ime_active: bool,
        ime_committed: bool,
    ) {
        let (down, up, enter, escape) = if ime_active {
            (false, false, false, false)
        } else {
            ctx.input_mut(|input| {
                let mut key = |key| input.consume_key(egui::Modifiers::NONE, key);
                (
                    key(egui::Key::ArrowDown),
                    key(egui::Key::ArrowUp),
                    key(egui::Key::Enter),
                    key(egui::Key::Escape),
                )
            })
        };
        if down {
            self.navigate(true);
        } else if up {
            self.navigate(false);
        }
        if escape {
            self.dismiss_quick(ctx);
        }
        let mut open = false;
        let mut show_main = false;
        let mut diagnose = false;
        let mut open_recent = None;
        let mut recent = Vec::new();
        if self.query.trim().is_empty() {
            if let Some(settings) = &self.settings {
                recent = self
                    .activity
                    .frecency
                    .iter()
                    .filter(|row| {
                        let path = Path::new(&row.path);
                        settings.allows_filename(path, false).unwrap_or(false)
                            || settings.allows_content(path, false).unwrap_or(false)
                    })
                    .take(4)
                    .cloned()
                    .collect::<Vec<_>>();
            }
        }
        if !recent.is_empty() {
            if down {
                self.quick_recent_selection = Some(
                    self.quick_recent_selection
                        .map_or(0, |row| (row + 1).min(recent.len() - 1)),
                );
            } else if up {
                self.quick_recent_selection =
                    Some(self.quick_recent_selection.unwrap_or(0).saturating_sub(1));
            } else if enter {
                open_recent = recent
                    .get(self.quick_recent_selection.unwrap_or(0))
                    .map(|item| item.path.clone());
            }
        }
        if !ime_active {
            ctx.input_mut(|input| {
                for (row, key) in [
                    egui::Key::Num1,
                    egui::Key::Num2,
                    egui::Key::Num3,
                    egui::Key::Num4,
                ]
                .into_iter()
                .enumerate()
                {
                    if input.consume_key(egui::Modifiers::COMMAND, key) {
                        open_recent = recent.get(row).map(|item| item.path.clone());
                    }
                }
            });
        }
        let mut changed = false;
        let mut launch_app_row = None;
        let mut open_connector_row = None;
        #[cfg(windows)]
        let mut native_menu = None;
        let external_only = self.external_only();
        let app_hits = self.matching_apps();
        let connector_hits = self.matching_connectors();
        egui::TopBottomPanel::bottom("quick_footer")
            .frame(
                egui::Frame::new()
                    .fill(BACKGROUND)
                    .inner_margin(egui::Margin::symmetric(16, 9)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(if self.searching {
                            "正在搜索…"
                        } else {
                            "↑↓ 选择   Enter 打开   Esc 隐藏"
                        })
                        .small()
                        .color(MUTED),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("打开主窗口 ↗").clicked() {
                            show_main = true;
                        }
                        self.basket.button(ui);
                    });
                });
            });
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(Color32::WHITE)
                    .inner_margin(egui::Margin::symmetric(18, 14)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.image((self.brand_icon.id(), Vec2::splat(22.0)));
                    ui.label(RichText::new("寻枢快捷搜索").strong().size(15.0).color(INK));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("隐藏").clicked() {
                            self.dismiss_quick(ctx);
                        }
                    });
                });
                ui.add_space(8.0);
                let edit = ui.add_sized(
                    [ui.available_width(), 38.0],
                    egui::TextEdit::singleline(&mut self.query)
                        .id(query_input_id(View::Quick))
                        .font(FontId::proportional(18.0))
                        .hint_text("搜索文件名、正文或应用"),
                );
                if self.focus_query {
                    self.focus_query = false;
                    edit.request_focus();
                }
                changed = edit.changed();
                self.filter_chip(ui);
                ui.add_space(8.0);
                ui.horizontal_wrapped(|ui| {
                    for filter in Filter::OPTIONS {
                        if ui
                            .selectable_label(self.filter == filter, filter.label())
                            .clicked()
                        {
                            self.filter = filter;
                            self.schedule_search(true);
                        }
                    }
                });
                ui.separator();
                if !app_hits.is_empty() {
                    ui.label(RichText::new("本机应用").small().color(ACCENT));
                    for (row, app) in app_hits.iter().enumerate() {
                        let response = ui.add_sized(
                            [ui.available_width(), 30.0],
                            egui::Button::selectable(
                                self.selected_app == Some(row),
                                format!("{}  ·  应用", app.name),
                            )
                            .truncate(),
                        );
                        if response.clicked() {
                            self.selected_app = Some(row);
                            self.selected_connector = None;
                            self.selected = None;
                            self.content.select_row(None);
                            edit.request_focus();
                        }
                        if response.double_clicked() {
                            launch_app_row = Some(row);
                        }
                    }
                    ui.separator();
                }
                if !connector_hits.is_empty() {
                    ui.label(RichText::new("已授权本地来源").small().color(ACCENT));
                    for (row, item) in connector_hits.iter().enumerate() {
                        let kind = if item.source == "connector:git_repo" {
                            "仓库"
                        } else if item.source.starts_with("plugin:") {
                            "本地来源"
                        } else {
                            "书签"
                        };
                        let response = ui.add_sized(
                            [ui.available_width(), 30.0],
                            egui::Button::selectable(
                                self.selected_connector == Some(row),
                                format!("{}  ·  {kind}", item.title),
                            )
                            .truncate(),
                        );
                        if response.clicked() {
                            self.selected_connector = Some(row);
                            self.selected_app = None;
                            self.selected = None;
                            self.content.select_row(None);
                            edit.request_focus();
                        }
                        if response.double_clicked() {
                            open_connector_row = Some(row);
                        }
                    }
                    ui.separator();
                }
                let body_hits = self.show_body_results(ui, true);
                if let Some(error) = self.error.as_deref() {
                    ui.add(
                        egui::Label::new(
                            RichText::new(error.lines().next().unwrap_or(error))
                                .small()
                                .color(ERROR),
                        )
                        .truncate(),
                    );
                }
                if let Some(error) = &self.search_error {
                    ui.colored_label(ERROR, format!("搜索未完成：{error}"));
                    if self.search_error.as_deref() == Some(SEARCH_TIMEOUT)
                        && ui.button("重试搜索").clicked()
                    {
                        self.schedule_search(true);
                    }
                } else if external_only {
                    if app_hits.is_empty() && connector_hits.is_empty() {
                        empty_state(
                            ui,
                            "没有匹配的已载入条目",
                            "可在应用启动器与连接器面板刷新应用或明确载入书签、仓库。",
                            false,
                        );
                    }
                } else if self.loading {
                    empty_state(ui, "正在加载索引", "稍候即可搜索已收录的文件。", true);
                } else if self.query.trim().is_empty() && !changed && !recent.is_empty() {
                    ui.label(RichText::new("最近打开").strong().color(INK));
                    for (row, entry) in recent.iter().enumerate() {
                        let path = Path::new(&entry.path);
                        let name = path
                            .file_name()
                            .and_then(|name| name.to_str())
                            .unwrap_or(&entry.path);
                        let parent = path
                            .parent()
                            .map(|path| path.to_string_lossy())
                            .unwrap_or_default();
                        let extension = path
                            .extension()
                            .and_then(|ext| ext.to_str())
                            .unwrap_or("文件");
                        ui.horizontal(|ui| {
                            let tile = extension.chars().take(4).collect::<String>().to_uppercase();
                            ui.add_sized(
                                [42.0, 28.0],
                                egui::Label::new(
                                    RichText::new(tile).small().strong().color(ACCENT),
                                )
                                .truncate(),
                            );
                            ui.vertical(|ui| {
                                if ui
                                    .add(
                                        egui::Button::selectable(
                                            self.quick_recent_selection == Some(row),
                                            name,
                                        )
                                        .truncate(),
                                    )
                                    .on_hover_text(&entry.path)
                                    .clicked()
                                {
                                    open_recent = Some(entry.path.clone());
                                }
                                ui.add(
                                    egui::Label::new(RichText::new(parent).small().color(MUTED))
                                        .truncate(),
                                );
                            });
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.label(
                                        RichText::new(format!("Ctrl+{}", row + 1))
                                            .small()
                                            .color(MUTED),
                                    );
                                },
                            );
                        });
                    }
                } else if self.index.is_none() && !body_hits {
                    if self.scan_cancel.is_some() {
                        empty_state(
                            ui,
                            "首次扫描进行中",
                            "首批可搜索文件发布后会自动显示。",
                            true,
                        );
                    } else {
                        empty_state(ui, "还没有可用索引", "在主窗口设置范围并扫描文件。", false);
                        diagnose = ui.button("在主窗口排查").clicked();
                    }
                } else if self.query.trim().is_empty() {
                    empty_state(ui, "搜索本地文件", "输入文件名或记得的一段正文。", false);
                } else if let Some(results) = &self.results {
                    if results.results.is_empty() && body_hits {
                        // 正文命中已经在同一个快捷窗口内显示。
                    } else if results.results.is_empty() {
                        let (title, detail) = filename_empty_status(
                            results.complete,
                            results.coverage_complete,
                            self.scan_cancel.is_some(),
                        );
                        empty_state(ui, title, detail, self.scan_cancel.is_some());
                        if self.filter != Filter::All && ui.small_button("清除分类").clicked() {
                            self.filter = Filter::All;
                            self.schedule_search(true);
                        }
                        diagnose = ui.button("在主窗口排查").clicked();
                    } else {
                        let mut selected = self.selected;
                        egui::ScrollArea::vertical()
                            .id_salt("quick_results")
                            .show(ui, |ui| {
                                for (row, hit) in results.results.iter().enumerate() {
                                    let path = Path::new(&hit.path);
                                    let kind = if hit.is_dir {
                                        "目录"
                                    } else {
                                        path.extension()
                                            .and_then(|ext| ext.to_str())
                                            .unwrap_or("文件")
                                    };
                                    let parent = path
                                        .parent()
                                        .map(|path| path.to_string_lossy())
                                        .unwrap_or_default();
                                    let title = format!("{}  ·  {}\n{}", hit.name, kind, parent);
                                    let response = ui
                                        .add_sized(
                                            [ui.available_width(), 42.0],
                                            egui::Button::selectable(selected == Some(row), title)
                                                .truncate(),
                                        )
                                        .on_hover_text(&hit.path);
                                    if response.clicked() {
                                        self.content.select_row(None);
                                        selected = Some(row);
                                        self.selected_app = None;
                                        self.selected_connector = None;
                                        edit.request_focus();
                                    }
                                    if response.double_clicked() {
                                        selected = Some(row);
                                        self.selected_app = None;
                                        self.selected_connector = None;
                                        open = true;
                                    }
                                    #[cfg(windows)]
                                    if hit.source == "local" && response.secondary_clicked() {
                                        self.content.select_row(None);
                                        selected = Some(row);
                                        self.selected_app = None;
                                        self.selected_connector = None;
                                        native_menu = Some(row);
                                    }
                                    if selected == Some(row) && (down || up) {
                                        response.scroll_to_me(None);
                                    }
                                }
                            });
                        self.selected = selected;
                        if !results.coverage_complete || !results.complete {
                            let status = if !results.coverage_complete {
                                "索引尚未覆盖全部收录范围"
                            } else if self.searching {
                                "正在补全结果"
                            } else {
                                "仅显示已核实的部分结果"
                            };
                            ui.label(RichText::new(status).small().color(MUTED));
                        }
                    }
                }
            });
        #[cfg(windows)]
        if let Some(row) = native_menu.filter(|_| !changed) {
            self.native_file_menu(row);
            return;
        }
        if let Some(path) = open_recent.filter(|_| !changed) {
            self.open_recent(&path, ctx);
        }
        if !self.ime_composing && (changed || ime_committed) {
            self.query_edited();
            self.schedule_search(false);
        } else if enter && !self.query.trim().is_empty() {
            if let Some(path) = self.content.selected_path().map(str::to_owned) {
                self.open_body_result(&path, ctx);
                return;
            }
            if self.selected_app.is_none()
                && self.selected_connector.is_none()
                && self.selected.is_none()
                && external_only
                && !app_hits.is_empty()
            {
                self.selected_app = Some(0);
            }
            if self.selected_app.is_none()
                && self.selected_connector.is_none()
                && self.selected.is_none()
                && external_only
                && !connector_hits.is_empty()
            {
                self.selected_connector = Some(0);
            }
            if self.selected_app.is_none()
                && self.selected_connector.is_none()
                && self.selected.is_none()
                && self
                    .results
                    .as_ref()
                    .is_some_and(|result| !result.results.is_empty())
            {
                self.selected = Some(0);
            }
            open |= self.selected.is_some()
                || self.selected_app.is_some()
                || self.selected_connector.is_some();
            if !open && !self.searching {
                if let Some(path) = self.content.first_path().map(str::to_owned) {
                    self.open_body_result(&path, ctx);
                } else {
                    self.schedule_search(true);
                }
            }
        }
        if diagnose {
            let filter = self.filter;
            self.switch_view(ctx, View::Main, Some(self.query.clone()));
            self.filter = filter;
            self.schedule_search(true);
            self.diagnostics.open_probe(ctx, &self.data_dir);
        } else if show_main {
            self.switch_view(ctx, View::Main, Some(self.query.clone()));
        } else if let Some(row) = launch_app_row {
            if !changed {
                self.launch_app(row, ctx);
            }
        } else if let Some(row) = open_connector_row {
            if !changed {
                self.open_connector(row, ctx);
            }
        } else if open && !changed {
            self.open_selected(ctx);
        }
    }
}
