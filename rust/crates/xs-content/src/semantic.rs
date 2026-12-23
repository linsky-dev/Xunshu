//! 受限常驻模型进程与两级量化向量检索（Binary POPCNT 粗排 + INT8 仿射精排）。
//!
//! 查询期间支持即时取消并回收子进程；存储采用 64 字节 1-bit 符号量化与 512 字节 INT8 量化，
//! 相比 FP32 原始向量节省约 72% 磁盘与内存占用，同时保持高精度排序。

use crate::{
    transport::{Framing, Transport},
    WorkerOptions,
};
use anyhow::{bail, ensure, Context, Result};
use serde::Deserialize;
use serde_json::json;
use std::{
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicBool, Ordering},
};
use unicode_segmentation::UnicodeSegmentation;

pub(crate) const DIMENSION: usize = 512;
pub(crate) const BINARY_BYTES: usize = DIMENSION / 8;
const MAX_REQUEST: usize = 128 * 1024;
const MAX_RESPONSE: usize = 8 * 1024 * 1024;
const DEFAULT_MODEL_MEMORY_MIB: u32 = 1024;
const PASSAGE_CHARS: usize = 320;
const LONG_SENTENCE_OVERLAP: usize = 48;

/// 按句子分片后再由模型做 token 分窗。长段落尾句单独保留，避免前文稀释短主题。
pub(crate) fn passages(text: &str) -> Vec<(usize, &str)> {
    let mut ranges = Vec::new();
    let mut current = None;
    let mut last_sentence = None;
    for (offset, sentence) in text.split_sentence_bound_indices() {
        let trimmed = sentence.trim();
        if trimmed.is_empty() {
            continue;
        }
        let start = offset + (sentence.len() - sentence.trim_start().len());
        let end = start + trimmed.len();
        let length = trimmed.chars().count();
        last_sentence = Some((start, end, length));
        if length > PASSAGE_CHARS {
            ranges.extend(current.take());
            let mut tail = trimmed;
            let mut position = start;
            while let Some((index, _)) = tail.char_indices().nth(PASSAGE_CHARS) {
                ranges.push((position, position + index));
                let (next, _) = tail
                    .char_indices()
                    .nth(PASSAGE_CHARS - LONG_SENTENCE_OVERLAP)
                    .expect("重叠应小于窗口");
                tail = &tail[next..];
                position += next;
            }
            ranges.push((position, end));
            continue;
        }
        current = match current.take() {
            Some((left, right)) if text[left..end].chars().count() > PASSAGE_CHARS => {
                ranges.push((left, right));
                Some((start, end))
            }
            Some((left, _)) => Some((left, end)),
            None => Some((start, end)),
        };
    }
    ranges.extend(current);
    if let Some((start, end, _)) = last_sentence.filter(|(start, _, length)| {
        ranges.len() > 1
            && ranges.last().is_some_and(|(last, _)| start > last)
            && (8..=PASSAGE_CHARS).contains(length)
    }) {
        ranges.push((start, end));
    }
    ranges
        .into_iter()
        .map(|(start, end)| (start, &text[start..end]))
        .collect()
}

/// 1-bit 符号量化：将 512 维浮点向量压缩为 64 字节位图（`x > 0.0` 置 1）。
pub fn quantize_binary(vec: &[f32]) -> [u8; BINARY_BYTES] {
    let mut bits = [0_u8; BINARY_BYTES];
    for (idx, &val) in vec.iter().take(DIMENSION).enumerate() {
        if val > 0.0 {
            bits[idx / 8] |= 1_u8 << (idx % 8);
        }
    }
    bits
}

/// 仿射 INT8 量化：将 512 维浮点向量线性映射到 `[-127, 127]`，返回 `(量化数组, scale, offset)`。
///
/// 反量化公式为 `x_hat = (q as f32) * scale + offset`。
pub fn quantize_int8(vec: &[f32]) -> ([i8; DIMENSION], f32, f32) {
    let mut min_val = f32::INFINITY;
    let mut max_val = f32::NEG_INFINITY;
    for &v in vec.iter().take(DIMENSION) {
        if v.is_finite() {
            min_val = min_val.min(v);
            max_val = max_val.max(v);
        }
    }

    let mut quantized = [0_i8; DIMENSION];
    if !min_val.is_finite() || !max_val.is_finite() {
        return (quantized, 1.0, 0.0);
    }

    let range = max_val - min_val;
    if range <= 1e-12 {
        return (quantized, 1.0, min_val);
    }

    let scale = range / 254.0;
    let offset = (min_val + max_val) * 0.5;
    let inv_scale = 1.0 / scale;
    for (slot, &v) in quantized.iter_mut().zip(vec.iter().take(DIMENSION)) {
        let q = ((v - offset) * inv_scale).round().clamp(-127.0, 127.0);
        *slot = q as i8;
    }
    (quantized, scale, offset)
}

