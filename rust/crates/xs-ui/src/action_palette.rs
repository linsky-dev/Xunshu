//! 搜索结果动作及系统打开、拖放和对话框跳转。

use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
enum PaletteAction {
    Open,
    Parent,
    CopyPath,
    Preview,
    CopyExcerpt,
    Basket,
}

impl PaletteAction {
    fn label(self) -> &'static str {
        match self {
            Self::Open => "打开文件",
            Self::Parent => "打开所在文件夹",
            Self::CopyPath => "复制路径",
            Self::Preview => "预览 (Space)",
            Self::CopyExcerpt => "复制命中段落",
            Self::Basket => "加入材料汇编篮 (Ctrl+B)",
        }
    }
}

pub(super) fn query_input_id(view: View) -> egui::Id {
    egui::Id::new(if view == View::Quick {
        "quick_query"
    } else {
        "main_query"
    })
}

const FILTER_CHIPS: &[(&str, &str, &str)] = &[
    ("pdf", "ext:pdf", "PDF"),
    ("ofd", "ext:ofd", "OFD"),
    ("微信", "source:wechat", "微信文件"),
    ("本周", "dm:thisweek", "本周修改"),
];

fn last_token(query: &str) -> (&str, &str) {
    let trimmed = query.trim();
    trimmed
        .rsplit_once(char::is_whitespace)
        .unwrap_or(("", trimmed))
}

fn apply_chip(query: &str) -> Option<String> {
    let (prefix, token) = last_token(query);
    let (_, predicate, _) = FILTER_CHIPS
        .iter()
        .find(|(trigger, _, _)| token.eq_ignore_ascii_case(trigger))?;
    if prefix.contains('"') && prefix.bytes().filter(|byte| *byte == b'"').count() % 2 != 0 {
        return None;
    }
    Some(if prefix.trim().is_empty() {
        (*predicate).into()
    } else {
        format!("{} {predicate}", prefix.trim_end())
    })
}

impl App {
    #[cfg(windows)]
    pub(super) fn native_file_menu(&mut self, row: usize) {
        let result = (|| -> Result<()> {
            let window = self.native_window.context("当前窗口无法打开系统菜单")?;
            let index = self.index.as_ref().context("索引正在重新加载")?;
            let response = self.results.as_ref().context("结果已更新，请重新选择")?;
            let hit = response
                .results
                .get(row)
                .context("结果已更新，请重新选择")?;
            ensure!(
                hit.source == "local" && response.generation == index.generation(),
                "结果已更新，请重新选择"
            );
            let expected = index
                .record_revision(hit.id)?
                .context("请重新扫描后打开系统菜单")?;
            let current = || -> Result<PathBuf> {
                let path = operations::authorize_indexed_open(&self.data_dir, index, hit.id)?;
                ensure!(
                    xs_platform::FileRevision::at_path(&path)? == expected,
                    "文件已变更，请重新搜索"
                );
                Ok(path)
            };
            let path = current()?;
            desktop::windows::show_file_menu(window, &path, || current().map(|_| ()))
        })();
        if let Err(error) = result {
            self.error = Some(format!("系统右键菜单未完成：{error:#}"));
        }
    }

    pub(super) fn action_keys(&mut self, ctx: &egui::Context, ime_active: bool) {
        if ime_active || self.wizard.is_some() || self.guide.is_open() || self.basket.is_open() {
            return;
        }
        let key = |modifiers, key| ctx.input_mut(|input| input.consume_key(modifiers, key));
        let query_focused = ctx.memory(|memory| memory.has_focus(query_input_id(self.view)));
        if self.action_row.is_none() && query_focused {
            if let Some(query) = apply_chip(&self.query) {
                if key(egui::Modifiers::NONE, egui::Key::Tab) {
                    self.query = query;
                    self.query_edited();
                    self.schedule_search(true);
                    self.focus_query = true;
                    return;
                }
            }
        }
        let actions = self.palette_actions();
        if actions.is_empty() {
            self.action_row = None;
            return;
        }
        if key(egui::Modifiers::COMMAND, egui::Key::K)
            || (self.action_row.is_none()
                && !query_focused
                && key(egui::Modifiers::NONE, egui::Key::Tab))
        {
            self.action_row = self.action_row.is_none().then_some(0);
            return;
        }
        if let Some(row) = self.action_row.as_mut() {
            *row = (*row).min(actions.len() - 1);
            if key(egui::Modifiers::NONE, egui::Key::Escape) {
                self.action_row = None;
            } else if key(egui::Modifiers::NONE, egui::Key::ArrowDown) {
                *row = (*row + 1) % actions.len();
            } else if key(egui::Modifiers::NONE, egui::Key::ArrowUp) {
                *row = (*row + actions.len() - 1) % actions.len();
            } else if key(egui::Modifiers::NONE, egui::Key::Enter) {
                let action = actions[*row];
                self.run_palette_action(ctx, action);
            }
        } else if !ctx.wants_keyboard_input()
            && actions.contains(&PaletteAction::Preview)
            && key(egui::Modifiers::NONE, egui::Key::Space)
        {
            self.run_palette_action(ctx, PaletteAction::Preview);
        }
    }

