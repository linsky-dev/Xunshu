//! Stage 0 端到端单调时钟匿名耗时埋点。
//!
//! 仅当环境变量 `XS_TRACE_FILE` 显式配置时以 JSONL 追加写入，未配置时零 I/O 零分配。
//! 所有事件严格只含脱敏数值与固定枚举标签，绝不记录任何文件路径、文件名、查询词或正文内容。

use serde_json::json;
use std::{
    fs::{File, OpenOptions},
    io::Write,
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex, OnceLock,
    },
};

struct TraceSink {
    path: PathBuf,
    file: Mutex<Option<File>>,
    next_id: AtomicU64,
}

static SINK: OnceLock<Option<TraceSink>> = OnceLock::new();

fn sink() -> Option<&'static TraceSink> {
    SINK.get_or_init(|| {
        let raw = std::env::var_os("XS_TRACE_FILE")?;
        if raw.is_empty() {
            return None;
        }
        Some(TraceSink {
            path: PathBuf::from(raw),
            file: Mutex::new(None),
            next_id: AtomicU64::new(1),
        })
    })
    .as_ref()
}

/// 返回当前进程是否启用了单调时钟埋点。未设置 `XS_TRACE_FILE` 时零开销返回 `false`。
pub(crate) fn enabled() -> bool {
    sink().is_some()
}

/// 分配单调递增的匿名事件追踪 ID；未启用时直接返回 `0`（零原子开销）。
pub(crate) fn next_event_id() -> u64 {
    let Some(s) = sink() else {
        return 0;
    };
    s.next_id.fetch_add(1, Ordering::Relaxed)
}

/// 记录一条匿名单调耗时事件。未启用 `XS_TRACE_FILE` 时立即返回，零 I/O 零堆分配。
pub(crate) fn record(
    event_id: u64,
    stage: &'static str,
    category: &'static str,
    batch_size: usize,
    mono_ms: u64,
    elapsed_ms: Option<u64>,
    generation: Option<u64>,
) {
    let Some(s) = sink() else {
        return;
    };
    let line = json!({
        "event_id": event_id,
        "stage": stage,
        "category": category,
        "batch_size": batch_size,
        "mono_ms": mono_ms,
        "elapsed_ms": elapsed_ms,
        "generation": generation,
    });
    let Ok(mut bytes) = serde_json::to_vec(&line) else {
        return;
    };
    bytes.push(b'\n');
    let mut guard = s.file.lock().unwrap_or_else(|p| p.into_inner());
    if guard.is_none() {
        if let Some(parent) = s.path.parent() {
            if !parent.as_os_str().is_empty() {
                let _ = std::fs::create_dir_all(parent);
            }
        }
        *guard = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&s.path)
            .ok();
    }
    if let Some(file) = guard.as_mut() {
        let _ = file.write_all(&bytes);
    }
}
