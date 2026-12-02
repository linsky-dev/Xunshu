//! 全局色彩、字体回退、缩放与高对比度。

use super::*;
use std::io::Read;

pub(crate) const INK: Color32 = Color32::from_rgb(23, 34, 32);
pub(crate) const MUTED: Color32 = Color32::from_rgb(76, 91, 87);
pub(crate) const ACCENT: Color32 = Color32::from_rgb(8, 103, 89);
pub(crate) const SOFT: Color32 = Color32::from_rgb(223, 241, 234);
pub(crate) const BORDER: Color32 = Color32::from_rgb(215, 225, 221);
pub(crate) const BACKGROUND: Color32 = Color32::from_rgb(246, 248, 246);
pub(crate) const ERROR: Color32 = Color32::from_rgb(164, 48, 48);
fn read_font(mut file: std::fs::File) -> Result<Vec<u8>> {
    const LIMIT: u64 = 64 * 1024 * 1024;
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file() && metadata.len() <= LIMIT,
        "字体必须是小于 64 MiB 的本地常规文件。"
    );
    let mut bytes = Vec::new();
    (&mut file).take(LIMIT + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 <= LIMIT, "字体超过大小限制。");
    let face =
        ttf_parser::Face::parse(&bytes, 0).map_err(|_| anyhow::anyhow!("无法识别字体格式"))?;
    ensure!(
        face.glyph_index('寻').is_some() && face.glyph_index('枢').is_some(),
        "字体缺少简体中文字符"
    );
    Ok(bytes)
}
pub(super) fn read_requested_font(path: &Path) -> Result<Vec<u8>> {
    let file = xs_platform::open_local_read(path)
        .context("--font 只允许安全的本机字体文件，禁止网络路径和符号链接")?;
    read_font(file)
}

pub(super) fn configure_ui(ctx: &egui::Context, requested_font: Option<Vec<u8>>) -> bool {
    let candidates = [
        "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/truetype/noto/NotoSansSC-Regular.ttf",
        "/usr/share/fonts/truetype/wqy/wqy-microhei.ttc",
        "C:\\Windows\\Fonts\\msyh.ttc",
        "C:\\Windows\\Fonts\\simhei.ttf",
        "/System/Library/Fonts/PingFang.ttc",
    ];
    // These fixed OS font locations are trusted application resources. Any
    // user-provided --font has already passed the strict local descriptor guard.
    let font = requested_font.or_else(|| {
        candidates
            .iter()
            .find_map(|path| read_font(std::fs::File::open(path).ok()?).ok())
    });
    let cjk_font = font.is_some();
    if let Some(bytes) = font {
        let mut fonts = egui::FontDefinitions::default();
        fonts
            .font_data
            .insert("local-cjk".into(), egui::FontData::from_owned(bytes).into());
        fonts
            .families
            .get_mut(&egui::FontFamily::Proportional)
            .unwrap()
            .insert(0, "local-cjk".into());
        fonts
            .families
            .get_mut(&egui::FontFamily::Monospace)
            .unwrap()
            .push("local-cjk".into());
        ctx.set_fonts(fonts);
    }
    ctx.set_theme(egui::Theme::Light);
    configure_visuals(ctx, false);
    let mut style = (*ctx.style_of(egui::Theme::Light)).clone();
    style.spacing.item_spacing = Vec2::new(8.0, 6.0);
    style.spacing.button_padding = Vec2::new(9.0, 5.0);
    style
        .text_styles
        .insert(egui::TextStyle::Body, FontId::proportional(14.0));
    style
        .text_styles
        .insert(egui::TextStyle::Button, FontId::proportional(14.0));
    style
        .text_styles
        .insert(egui::TextStyle::Small, FontId::proportional(12.0));
    ctx.set_style_of(egui::Theme::Light, style);
    cjk_font
}

pub(super) fn configure_visuals(ctx: &egui::Context, high_contrast: bool) {
    let mut visuals = egui::Visuals::light();
    let edge = if high_contrast {
        Color32::BLACK
    } else {
        ACCENT
    };
    let border = if high_contrast {
        Color32::BLACK
    } else {
        BORDER
    };
    let stroke = if high_contrast { 2.0_f32 } else { 1.0_f32 };
    visuals.override_text_color = Some(if high_contrast { Color32::BLACK } else { INK });
    visuals.panel_fill = Color32::WHITE;
    visuals.window_fill = Color32::WHITE;
    visuals.selection.bg_fill = SOFT;
    visuals.selection.stroke = Stroke::new(stroke, edge);
    visuals.widgets.inactive.bg_fill = BACKGROUND;
    visuals.widgets.inactive.weak_bg_fill = BACKGROUND;
    visuals.widgets.inactive.bg_stroke = Stroke::new(stroke, border);
    visuals.widgets.hovered.bg_fill = SOFT;
    visuals.widgets.hovered.weak_bg_fill = SOFT;
    visuals.widgets.hovered.bg_stroke = Stroke::new(stroke, edge);
    if high_contrast {
        visuals.widgets.noninteractive.bg_stroke = Stroke::new(stroke, border);
    }
    visuals.widgets.active.bg_fill = SOFT;
    visuals.widgets.active.weak_bg_fill = SOFT;
    visuals.widgets.active.bg_stroke = Stroke::new(stroke, edge);
    ctx.set_visuals_of(egui::Theme::Light, visuals);
}
pub(crate) fn primary(text: &str) -> egui::Button<'_> {
    egui::Button::new(RichText::new(text).color(Color32::WHITE))
        .fill(ACCENT)
        .corner_radius(7)
}
pub(super) fn magnifier(ui: &mut egui::Ui, size: f32, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(size), egui::Sense::hover());
    let center = rect.min + Vec2::splat(size * 0.4);
    let radius = size * 0.27;
    let stroke = Stroke::new((size * 0.055).max(1.4), color);
    ui.painter().circle_stroke(center, radius, stroke);
    ui.painter().line_segment(
        [
            center + Vec2::splat(radius * std::f32::consts::FRAC_1_SQRT_2),
            rect.min + Vec2::splat(size * 0.88),
        ],
        stroke,
    );
}
