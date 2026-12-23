use anyhow::{ensure, Context, Result};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    io::{BufRead, Read, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
};
use xs_core::{operations, persistence::Store, Index, SearchOptions, SearchResponse};

const MAX_INPUT: usize = 64 * 1024;
const MAX_OUTPUT: usize = 16 * 1024 * 1024;

#[derive(Deserialize)]
struct Request {
    id: u64,
    #[serde(flatten)]
    operation: Operation,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Operation {
    Hello {
        protocol: u32,
    },
    Search {
        query: String,
        #[serde(default)]
        options: SearchOptions,
        #[serde(default)]
        preview: bool,
    },
    Cancel {
        target: u64,
    },
}

struct Job {
    id: u64,
    cancel: Arc<AtomicBool>,
    handle: JoinHandle<Result<()>>,
}

struct Resident {
    dir: PathBuf,
    store: Store,
    loaded: Option<Index>,
}

#[derive(Debug)]
struct GenerationChanged;

impl std::fmt::Display for GenerationChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("索引已更新，请重试查询")
    }
}
impl std::error::Error for GenerationChanged {}

impl Resident {
    fn search(
        &mut self,
        request_id: u64,
        query: &str,
        options: &SearchOptions,
        preview: bool,
        cancel: &AtomicBool,
        mut emit: impl FnMut(&str, SearchResponse) -> Result<()>,
    ) -> Result<()> {
        // 并发提交后从新代次重新搜索，复用原始截止时间，避免要求用户重新输入。
        let started = std::time::Instant::now();
        let mut next = options.clone();
        for attempt in 0..=3 {
            let result = self.search_once(
                request_id,
                query,
                &next,
                preview && attempt == 0,
                cancel,
                &mut emit,
            );
            if !result
                .as_ref()
                .is_err_and(|err| err.is::<GenerationChanged>())
                || cancel.load(Ordering::Relaxed)
                || attempt == 3
            {
                return result;
            }
            next.time_budget_ms = options
                .time_budget_ms
                .saturating_sub(started.elapsed().as_millis() as u64);
            if next.time_budget_ms == 0 {
                return result;
            }
        }
        Err(GenerationChanged.into())
    }

    fn search_once(
        &mut self,
        request_id: u64,
        query: &str,
        options: &SearchOptions,
        preview: bool,
        cancel: &AtomicBool,
        mut emit: impl FnMut(&str, SearchResponse) -> Result<()>,
    ) -> Result<()> {
        let trace_started_ms = crate::trace::enabled().then(xs_platform::monotonic_ms);
        let generation = self
            .store
            .current_generation()?
            .context("还没有文件名索引")?;
        let reloaded = self
            .loaded
            .as_ref()
            .is_none_or(|index| index.generation() != generation);
        if reloaded {
            self.loaded = Some(self.store.load()?);
        }
        let index = self.loaded.as_ref().context("文件名索引未加载")?;
        let current = || -> Result<_> {
            ensure!(!cancel.load(Ordering::Relaxed), "查询已取消");
            let settings = operations::load_settings(&self.dir)?;
            operations::validate_index_scope(index, &settings)?;
            if self.store.current_generation()? != Some(index.generation()) {
                return Err(GenerationChanged.into());
            }
            Ok(settings)
        };
        let settings = current()?;
        if preview && options.offset == 0 {
            let preview_options = SearchOptions {
                time_budget_ms: 8,
                ..options.clone()
            };
            let first = operations::search_verified_page(
                &self.dir,
                &settings,
                &preview_options,
                Some(cancel),
                |options| index.search_preview(query, options, Some(cancel)),
            )?;
            current()?;
            // 零命中仍需执行普通查询的分隔符和数字顺序容错。
            if first.complete && first.total > 0 {
                let total = first.total;
                let gen = index.generation();
                emit("final", first)?;
                if let Some(started_ms) = trace_started_ms {
                    let now_ms = xs_platform::monotonic_ms();
                    crate::trace::record(
                        request_id,
                        "query_visible",
                        "name",
                        total,
                        now_ms,
                        Some(now_ms.saturating_sub(started_ms)),
                        Some(gen),
                    );
                }
                return Ok(());
            }
            if !first.complete {
                emit("preview", first)?;
            }
        }
        let response = operations::search_verified_page(
            &self.dir,
            &settings,
            options,
            Some(cancel),
            |options| index.search(query, options, Some(cancel)),
        )?;
        current()?;
        let total = response.total;
        let gen = index.generation();
        emit("final", response)?;
        if let Some(started_ms) = trace_started_ms.filter(|_| reloaded || total > 0) {
            let now_ms = xs_platform::monotonic_ms();
            crate::trace::record(
                request_id,
                "query_visible",
                "name",
                total,
                now_ms,
                Some(now_ms.saturating_sub(started_ms)),
                Some(gen),
            );
        }
        Ok(())
    }
}

