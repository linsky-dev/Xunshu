//! 正文工作进程的 OCR 选择与预处理。

use crate::{ocr::decode_image, Assets, Ocr, TextLine};
use anyhow::{ensure, Result};
use image::DynamicImage;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Preprocess {
    #[default]
    Original,
    Grayscale,
    RedStamp,
    Binary,
}

impl Preprocess {
    pub fn configured() -> Result<Self> {
        let value = std::env::var_os("XUNSHU_OCR_PREPROCESS");
        match value.as_deref().map(|text| text.to_str()) {
            None | Some(Some("original")) => Ok(Self::Original),
            Some(Some("gray")) => Ok(Self::Grayscale),
            Some(Some("red-stamp")) => Ok(Self::RedStamp),
            Some(Some("binary")) => Ok(Self::Binary),
            _ => anyhow::bail!("XUNSHU_OCR_PREPROCESS 应为 original、gray、red-stamp 或 binary"),
        }
    }

    pub fn id(self) -> &'static str {
        match self {
            Self::Original => "original",
            Self::Grayscale => "gray",
            Self::RedStamp => "red-stamp",
            Self::Binary => "binary",
        }
    }
}

fn prepare(input: DynamicImage, preprocess: Preprocess) -> DynamicImage {
    match preprocess {
        Preprocess::Original => input,
        Preprocess::Grayscale => DynamicImage::ImageLuma8(input.into_luma8()),
        Preprocess::RedStamp => {
            let rgb = input.into_rgb8();
            let gray = image::GrayImage::from_fn(rgb.width(), rgb.height(), |x, y| {
                let [red, green, blue] = rgb[(x, y)].0;
                let luma =
                    (77 * u16::from(red) + 150 * u16::from(green) + 29 * u16::from(blue)) / 256;
                image::Luma([if red > 100 && red.saturating_sub(green.max(blue)) > 40 {
                    red
                } else {
                    luma as u8
                }])
            });
            DynamicImage::ImageLuma8(gray)
        }
        Preprocess::Binary => {
            let mut gray = input.into_luma8();
            for pixel in gray.pixels_mut() {
                pixel.0[0] = if pixel.0[0] < 160 { 0 } else { 255 };
            }
            DynamicImage::ImageLuma8(gray)
        }
    }
}

/// Windows 系统轨成功时延迟加载 ONNX。其他桌面安装继续使用已校验的本地模型。
#[derive(Default)]
pub struct DocumentOcr {
    enhanced: Option<Ocr>,
    #[cfg(windows)]
    native: Option<Option<crate::native_ocr::NativeOcr>>,
}

impl DocumentOcr {
    pub fn backend_id() -> Result<&'static str> {
        match std::env::var_os("XUNSHU_OCR_BACKEND")
            .as_deref()
            .map(|text| text.to_str())
        {
            None | Some(Some("system-first")) => Ok("system-first"),
            Some(Some("enhanced")) => Ok("enhanced"),
            _ => anyhow::bail!("XUNSHU_OCR_BACKEND 应为 system-first 或 enhanced"),
        }
    }

    pub fn recognize(
        &mut self,
        bytes: &[u8],
        preprocess: Preprocess,
        cancel: &AtomicBool,
    ) -> Result<Vec<TextLine>> {
        ensure!(!cancel.load(Ordering::Acquire), "OCR 已取消");
        self.recognize_image(decode_image(bytes)?, preprocess, cancel)
    }

    pub fn recognize_image(
        &mut self,
        input: DynamicImage,
        preprocess: Preprocess,
        cancel: &AtomicBool,
    ) -> Result<Vec<TextLine>> {
        ensure!(!cancel.load(Ordering::Acquire), "OCR 已取消");
        ensure!(
            input.width() > 0
                && input.height() > 0
                && u64::from(input.width()) * u64::from(input.height()) <= 32 * 1024 * 1024,
            "图片像素数超过 OCR 预算"
        );
        let input = prepare(input, preprocess);
        #[cfg(windows)]
        if Self::backend_id()? == "system-first" {
            if let Some(native) = self
                .native
                .get_or_insert_with(crate::native_ocr::NativeOcr::try_create)
            {
                if let Ok(lines) = native.recognize(&input) {
                    ensure!(!cancel.load(Ordering::Acquire), "OCR 已取消");
                    return Ok(lines);
                }
            }
        }
        ensure!(!cancel.load(Ordering::Acquire), "OCR 已取消");
        if self.enhanced.is_none() {
            self.enhanced = Some(Ocr::new(&Assets::installed()?)?);
        }
        self.enhanced
            .as_mut()
            .expect("离线增强 OCR 已初始化")
            .recognize_image(input, cancel)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgb, RgbImage};

    #[test]
    fn red_stamp_filter_keeps_black_text_and_lightens_saturated_red() {
        let image = DynamicImage::ImageRgb8(RgbImage::from_fn(3, 1, |x, _| {
            [Rgb([10, 10, 10]), Rgb([225, 25, 28]), Rgb([240, 240, 240])][x as usize]
        }));
        let cleaned = prepare(image, Preprocess::RedStamp).to_luma8();
        assert!(cleaned[(0, 0)].0[0] < 20);
        assert!(cleaned[(1, 0)].0[0] >= 220);
        assert_eq!(cleaned[(2, 0)].0[0], 240);
        assert_eq!(cleaned.dimensions(), (3, 1));
    }
}