/// 将 `[i8; 512]` 转为可写入 SQLite BLOB 的 `[u8; 512]` 视图。
pub(crate) fn int8_to_blob(values: &[i8; DIMENSION]) -> [u8; DIMENSION] {
    let mut out = [0_u8; DIMENSION];
    for (dst, &src) in out.iter_mut().zip(values.iter()) {
        *dst = src as u8;
    }
    out
}

/// 预计算查询向量的 Binary 编码与元素和，加速两阶段检索。
pub(crate) struct QueryEmbedding {
    pub binary: [u8; BINARY_BYTES],
    pub vector: Vec<f32>,
    pub sum: f32,
}

impl QueryEmbedding {
    pub(crate) fn from_window(window: &Window) -> Self {
        let sum = window.vector.iter().copied().sum();
        Self {
            binary: quantize_binary(&window.vector),
            vector: window.vector.clone(),
            sum,
        }
    }
}

/// 利用 8 次 `u64::count_ones` 硬件 POPCNT 计算 64 字节二进制向量的最小汉明距离。
pub(crate) fn min_binary_hamming(blob: &[u8], queries: &[QueryEmbedding]) -> Result<u32> {
    ensure!(blob.len() == BINARY_BYTES, "正文库二值量化向量长度无效");
    let mut doc_words = [0_u64; 8];
    for (slot, chunk) in doc_words.iter_mut().zip(blob.as_chunks::<8>().0) {
        *slot = u64::from_le_bytes(*chunk);
    }

    let mut best = u32::MAX;
    for q in queries {
        let mut dist = 0_u32;
        for (dw, q_chunk) in doc_words.iter().zip(q.binary.as_chunks::<8>().0) {
            let qw = u64::from_le_bytes(*q_chunk);
            dist += (dw ^ qw).count_ones();
        }
        best = best.min(dist);
    }
    Ok(best)
}

/// 对 INT8 仿射量化向量计算与查询向量的最大近似余弦点积。
pub(crate) fn dot_int8(
    int8_blob: &[u8],
    scale: f32,
    offset: f32,
    queries: &[QueryEmbedding],
) -> Result<f64> {
    ensure!(int8_blob.len() == DIMENSION, "正文库 INT8 量化向量长度无效");
    ensure!(
        scale.is_finite() && offset.is_finite(),
        "正文库量化参数无效"
    );

    let mut best = f32::NEG_INFINITY;
    for q in queries {
        let mut raw_dot = 0.0_f32;
        for (&byte, &qv) in int8_blob.iter().zip(&q.vector) {
            raw_dot += f32::from(byte as i8) * qv;
        }
        let score = scale * raw_dot + offset * q.sum;
        ensure!(score.is_finite(), "正文库 INT8 向量计算出现非法值");
        best = best.max(score);
    }
    Ok(f64::from(best))
}

#[derive(Deserialize)]
struct Hello {
    protocol: u32,
    model: String,
    dimension: usize,
    fingerprint: String,
}

#[derive(Deserialize)]
pub(crate) struct Window {
    pub(crate) start: usize,
    pub(crate) end: usize,
    pub(crate) vector: Vec<f32>,
}

impl Window {
    /// 生成两级量化落盘负载：`(binary_q, int8_q, scale, offset)`。
    pub(crate) fn quantize(&self) -> ([u8; BINARY_BYTES], [u8; DIMENSION], f32, f32) {
        let binary = quantize_binary(&self.vector);
        let (q_i8, scale, offset) = quantize_int8(&self.vector);
        (binary, int8_to_blob(&q_i8), scale, offset)
    }
}

#[derive(Deserialize)]
struct Reply {
    id: u64,
    ok: bool,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    windows: Vec<Window>,
}

pub(crate) fn adjacent_to(executable: &Path) -> PathBuf {
    executable.with_file_name(format!("xs-model-worker{}", std::env::consts::EXE_SUFFIX))
}

pub(crate) struct ModelClient {
    process: Transport,
    fingerprint: String,
    next: u64,
}