fn send(output: &Mutex<impl Write>, value: &Value) -> Result<()> {
    let bytes = serde_json::to_vec(value)?;
    ensure!(bytes.len() <= MAX_OUTPUT, "服务响应超出长度限制");
    let mut output = output
        .lock()
        .map_err(|_| anyhow::anyhow!("服务输出锁已失效"))?;
    output.write_all(&bytes)?;
    output.write_all(b"\n")?;
    output.flush()?;
    Ok(())
}

pub(crate) fn serve(
    dir: &Path,
    mut input: impl BufRead,
    output: impl Write + Send + 'static,
) -> Result<()> {
    let output = Arc::new(Mutex::new(output));
    let resident = Arc::new(Mutex::new(Resident {
        dir: dir.to_owned(),
        store: Store::open(dir.join("index"))?,
        loaded: None,
    }));
    let mut negotiated = false;
    let mut job: Option<Job> = None;
    let mut line = Vec::new();
    let result = (|| -> Result<()> {
        loop {
            line.clear();
            if Read::take(&mut input, MAX_INPUT as u64 + 1).read_until(b'\n', &mut line)? == 0 {
                return Ok(());
            }
            ensure!(line.len() <= MAX_INPUT, "服务请求超出长度限制");
            if job.as_ref().is_some_and(|job| job.handle.is_finished()) {
                finish(job.take())?;
            }
            let request: Request = match serde_json::from_slice(&line) {
                Ok(request) => request,
                Err(error) => {
                    send(
                        &output,
                        &json!({"id":null,"ok":false,"error":format!("服务请求无效：{error}")}),
                    )?;
                    continue;
                }
            };
            let id = request.id;
            match request.operation {
                Operation::Hello { protocol: 2 } => {
                    negotiated = true;
                    send(
                        &output,
                        &json!({"id":id,"ok":true,"protocol":2,"preview":true,"cancel":true,"auto_reload":true}),
                    )?;
                }
                Operation::Hello { .. } => send(
                    &output,
                    &json!({"id":id,"ok":false,"error":"不兼容的协议版本"}),
                )?,
                _ if !negotiated => {
                    send(&output, &json!({"id":id,"ok":false,"error":"请先协商协议"}))?
                }
                Operation::Cancel { target } => {
                    let cancelled =
                        job.as_ref()
                            .filter(|job| job.id == target)
                            .is_some_and(|job| {
                                job.cancel.store(true, Ordering::Relaxed);
                                true
                            });
                    send(&output, &json!({"id":id,"ok":true,"cancelled":cancelled}))?;
                }
                Operation::Search { .. } if job.is_some() => send(
                    &output,
                    &json!({"id":id,"ok":false,"error":"上一次查询尚未结束"}),
                )?,
                Operation::Search {
                    query,
                    options,
                    preview,
                } => {
                    let cancel = Arc::new(AtomicBool::new(false));
                    let task_cancel = cancel.clone();
                    let task_output = output.clone();
                    let task_resident = resident.clone();
                    let handle = thread::Builder::new().name("xunshu-search".into()).spawn(move || {
                        let mut resident = task_resident.lock().map_err(|_| anyhow::anyhow!("服务状态已失效"))?;
                        let result = resident.search(id, &query, &options, preview, &task_cancel, |phase, response| {
                            send(&task_output, &json!({"id":id,"ok":true,"phase":phase,"result":response}))
                        });
                        if let Err(error) = result {
                            send(&task_output, &json!({"id":id,"ok":false,"phase":"final","error":error.to_string()}))?;
                        }
                        Ok(())
                    })?;
                    job = Some(Job { id, cancel, handle });
                }
            }
        }
    })();
    if let Some(job) = &job {
        job.cancel.store(true, Ordering::Relaxed);
    }
    let joined = finish(job);
    result.and(joined)
}

fn finish(job: Option<Job>) -> Result<()> {
    if let Some(job) = job {
        job.handle
            .join()
            .map_err(|_| anyhow::anyhow!("搜索线程异常退出"))??;
    }
    Ok(())
}
