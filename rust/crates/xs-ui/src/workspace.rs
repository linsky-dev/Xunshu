//! 工作台、收录状态和分组文件名结果。

use super::*;

impl App {
    pub(super) fn header(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::top("app_header")
            .frame(
                egui::Frame::new()
                    .fill(Color32::WHITE)
                    .inner_margin(egui::Margin::symmetric(18, 8)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.image((self.brand_icon.id(), Vec2::splat(28.0)));
                    ui.add_space(8.0);
                    ui.label(RichText::new("寻枢").size(19.0).strong().color(INK));
                    ui.separator();
                    ui.label(RichText::new("本地文件搜索").color(MUTED));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .add_enabled(
                                self.settings.is_some()
                                    && self.scan_cancel.is_none()
                                    && !self.saving,
                                egui::Button::new("搜索范围与设置")
                                    .min_size(Vec2::new(116.0, 28.0)),
                            )
                            .clicked()
                        {
                            self.setup(ctx);
                        }
                        ui.add_space(10.0);
                        if ui.button("快捷搜索").clicked() {
                            self.switch_view(ctx, View::Quick, None);
                        }
                        if ui.button("本地工具").clicked() {
                            self.utility.open = true;
                        }
                        if ui
                            .toggle_value(&mut self.high_contrast, "高对比度")
                            .changed()
                        {
                            configure_visuals(ctx, self.high_contrast);
                        }
                        if ui.button("正文收录").clicked() {
                            self.show_content_settings = true;
                        }
                    });
                });
            });
    }
    pub(super) fn footer(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::bottom("status_bar")
            .frame(
                egui::Frame::new()
                    .fill(Color32::WHITE)
                    .inner_margin(egui::Margin::symmetric(24, 9)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("本地索引").small().color(MUTED));
                    if let Some(index) = &self.index {
                        ui.separator();
                        ui.label(
                            RichText::new(format!(
                                "{} 项 · 索引 {} · {}{}",
                                index.len(),
                                index.generation(),
                                size_label(index.storage_bytes() as u64),
                                if index.coverage_complete() {
                                    ""
                                } else {
                                    " · 覆盖未完成"
                                },
                            ))
                            .small()
                            .color(MUTED),
                        );
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .add_enabled(
                                !self.loading && !self.saving && self.scan_cancel.is_none(),
                                egui::Button::new("重新加载").small(),
                            )
                            .on_hover_text("加载其他窗口或命令行已保存的配置与索引")
                            .clicked()
                        {
                            self.reload(ctx);
                        }
                        ui.label(RichText::new("数据目录").small().color(MUTED))
                            .on_hover_text(self.data_dir.display().to_string());
                        if ui.small_button("索引状态").clicked() {
                            self.diagnostics.open(ctx, &self.data_dir);
                        }
                        if ui.button("应用与连接器").clicked() {
                            self.connectors.toggle();
                        }
                        self.basket.button(ui);
                    });
                });
            });
    }
    pub(super) fn sidebar(&mut self, ctx: &egui::Context) {
        egui::SidePanel::left("sidebar")
            .resizable(false)
            .exact_width(152.0)
            .frame(
                egui::Frame::new()
                    .fill(BACKGROUND)
                    .inner_margin(egui::Margin::symmetric(13, 16)),
            )
            .show(ctx, |ui| {
                ui.label(RichText::new("工作空间").size(12.0).color(MUTED));
                ui.add_space(8.0);
                egui::Frame::new()
                    .fill(SOFT)
                    .corner_radius(8)
                    .inner_margin(9)
                    .show(ui, |ui| {
                        ui.set_min_width(108.0);
                        ui.horizontal(|ui| {
                            magnifier(ui, 18.0, ACCENT);
                            ui.label(RichText::new("搜索文件").color(ACCENT).strong());
                        });
                    });
                ui.add_space(18.0);
                ui.horizontal(|ui| {
                    ui.label(RichText::new("已配置范围").small().color(MUTED));
                    if let Some(s) = &self.settings {
                        ui.label(
                            RichText::new(s.roots.len().to_string())
                                .small()
                                .color(ACCENT),
                        );
                    }
                });
                ui.add_space(10.0);
                let roots = self
                    .settings
                    .as_ref()
                    .map(|s| s.roots.clone())
                    .unwrap_or_default();
                if roots.is_empty() {
                    ui.label(RichText::new("还没有添加目录").size(13.0).color(MUTED));
                }
                egui::ScrollArea::vertical()
                    .id_salt("sidebar_roots")
                    .max_height(250.0)
                    .show(ui, |ui| {
                        for scope in &roots {
                            let name = Path::new(&scope.path)
                                .file_name()
                                .and_then(|x| x.to_str())
                                .unwrap_or(&scope.path);
                            ui.label(RichText::new(shorten(name, 18)).size(13.0).color(INK))
                                .on_hover_text(&scope.path);
                            ui.add_space(8.0);
                        }
                    });
                ui.add_space(16.0);
                if ui
                    .add_enabled(
                        !roots.is_empty()
                            && self.scan_cancel.is_none()
                            && !self.loading
                            && !self.saving,
                        egui::Button::new("重新扫描范围").min_size(Vec2::new(114.0, 30.0)),
                    )
                    .clicked()
                {
                    self.scan(ctx);
                }
                self.targeted_scan_menu(ui, ctx, "补扫单个目录");
                ui.add_space(15.0);
                ui.separator();
                ui.add_space(10.0);
                for (label, query, filter, hint) in [
                    ("最近接收", "file: dm:last30d <path:Downloads | path:下载 | source:wechat | source:dingtalk | source:oa>",
                        Filter::All, "依据已收录接收目录和最近 30 天修改时间筛选"),
                    ("微信文件", "source:wechat", Filter::Files, "搜索已收录的微信保存目录"),
                    ("截图文字", "", Filter::Pictures, "输入截图上的文字，检索已完成 OCR 的图片"),
                    ("待整理", "dupe:name", Filter::All, "检查同名文件"),
                ] {
                    if ui.small_button(label).on_hover_text(hint).clicked() {
                        self.query = query.into();
                        self.filter = filter;
                        self.query_edited();
                        self.schedule_search(true);
                        self.focus_query = true;
                        if query.is_empty() {
                            self.notice = Some(hint.into());
                        }
                    }
                }
                ui.add_space(8.0);
                if ui.small_button("搜索语法").clicked() {
                    self.show_help = !self.show_help;
                }
                if ui.small_button("快速上手").clicked() {
                    self.guide.reopen();
                }
                if ui.small_button("搜索历史与书签").clicked() {
                    self.show_activity = true;
                    self.activity_job(ctx, None);
                }
            });
    }

    pub(super) fn targeted_scan_menu(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        label: &str,
    ) {
        let Some(settings) = self
            .settings
            .as_ref()
            .filter(|settings| settings.mode == SpeedMode::Standard && !settings.roots.is_empty())
        else {
            return;
        };
        let mut chosen = None;
        ui.add_enabled_ui(
            self.scan_cancel.is_none() && !self.loading && !self.saving,
            |ui| {
                ui.menu_button(label, |ui| {
                    for scope in &settings.roots {
                        let path = Path::new(&scope.path);
                        let label = path
                            .file_name()
                            .and_then(|name| name.to_str())
                            .unwrap_or(&scope.path);
                        if ui
                            .button(shorten(label, 28))
                            .on_hover_text(&scope.path)
                            .clicked()
                        {
                            chosen = Some(path.to_path_buf());
                            ui.close();
                        }
                    }
                });
            },
        );
        if let Some(root) = chosen {
            self.scan_scope(ctx, Some(root));
        }
    }
    pub(super) fn search_bar(
        &mut self,
        ctx: &egui::Context,
        ime_active: bool,
        ime_committed: bool,
    ) {
        egui::TopBottomPanel::top("search_bar")
            .frame(
                egui::Frame::new()
                    .fill(Color32::WHITE)
                    .inner_margin(egui::Margin::symmetric(18, 14)),
            )
            .show(ctx, |ui| {
                let mut changed = false;
                let mut immediate = false;
                ui.horizontal(|ui| {
                    let width = ui.available_width();
                    egui::Frame::new()
                        .fill(BACKGROUND)
                        .stroke(ui.visuals().widgets.inactive.bg_stroke)
                        .corner_radius(8)
                        .inner_margin(egui::Margin::symmetric(12, 8))
                        .show(ui, |ui| {
                            magnifier(ui, 20.0, ACCENT);
                            let edit = ui.add_sized(
                                [(width - 182.0).max(160.0), 26.0],
                                egui::TextEdit::singleline(&mut self.query)
                                    .id(query_input_id(View::Main))
                                    .font(FontId::proportional(19.0))
                                    .hint_text("搜索文件名、正文或路径")
                                    .frame(false),
                            );
                            changed = edit.changed();
                            if self.focus_query
                                || ui.input(|i| i.modifiers.command && i.key_pressed(egui::Key::K))
                            {
                                self.focus_query = false;
                                edit.request_focus();
                            }
                            if !ime_active
                                && edit.lost_focus()
                                && ui.input(|i| i.key_pressed(egui::Key::Enter))
                            {
                                immediate = true;
                                edit.request_focus();
                            }
                            if ui
                                .add_enabled(!self.query.is_empty(), egui::Button::new("×"))
                                .on_hover_text("清空搜索")
                                .clicked()
                            {
                                self.query.clear();
                                changed = true;
                                edit.request_focus();
                            }
                        });
                    if ui.add_sized([88.0, 44.0], primary("搜索")).clicked() {
                        immediate = true;
                    }
                });
                let changed = !self.ime_composing && (changed || ime_committed);
                let immediate = immediate && !self.ime_composing;
                if changed {
                    self.query_edited();
                }
                if immediate && !self.query.trim().is_empty() {
                    self.activity_job(ctx, Some(activity::Edit::Remember(self.query.clone())));
                }
                if changed || immediate {
                    self.schedule_search(immediate);
                }
                self.filter_chip(ui);
            });
    }

    pub(super) fn main_panel(&mut self, ctx: &egui::Context) {
        egui::CentralPanel::default().frame(egui::Frame::new().fill(Color32::WHITE).inner_margin(egui::Margin::symmetric(18, 14))).show(ctx, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("类型").small().color(MUTED));
                let enabled = !self.external_only();
                for filter in Filter::OPTIONS {
                    let mut button = ui.add_enabled(
                        enabled,
                        egui::Button::selectable(self.filter == filter, filter.label()),
                    );
                    if filter == Filter::Other {
                        button = button.on_hover_text("其他扩展名与无扩展名的文件");
                    }
                    if button.clicked() && self.filter != filter {
                        self.filter = filter;
                        self.schedule_search(true);
                    }
                }
            });
            ui.horizontal(|ui| {
                ui.label(RichText::new("全局排序").small().color(MUTED));
                let previous = self.sort;
                if ui.selectable_label(self.sort.is_none(), "相关度").clicked() { self.sort = None; }
                for (column, label) in [(SortColumn::Name, "名称"), (SortColumn::Path, "路径"), (SortColumn::Size, "大小"), (SortColumn::Modified, "修改时间")] {
                    let current = self.sort.filter(|sort| sort.column == column);
                    let label = match current {
                        Some(sort) if sort.descending => format!("{label} ↓"),
                        Some(_) => format!("{label} ↑"),
                        None => label.to_owned(),
                    };
                    if ui.selectable_label(current.is_some(), label).clicked() {
                        self.sort = Some(ColumnSort { column, descending: current.is_some_and(|sort| !sort.descending) });
                    }
                }
                if self.sort != previous { self.schedule_search(true); }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if self.searching { ui.spinner(); ui.label(RichText::new("搜索中").small().color(MUTED)); }
                    else if let Some(r) = &self.results {
                        let quantity = r.version_page.as_ref().map_or_else(
                            || format!("{} 项", r.total),
                            |page| format!("{} 组 · {} 个匹配项", r.total, page.matched_items),
                        );
                        ui.label(RichText::new(format!("{}{} · {:.1} ms", if r.complete { "" } else { "至少 " }, quantity, r.elapsed_ms)).small().color(MUTED));
                    }
                });
            });
            if self.show_help {
                ui.add_space(12.0);
                egui::Frame::new().fill(BACKGROUND).corner_radius(8).inner_margin(12).show(ui, |ui| {
                    ui.label(RichText::new("动议 2026 pdf　·　同时匹配动议和 2026，限定 PDF").size(12.0));
                    ui.label(RichText::new("空格组合条件，| 表示或，! 排除，< > 分组。也可用 ext:pdf 明确限定后缀。").small().color(MUTED));
                });
            }
            if !self.cjk_font { ui.colored_label(ERROR, "缺少中文字体。请修复安装，或通过 --font 指定本地字体。"); }
            if let Some(error) = self.search_error.clone() {
                ui.add_space(10.0);
                ui.colored_label(ERROR, format!("搜索未完成：{error}"));
                if error == SEARCH_TIMEOUT && ui.button("重试搜索").clicked() { self.schedule_search(true); }
            }
            if let Some(error) = self.error.clone() {
                ui.add_space(12.0);
                egui::Frame::new().fill(Color32::from_rgb(255, 244, 243)).corner_radius(8).inner_margin(10).show(ui, |ui| {
                    ui.horizontal(|ui| { ui.colored_label(ERROR, "操作未完成"); if ui.small_button("收起").clicked() { self.error = None; } });
                    egui::ScrollArea::vertical().id_salt("operation_error").max_height(90.0).show(ui, |ui| { ui.label(RichText::new(error).size(12.0).color(ERROR)); });
                });
            }
            if let Some(notice) = &self.notice { ui.add_space(10.0); ui.label(RichText::new(notice).size(12.0).color(MUTED)); }
            if !self.scan_issues.is_empty() {
                egui::CollapsingHeader::new(format!("扫描详情 · {} 个读取问题", self.scan_issue_count))
                    .id_salt("scan_issues")
                    .show(ui, |ui| {
                        egui::ScrollArea::vertical().id_salt("scan_issue_list").max_height(90.0).show(ui, |ui| {
                            for issue in &self.scan_issues {
                                ui.label(RichText::new(issue).size(12.0).color(MUTED));
                            }
                            if self.scan_issue_count > self.scan_issues.len() {
                                ui.label(RichText::new(format!("另有 {} 个读取问题。", self.scan_issue_count - self.scan_issues.len())).small().color(MUTED));
                            }
                        });
                    });
            }
            self.scan_panel(ui);
            let app_hits = self.matching_apps();
            let connector_hits = self.matching_connectors();
            if !app_hits.is_empty() {
                ui.add_space(10.0);
                ui.label(RichText::new("本机应用 · 点击启动").strong().color(ACCENT));
                let mut launch = None;
                for (row, app) in app_hits.iter().enumerate() {
                    if ui.button(format!("{}  ·  应用", app.name)).clicked() {
                        launch = Some(row);
                    }
                }
                if let Some(row) = launch {
                    self.launch_app(row, ctx);
                }
            }
            if !connector_hits.is_empty() {
                ui.add_space(10.0);
                ui.label(RichText::new("已授权本地来源 · 点击打开").strong().color(ACCENT));
                let mut open_item = None;
                for (row, item) in connector_hits.iter().enumerate() {
                    let kind = if item.source == "connector:git_repo" { "仓库" }
                        else if item.source.starts_with("plugin:") { "本地来源" }
                        else { "书签" };
                    if ui.button(format!("{}  ·  {kind}", item.title)).clicked() {
                        open_item = Some(row);
                    }
                }
                if let Some(row) = open_item { self.open_connector(row, ctx); }
            }
            ui.add_space(12.0); ui.separator();
            let body_hits = self.show_body_results(ui, false);
            if self.external_only() {
                if app_hits.is_empty() && connector_hits.is_empty() {
                    empty_state(ui, "未找到已载入条目", "可在应用启动器与连接器面板刷新应用或明确载入书签、仓库。", false);
                }
            }
            else if self.loading { empty_state(ui, "正在加载索引", "索引加载在后台进行。", true); }
            else if self.index.is_none() && !body_hits {
                let configured = self.settings.as_ref().is_some_and(|s|!s.roots.is_empty());
                if self.scan_cancel.is_some() {
                    empty_state(ui, "首次扫描进行中", "首批可搜索文件发布后会自动显示。", true);
                } else {
                    empty_state(ui, if configured { "准备建立你的搜索索引" } else { "先选择你想搜索的目录" },
                        if configured { "开始扫描后，首批结果发布即可搜索。" } else { "选择需要收录的本地目录。" }, false);
                    ui.vertical_centered(|ui| {
                        if ui.add_enabled(self.settings.is_some(), primary(if configured { "开始扫描" } else { "设置搜索范围" })).clicked() {
                            if configured { self.scan(ctx) } else { self.setup_recommended(ctx) }
                        }
                    });
                }
            } else if let Some(result) = &self.results {
                if result.results.is_empty() && body_hits {
                    // 保留正文结果，省略文件名空状态。
                } else if result.results.is_empty() {
                    let complete = result.complete;
                    let covered = result.coverage_complete;
                    let (title, description) = filename_empty_status(complete, covered, self.scan_cancel.is_some());
                    empty_state(ui, title, description, self.scan_cancel.is_some());
                    ui.vertical_centered(|ui| {
                        if covered && !complete && self.budget_ms < 60_000 && ui.button("延长查询时间").clicked() { self.budget_ms = (self.budget_ms * 4).min(60_000); self.run_search(ctx); }
                        if self.offset > 0 && ui.button("返回第一页").clicked() { self.offset = 0; self.run_search(ctx); }
                        if self.filter != Filter::All && ui.button("清除分类").clicked() {
                            self.filter = Filter::All;
                            self.schedule_search(true);
                        }
                        if !covered && self.scan_cancel.is_none() {
                            self.targeted_scan_menu(ui, ctx, "补扫指定目录");
                        }
                        if ui.button("为什么搜不到").clicked() {
                            self.diagnostics.open_probe(ctx, &self.data_dir);
                        }
                    });
                } else { self.results_workspace(ui, ctx); }
            } else if self.searching { empty_state(ui, "正在搜索", "输入新关键词可立即取消旧查询。", true); }
        });
    }
    pub(super) fn scan_panel(&mut self, ui: &mut egui::Ui) {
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
    pub(super) fn results_workspace(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let width = ui.available_width();
        if width < 800.0 {
            self.result_list(ui, ctx, false);
            return;
        }

        // 宽窗口同时显示结果和所选文件的详情，窄窗口保留行尾操作。
        let details_width = (width * 0.31).clamp(266.0, 370.0);
        let height = ui.available_height();
        ui.horizontal_top(|ui| {
            let list_width = width - details_width - 13.0;
            ui.allocate_ui_with_layout(
                Vec2::new(list_width, height),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    ui.set_width(list_width);
                    self.result_list(ui, ctx, true);
                },
            );
            ui.separator();
            ui.allocate_ui_with_layout(
                Vec2::new(details_width, height),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    ui.set_width(details_width);
                    self.file_details(ui, ctx);
                },
            );
        });
    }
    pub(super) fn result_list(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, inspector: bool) {
        let response = self.results.as_ref().unwrap();
        let total = response.total;
        let complete = response.complete;
        let coverage_complete = response.coverage_complete;
        let version_page = response.version_page.as_ref();
        let grouped = version_page.is_some();
        let count = version_page.map_or(response.results.len(), |page| page.groups.len());
        let items = &response.results;
        let can_fold = !matches!(
            xs_core::duplicates::Mode::from_query(&self.query),
            Ok(Some(_))
        );
        if can_fold
            && ui
                .checkbox(&mut self.fold_versions, "折叠相似版本")
                .changed()
        {
            self.expanded_versions.clear();
            self.schedule_search(true);
            return;
        }
        let mut visible = Vec::with_capacity(items.len());
        if self.fold_versions && can_fold {
            let local_groups;
            let groups = if let Some(page) = version_page {
                &page.groups
            } else {
                local_groups = xs_core::versions::group_page(items);
                &local_groups
            };
            for group in groups {
                let representative = group.representative;
                let row_id = items[representative].id;
                let expanded = self.expanded_versions.contains(&row_id);
                visible.push((representative, group.older.len(), expanded));
                if expanded {
                    visible.extend(group.older.iter().map(|&row| (row, 0, false)));
                }
            }
        } else {
            visible.extend((0..count).map(|row| (row, 0, false)));
        }
        ui.add_space(5.0);
        let table = ui.available_width() >= 485.0;
        let (header, _) =
            ui.allocate_exact_size(Vec2::new(ui.available_width(), 27.0), egui::Sense::hover());
        let labels = if table {
            ["名称", "所在位置", "类型", "大小", "修改时间"].as_slice()
        } else {
            ["名称 / 所在位置"].as_slice()
        };
        for (i, label) in labels.iter().enumerate() {
            ui.painter().text(
                egui::pos2(result_columns(header)[i], header.center().y),
                egui::Align2::LEFT_CENTER,
                label,
                FontId::proportional(12.0),
                MUTED,
            );
        }
        let mut action = None;
        #[cfg(windows)]
        let mut native_menu = None;
        let mut selected = self.selected;
        let mut toggle_group = None;
        #[cfg(windows)]
        let mut dragged = None;
        let list_height = (ui.available_height() - if inspector { 70.0 } else { 108.0 }).max(100.0);
        let row_height = if table { 42.0 } else { 51.0 };
        egui::ScrollArea::vertical()
            .id_salt("results")
            .max_height(list_height)
            .auto_shrink([false, false])
            .show_rows(ui, row_height, visible.len(), |ui, rows| {
                for item in rows {
                    let (row, versions, expanded) = visible[item];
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
                        selected = Some(row);
                    }
                    if response.clicked() {
                        selected = Some(row);
                    }
                    response.widget_info(|| {
                        egui::WidgetInfo::selected(
                            egui::WidgetType::SelectableLabel,
                            true,
                            selected == Some(row),
                            format!("{}，{}", hit.name, hit.path),
                        )
                    });
                    if response.double_clicked() {
                        selected = Some(row);
                        if hit.source == "local" {
                            action = Some(ResultAction::Open);
                        }
                    }
                    if cfg!(windows) && hit.source == "local" {
                        #[cfg(windows)]
                        if response.secondary_clicked() {
                            selected = Some(row);
                            native_menu = Some(row);
                        }
                    } else {
                        response.context_menu(|ui| {
                            ui.add_enabled_ui(!self.opening, |ui| {
                                if let Some(next) = result_actions(ui, hit, true) {
                                    selected = Some(row);
                                    action = Some(next);
                                    ui.close();
                                }
                            });
                        });
                    }
                    let chosen = selected == Some(row);
                    ui.painter().rect_filled(
                        rect.shrink2(Vec2::new(0.0, 2.0)),
                        6.0,
                        if chosen {
                            SOFT
                        } else if response.hovered() {
                            BACKGROUND
                        } else {
                            Color32::WHITE
                        },
                    );
                    if chosen {
                        let stripe = egui::Rect::from_min_size(
                            rect.min + Vec2::new(0.0, 3.0),
                            Vec2::new(3.0, rect.height() - 6.0),
                        );
                        ui.painter().rect_filled(stripe, 2.0, ACCENT);
                    }
                    if response.has_focus() {
                        ui.painter().rect_stroke(
                            rect.shrink(1.0),
                            6.0,
                            Stroke::new(2.0_f32, ACCENT),
                            egui::StrokeKind::Inside,
                        );
                    }
                    ui.painter()
                        .hline(rect.x_range(), rect.bottom(), Stroke::new(1.0_f32, BORDER));

                    let columns = result_columns(rect);
                    let name_end = if table {
                        columns[1] - 7.0
                    } else {
                        rect.right() - 65.0
                    };
                    let name_end = if versions == 0 {
                        name_end
                    } else {
                        name_end - 72.0
                    };
                    let name_y = if table {
                        rect.top() + 10.0
                    } else {
                        rect.top() + 5.0
                    };
                    let name_cell =
                        egui::Rect::from_x_y_ranges(columns[0]..=name_end, rect.y_range());
                    let name = ui
                        .painter()
                        .with_clip_rect(name_cell.intersect(ui.clip_rect()));
                    let mut label = name_highlight(&hit.name, &self.query);
                    label.wrap.max_width = name_cell.width();
                    label.wrap.max_rows = 1;
                    label.wrap.break_anywhere = true;
                    name.galley(egui::pos2(columns[0], name_y), name.layout_job(label), INK);
                    if versions != 0 {
                        let control = egui::Rect::from_center_size(
                            egui::pos2(name_end + 34.0, rect.center().y),
                            Vec2::new(68.0, 22.0),
                        );
                        let label = if expanded {
                            "收起版本".to_owned()
                        } else {
                            format!("+{versions} 个版本")
                        };
                        if ui
                            .put(control, egui::Button::new(label).small())
                            .on_hover_text("查看各版本的时间、大小和位置")
                            .clicked()
                        {
                            toggle_group = Some(hit.id);
                            selected = Some(row);
                        }
                    }
                    let folder = Path::new(&hit.path)
                        .parent()
                        .filter(|path| !path.as_os_str().is_empty());
                    let kind = if hit.source == "local" {
                        file_kind(hit)
                    } else {
                        "离线目录".into()
                    };
                    let size = if hit.is_dir {
                        "—".into()
                    } else {
                        size_label(hit.size)
                    };
                    if table {
                        let location = folder.map_or("—".into(), |dir| {
                            dir.file_name().unwrap_or(dir.as_os_str()).to_string_lossy()
                        });
                        let modified = modified_label(hit.modified);
                        for (i, value) in [location.as_ref(), &kind, &size, &modified]
                            .iter()
                            .enumerate()
                        {
                            paint_result_cell(
                                ui,
                                rect,
                                columns[i + 1],
                                columns[i + 2],
                                rect.center().y,
                                value,
                            );
                        }
                    } else {
                        let location = folder.map_or("—".into(), Path::to_string_lossy);
                        paint_result_cell(
                            ui,
                            rect,
                            columns[0],
                            name_end,
                            rect.top() + 36.0,
                            &location,
                        );
                        paint_result_cell(ui, rect, name_end, rect.right(), rect.center().y, &size);
                    }
                    response.on_hover_text(&hit.path);
                }
            });
        if selected.is_some() && self.selected != selected {
            self.content.select_row(None);
        }
        self.selected = selected;
        if self.wizard.is_none()
            && self.selected.is_some()
            && ui
                .ctx()
                .input(|i| i.modifiers.command && i.key_pressed(egui::Key::G))
        {
            action = Some(ResultAction::QuickSwitch);
        }
        if self.wizard.is_none() && !ui.ctx().wants_keyboard_input() {
            let current = self
                .selected
                .and_then(|row| visible.iter().position(|(entry, _, _)| *entry == row));
            if ui.input(|i| i.key_pressed(egui::Key::ArrowDown)) {
                self.selected = visible
                    .get(current.map_or(0, |n| (n + 1).min(visible.len() - 1)))
                    .map(|item| item.0);
            }
            if ui.input(|i| i.key_pressed(egui::Key::ArrowUp)) {
                self.selected = visible
                    .get(current.unwrap_or(0).saturating_sub(1))
                    .map(|item| item.0);
            }
            if ui.input(|i| i.key_pressed(egui::Key::ArrowRight)) {
                if let Some((row, versions, _)) = current.and_then(|n| visible.get(n)) {
                    if *versions > 0 {
                        toggle_group = Some(items[*row].id);
                    }
                }
            }
            if ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                action = Some(ResultAction::Open);
            }
        }
        if let Some(group) = toggle_group {
            if !self.expanded_versions.remove(&group) {
                self.expanded_versions.insert(group);
            }
        }
        ui.separator();
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            if ui
                .add_enabled(
                    self.offset > 0 && !self.searching,
                    egui::Button::new("上一页").small(),
                )
                .clicked()
            {
                self.offset = self.offset.saturating_sub(PAGE_SIZE);
                self.run_search(ctx);
            }
            ui.label(
                RichText::new(format!(
                    "第 {}–{} {}",
                    self.offset + 1,
                    self.offset + count,
                    if grouped { "组" } else { "项" }
                ))
                .small()
                .color(MUTED),
            );
            if ui
                .add_enabled(
                    self.offset + count < total
                        && self.offset + PAGE_SIZE <= 10_000
                        && !self.searching,
                    egui::Button::new("下一页").small(),
                )
                .clicked()
            {
                self.offset += PAGE_SIZE;
                self.run_search(ctx);
            }
            if coverage_complete
                && !complete
                && self.budget_ms < 60_000
                && ui
                    .small_button("延长查询时间")
                    .on_hover_text("扩大本次查询的时间预算，重新检索当前索引")
                    .clicked()
            {
                self.budget_ms = (self.budget_ms * 4).min(60_000);
                self.run_search(ctx);
            }
        });
        if self.fold_versions
            && can_fold
            && !grouped
            && !self.searching
            && total > xs_core::versions::MAX_GROUPED_MATCHES
        {
            ui.label(
                RichText::new("匹配项较多，当前按页折叠。缩小搜索范围后可跨页归组。")
                    .small()
                    .color(MUTED),
            );
        }
        if !complete || !coverage_complete {
            let status = if !coverage_complete {
                "索引尚未覆盖全部收录范围。"
            } else if self.searching {
                "正在补全排序和计数，当前数量为下限。"
            } else {
                "查询已达时间预算，当前数量为下限。"
            };
            ui.label(RichText::new(status).small().color(MUTED));
        }
        if !inspector {
            ui.add_space(7.0);
            let selected_hit = self
                .selected
                .and_then(|n| self.results.as_ref()?.results.get(n))
                .cloned();
            if let Some(hit) = selected_hit {
                ui.horizontal_wrapped(|ui| {
                    ui.add_enabled_ui(!self.opening, |ui| {
                        if let Some(next) = result_actions(ui, &hit, false) {
                            action = Some(next);
                        }
                    });
                    ui.label(
                        RichText::new(if hit.source == "local" {
                            "双击打开 · 打开前重新校验范围"
                        } else {
                            "离线目录仅显示文件信息"
                        })
                        .small()
                        .color(MUTED),
                    );
                });
            } else {
                ui.label(
                    RichText::new("选择一项查看操作，双击打开本地文件。")
                        .small()
                        .color(MUTED),
                );
            }
        }
        #[cfg(windows)]
        if let Some(row) = native_menu {
            self.native_file_menu(row);
            return;
        }
        #[cfg(windows)]
        if let Some(row) = dragged {
            self.drag_result(row);
            return;
        }
        if let Some(action) = action {
            self.result_action(ctx, action);
        }
    }
}

