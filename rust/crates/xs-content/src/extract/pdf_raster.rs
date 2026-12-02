//! 整页扫描 PDF 渲染使用工作进程内的 CPU 栅格化，不调用宿主或外部应用。

use hayro::{InterpreterSettings, Pdf, RenderSettings};
use image::{DynamicImage, RgbaImage};
use std::sync::Arc;

const PAGE_SIDE: f32 = 1500.0;

pub(super) fn parse(bytes: &[u8]) -> Option<Pdf> {
    Pdf::new(Arc::new(bytes.to_owned())).ok()
}

pub(super) fn render(pdf: &Pdf, number: u32) -> Option<DynamicImage> {
    let page = pdf.pages().get(number.checked_sub(1)? as usize)?;
    let (width, height) = page.render_dimensions();
    if !width.is_finite() || !height.is_finite() || width <= 0.0 || height <= 0.0 {
        return None;
    }
    let scale = (PAGE_SIDE / width.max(height)).min(2.0);
    let bounded = |size: f32| (size * scale).round().clamp(1.0, PAGE_SIDE) as u16;
    let (width, height) = (bounded(width), bounded(height));
    let pixmap = hayro::render(
        page,
        &InterpreterSettings::default(),
        &RenderSettings {
            x_scale: scale,
            y_scale: scale,
            width: Some(width),
            height: Some(height),
        },
    );
    RgbaImage::from_raw(
        u32::from(width),
        u32::from(height),
        pixmap.data_as_u8_slice().to_vec(),
    )
    .map(DynamicImage::ImageRgba8)
}
