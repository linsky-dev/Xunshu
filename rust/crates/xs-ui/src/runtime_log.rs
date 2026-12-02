//! 记录可安全分享的桌面事件。日志文件只包含固定事件名与数字。

use std::{
    io::Read,
    path::{Path, PathBuf},
    sync::{mpsc, OnceLock},
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};

const LIMIT: u64 = 128 * 1024;
const CURRENT: &str = "desktop.jsonl";
const PREVIOUS: &str = "desktop.previous.jsonl";
static LOGGER: OnceLock<mpsc::SyncSender<Record>> = OnceLock::new();

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Event {
    Startup,
    WindowReady,
    StartupFailed,
    RendererExit,
    Panic,
    SearchFailed,
    SearchSlow,
    SearchTimeout,
    ScanFinished,
    ScanFailed,
    ResultActionFailed,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Record {
    timestamp: u64,
    pid: u32,
    event: Event,
    values: [u64; 3],
}

impl Record {
    fn new(event: Event, values: [u64; 3]) -> Self {
        Self {
            timestamp: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
            pid: std::process::id(),
            event,
            values,
        }
    }
}

pub(crate) fn init(profile: &Path) {
    let dir = profile.join("logs");
    let _ = append(&dir, &Record::new(Event::Startup, [0; 3]));
    let (tx, rx) = mpsc::sync_channel(32);
    let panic_dir = dir.clone();
    if std::thread::Builder::new()
        .name("xunshu-diagnostics".into())
        .spawn(move || {
            for record in rx {
                let _ = append(&dir, &record);
            }
        })
        .is_ok()
    {
        let _ = LOGGER.set(tx);
    }
    let previous_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = append(&panic_dir, &Record::new(Event::Panic, [0; 3]));
        previous_hook(info);
    }));
}

pub(crate) fn event(event: Event, values: [u64; 3]) {
    if let Some(logger) = LOGGER.get() {
        let _ = logger.try_send(Record::new(event, values));
    }
}

pub(crate) fn startup_failed(profile: &Path) {
    let _ = append(
        &profile.join("logs"),
        &Record::new(Event::StartupFailed, [0; 3]),
    );
}

fn read(path: PathBuf) -> anyhow::Result<Vec<u8>> {
    match xs_platform::open_local_read(&path) {
        Ok(file) => {
            let mut data = Vec::new();
            file.take(LIMIT + 1).read_to_end(&mut data)?;
            anyhow::ensure!(data.len() as u64 <= LIMIT, "诊断日志超过大小限制");
            Ok(data)
        }
        Err(xs_platform::PlatformError::Io { source, .. })
            if source.kind() == std::io::ErrorKind::NotFound =>
        {
            Ok(Vec::new())
        }
        Err(error) => Err(error.into()),
    }
}

fn append(dir: &Path, record: &Record) -> anyhow::Result<()> {
    xs_platform::create_local_dir_all(dir)?;
    let lock = xs_platform::open_or_create_local_lock(&dir.join("log.lock"))?;
    // 日志写入失败或被另一进程占用时，桌面功能可继续运行。
    fs2::FileExt::try_lock_exclusive(&lock)?;
    let current = dir.join(CURRENT);
    let mut data = read(current.clone())?;
    let mut line = serde_json::to_vec(record)?;
    line.push(b'\n');
    if data.len() as u64 + line.len() as u64 > LIMIT {
        xs_platform::atomic_write_local(&dir.join(PREVIOUS), &data, true)?;
        data.clear();
    }
    data.extend(line);
    xs_platform::atomic_write_local(&current, &data, true)?;
    Ok(())
}

pub(crate) fn recent(profile: &Path) -> Vec<Record> {
    let dir = profile.join("logs");
    let mut records = Vec::new();
    for name in [PREVIOUS, CURRENT] {
        if let Ok(data) = read(dir.join(name)) {
            records.extend(
                data.split(|byte| *byte == b'\n')
                    .filter_map(|line| serde_json::from_slice::<Record>(line).ok()),
            );
        }
    }
    let start = records.len().saturating_sub(200);
    records.drain(..start);
    records
}

pub(crate) fn export(profile: &Path, doctor: serde_json::Value) -> anyhow::Result<PathBuf> {
    let dir = profile.join("diagnostics");
    xs_platform::create_local_dir_all(&dir)?;
    let nonce = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let path = dir.join(format!("xunshu-feedback-{nonce}.json"));
    let data = serde_json::to_vec_pretty(&serde_json::json!({
        "schema": 1, "doctor": doctor, "events": recent(profile),
    }))?;
    xs_platform::atomic_write_local(&path, &data, false)?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotation_keeps_two_bounded_files_and_export_filters_malformed_records() {
        let profile = tempfile::tempdir().unwrap();
        let dir = profile.path().join("logs");
        xs_platform::create_local_dir_all(&dir).unwrap();
        let mut old = vec![b' '; LIMIT as usize];
        old[..6].copy_from_slice(b"SECRET");
        xs_platform::atomic_write_local(&dir.join(CURRENT), &old, false).unwrap();
        append(&dir, &Record::new(Event::SearchTimeout, [0; 3])).unwrap();
        assert_eq!(std::fs::metadata(dir.join(PREVIOUS)).unwrap().len(), LIMIT);
        assert!(std::fs::metadata(dir.join(CURRENT)).unwrap().len() < LIMIT);
        let path = export(profile.path(), serde_json::json!({"schema":1})).unwrap();
        let data = std::fs::read_to_string(path).unwrap();
        assert!(data.contains("search_timeout"));
        assert!(!data.contains("SECRET"));
    }
}
