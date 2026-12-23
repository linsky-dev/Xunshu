use crate::{session, Assets};
use anyhow::{ensure, Result};
use image::{
    imageops::{rotate90, FilterType},
    DynamicImage, ImageReader, Limits, RgbImage,
};
use ort::{session::Session, value::Tensor};
use serde::{Deserialize, Serialize};
use std::{
    io::Cursor,
    sync::atomic::{AtomicBool, Ordering},
};

const MAX_IMAGE_BYTES: usize = 64 * 1024 * 1024;
/// 提升至 1280 像素上限：相比旧版 960 显著改善中文扫描页、表格与小字姓名召回，同时控制 ONNX 检测张量内存与推理时延。
const MAX_SIDE: u32 = 1280;
/// 网页小图标、装饰按钮等极小图像直接跳过推理。
const MIN_OCR_SIDE: u32 = 48;
const MIN_OCR_AREA: u64 = 4096;
const RECOGNITION_HEIGHT: u32 = 48;
const MAX_LINES: usize = 512;
const MAX_ORIENTATION_PROBES: usize = 2;

fn is_too_small_for_ocr(width: u32, height: u32) -> bool {
    width < MIN_OCR_SIDE
        || height < MIN_OCR_SIDE
        || u64::from(width) * u64::from(height) < MIN_OCR_AREA
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TextLine {
    pub text: String,
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    pub confidence: f32,
}

pub struct Ocr {
    det: Session,
    rec: Session,
    dictionary: Vec<String>,
}

#[derive(Clone, Copy)]
struct Region {
    left: u32,
    top: u32,
    right: u32,
    bottom: u32,
}

impl Region {
    fn width(self) -> u32 {
        self.right - self.left
    }

    fn height(self) -> u32 {
        self.bottom - self.top
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Rotation {
    Upright,
    Clockwise,
    HalfTurn,
    Counterclockwise,
}

impl Rotation {
    /// 将检测坐标映射回原图，命中框继续指向同一个文字区域。
    fn to_source(self, region: Region, width: u32, height: u32) -> Region {
        match self {
            Self::Upright => region,
            Self::Clockwise => Region {
                left: region.top,
                top: height - region.right,
                right: region.bottom,
                bottom: height - region.left,
            },
            Self::HalfTurn => Region {
                left: width - region.right,
                top: height - region.bottom,
                right: width - region.left,
                bottom: height - region.top,
            },
            Self::Counterclockwise => Region {
                left: width - region.bottom,
                top: region.left,
                right: width - region.top,
                bottom: region.right,
            },
        }
    }
}

#[derive(Default)]
struct OrientationProbe {
    score: f32,
    reliable_line: bool,
    sampled: Vec<(usize, Option<TextLine>)>,
}

impl OrientationProbe {
    fn add(&mut self, index: usize, line: Option<TextLine>) {
        if let Some(line) = &line {
            let chars = line.text.chars().filter(|ch| ch.is_alphanumeric()).count();
            // 置信度和文字长度共同决定证据量，避免倒置页上的个别高置信度标点主导方向。
            if chars >= 2 {
                self.score += (chars.min(64) as f32).sqrt() * (line.confidence - 0.45).max(0.0);
            }
            self.reliable_line |= chars >= 6 && line.confidence >= 0.86;
        }
        self.sampled.push((index, line));
    }

    fn improves_on(&self, other: &Self) -> bool {
        self.score > other.score * 1.10 + 0.10
    }
}

struct Reading {
    regions: Vec<Region>,
    sideways: bool,
    reversed: bool,
    probe: OrientationProbe,
}

impl Ocr {
    pub fn new(assets: &Assets) -> Result<Self> {
        assets.initialize()?;
        let text = std::fs::read_to_string(assets.path("ppocr-dictionary.txt"))?;
        let dictionary: Vec<_> = text.lines().map(str::to_owned).collect();
        ensure!(
            !dictionary.is_empty() && dictionary.len() <= 32768,
            "OCR 字典不受支持，请修复安装"
        );
        Ok(Self {
            det: session(&assets.path("ppocr-det.onnx"))?,
            rec: session(&assets.path("ppocr-rec.onnx"))?,
            dictionary,
        })
    }

    pub fn recognize(&mut self, bytes: &[u8], cancel: &AtomicBool) -> Result<Vec<TextLine>> {
        ensure!(bytes.len() <= MAX_IMAGE_BYTES, "图片超过 OCR 输入上限");
        let mut reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
        let mut limits = Limits::default();
        limits.max_image_width = Some(8192);
        limits.max_image_height = Some(8192);
        limits.max_alloc = Some(96 * 1024 * 1024);
        reader.limits(limits);
        self.recognize_image(reader.decode()?, cancel)
    }

    pub fn recognize_image(
        &mut self,
        input: DynamicImage,
        cancel: &AtomicBool,
    ) -> Result<Vec<TextLine>> {
        ensure!(!cancel.load(Ordering::Relaxed), "OCR 已取消");
        let original_width = input.width();
        let original_height = input.height();
        ensure!(
            original_width > 0
                && original_height > 0
                && u64::from(original_width) * u64::from(original_height) <= 32 * 1024 * 1024,
            "图片像素数超过 OCR 预算"
        );
        if is_too_small_for_ocr(original_width, original_height) {
            return Ok(Vec::new());
        }
        let scale = (MAX_SIDE as f32 / original_width.max(original_height) as f32).min(1.0);
        let dimension = |length: u32| (((length as f32 * scale / 32.0).round() as u32).max(1)) * 32;
        let width = dimension(original_width);
        let height = dimension(original_height);
        let image = input
            .resize_exact(width, height, FilterType::Triangle)
            .to_rgb8();
        if image.pixels().all(|pixel| *pixel == image[(0, 0)]) {
            return Ok(Vec::new());
        }
        let mut reading = self.probe_axis(&input, &image, false, cancel)?;
        if !reading.probe.reliable_line {
            // 只在既有方向证据不足时重复检测。旋转的是缩小后的检测图，
            // 原始大图只在识别某一行时旋转对应裁剪，避免双份整页内存。
            ensure!(!cancel.load(Ordering::Relaxed), "OCR 已取消");
            let turned = self.probe_axis(&input, &rotate90(&image), true, cancel)?;
            if turned.probe.improves_on(&reading.probe) {
                reading = turned;
            }
        }

        // 倒置会改变行顺序。按校正方向排列文字，保留原图坐标供预览定位。
        let (axis_width, axis_height) = if reading.sideways {
            (height, width)
        } else {
            (width, height)
        };
        let mut indices: Vec<_> = (0..reading.regions.len()).collect();
        if reading.reversed {
            indices.sort_by_key(|&index| {
                let region =
                    Rotation::HalfTurn.to_source(reading.regions[index], axis_width, axis_height);
                (region.top / 12, region.left, region.top)
            });
        }
        let mut lines = Vec::with_capacity(indices.len());
        for index in indices {
            ensure!(!cancel.load(Ordering::Relaxed), "OCR 已取消");
            let line = if let Some(at) = reading.probe.sampled.iter().position(|(i, _)| *i == index)
            {
                reading.probe.sampled.swap_remove(at).1
            } else {
                let rect = source_crop(
                    &input,
                    reading.regions[index],
                    axis_width,
                    axis_height,
                    reading.sideways,
                );
                self.recognize_region(&input, rect, rotation(reading.sideways, reading.reversed))?
            };
            lines.extend(line);
        }
        Ok(lines)
    }

    fn detect(&mut self, image: &RgbImage) -> Result<Vec<Region>> {
        let (width, height) = image.dimensions();
        let tensor = Tensor::from_array((
            [1, 3, height as usize, width as usize],
            planar(image, width, [0.485, 0.456, 0.406], [0.229, 0.224, 0.225]),
        ))?;
        let outputs = self.det.run(ort::inputs![tensor])?;
        let (shape, map) = outputs[0].try_extract_tensor::<f32>()?;
        ensure!(
            shape.as_ref() == [1, 1, i64::from(height), i64::from(width)],
            "OCR 检测模型输出形状无效"
        );
        Ok(regions(map, width, height))
    }

    fn probe_axis(
        &mut self,
        input: &DynamicImage,
        image: &RgbImage,
        sideways: bool,
        cancel: &AtomicBool,
    ) -> Result<Reading> {
        let (width, height) = image.dimensions();
        let regions = self.detect(image)?;
        let mut candidates: Vec<_> = (0..regions.len())
            .filter(|&index| regions[index].width() >= regions[index].height() * 2)
            .collect();
        candidates.sort_by_key(|&index| std::cmp::Reverse(regions[index].width()));
        let mut forward = OrientationProbe::default();
        let mut reverse = OrientationProbe::default();
        for index in candidates.into_iter().take(MAX_ORIENTATION_PROBES) {
            ensure!(!cancel.load(Ordering::Relaxed), "OCR 已取消");
            let rect = source_crop(input, regions[index], width, height, sideways);
            forward.add(
                index,
                self.recognize_region(input, rect, rotation(sideways, false))?,
            );
            ensure!(!cancel.load(Ordering::Relaxed), "OCR 已取消");
            reverse.add(
                index,
                self.recognize_region(input, rect, rotation(sideways, true))?,
            );
            if (forward.reliable_line && forward.score >= reverse.score * 1.6 + 0.2)
                || (reverse.reliable_line && reverse.score >= forward.score * 1.6 + 0.2)
            {
                break;
            }
        }
        let reversed = reverse.improves_on(&forward);
        Ok(Reading {
            regions,
            sideways,
            reversed,
            probe: if reversed { reverse } else { forward },
        })
    }

    fn recognize_region(
        &mut self,
        input: &DynamicImage,
        region: Region,
        direction: Rotation,
    ) -> Result<Option<TextLine>> {
        let w = region.width().max(1);
        let h = region.height().max(1);
        let crop = input.crop_imm(region.left, region.top, w, h);
        let sideways = matches!(direction, Rotation::Clockwise | Rotation::Counterclockwise);
        let (width, height) = if sideways { (h, w) } else { (w, h) };
        let resized_width = ((u64::from(width) * u64::from(RECOGNITION_HEIGHT))
            .div_ceil(u64::from(height)) as u32)
            .clamp(1, 1600);
        // 先缩放再翻转，保持识别尺寸与原流程一致，限制旋转缓冲区。
        let (scale_width, scale_height) = if sideways {
            (RECOGNITION_HEIGHT, resized_width)
        } else {
            (resized_width, RECOGNITION_HEIGHT)
        };
        let crop = crop.resize_exact(scale_width, scale_height, FilterType::Triangle);
        let crop = match direction {
            Rotation::Upright => crop,
            Rotation::Clockwise => crop.rotate90(),
            Rotation::HalfTurn => crop.rotate180(),
            Rotation::Counterclockwise => crop.rotate270(),
        }
        .to_rgb8();
        let padded_width = resized_width.max(320);
        let tensor = Tensor::from_array((
            [1, 3, RECOGNITION_HEIGHT as usize, padded_width as usize],
            planar(&crop, padded_width, [0.5; 3], [0.5; 3]),
        ))?;
        let outputs = self.rec.run(ort::inputs![tensor])?;
        let (shape, values) = outputs[0].try_extract_tensor::<f32>()?;
        ensure!(
            shape.len() == 3 && shape[0] == 1,
            "OCR 识别模型输出形状无效"
        );
        let classes = usize::try_from(shape[2])?;
        let (text, confidence) = decode(values, classes, &self.dictionary)?;
        Ok((!text.trim().is_empty()).then_some(TextLine {
            text,
            x: region.left,
            y: region.top,
            width: w,
            height: h,
            confidence,
        }))
    }
}

fn rotation(sideways: bool, reversed: bool) -> Rotation {
    match (sideways, reversed) {
        (false, false) => Rotation::Upright,
        (false, true) => Rotation::HalfTurn,
        (true, false) => Rotation::Clockwise,
        (true, true) => Rotation::Counterclockwise,
    }
}

fn source_crop(
    input: &DynamicImage,
    region: Region,
    width: u32,
    height: u32,
    sideways: bool,
) -> Region {
    let region = if sideways {
        Rotation::Clockwise.to_source(region, height, width)
    } else {
        region
    };
    let (width, height) = if sideways {
        (height, width)
    } else {
        (width, height)
    };
    let scale_x = |x: u32| ((u64::from(x) * u64::from(input.width())) / u64::from(width)) as u32;
    let scale_y = |y: u32| ((u64::from(y) * u64::from(input.height())) / u64::from(height)) as u32;
    Region {
        left: scale_x(region.left),
        top: scale_y(region.top),
        right: scale_x(region.right),
        bottom: scale_y(region.bottom),
    }
}

fn planar(image: &RgbImage, padded_width: u32, mean: [f32; 3], std: [f32; 3]) -> Vec<f32> {
    let row = padded_width as usize;
    let area = row * image.height() as usize;
    let mut result = vec![0.0; area * 3];
    for (x, y, pixel) in image.enumerate_pixels() {
        let at = y as usize * row + x as usize;
        for channel in 0..3 {
            result[channel * area + at] =
                (f32::from(pixel[2 - channel]) / 255.0 - mean[channel]) / std[channel];
        }
    }
    result
}

/// 在检测概率图上找相连区域并为裁剪补足边距，坐标始终位于输入内。
fn regions(map: &[f32], width: u32, height: u32) -> Vec<Region> {
    let mut mask: Vec<_> = map.iter().map(|&value| value >= 0.3).collect();
    let mut stack = Vec::new();
    let mut regions = Vec::new();
    for position in 0..mask.len() {
        if !mask[position] {
            continue;
        }
        mask[position] = false;
        let x = position as u32 % width;
        let y = position as u32 / width;
        let mut bounds = Region {
            left: x,
            top: y,
            right: x,
            bottom: y,
        };
        let mut count = 0;
        stack.push(position as u32);
        while let Some(position) = stack.pop() {
            let x = position % width;
            let y = position / width;
            count += 1;
            bounds.left = bounds.left.min(x);
            bounds.right = bounds.right.max(x);
            bounds.top = bounds.top.min(y);
            bounds.bottom = bounds.bottom.max(y);
            for yy in y.saturating_sub(1)..=(y + 1).min(height - 1) {
                for xx in x.saturating_sub(1)..=(x + 1).min(width - 1) {
                    let neighbor = (yy * width + xx) as usize;
                    if mask[neighbor] {
                        mask[neighbor] = false;
                        stack.push(neighbor as u32);
                    }
                }
            }
        }
        let w = bounds.right - bounds.left + 1;
        let h = bounds.bottom - bounds.top + 1;
        if count < 12 || w < 3 || h < 3 {
            continue;
        }
        let pad = ((w * h) / (w + h)).max(2) / 2 + 1;
        bounds.left = bounds.left.saturating_sub(pad);
        bounds.top = bounds.top.saturating_sub(pad);
        bounds.right = (bounds.right + pad + 1).min(width);
        bounds.bottom = (bounds.bottom + pad + 1).min(height);
        regions.push(bounds);
        if regions.len() == MAX_LINES {
            break;
        }
    }
    regions.sort_by_key(|region| (region.top / 12, region.left, region.top));
    regions
}

fn decode(values: &[f32], classes: usize, dictionary: &[String]) -> Result<(String, f32)> {
    ensure!(
        (classes == dictionary.len() + 1 || classes == dictionary.len() + 2)
            && values.len().is_multiple_of(classes),
        "OCR 识别模型与字典不匹配"
    );
    let mut text = String::new();
    let mut previous = 0;
    let mut count = 0;
    let mut score = 0.0;
    for step in values.chunks_exact(classes) {
        let Some((id, confidence)) = step
            .iter()
            .copied()
            .enumerate()
            .filter(|(_, value)| value.is_finite())
            .max_by(|a, b| a.1.total_cmp(&b.1))
        else {
            continue;
        };
        if id != 0 && id != previous {
            text.push_str(dictionary.get(id - 1).map_or(" ", String::as_str));
            count += 1;
            score += confidence;
        }
        previous = id;
    }
    Ok((text, if count > 0 { score / count as f32 } else { 0.0 }))
}

#[cfg(test)]
mod tests {
    use super::{source_crop, OrientationProbe, Region, Rotation, TextLine};
    use image::DynamicImage;

    #[test]
    fn ctc_blank_and_duplicate_collapse() {
        let predictions = [
            0.0, 1.0, 0.0, 0.0, 1.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0,
        ];
        assert_eq!(
            super::decode(&predictions, 3, &["中".into(), "文".into()]).unwrap(),
            ("中文".replace('中', "中中"), 1.0)
        );
    }

    #[test]
    fn skips_tiny_icon_images_and_raises_max_side_to_1280() {
        assert_eq!(super::MAX_SIDE, 1280);
        assert!(super::is_too_small_for_ocr(32, 32));
        assert!(super::is_too_small_for_ocr(120, 40));
        assert!(super::is_too_small_for_ocr(40, 120));
        assert!(super::is_too_small_for_ocr(60, 60)); // 面积 3600 < 4096
        assert!(!super::is_too_small_for_ocr(64, 64)); // 面积 4096 且双边 >= 48
        assert!(!super::is_too_small_for_ocr(1200, 1600));
    }

    #[test]
    fn rotated_detection_rect_preserves_original_preview_location() {
        let input = DynamicImage::new_rgb8(240, 120);
        let rotated_rect = Region {
            left: 4,
            top: 7,
            right: 23,
            bottom: 43,
        };
        let bounds = source_crop(&input, rotated_rect, 60, 120, true);
        assert_eq!(
            (bounds.left, bounds.top, bounds.right, bounds.bottom),
            (14, 74, 86, 112)
        );
        let reversed = Rotation::HalfTurn.to_source(rotated_rect, 60, 120);
        let bounds = Rotation::Counterclockwise.to_source(reversed, 120, 60);
        assert_eq!(
            (bounds.left, bounds.top, bounds.right, bounds.bottom),
            (7, 37, 43, 56)
        );
    }

    #[test]
    fn orientation_probe_favors_reliable_words_over_isolated_symbols() {
        let line = |text: &str, confidence| TextLine {
            text: text.to_owned(),
            x: 0,
            y: 0,
            width: 10,
            height: 8,
            confidence,
        };
        let mut first = OrientationProbe::default();
        first.add(0, Some(line("一。—!", 0.99)));
        first.add(1, Some(line("泪计七大", 0.54)));
        let mut second = OrientationProbe::default();
        second.add(0, Some(line("档案复核交接登记", 0.92)));
        assert!(second.improves_on(&first));
        assert!(second.reliable_line);
        assert!(!first.reliable_line);
    }
}