    pub(super) fn filter_chip(&mut self, ui: &mut egui::Ui) {
        let (prefix, predicate) = last_token(&self.query);
        let Some((_, _, label)) = FILTER_CHIPS.iter().find(|(_, key, _)| *key == predicate) else {
            return;
        };
        if ui
            .add(
                egui::Button::new(RichText::new(format!("{label} ×")).small().color(ACCENT))
                    .fill(SOFT)
                    .corner_radius(9),
            )
            .on_hover_text("移除筛选")
            .clicked()
        {
            self.query = prefix.trim_end().into();
            self.query_edited();
            self.schedule_search(true);
            self.focus_query = true;
        }
    }

    fn palette_actions(&self) -> Vec<PaletteAction> {
        use PaletteAction::*;
        if self.content.selected_row().is_some() {
            return vec![Open, Parent, CopyPath, Preview, CopyExcerpt, Basket];
        }
        let Some(hit) = self
            .selected
            .and_then(|row| self.results.as_ref()?.results.get(row))
        else {
            return Vec::new();
        };
        if hit.source != "local" {
            return vec![CopyPath];
        }
        let mut actions = vec![Open, Parent, CopyPath];
        if !hit.is_dir {
            if preview_format(Path::new(&hit.path)).is_some() {
                actions.push(Preview);
            }
            actions.push(Basket);
        }
        actions
    }

    fn run_palette_action(&mut self, ctx: &egui::Context, action: PaletteAction) {
        self.action_row = None;
        if action == PaletteAction::Basket {
            let item = self.basket_selected();
            self.basket.add(item);
            return;
        }
        if let Some(path) = self.content.selected_path().map(str::to_owned) {
            if action == PaletteAction::Preview {
                self.content.open_document_preview();
                return;
            }
            let result = (|| -> Result<()> {
                if action == PaletteAction::Open {
                    self.open_body_result(&path, ctx);
                    return Ok(());
                }
                let item = self.basket_selected()?;
                match action {
                    PaletteAction::Parent => {
                        let parent = item.path().parent().context("没有上一级文件夹")?;
                        let settings = operations::load_settings(&self.data_dir)?;
                        ensure!(
                            settings.allows_filename(parent, true)?
                                || settings.allows_content(parent, true)?,
                            "所在文件夹超出授权范围"
                        );
                        xs_platform::validate_local_path(parent, false)?;
                        open_path(parent)
                    }
                    PaletteAction::CopyPath => {
                        ctx.copy_text(path);
                        Ok(())
                    }
                    PaletteAction::CopyExcerpt => {
                        let snippet = xs_content::basket::merge_snippets(&self.data_dir, &[item])?;
                        ctx.copy_text(snippet);
                        Ok(())
                    }
                    _ => bail!("当前正文结果不提供此操作"),
                }
            })();
            if let Err(error) = result {
                self.error = Some(format!("{error:#}"));
            }
            return;
        }
        self.result_action(
            ctx,
            match action {
                PaletteAction::Open => ResultAction::Open,
                PaletteAction::Parent => ResultAction::OpenParent,
                PaletteAction::CopyPath => ResultAction::CopyPath,
                PaletteAction::Preview => ResultAction::Preview,
                PaletteAction::CopyExcerpt | PaletteAction::Basket => return,
            },
        );
    }

    pub(super) fn palette(&mut self, ctx: &egui::Context) {
        let Some(row) = self.action_row else { return };
        let choices = self.palette_actions();
        let mut open = true;
        let mut picked = None;
        egui::Window::new("结果操作")
            .open(&mut open)
            .order(egui::Order::Foreground)
            .default_width(248.0)
            .resizable(false)
            .show(ctx, |ui| {
                for (index, choice) in choices.into_iter().enumerate() {
                    if ui.selectable_label(index == row, choice.label()).clicked() {
                        picked = Some(choice);
                    }
                }
                ui.label(
                    RichText::new("↑↓ 选择　Enter 执行　Esc 关闭")
                        .small()
                        .color(MUTED),
                );
            });
        if !open {
            self.action_row = None;
        }
        if let Some(action) = picked {
            self.run_palette_action(ctx, action);
        }
    }

