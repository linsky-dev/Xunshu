//! 搜索结果动作及系统打开、拖放和对话框跳转。

use super::*;

impl App {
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
                if desktop::windows::jump_active_file_dialog(target_dir)? {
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
    }
}