impl ModelClient {
    pub(crate) fn start(
        executable: &Path,
        options: &WorkerOptions,
        cancel: &AtomicBool,
    ) -> Result<Self> {
        ensure!(!cancel.load(Ordering::Acquire), "语义任务已取消");
        xs_platform::validate_local_path(executable, false)
            .context("内置语义程序缺失，请修复安装")?;
        let mut command = Command::new(executable);
        command.arg("serve");
        let memory = options.memory_mib.max(DEFAULT_MODEL_MEMORY_MIB);
        let process = Transport::start(
            command,
            memory,
            options.timeout_ms,
            Framing::Line,
            MAX_RESPONSE,
        )?;
        let hello: Hello = serde_json::from_slice(&process.receive(cancel)?)?;
        ensure!(
            hello.protocol == 1
                && hello.model == "bge-small-zh-v1.5"
                && hello.dimension == DIMENSION
                && hello
                    .fingerprint
                    .split_once(':')
                    .is_some_and(|(model, tokenizer)| {
                        [model, tokenizer].iter().all(|sha| {
                            sha.len() == 64 && sha.bytes().all(|byte| byte.is_ascii_hexdigit())
                        })
                    }),
            "内置语义程序能力不匹配，请修复安装"
        );
        Ok(Self {
            process,
            fingerprint: format!("sentence-v2q:{}", hello.fingerprint),
            next: 0,
        })
    }

    pub(crate) fn fingerprint(&self) -> &str {
        &self.fingerprint
    }

    pub(crate) fn embed(&mut self, text: &str, cancel: &AtomicBool) -> Result<Vec<Window>> {
        ensure!(!cancel.load(Ordering::Acquire), "语义任务已取消");
        self.next = self.next.checked_add(1).context("语义请求编号耗尽")?;
        let mut frame = serde_json::to_vec(&json!({"id": self.next, "text": text}))?;
        frame.push(b'\n');
        ensure!(frame.len() <= MAX_REQUEST, "语义请求过大");
        let reply: Reply =
            serde_json::from_slice(&self.process.request(frame, Vec::new(), cancel)?)?;
        ensure!(reply.id == self.next, "语义进程返回了错位响应");
        if !reply.ok {
            bail!("{}", reply.error.unwrap_or_else(|| "语义推理失败".into()));
        }
        for window in &reply.windows {
            ensure!(
                window.start < window.end
                    && text.is_char_boundary(window.start)
                    && text.is_char_boundary(window.end)
                    && window.vector.len() == DIMENSION
                    && window
                        .vector
                        .iter()
                        .all(|value| value.is_finite() && value.abs() <= 1.01),
                "语义进程返回了无效的分窗向量"
            );
        }
        Ok(reply.windows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passages_keep_long_utf8_tail_at_its_original_offset() {
        let terminal = "超导量子计算设备利用低温控制芯片。";
        let text = format!("{}{terminal}", "普通会议纪要按月整理并归档。".repeat(90));
        let segments = passages(&text);
        assert!(segments.len() > 2);
        assert!(segments.iter().all(|(start, part)| {
            part.chars().count() <= PASSAGE_CHARS && &text[*start..*start + part.len()] == *part
        }));
        let (offset, last) = segments.last().unwrap();
        assert_eq!(*last, terminal);
        assert_eq!(*offset + last.len(), text.len());
    }

    #[test]
    fn binary_and_int8_quantization_preserve_similarity_and_precision() {
        let make_unit = |phase: f32| -> Vec<f32> {
            let mut v: Vec<f32> = (0..DIMENSION)
                .map(|i| ((i as f32) * 0.13 + phase).sin())
                .collect();
            let norm: f32 = v.iter().map(|x| x * x).sum::<f32>().sqrt();
            for x in &mut v {
                *x /= norm;
            }
            v
        };

        let a = make_unit(0.1);
        let b = make_unit(0.15); // 非常相近
        let c = make_unit(2.8); // 相反方向

        let qa = Window {
            start: 0,
            end: 1,
            vector: a.clone(),
        };
        let qb = Window {
            start: 0,
            end: 1,
            vector: b.clone(),
        };
        let qc = Window {
            start: 0,
            end: 1,
            vector: c.clone(),
        };
        let query = [QueryEmbedding::from_window(&qa)];

        let (bin_b, i8_b, s_b, o_b) = qb.quantize();
        let (bin_c, i8_c, s_c, o_c) = qc.quantize();

        let ham_b = min_binary_hamming(&bin_b, &query).unwrap();
        let ham_c = min_binary_hamming(&bin_c, &query).unwrap();
        assert!(ham_b < 40, "相近向量二值汉明距离应很小: {ham_b}");
        assert!(ham_c > 300, "反向向量二值汉明距离应很大: {ham_c}");

        let exact_ab: f32 = a.iter().zip(&b).map(|(x, y)| x * y).sum();
        let approx_ab = dot_int8(&i8_b, s_b, o_b, &query).unwrap() as f32;
        assert!(
            (exact_ab - approx_ab).abs() < 0.005,
            "INT8 点积误差过大: exact={exact_ab}, approx={approx_ab}"
        );
        let approx_ac = dot_int8(&i8_c, s_c, o_c, &query).unwrap();
        assert!(f64::from(approx_ab) > approx_ac + 1.0);
    }
}