    pub(super) fn basket_selected(&self) -> Result<xs_content::basket::Item> {
        if let Some(item) = self.content.basket_selection(&self.data_dir) {
            return item;
        }
        let response = self.results.as_ref().context("请选择一条本地文件结果")?;
        let hit = self
            .selected
            .and_then(|row| response.results.get(row))
            .context("请选择一条本地文件结果")?;
        ensure!(!hit.is_dir && hit.source == "local", "汇编篮只收集本地文件");
        let index = self.index.as_ref().context("索引正在重新加载")?;
        ensure!(
            response.generation == index.generation(),
            "搜索结果已更新，请重新选择"
        );
        let path = operations::authorize_indexed_open(&self.data_dir, index, hit.id)?;
        let revision = index
            .record_revision(hit.id)?
            .context("请重新扫描后加入材料")?;
        xs_content::basket::Item::from_filename(&self.data_dir, path, revision)
    }

    #[cfg(windows)]
    pub(super) fn drag_result(&mut self, row: usize) {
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
    pub(super) fn result_action(&mut self, ctx: &egui::Context, action: ResultAction) {
        if self.opening {
            return;
        }
        let Some(hit) = self
            .selected
            .and_then(|n| self.results.as_ref()?.results.get(n))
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
        let dir = self.data_dir.clone();
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        let (request, epoch) = (self.gate.request, self.gate.epoch);
        std::thread::spawn(move || {
            let result = execute_result_action(&dir, &index, &hit, action).map_err(|e| {
                if e.chain().any(|source| {
                    source
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound)
                }) {
                    "文件已删除或移动，请重新搜索或补扫所在目录。".to_owned()
                } else {
                    format!("{e:#}")
                }
            });
            send(
                &tx,
                &ctx,
                Message::ResultAction {
                    request,
                    epoch,
                    result,
                },
            );
        });
    }
}

pub(super) fn result_actions(
    ui: &mut egui::Ui,
    hit: &xs_core::SearchHit,
    menu: bool,
) -> Option<ResultAction> {
    let local = hit.source == "local";
    let mut action = None;
    for (candidate, label, enabled) in [
        (ResultAction::Open, "打开", local),
        (ResultAction::OpenParent, "所在文件夹", local),
        (ResultAction::CopyPath, "复制路径", true),
        (
            ResultAction::Preview,
            "预览",
            local && !hit.is_dir && preview_format(Path::new(&hit.path)).is_some(),
        ),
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

#[cfg(windows)]
pub(super) fn authorize_drag(
    dir: &Path,
    index: &Index,
    hit: &xs_core::SearchHit,
) -> Result<PathBuf> {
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

pub(super) fn execute_result_action(
    dir: &Path,
    index: &Index,
    hit: &xs_core::SearchHit,
    action: ResultAction,
) -> Result<ActionOutcome> {
    if matches!(action, ResultAction::CopyPath) && hit.source != "local" {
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
        ResultAction::CopyPath => Ok(ActionOutcome::CopyPath(path.to_string_lossy().into_owned())),
        ResultAction::Preview => read_preview(dir, index, hit, &path),
        ResultAction::QuickSwitch => {
            let target_dir = if hit.is_dir {
                path.as_path()
            } else {
                path.parent().context("该文件没有上级目录")?
            };
            #[cfg(windows)]
            {
                if desktop::windows::fill_active_file_dialog(target_dir, true)? {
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
        #[cfg(windows)]
        ResultAction::FillDialog => {
            ensure!(
                desktop::windows::fill_active_file_dialog(&path, hit.is_dir)?,
                "文件对话框已关闭"
            );
            Ok(ActionOutcome::Opened)
        }
    }
}

#[cfg(test)]
mod chip_tests {
    use super::*;

    #[test]
    fn tab_expands_only_a_complete_supported_token() {
        assert_eq!(apply_chip("动议 PDF").as_deref(), Some("动议 ext:pdf"));
        assert_eq!(apply_chip("本周").as_deref(), Some("dm:thisweek"));
        assert_eq!(apply_chip("微信").as_deref(), Some("source:wechat"));
        assert!(apply_chip("动议 xpdf").is_none());
        assert!(apply_chip("\"文件 pdf").is_none());
    }
}