pub(super) fn filename_empty_status(
    complete: bool,
    covered: bool,
    scanning: bool,
) -> (&'static str, &'static str) {
    if scanning {
        (
            "扫描仍在进行",
            "可继续搜索已收录的文件，后续结果会自动补充。",
        )
    } else if !covered {
        (
            "已收录部分暂无匹配",
            "索引尚未覆盖全部范围。可以补扫需要的目录。",
        )
    } else if !complete {
        ("查询尚未完成", "可以延长查询时间或缩小条件。")
    } else {
        ("没有匹配的文件名", "试试更短的关键词，或排查文件路径。")
    }
}

pub(super) fn empty_state(ui: &mut egui::Ui, title: &str, detail: &str, spinner: bool) {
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
pub(super) fn shorten(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_owned()
    } else {
        format!(
            "{}…",
            text.chars().take(max.saturating_sub(1)).collect::<String>()
        )
    }
}
pub(crate) fn size_label(size: u64) -> String {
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
// 为列表和表头使用相同的列基准，避免放大或缩放时文字错位。
pub(super) fn result_columns(rect: egui::Rect) -> [f32; 6] {
    let right = rect.right();
    let flexible = rect.width() - 227.0;
    [
        rect.left() + 9.0,
        rect.left() + flexible * 0.57,
        right - 227.0,
        right - 177.0,
        right - 111.0,
        right,
    ]
}

pub(super) fn paint_result_cell(
    ui: &egui::Ui,
    rect: egui::Rect,
    left: f32,
    right: f32,
    y: f32,
    value: &str,
) {
    let clip = egui::Rect::from_x_y_ranges(left..=(right - 4.0).max(left), rect.y_range());
    let painter = ui.painter().with_clip_rect(clip.intersect(ui.clip_rect()));
    let mut job = egui::text::LayoutJob::simple_singleline(
        value.to_owned(),
        FontId::proportional(12.0),
        MUTED,
    );
    job.wrap.max_width = clip.width();
    job.wrap.max_rows = 1;
    job.wrap.break_anywhere = true;
    let galley = painter.layout_job(job);
    painter.galley(egui::pos2(left, y - galley.size().y / 2.0), galley, MUTED);
}

pub(super) fn file_kind(hit: &xs_core::SearchHit) -> String {
    if hit.is_dir {
        return "文件夹".into();
    }
    Path::new(&hit.name)
        .extension()
        .and_then(|ext| ext.to_str())
        .filter(|ext| !ext.is_empty())
        .map_or_else(|| "文件".into(), str::to_uppercase)
}

pub(super) fn modified_label(seconds: i64) -> String {
    chrono::DateTime::from_timestamp(seconds, 0).map_or_else(
        || "—".into(),
        |stamp| {
            stamp
                .with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        },
    )
}
pub(super) fn name_highlight(name: &str, query: &str) -> egui::text::LayoutJob {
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
