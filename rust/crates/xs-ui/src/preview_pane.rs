//! 文件详情、授权预览读取和图片解码。

use super::*;
use std::io::Read;

impl App {
    pub(super) fn file_details(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let Some(hit) = self
            .selected
            .and_then(|row| self.results.as_ref()?.results.get(row))
            .cloned()
        else {
            ui.add_space(12.0);
            ui.label(RichText::new("文件详情").strong().color(INK));
            ui.label(RichText::new("选择一条结果查看详情和操作。").color(MUTED));
            return;
        };
        let local = hit.source == "local";
        let mut action = None;
        egui::ScrollArea::vertical()
            .id_salt("file_details")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.add_space(12.0);
                ui.label(
                    RichText::new(file_kind(&hit))
                        .small()
                        .strong()
                        .color(ACCENT),
                );
                ui.label(RichText::new(&hit.name).size(20.0).strong().color(INK))
                    .on_hover_text(&hit.name);
                ui.add_space(4.0);
                ui.label(
                    RichText::new(if hit.is_dir {
                        modified_label(hit.modified)
                    } else {
                        format!(
                            "{} · {}",
                            size_label(hit.size),
                            modified_label(hit.modified)
                        )
                    })
                    .color(MUTED),
                );
                ui.add_space(10.0);
                ui.add_enabled_ui(!self.opening, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        if ui.add_enabled(local, primary("打开")).clicked() {
                            action = Some(ResultAction::Open);
                        }
                        if ui
                            .add_enabled(local, egui::Button::new("所在文件夹"))
                            .clicked()
                        {
                            action = Some(ResultAction::OpenParent);
                        }
                        if ui
                            .add_enabled(
                                local
                                    && !hit.is_dir
                                    && preview_format(Path::new(&hit.path)).is_some(),
                                egui::Button::new("预览"),
                            )
                            .clicked()
                        {
                            action = Some(ResultAction::Preview);
                        }
                    });
                });
                ui.add_space(12.0);
                ui.separator();
                ui.add_space(8.0);
                ui.label(RichText::new("完整路径").small().strong().color(MUTED));
                ui.add(egui::Label::new(&hit.path).wrap())
                    .on_hover_text(&hit.path);
                if ui
                    .add_enabled(!self.opening, egui::Button::new("复制路径"))
                    .clicked()
                {
                    action = Some(ResultAction::CopyPath);
                }
                ui.add_space(12.0);
                ui.label(
                    RichText::new(if local {
                        "本地文件系统"
                    } else {
                        "离线目录"
                    })
                    .small()
                    .color(MUTED),
                );
            });
        if let Some(action) = action {
            self.result_action(ctx, action);
        }
    }
    pub(super) fn preview_dialog(&mut self, ctx: &egui::Context) {
        let Some(preview) = &mut self.preview else {
            return;
        };
        let mut open = true;
        egui::Window::new("已授权的文件预览")
            .open(&mut open)
            .default_size([520.0, 360.0])
            .show(ctx, |ui| {
                ui.strong(&preview.name);
                match &preview.content {
                    PreviewContent::Text { text, truncated } => {
                        if *truncated {
                            ui.label("仅显示文件开头。");
                        }
                        let find_id = egui::Id::new("preview_find_box");
                        if ctx.input(|i| i.modifiers.command && i.key_pressed(egui::Key::F)) {
                            ctx.memory_mut(|m| m.request_focus(find_id));
                        }
                        let needle = preview.find_query.trim().to_lowercase();
                        let matched_lines: Vec<usize> = if needle.is_empty() {
                            Vec::new()
                        } else {
                            text.lines()
                                .enumerate()
                                .filter(|(_, line)| line.to_lowercase().contains(&needle))
                                .map(|(idx, _)| idx)
                                .collect()
                        };
                        if !matched_lines.is_empty() {
                            preview.find_index %= matched_lines.len();
                        } else {
                            preview.find_index = 0;
                        }
                        ui.horizontal(|ui| {
                            let resp = ui.add(
                                egui::TextEdit::singleline(&mut preview.find_query)
                                    .id(find_id)
                                    .desired_width(210.0)
                                    .hint_text("页内查找 (Ctrl+F)"),
                            );
                            if resp.changed() {
                                preview.find_index = 0;
                            }
                            if !needle.is_empty() {
                                let summary = if matched_lines.is_empty() {
                                    "0 处匹配".to_owned()
                                } else {
                                    format!(
                                        "第 {} / {} 行",
                                        preview.find_index + 1,
                                        matched_lines.len()
                                    )
                                };
                                ui.label(RichText::new(summary).small().color(MUTED));
                                if !matched_lines.is_empty() {
                                    if ui.small_button("上一处").clicked() {
                                        preview.find_index = if preview.find_index == 0 {
                                            matched_lines.len() - 1
                                        } else {
                                            preview.find_index - 1
                                        };
                                    }
                                    if ui.small_button("下一处").clicked() {
                                        preview.find_index =
                                            (preview.find_index + 1) % matched_lines.len();
                                    }
                                }
                            }
                        });
                        ui.separator();
                        let active_line = matched_lines.get(preview.find_index).copied();
                        egui::ScrollArea::both().show(ui, |ui| {
                            if needle.is_empty() {
                                ui.monospace(text);
                            } else {
                                for (idx, line) in text.lines().enumerate() {
                                    let is_active = active_line == Some(idx);
                                    let is_hit = line.to_lowercase().contains(&needle);
                                    let rich = if is_active {
                                        RichText::new(line).monospace().strong().color(ACCENT)
                                    } else if is_hit {
                                        RichText::new(line).monospace().color(INK)
                                    } else {
                                        RichText::new(line).monospace().color(MUTED)
                                    };
                                    let label = ui.label(rich);
                                    if is_active {
                                        label.scroll_to_me(Some(egui::Align::Center));
                                    }
                                }
                            }
                        });
                    }
                    PreviewContent::Image(image) => {
                        ui.add(
                            egui::Image::new(image)
                                .max_size(egui::vec2(620.0, 440.0))
                                .alt_text(&preview.name),
                        );
                    }
                }
            });
        if !open {
            self.preview = None;
        }
    }
}

