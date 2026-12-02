//! 在具有 Windows 包身份的正文工作进程中调用本机 WinRT OCR。

use crate::TextLine;
use anyhow::{ensure, Context, Result};
use image::{imageops::FilterType, DynamicImage};
use windows::{
    core::HSTRING,
    Globalization::Language,
    Graphics::Imaging::{BitmapPixelFormat, SoftwareBitmap},
    Media::Ocr::OcrEngine,
    Storage::Streams::DataWriter,
    Win32::{
        Foundation::ERROR_INSUFFICIENT_BUFFER,
        Storage::Packaging::Appx::GetCurrentPackageFullName,
        System::WinRT::{RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED},
    },
};

struct Apartment;

impl Apartment {
    fn initialize() -> windows::core::Result<Self> {
        unsafe { RoInitialize(RO_INIT_MULTITHREADED) }?;
        Ok(Self)
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        // 对创建引擎的同一工作线程平衡 RoInitialize。
        unsafe { RoUninitialize() };
    }
}

pub(crate) struct NativeOcr {
    engine: OcrEngine,
    max_side: u32,
    _apartment: Apartment,
}

fn has_package_identity() -> bool {
    let mut length = 0;
    let status = unsafe { GetCurrentPackageFullName(&mut length, None) };
    status == ERROR_INSUFFICIENT_BUFFER && length > 1
}

impl NativeOcr {
    pub(crate) fn try_create() -> Option<Self> {
        if !has_package_identity() {
            return None;
        }
        let apartment = Apartment::initialize().ok()?;
        let max_side = OcrEngine::MaxImageDimension().ok()?.min(4096);
        if max_side == 0 {
            return None;
        }
        for tag in ["zh-Hans", "zh-CN", "en-US", "en-GB"] {
            let Ok(language) = Language::CreateLanguage(&HSTRING::from(tag)) else {
                continue;
            };
            if !OcrEngine::IsLanguageSupported(&language).unwrap_or(false) {
                continue;
            }
            if let Ok(engine) = OcrEngine::TryCreateFromLanguage(&language) {
                return Some(Self {
                    engine,
                    max_side,
                    _apartment: apartment,
                });
            }
        }
        None
    }

    pub(crate) fn recognize(&self, input: &DynamicImage) -> Result<Vec<TextLine>> {
        let old_width = input.width();
        let old_height = input.height();
        let gray = if old_width.max(old_height) > self.max_side {
            input
                .resize(self.max_side, self.max_side, FilterType::Triangle)
                .into_luma8()
        } else {
            input.to_luma8()
        };
        let (width, height) = gray.dimensions();
        let writer = DataWriter::new()?;
        writer.WriteBytes(gray.as_raw())?;
        let buffer = writer.DetachBuffer()?;
        let bitmap = SoftwareBitmap::CreateCopyFromBuffer(
            &buffer,
            BitmapPixelFormat::Gray8,
            width as i32,
            height as i32,
        )?;
        let recognized = self.engine.RecognizeAsync(&bitmap)?.get()?;
        let lines = recognized.Lines()?;
        let count = lines.Size()?;
        ensure!(count <= 512, "Windows OCR 行数超出预算");
        let mut output = Vec::with_capacity(count as usize);
        for idx in 0..count {
            let line = lines.GetAt(idx)?;
            let text = line.Text()?.to_string_lossy();
            if text.trim().is_empty() {
                continue;
            }
            let words = line.Words()?;
            let mut bounds = (width as f32, height as f32, 0.0_f32, 0.0_f32);
            for idx in 0..words.Size()? {
                let rect = words.GetAt(idx)?.BoundingRect()?;
                bounds.0 = bounds.0.min(rect.X);
                bounds.1 = bounds.1.min(rect.Y);
                bounds.2 = bounds.2.max(rect.X + rect.Width);
                bounds.3 = bounds.3.max(rect.Y + rect.Height);
            }
            let scale = |value: f32, actual: u32, working: u32| {
                let clamped = value.clamp(0.0, working as f32);
                (clamped * actual as f32 / working as f32) as u32
            };
            let x = scale(bounds.0, old_width, width);
            let y = scale(bounds.1, old_height, height);
            let right = scale(bounds.2.ceil(), old_width, width);
            let bottom = scale(bounds.3.ceil(), old_height, height);
            let width = right
                .checked_sub(x)
                .filter(|value| *value > 0)
                .context("Windows OCR 未给出有效行位置")?;
            let height = bottom
                .checked_sub(y)
                .filter(|value| *value > 0)
                .context("Windows OCR 未给出有效行位置")?;
            output.push(TextLine {
                text,
                x,
                y,
                width,
                height,
                // WinRT 未提供可信度数值。
                confidence: 0.0,
            });
        }
        Ok(output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unpackaged_process_never_initializes_system_ocr() {
        if !has_package_identity() {
            assert!(NativeOcr::try_create().is_none());
        }
    }
}