pub(super) enum PreviewFormat {
    Text,
    Image(image::ImageFormat),
}

pub(super) fn preview_format(path: &Path) -> Option<PreviewFormat> {
    match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
        "txt" | "md" | "log" | "csv" | "rs" | "json" | "toml" | "yaml" | "yml" => {
            Some(PreviewFormat::Text)
        }
        "png" => Some(PreviewFormat::Image(image::ImageFormat::Png)),
        "jpg" | "jpeg" => Some(PreviewFormat::Image(image::ImageFormat::Jpeg)),
        _ => None,
    }
}
pub(super) fn read_preview(
    dir: &Path,
    index: &Index,
    hit: &xs_core::SearchHit,
    path: &Path,
) -> Result<ActionOutcome> {
    ensure!(!hit.is_dir, "文件夹不支持预览");
    let format = preview_format(path).context("当前文件类型无法预览")?;
    let settings = operations::load_settings(dir)?;
    let content_token = settings.content_scope_token()?;
    ensure!(
        settings.allows_content(path, false)?,
        "请先在正文页授权预览此位置和文件类型"
    );
    let expected = index
        .record_revision(hit.id)?
        .context("此索引缺少文件版本，请重新扫描后预览")?;
    let file = xs_platform::open_local_read_preserve_atime(path)
        .context("当前权限无法在保留访问时间的条件下预览文件")?;
    ensure!(
        xs_platform::FileRevision::from_file(&file)? == expected,
        "文件在预览前已发生变化"
    );
    let content = decode_preview(&file, format)?;
    ensure!(
        xs_platform::FileRevision::from_file(&file)? == expected,
        "文件在预览过程中已发生变化"
    );
    operations::authorize_indexed_open(dir, index, hit.id)?;
    let settings = operations::load_settings(dir)?;
    ensure!(
        settings.content_scope_token()? == content_token,
        "正文授权在预览期间已更改"
    );
    Ok(ActionOutcome::Preview(Preview {
        name: hit.name.clone(),
        content,
        find_query: String::new(),
        find_index: 0,
    }))
}

pub(super) fn decode_preview(
    reader: impl Read,
    format: PreviewFormat,
) -> Result<PreviewContent<egui::ColorImage>> {
    let limit = match format {
        PreviewFormat::Text => 16 * 1024,
        PreviewFormat::Image(_) => 8 * 1024 * 1024,
    };
    let mut bytes = Vec::new();
    reader.take((limit + 1) as u64).read_to_end(&mut bytes)?;
    let truncated = bytes.len() > limit;
    match format {
        PreviewFormat::Text => {
            bytes.truncate(limit);
            let text = match std::str::from_utf8(&bytes) {
                Ok(text) => text,
                Err(error) if truncated && error.error_len().is_none() => {
                    std::str::from_utf8(&bytes[..error.valid_up_to()])?
                }
                Err(_) => bail!("仅支持 UTF-8 文本预览"),
            };
            Ok(PreviewContent::Text {
                text: text.to_owned(),
                truncated,
            })
        }
        PreviewFormat::Image(format) => {
            ensure!(!truncated, "图片超过 8 MiB 预览限制");
            let mut limits = image::Limits::default();
            limits.max_image_width = Some(2048);
            limits.max_image_height = Some(2048);
            limits.max_alloc = Some(32 * 1024 * 1024);
            let mut reader = image::ImageReader::with_format(std::io::Cursor::new(bytes), format);
            reader.limits(limits);
            let rgba = reader.decode()?.into_rgba8();
            let size = [rgba.width() as usize, rgba.height() as usize];
            Ok(PreviewContent::Image(
                egui::ColorImage::from_rgba_unmultiplied(size, rgba.as_raw()),
            ))
        }
    }
}
