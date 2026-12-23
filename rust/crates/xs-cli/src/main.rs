use anyhow::{bail, ensure, Result};
use clap::{CommandFactory, Parser, Subcommand};
use serde_json::{json, Value};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{atomic::AtomicBool, Arc},
    time::Instant,
};
use xs_core::{operations, persistence::Store, FileRecord, Index, IndexBuilder, SearchOptions};
use xs_platform::{Scope, Settings, SetupState};

mod doctor;
mod efu;
mod mcp;
mod service_v2;
mod trace;
mod watch;

#[derive(Parser)]
#[command(
    name = "xunshu",
    version,
    about = "寻枢 · Rust 原生离线文件搜索（显式范围，无联网）"
)]
struct App {
    #[arg(long, global = true)]
    data_dir: Option<PathBuf>,
    /// 向下兼容旧版 SCM 注册的 `--service-pipe` 启动参数，平滑转入 `service serve`。
    #[arg(long = "service-pipe", global = true, hide = true)]
    service_pipe: bool,
    #[command(subcommand)]
    command: Option<Command>,
}

fn resolve_cli_command(app: App) -> std::result::Result<(Option<PathBuf>, Command), clap::Error> {
    let command = match (app.command, app.service_pipe) {
        (Some(cmd), false) => cmd,
        (None, true) => Command::Service {
            action: "serve".into(),
            exe: None,
        },
        (Some(Command::Service { action, exe }), true)
            if action.trim().eq_ignore_ascii_case("serve") =>
        {
            Command::Service { action, exe }
        }
        (Some(_), true) => {
            return Err(App::command().error(
                clap::error::ErrorKind::ArgumentConflict,
                "--service-pipe 仅可用于启动只读管道服务（xunshu service serve）",
            ));
        }
        (None, false) => {
            return Err(App::command().error(
                clap::error::ErrorKind::MissingSubcommand,
                "缺少子命令；运行 `xunshu --help` 查看可用命令",
            ));
        }
    };
    Ok((app.data_dir, command))
}

#[cfg(test)]
fn try_parse_cli<I, T>(itr: I) -> std::result::Result<(Option<PathBuf>, Command), clap::Error>
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString> + Clone,
{
    let app = App::try_parse_from(itr)?;
    resolve_cli_command(app)
}
#[derive(Subcommand)]
enum Command {
    /// 创建收录配置；不会扫描，已有配置需显式 --replace
    Init {
        #[arg(long = "root")]
        roots: Vec<PathBuf>,
        #[arg(long)]
        ext: Option<String>,
        #[arg(long)]
        directories_only: bool,
        #[arg(long)]
        defer: bool,
        #[arg(long)]
        replace: bool,
        #[cfg(windows)]
        #[arg(long, conflicts_with_all = ["ext", "directories_only", "defer"])]
        fast_volume: bool,
    },
    /// 显示本地卷能力；不会扫描卷
    Volumes,
    /// 显示设置与实际索引代次
    Status {
        /// 同时校验已安装的模型资源摘要，不加载推理库
        #[arg(long)]
        verify_assets: bool,
    },
    /// 只读检查本机配置和索引，默认输出脱敏诊断摘要
    Doctor {
        /// 以 JSON 输出脱敏结果
        #[arg(long)]
        json: bool,
        /// 将同一份脱敏 JSON 另存为新文件
        #[arg(long)]
        export: Option<PathBuf>,
    },
    /// 只扫描当前已保存范围，Ctrl-C 取消，失败保留原索引
    Scan,
    /// 优先校准已授权目录的直属文件，保留其他目录和未完成覆盖标记。
    #[cfg(windows)]
    RefreshPriority,
    /// 监听当前文件名范围，在变更、通知丢失或范围调整时校准索引
    Watch,
    /// 显式确认指定收录根目录（或存储介质）的新身份基线，解除同路径换盘拦截
    AcceptRootIdentity {
        /// 待确认的已授权收录根目录路径
        #[arg(long = "root")]
        root: PathBuf,
    },
    /// 从当前授权范围的历史完整代次恢复文件名索引
    Recover,
    /// 独立设置正文收录范围，保留文件名范围
    ContentConfigure {
        #[arg(
            long = "root",
            required_unless_present = "disable",
            conflicts_with = "disable"
        )]
        roots: Vec<PathBuf>,
        #[arg(long)]
        disable: bool,
        #[arg(long, conflicts_with = "disable")]
        ocr: bool,
        #[arg(long, conflicts_with = "disable")]
        semantic: bool,
    },
    /// 仅开启本地 OCR，沿用既有正文范围、排除项和语义设置
    ContentEnableOcr,
    /// 由独立工作进程抽取正文并提交索引，Ctrl-C 取消
    ContentRebuild {
        /// 容错模式：隔离损坏/加密/超限文件至死信表并继续发布其余正常文档
        #[arg(long)]
        resilient: bool,
        /// 电池供电时自动在文档间轻微退让以降低功耗与风扇噪声
        #[arg(long)]
        respect_battery: bool,
    },
    /// 搜索已经发布的正文索引
    ContentSearch {
        query: String,
        #[arg(long, default_value_t = 40)]
        limit: usize,
        #[arg(long, default_value_t = 0)]
        offset: usize,
        /// 纯语义向量检索模式
        #[arg(long)]
        semantic: bool,
        /// 词法与语义混合重排检索模式
        #[arg(long, conflicts_with = "semantic")]
        hybrid: bool,
        /// 一键屏蔽含涉密/内部敏感标识的文档
        #[arg(long)]
        exclude_sensitive: bool,
        /// 按扩展名过滤（支持逗号/分号分隔或多次传入，如 --ext pdf,ofd）
        #[arg(long = "ext")]
        ext: Vec<String>,
        /// 按目录前缀过滤（可多次传入，仅返回位于指定目录下的正文结果）
        #[arg(long = "path-prefix")]
        path_prefix: Vec<String>,
        /// 查询匹配作用域：document（同一文档满足全部条件，默认）或 segment（同一段落内满足）
        #[arg(long = "match-scope", default_value = "document")]
        match_scope: String,
        /// 可选文件属性过滤表达式（支持 size:/dm:/dc: 等 xs-query 语法，如 "size:>1MB dm:2025"）
        #[arg(long = "file-filter")]
        file_filter: Option<String>,
    },
    /// 输出正文索引覆盖与异常归因结构化状态汇总（14 项指标）
    ContentStatus,
    /// 单文件实时增量写入或更新正文索引
    ContentUpsert { file: PathBuf },
    /// 从正文索引中增量移除单个文档
    ContentRemove { file: PathBuf },
    /// 列出容错重建期间隔离跳过的坏文件死信清单
    ContentDeadLetters,
    /// 输出政务公文多维统计分面（发文机关、年度、密级、紧急程度）
    ContentGovFacets,
    /// 输出涉密/内部敏感文档红线自查清单
    ContentGovAudit,
    /// 基于 64 位 SimHash 聚合公文相似版本家族
    ContentSimilar {
        path: PathBuf,
        #[arg(long, default_value_t = 10)]
        max_distance: u32,
    },
    /// 对比两份已索引文档并输出段落级红绿 Diff
    ContentDiff { left: PathBuf, right: PathBuf },
    /// 安全覆写并擦除本地正文索引库文件
    ContentShred,
    /// 本地文件极速查重（支持按文件名 name / 字节大小 size / 内容哈希 sha256）
    Dupe {
        #[arg(default_value = "")]
        query: String,
        #[arg(long, default_value = "size")]
        by: String,
    },
    /// 登记离线物理载体（U盘/移动硬盘/光盘/归档介质）生成 EFU 2.0 离线快照
    CarrierRegister {
        root: PathBuf,
        #[arg(long)]
        label: String,
        #[arg(long, default_value = "usb")]
        kind: String,
        #[arg(long, default_value = "")]
        notes: String,
    },
    /// 列出已登记的全部离线物理载体
    CarrierList,
    /// 移除已登记的离线物理载体及其在主索引中的记录
    CarrierRemove { id: String },
    /// 管理 Windows 资源管理器目录右键菜单（register / unregister / status）
    ExplorerMenu { action: String },
    /// 管理只读提权常驻极速服务与命名管道（status / install / uninstall / ping / serve）
    Service {
        action: String,
        #[arg(long)]
        exe: Option<PathBuf>,
    },
    /// 生成《寻枢纯本地零联网合规自检报告》（只读探针，支持 Markdown 与导出）
    ComplianceReport {
        #[arg(long)]
        markdown: bool,
        #[arg(long)]
        export: Option<PathBuf>,
    },
    #[command(hide = true)]
    ContentSelfTest { query: String },
    /// 为桌面提供继承式正文查询进程
    ContentServe,
    /// 启动本地 MCP 标准输入输出服务
    Mcp,
    /// 查看需要逐次授权的 Agent 请求
    AgentInspect { request_id: String },
    /// 授权一条已核对的 Agent 请求，仅限当前会话一次
    AgentApprove { request_id: String },
    /// 搜索现有索引；查询语法错误显式返回
    Search {
        query: String,
        #[arg(long, default_value_t = 100)]
        limit: usize,
        #[arg(long, default_value_t = 0)]
        offset: usize,
        #[arg(long, default_value_t = 5000)]
        timeout_ms: u64,
    },
    /// EFU 目录作为不可打开的离线元数据导入，保留其他来源
    ImportEfu {
        file: PathBuf,
        #[arg(long, default_value = "catalog")]
        name: String,
    },
    /// 只读导入旧 schema4；替换上次 schema4 导入的全部来源，不改旧数据库
    ImportLegacy { file: PathBuf },
    /// 导出当前有效范围内全部元数据
    ExportEfu { file: PathBuf },
    /// 查看 EFU 行号及当前文件版本，供另存编辑时复核
    EfuInspect {
        file: PathBuf,
        #[arg(long)]
        row: usize,
    },
    /// 修改或删除一行并另存为新的 EFU 文件
    EfuEdit {
        input: PathBuf,
        output: PathBuf,
        #[arg(long)]
        row: usize,
        #[arg(long)]
        revision: String,
        #[arg(
            long = "set",
            required_unless_present = "delete",
            conflicts_with = "delete"
        )]
        fields: Vec<String>,
        #[arg(long)]
        delete: bool,
    },
    /// 比较两个离线清单中的新增、删除与属性差异
    EfuCompare {
        left: PathBuf,
        right: PathBuf,
        #[arg(long, default_value_t = 100)]
        limit: usize,
    },
    /// 比较两个已授权目录在当前完整文件名索引中的内容
    FolderCompare {
        left: PathBuf,
        right: PathBuf,
        #[arg(long, default_value_t = 100)]
        limit: usize,
    },
    /// 迁移旧设置到独立新文件，旧文件保持不变
    MigrateSettings { file: PathBuf },
    /// 将 M1 的设置和索引只读复制到当前全新数据目录
    MigrateM1 { source: PathBuf },
    /// 纯本地 JSON-lines 子进程服务，不开放 TCP/HTTP
    Serve,
    /// 可取消并自动重载的本地文件名搜索服务，协议版本 2
    ServeV2,
    /// 工作区合成基准，不访问文件名对应路径
    Benchmark {
        #[arg(long, default_value_t = 100000)]
        entries: usize,
        #[arg(long, default_value_t = 20)]
        iterations: usize,
        #[arg(long)]
        output: Option<PathBuf>,
    },
    #[command(hide = true)]
    BenchmarkRead {
        snapshot: PathBuf,
        #[arg(long, default_value_t = 20)]
        iterations: usize,
    },
}
fn absolute(path: PathBuf) -> Result<PathBuf> {
    Ok(std::path::absolute(path)?)
}
fn print_json(value: &Value) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}
fn main() {
    if let Err(error) = run() {
        eprintln!("{}", json!({"ok":false,"error":format!("{error:#}")}));
        std::process::exit(1)
    }
}
fn run() -> Result<()> {
    xs_runtime::enforce_offline()?;
    let (data_dir, command) = resolve_cli_command(App::parse()).unwrap_or_else(|err| err.exit());
    let dir = absolute(match data_dir {
        Some(p) => p,
        None => operations::default_data_dir()?,
    })?;
    let value = match command {
        Command::Init {
            roots,
            ext,
            directories_only,
            defer,
            replace,
            #[cfg(windows)]
            fast_volume,
        } => {
            ensure!(
                !(ext.is_some() && directories_only),
                "--ext 与 --directories-only 不能同时使用"
            );
            let path = operations::settings_path(&dir);
            ensure!(
                replace || !path.exists(),
                "设置已存在，修改时需 --replace；旧索引会在重新扫描前停用"
            );
            let extensions = if directories_only {
                Some(Vec::new())
            } else {
                ext.map(|s| {
                    s.split([',', ';'])
                        .map(str::trim)
                        .map(str::to_owned)
                        .collect()
                })
            };
            let mut settings = Settings::default();
            for root in roots {
                let mut scope = Scope::new(absolute(root)?.to_string_lossy().into_owned());
                scope.extensions = extensions.clone();
                settings.roots.push(scope);
            }
            #[cfg(windows)]
            if fast_volume {
                ensure!(
                    settings.roots.len() == 1
                        && Path::new(&settings.roots[0].path).parent().is_none(),
                    "极速模式需要显式选择一个本地卷根目录"
                );
                ensure!(
                    !xs_platform::local_path_within(&dir, Path::new(&settings.roots[0].path))?,
                    "极速模式的数据目录必须位于所选卷之外"
                );
                settings.mode = xs_platform::SpeedMode::OnDemandElevated;
            }
            if defer {
                settings.defer_setup()
            } else {
                ensure!(
                    !settings.roots.is_empty(),
                    "请通过 --root 明确添加目录，或 --defer 稍后设置"
                );
                settings.setup_state = SetupState::Completed;
                bind_initial_name_roots(&mut settings)?;
            }
            let commit = operations::save_settings(&dir, &settings)?;
            json!({"ok":true,"settings":settings,"commit":commit,"message":"范围已保存；运行 scan 后生效。正文、OCR、语义默认关闭。"})
        }
        Command::Volumes => serde_json::to_value(xs_platform::volumes()?)?,
        Command::Doctor { json, export } => {
            let report = doctor::report(&dir);
            if let Some(path) = export {
                doctor::export(&absolute(path)?, &report)?;
            }
            if json {
                return print_json(&report);
            }
            doctor::print_summary(&report);
            return Ok(());
        }
        Command::Status { verify_assets } => {
            let settings = operations::load_settings(&dir)?;
            let store = Store::open(dir.join("index"))?;
            let index = if store.has_snapshot()? {
                match store.load() {
                    Ok(index) => {
                        json!({"entries":index.len(),"generation":index.generation(),"mapped":index.is_mapped(),"snapshot_bytes":index.storage_bytes(),"coverage_complete":index.coverage_complete(),"scope_matches":operations::validate_index_scope(&index,&settings).is_ok()})
                    }
                    Err(e) => json!({"error":format!("{e:#}")}),
                }
            } else {
                Value::Null
            };
            let model = if verify_assets {
                match xs_inference::Assets::installed() {
                    Ok(_) => json!({"state":"verified"}),
                    Err(error) => json!({"state":"repair_required","message":error.to_string()}),
                }
            } else {
                json!({"state":"checked_on_use"})
            };
            let offline_policy = offline_policy_json();
            let fast_service_state = xs_platform::service_status();
            let power_status = xs_platform::query_power_status();
            json!({
                "version": env!("CARGO_PKG_VERSION"),
                "runtime": "Rust",
                "data_dir": dir,
                "settings": settings,
                "index": index,
                "network": false,
                "offline_policy": offline_policy,
                "fast_service_state": fast_service_state,
                "power_status": power_status,
                "model_resources": model,
                "capabilities": {
                    "filename_search": true,
                    "stdio_ipc": true,
                    "stdio_ipc_v2": true,
                    "mmap_snapshot": true,
                    "native_ui": true,
                    "directory_watch": true,
                    "content_search": true,
                    "mcp_content": true,
                    "mft_usn": cfg!(windows),
                    "fast_service": fast_service_state == xs_platform::ServiceState::Running,
                    "ocr": true,
                    "semantic": true,
                    "hybrid": true,
                    "legacy_query_full_parity": false
                }
            })
        }
        Command::Scan => {
            // 兼容从未启动过托盘监听的旧配置。在扫描之前绑定，不能事后猜测原始卷身份。
            let mut settings = operations::load_settings(&dir)?;
            if bind_initial_name_roots(&mut settings)? {
                operations::save_settings(&dir, &settings)?;
            }
            let cancel = Arc::new(AtomicBool::new(false));
            let c = cancel.clone();
            ctrlc::set_handler(move || c.store(true, std::sync::atomic::Ordering::Relaxed))?;
            let mut last = Instant::now();
            let outcome = operations::rebuild(&dir, &cancel, |p| {
                if last.elapsed().as_millis() > 500 {
                    eprintln!(
                        "已查看 {} 项，收录 {} 项，错误 {} 项",
                        p.visited, p.indexed, p.errors
                    );
                    last = Instant::now();
                }
            })?;
            let value = serde_json::to_value(&outcome)?;
            if !outcome.published {
                print_json(&value)?;
                bail!("扫描未完整完成，已有索引保持不变")
            }
            value
        }
        #[cfg(windows)]
        Command::RefreshPriority => {
            let settings = operations::load_settings(&dir)?;
            let stop = AtomicBool::new(false);
            let (changed, paths) =
                operations::refresh_priority(&dir, &settings.scope_token()?, &stop)?;
            let docs: Vec<_> = paths
                .iter()
                .filter(|p| {
                    settings.content_enabled
                        && settings.allows_content(p, false).unwrap_or(false)
                        && xs_content::supports_extension(
                            p.extension().and_then(|e| e.to_str()).unwrap_or(""),
                            settings.ocr_enabled,
                        )
                })
                .cloned()
                .collect();
            let options = xs_content::BuildOptions {
                strict_fail_fast: false,
                respect_battery: true,
                ..Default::default()
            };
            let worker = content_worker_executable()?;
            let mut failed = 0;
            let mut reused = 0;
            for batch in docs.chunks(32) {
                let report = xs_content::upsert_files(&dir, &worker, batch, &options, &stop)?;
                failed += report.failed;
                reused += report.reused_documents;
            }
            json!({"examined":paths.len(),"changed":changed,"body_candidates":docs.len(),"failed":failed,"reused":reused})
        }
        Command::Watch => {
            let cancel = Arc::new(AtomicBool::new(false));
            if std::env::var_os("XS_WATCH_PARENT_PIPE").as_deref()
                == Some(std::ffi::OsStr::new("1"))
            {
                let shutdown = Arc::clone(&cancel);
                std::thread::spawn(move || {
                    use std::io::Read;
                    let _ = std::io::stdin().read(&mut [0u8; 1]);
                    shutdown.store(true, std::sync::atomic::Ordering::Release);
                });
            }
            let signal = cancel.clone();
            ctrlc::set_handler(move || signal.store(true, std::sync::atomic::Ordering::Relaxed))?;
            watch::run(&dir, &cancel, |event| println!("{event}"))?;
            return Ok(());
        }
        Command::AcceptRootIdentity { root } => accept_root_identity(&dir, &root)?,
        Command::Recover => {
            let settings = operations::load_settings(&dir)?;
            let store = Store::open(dir.join("index"))?;
            let publication = store.recover(&settings.scope_token()?)?;
            json!({"ok":true,"generation":store.current_generation()?,"durable":publication.durable,"warning":publication.warning})
        }
        Command::ContentConfigure {
            roots,
            disable,
            ocr,
            semantic,
        } => {
            let mut settings = operations::load_settings(&dir)?;
            if disable {
                settings.set_content_mode(xs_platform::ContentScopeMode::Disabled);
            } else {
                let configured_roots = roots
                    .into_iter()
                    .map(|path| {
                        let path = absolute(path)?;
                        xs_platform::validate_local_path(&path, false)?;
                        ensure!(path.is_dir(), "正文范围必须是本地目录");
                        Ok(Scope::new(
                            path.to_str()
                                .ok_or_else(|| anyhow::anyhow!("目录编码不受支持"))?,
                        ))
                    })
                    .collect::<Result<Vec<_>>>()?;
                settings.set_content_mode(xs_platform::ContentScopeMode::Independent);
                settings.content_roots = configured_roots;
            }
            settings.ocr_enabled = ocr;
            settings.semantic_enabled = semantic;
            let commit = operations::save_settings(&dir, &settings)?;
            json!({
                "ok": true,
                "content_enabled": settings.content_enabled,
                "content_mode": settings.effective_content_mode(),
                "commit": commit
            })
        }
        Command::ContentEnableOcr => {
            let mut settings = operations::load_settings(&dir)?;
            ensure!(
                settings.content_enabled && !settings.content_roots.is_empty(),
                "请先指定正文收录范围"
            );
            // 仅切换 OCR 开关，完整保留原正文范围、排除项与语义设置；同步透出模型健康提示但不阻断开启。
            let (model_health, model_degraded_reason) =
                xs_content::probe_model_health(true, settings.semantic_enabled);
            let changed = !settings.ocr_enabled;
            if changed {
                settings.ocr_enabled = true;
                let commit = operations::save_settings(&dir, &settings)?;
                ensure!(
                    operations::load_settings(&dir)? == settings,
                    "设置已经改变，请检查当前配置"
                );
                json!({
                    "ok": true,
                    "changed": true,
                    "commit": commit,
                    "model_health": model_health,
                    "model_degraded_reason": model_degraded_reason
                })
            } else {
                json!({
                    "ok": true,
                    "changed": false,
                    "model_health": model_health,
                    "model_degraded_reason": model_degraded_reason
                })
            }
        }
        Command::ContentRebuild {
            resilient,
            respect_battery,
        } => {
            let cancel = Arc::new(AtomicBool::new(false));
            let signal = cancel.clone();
            ctrlc::set_handler(move || signal.store(true, std::sync::atomic::Ordering::Relaxed))?;
            let worker = content_worker_executable()?;
            let options = xs_content::BuildOptions {
                strict_fail_fast: !resilient,
                respect_battery,
                ..Default::default()
            };
            let report = if resilient {
                xs_content::rebuild_resilient(&dir, &worker, &options, &cancel)?
            } else {
                xs_content::rebuild_with_options(&dir, &worker, &options, &cancel)?
            };
            serde_json::to_value(report)?
        }
        Command::ContentSearch {
            query,
            limit,
            offset,
            semantic,
            hybrid,
            exclude_sensitive,
            ext,
            path_prefix,
            match_scope,
            file_filter,
        } => {
            let mut reader = xs_content::ContentReader::new(&dir);
            let path_prefixes = if path_prefix.is_empty() {
                None
            } else {
                Some(
                    path_prefix
                        .into_iter()
                        .map(|p| Ok(absolute(PathBuf::from(p))?.to_string_lossy().into_owned()))
                        .collect::<Result<Vec<_>>>()?,
                )
            };
            let file_filter = file_filter
                .map(|raw| raw.trim().to_owned())
                .filter(|raw| !raw.is_empty());
            let options = xs_content::SearchOptions {
                container_scope: xs_content::ContainerScope::All,
                limit,
                offset,
                exclude_sensitive,
                ext_filter: parse_ext_filter(&ext),
                path_prefixes,
                match_scope: parse_match_scope(&match_scope)?,
                file_filter,
            };
            let mode = if hybrid {
                xs_content::SearchMode::Hybrid
            } else if semantic {
                xs_content::SearchMode::Semantic
            } else {
                xs_content::SearchMode::Lexical
            };
            let cancel = AtomicBool::new(false);
            let response = reader.search_mode(&query, mode, &options, &cancel)?;
            xs_content::validate_response(&dir, &response)?;
            serde_json::to_value(response)?
        }
        Command::ContentStatus => serde_json::to_value(xs_content::content_status_summary(&dir)?)?,
        Command::ContentUpsert { file } => {
            let cancel = Arc::new(AtomicBool::new(false));
            let signal = cancel.clone();
            ctrlc::set_handler(move || signal.store(true, std::sync::atomic::Ordering::Relaxed))?;
            let worker = content_worker_executable()?;
            let path = absolute(file)?;
            let options = xs_content::BuildOptions {
                strict_fail_fast: false,
                ..Default::default()
            };
            let report = xs_content::upsert_file(&dir, &worker, &path, &options, &cancel)?;
            serde_json::to_value(report)?
        }
        Command::ContentRemove { file } => {
            let path = absolute(file)?;
            let removed = xs_content::remove_file(&dir, &path)?;
            json!({"ok": true, "path": path, "removed": removed})
        }
        Command::ContentDeadLetters => {
            let dead_letters = xs_content::list_dead_letters(&dir)?;
            json!({"count": dead_letters.len(), "dead_letters": dead_letters})
        }
        Command::ContentGovFacets => serde_json::to_value(xs_content::list_gov_facets(&dir)?)?,
        Command::ContentGovAudit => {
            let documents = xs_content::list_sensitive_documents(&dir)?;
            json!({"count": documents.len(), "documents": documents})
        }
        Command::ContentSimilar { path, max_distance } => {
            let abs = absolute(path)?;
            let path_str = abs
                .to_str()
                .ok_or_else(|| anyhow::anyhow!("文档路径包含无效 UTF-8 字符"))?;
            let similar = xs_content::find_similar_versions(&dir, path_str, max_distance)?;
            json!({
                "path": path_str,
                "max_distance": max_distance,
                "count": similar.len(),
                "similar": similar
            })
        }
        Command::ContentDiff { left, right } => {
            let left_abs = absolute(left)?;
            let right_abs = absolute(right)?;
            let left_str = left_abs
                .to_str()
                .ok_or_else(|| anyhow::anyhow!("左侧文档路径包含无效 UTF-8 字符"))?;
            let right_str = right_abs
                .to_str()
                .ok_or_else(|| anyhow::anyhow!("右侧文档路径包含无效 UTF-8 字符"))?;
            let ops = xs_content::diff_indexed_documents(&dir, left_str, right_str)?;
            json!({
                "left": left_str,
                "right": right_str,
                "count": ops.len(),
                "ops": ops
            })
        }
        Command::ContentShred => {
            xs_content::shred_index(&dir)?;
            json!({"ok": true, "shredded": true})
        }
        Command::Dupe { query, by } => {
            let strategy = parse_dupe_strategy(&by)?;
            let cancel = Arc::new(AtomicBool::new(false));
            let signal = cancel.clone();
            ctrlc::set_handler(move || signal.store(true, std::sync::atomic::Ordering::Relaxed))?;
            let index = operations::load_index(&dir)?;
            let report = xs_core::find_duplicates(&index, &query, strategy, Some(&cancel))?;
            operations::validate_index_scope(&index, &operations::load_settings(&dir)?)?;
            serde_json::to_value(report)?
        }
        Command::CarrierRegister {
            root,
            label,
            kind,
            notes,
        } => {
            let carrier_kind = parse_carrier_kind(&kind)?;
            let cancel = Arc::new(AtomicBool::new(false));
            let signal = cancel.clone();
            ctrlc::set_handler(move || signal.store(true, std::sync::atomic::Ordering::Relaxed))?;
            let root_abs = absolute(root)?;
            let manifest = xs_core::carrier::register_carrier_from_dir(
                &dir,
                &label,
                carrier_kind,
                &root_abs,
                &notes,
                Some(&cancel),
            )?;
            json!({"ok": true, "carrier": manifest})
        }
        Command::CarrierList => {
            let carriers = xs_core::carrier::list_carriers(&dir)?;
            json!({"count": carriers.len(), "carriers": carriers})
        }
        Command::CarrierRemove { id } => {
            let removed = xs_core::carrier::remove_carrier(&dir, &id)?;
            json!({"ok": true, "id": id, "removed": removed})
        }
        Command::ExplorerMenu { action } => match action.trim().to_ascii_lowercase().as_str() {
            "register" => {
                let exe = explorer_menu_executable()?;
                xs_platform::register_explorer_context_menu(&exe)?;
                json!({
                    "ok": true,
                    "action": "register",
                    "exe": exe,
                    "registered": xs_platform::is_explorer_context_menu_registered()
                })
            }
            "unregister" => {
                xs_platform::unregister_explorer_context_menu()?;
                json!({
                    "ok": true,
                    "action": "unregister",
                    "registered": xs_platform::is_explorer_context_menu_registered()
                })
            }
            "status" => json!({
                "ok": true,
                "action": "status",
                "registered": xs_platform::is_explorer_context_menu_registered()
            }),
            _ => bail!("不支持的右键菜单操作：{action}（支持 register / unregister / status）"),
        },
        Command::Service { action, exe } => match action.trim().to_ascii_lowercase().as_str() {
            "status" => {
                let state = xs_platform::service_status();
                json!({
                    "ok": true,
                    "action": "status",
                    "service_name": xs_platform::FAST_SERVICE_NAME,
                    "pipe_name": xs_platform::FAST_SERVICE_PIPE_NAME,
                    "state": state
                })
            }
            "install" => {
                let target_exe = match exe {
                    Some(path) => absolute(path)?,
                    None => std::env::current_exe()?,
                };
                xs_platform::install_fast_service(&target_exe)?;
                json!({
                    "ok": true,
                    "action": "install",
                    "service_name": xs_platform::FAST_SERVICE_NAME,
                    "exe": target_exe,
                    "state": xs_platform::service_status()
                })
            }
            "uninstall" => {
                xs_platform::uninstall_fast_service()?;
                json!({
                    "ok": true,
                    "action": "uninstall",
                    "service_name": xs_platform::FAST_SERVICE_NAME,
                    "state": xs_platform::service_status()
                })
            }
            "ping" => {
                let ping = xs_platform::query_service_pipe_ping()?;
                json!({"ok": true, "action": "ping", "ping": ping})
            }
            "serve" => {
                let stop = Arc::new(AtomicBool::new(false));
                let signal = stop.clone();
                ctrlc::set_handler(move || {
                    xs_platform::signal_service_pipe_stop(
                        xs_platform::FAST_SERVICE_PIPE_NAME,
                        &signal,
                    );
                })?;
                xs_platform::run_service_pipe_server(&stop)?;
                json!({
                    "ok": true,
                    "action": "serve",
                    "service_name": xs_platform::FAST_SERVICE_NAME,
                    "pipe_name": xs_platform::FAST_SERVICE_PIPE_NAME,
                    "stopped": true
                })
            }
            _ => bail!(
                "不支持的服务操作：{action}（支持 status / install / uninstall / ping / serve）"
            ),
        },
        Command::ComplianceReport { markdown, export } => {
            let current_exe = std::env::current_exe()?;
            let exe_dir = current_exe
                .parent()
                .ok_or_else(|| anyhow::anyhow!("无法定位当前可执行程序目录"))?;
            let report = xs_platform::generate_compliance_report(exe_dir, &dir)?;
            if let Some(export_path) = export {
                let export_abs = absolute(export_path)?;
                let (format, bytes) = if markdown {
                    let md = xs_platform::render_compliance_markdown(&report);
                    ("markdown", md.into_bytes())
                } else {
                    let mut raw = serde_json::to_vec_pretty(&report)?;
                    raw.push(b'\n');
                    ("json", raw)
                };
                let commit = xs_platform::atomic_write_local(&export_abs, &bytes, true)?;
                json!({
                    "ok": true,
                    "format": format,
                    "exported": export_abs,
                    "commit": commit,
                    "zero_network_verified": report.zero_network_verified,
                    "report": report
                })
            } else if markdown {
                print!("{}", xs_platform::render_compliance_markdown(&report));
                return Ok(());
            } else {
                serde_json::to_value(report)?
            }
        }
        Command::ContentSelfTest { query } => {
            let mut reader = xs_content::ContentReader::new(&dir);
            let response = reader.search(
                &query,
                &xs_content::SearchOptions::default(),
                &AtomicBool::new(false),
            )?;
            xs_content::validate_response(&dir, &response)?;
            ensure!(
                response
                    .hits
                    .iter()
                    .any(|hit| matches!(hit.location, xs_content::Location::PageRegion { .. })),
                "扫描 PDF 未通过图片文字检索自检"
            );
            json!({"ok":true,"scanned_pdf_ocr":true,"hits":response.hits.len()})
        }
        Command::ContentServe => {
            xs_content::serve(
                &dir,
                std::io::BufReader::new(std::io::stdin()),
                std::io::stdout(),
            )?;
            return Ok(());
        }
        Command::Mcp => {
            mcp::serve(&dir, std::io::stdin().lock(), std::io::stdout().lock())?;
            return Ok(());
        }
        Command::AgentInspect { request_id } => mcp::inspect(&dir, &request_id)?,
        Command::AgentApprove { request_id } => mcp::approve(&dir, &request_id)?,
        Command::Search {
            query,
            limit,
            offset,
            timeout_ms,
        } => {
            let index = operations::load_index(&dir)?;
            let settings = operations::load_settings(&dir)?;
            operations::validate_index_scope(&index, &settings)?;
            let response = operations::search_verified_page(
                &dir,
                &settings,
                &SearchOptions {
                    limit,
                    offset,
                    time_budget_ms: timeout_ms,
                },
                None,
                |options| index.search(&query, options, None),
            )?;
            operations::validate_index_scope(&index, &operations::load_settings(&dir)?)?;
            serde_json::to_value(response)?
        }
        Command::ImportEfu { file, name } => {
            ensure!(
                !name.is_empty()
                    && name.len() < 128
                    && !name.contains('\0')
                    && !name.starts_with("schema4:"),
                "目录名无效或使用了保留的 schema4: 前缀"
            );
            let store = Store::open(dir.join("index"))?;
            let next = next_generation(&store)?;
            let source = format!("offline:{name}");
            let imported = xs_core::interchange::import_efu(&absolute(file)?, &source, next)?;
            merge_catalog(&store, imported, &source, false)?
        }
        Command::ImportLegacy { file } => {
            let store = Store::open(dir.join("index"))?;
            let next = next_generation(&store)?;
            let imported = xs_core::interchange::import_schema4(&absolute(file)?, next)?;
            merge_catalog(&store, imported, "offline:schema4:", true)?
        }
        Command::ExportEfu { file } => {
            let index = operations::load_index(&dir)?;
            let path = absolute(file)?;
            let commit = xs_platform::write_local_new(&path, |file| {
                xs_core::interchange::export_efu(&index, file).map_err(std::io::Error::other)
            })?;
            json!({"exported":index.len(),"path":path,"commit":commit})
        }
        Command::EfuInspect { file, row } => efu::inspect(&absolute(file)?, row)?,
        Command::EfuEdit {
            input,
            output,
            row,
            revision,
            fields,
            delete,
        } => efu::edit(
            &absolute(input)?,
            &absolute(output)?,
            row,
            &revision,
            &fields,
            delete,
        )?,
        Command::EfuCompare { left, right, limit } => {
            efu::compare(&absolute(left)?, &absolute(right)?, limit)?
        }
        Command::FolderCompare { left, right, limit } => {
            efu::compare_folders(&dir, &absolute(left)?, &absolute(right)?, limit)?
        }
        Command::MigrateSettings { file } => {
            xs_platform::create_local_dir_all(&dir)?;
            let (settings, commit) =
                Settings::migrate_legacy(absolute(file)?, operations::settings_path(&dir))?;
            json!({"migrated":true,"settings":settings,"commit":commit,"original_modified":false})
        }
        Command::MigrateM1 { source } => {
            serde_json::to_value(operations::migrate_m1(&absolute(source)?, &dir)?)?
        }
        Command::Serve => {
            xs_core::service::serve(&dir, std::io::stdin().lock(), std::io::stdout().lock())?;
            return Ok(());
        }
        Command::ServeV2 => {
            service_v2::serve(&dir, std::io::stdin().lock(), std::io::stdout())?;
            return Ok(());
        }
        Command::Benchmark {
            entries,
            iterations,
            output,
        } => {
            let result = benchmark(&dir, entries, iterations)?;
            if let Some(output) = output {
                xs_core::persistence::atomic_write(
                    &absolute(output)?,
                    &serde_json::to_vec_pretty(&result)?,
                )?;
            }
            result
        }
        Command::BenchmarkRead {
            snapshot,
            iterations,
        } => benchmark_read(&snapshot, iterations)?,
    };
    print_json(&value)
}
/// 独立命令行索引也需要在线卷基线，否则首次启动监听前无法复核已删除的搜索结果。
fn bind_initial_name_roots(settings: &mut Settings) -> Result<bool> {
    let mut changed = false;
    for scope in settings.roots.clone() {
        let root = Path::new(&scope.path);
        if settings.root_identity(root).is_some() {
            continue;
        }
        if let Ok(revision) = xs_platform::FileRevision::at_path(root) {
            if root.is_dir() {
                settings.set_root_identity(root, revision.identity)?;
                changed = true;
            }
        }
    }
    Ok(changed)
}

/// 显式确认指定已授权收录根目录的当前磁盘身份基线，解除同路径替换目录/存储介质拦截。
fn accept_root_identity(dir: &Path, root: &Path) -> Result<Value> {
    let root_abs = absolute(root.to_path_buf())?;
    xs_platform::validate_local_path(&root_abs, false)?;
    ensure!(
        root_abs.is_dir(),
        "指定路径不是有效的本地目录：{}",
        root_abs.display()
    );

    let mut settings = operations::load_settings(dir)?;
    let matched_root = settings
        .roots
        .iter()
        .chain(settings.content_roots.iter())
        .find_map(|scope| {
            let candidate = Path::new(&scope.path);
            let is_same = xs_platform::local_path_within(&root_abs, candidate).unwrap_or(false)
                && xs_platform::local_path_within(candidate, &root_abs).unwrap_or(false);
            is_same.then(|| PathBuf::from(&scope.path))
        })
        .ok_or_else(|| {
            anyhow::anyhow!("指定目录不在当前已授权收录根列表中：{}", root_abs.display())
        })?;

    let previous_identity = settings.root_identity(&matched_root);
    let current_revision = xs_platform::FileRevision::at_path(&matched_root)?;
    settings.set_root_identity(&matched_root, current_revision.identity)?;
    let commit = operations::save_settings(dir, &settings)?;
    Ok(json!({
        "ok": true,
        "root": matched_root,
        "previous_identity": previous_identity,
        "identity": current_revision.identity,
        "commit": commit
    }))
}

/// 定位相邻的受信任正文抽取工作进程，并校验本地路径安全边界。
fn content_worker_executable() -> Result<PathBuf> {
    let worker = std::env::current_exe()?
        .with_file_name(format!("xs-content-worker{}", std::env::consts::EXE_SUFFIX));
    xs_platform::validate_local_path(&worker, false)?;
    Ok(worker)
}

/// 优先定位相邻的桌面端可执行文件（`xs-ui`）用于注册右键菜单，缺失时回退为当前 CLI。
fn explorer_menu_executable() -> Result<PathBuf> {
    let current = std::env::current_exe()?;
    let ui = current.with_file_name(format!("xs-ui{}", std::env::consts::EXE_SUFFIX));
    if xs_platform::validate_local_path(&ui, false).is_ok() && ui.is_file() {
        return Ok(ui);
    }
    xs_platform::validate_local_path(&current, false)?;
    Ok(current)
}

/// 解析 `--ext` 扩展名过滤参数（支持逗号/分号分隔与前导点号归一化）。
fn parse_ext_filter(raw: &[String]) -> Option<Vec<String>> {
    let exts: Vec<String> = raw
        .iter()
        .flat_map(|item| item.split([',', ';']))
        .map(|part| part.trim().trim_start_matches('.').to_ascii_lowercase())
        .filter(|part| !part.is_empty())
        .collect();
    if exts.is_empty() {
        None
    } else {
        Some(exts)
    }
}

/// 解析 `--match-scope` 正文匹配作用域参数（默认 `document`，可选 `segment`）。
fn parse_match_scope(raw: &str) -> Result<xs_content::MatchScope> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "document" | "doc" => Ok(xs_content::MatchScope::Document),
        "segment" | "seg" => Ok(xs_content::MatchScope::Segment),
        _ => bail!("不支持的匹配作用域：{raw}（支持 document / segment）"),
    }
}

/// 解析 `dupe --by` 查重策略字符串。
fn parse_dupe_strategy(by: &str) -> Result<xs_core::DupeStrategy> {
    match by.trim().to_ascii_lowercase().as_str() {
        "name" => Ok(xs_core::DupeStrategy::Name),
        "size" => Ok(xs_core::DupeStrategy::Size),
        "sha256" | "size_and_sha256" | "size;sha256" | "hash" => {
            Ok(xs_core::DupeStrategy::SizeAndSha256)
        }
        _ => bail!("不支持的查重维度：{by}（支持 name / size / sha256）"),
    }
}

/// 解析离线物理载体类型字符串。
fn parse_carrier_kind(kind: &str) -> Result<xs_core::CarrierKind> {
    match kind.trim().to_ascii_lowercase().as_str() {
        "usb" | "usb_drive" => Ok(xs_core::CarrierKind::UsbDrive),
        "hdd" | "external_hdd" | "disk" => Ok(xs_core::CarrierKind::ExternalHdd),
        "optical" | "optical_disc" | "disc" | "cd" | "dvd" => Ok(xs_core::CarrierKind::OpticalDisc),
        "archive" | "archive_media" | "media" => Ok(xs_core::CarrierKind::ArchiveMedia),
        _ => bail!("不支持的载体类型：{kind}（支持 usb / hdd / optical / archive）"),
    }
}

/// 将 `xs_runtime::offline_policy_summary()` 序列化为统一状态 JSON。
fn offline_policy_json() -> Value {
    let summary = xs_runtime::offline_policy_summary();
    json!({
        "platform": summary.platform,
        "arch": summary.arch,
        "kernel_sandbox_supported": summary.kernel_sandbox_supported,
        "kernel_sandbox_active": summary.kernel_sandbox_active,
        "policy_description": summary.policy_description,
    })
}

fn next_generation(store: &Store) -> Result<u64> {
    if let Some(generation) = store.current_generation()? {
        generation
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("generation exhausted"))
    } else {
        Ok(1)
    }
}
fn merge_catalog(store: &Store, imported: Index, replacement: &str, prefix: bool) -> Result<Value> {
    let count = imported.len();
    let old = if store.has_snapshot()? {
        Some(store.load()?)
    } else {
        None
    };
    let token = old
        .as_ref()
        .map(|i| i.scope_token().to_owned())
        .unwrap_or_default();
    let mut b = IndexBuilder::new(token);
    let mut deleted = Vec::new();
    if let Some(old) = &old {
        b.set_coverage_complete(old.coverage_complete());
        b.set_journal_checkpoint(old.journal_checkpoint().cloned());
        for id in 0..old.len() as u32 {
            let row = old.record(id)?;
            let replace = if prefix {
                row.source.starts_with(replacement)
            } else {
                row.source == replacement
            };
            if replace {
                deleted.push(id);
            }
        }
    }
    for id in 0..imported.len() as u32 {
        b.add_from_index(&imported, id)?;
    }
    let additions = b.finish(imported.generation())?;
    let (publication, total) = if let Some(old) = old {
        (
            store.publish_delta(old.generation(), &deleted, &additions)?,
            old.len() - deleted.len() + count,
        )
    } else {
        (store.publish(&additions)?, count)
    };
    Ok(
        json!({"imported":count,"total":total,"generation":additions.generation(),"replaced_source":replacement,"replaced_source_prefix":prefix,"durable":publication.durable,"durability_warning":publication.warning,"mode":"metadata_only","opened_catalog_paths":0}),
    )
}
fn memory() -> Value {
    #[cfg(target_os = "linux")]
    {
        let content = fs::read_to_string("/proc/self/status").unwrap_or_default();
        let get = |name: &str| {
            content
                .lines()
                .find(|l| l.starts_with(name))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|s| s.parse::<u64>().ok())
        };
        json!({"rss_kib":get("VmRSS:"),"peak_rss_kib":get("VmHWM:")})
    }
    #[cfg(not(target_os = "linux"))]
    {
        json!({"rss_kib":null,"peak_rss_kib":null})
    }
}
fn benchmark(dir: &Path, entries: usize, iterations: usize) -> Result<Value> {
    ensure!(
        (1..=10_000_000).contains(&entries),
        "entries must be 1..10000000"
    );
    ensure!((1..=100).contains(&iterations), "iterations must be 1..100");
    let store = Store::open(dir.join("benchmark"))?;
    let generation = next_generation(&store)?;
    let start = Instant::now();
    let mut b = IndexBuilder::default();
    for i in 0..entries {
        let name = match i % 5 {
            0 => format!("干部任免报告_{i:07}.docx"),
            1 => format!("project_budget_final_{i:07}.pdf"),
            2 => format!("photo_archive_{i:07}.jpg"),
            3 => format!("readme_source_{i:07}.rs"),
            _ => format!("meeting_notes_{i:07}.txt"),
        };
        b.add(FileRecord {
            path: format!(
                "/synthetic/department_{:03}/year_{}/{}",
                (i / 1000) % 1000,
                2020 + (i % 7),
                name
            ),
            size: (i as u64 * 7919) % 10_000_000,
            modified: 1700000000 + (i % 86400) as i64,
            is_dir: false,
            source: "offline:benchmark".into(),
        })?;
    }
    let index = b.finish(generation)?;
    let build_ms = start.elapsed().as_secs_f64() * 1000.;
    let start = Instant::now();
    let publication = store.publish(&index)?;
    let snapshot = publication.path;
    let persist_ms = start.elapsed().as_secs_f64() * 1000.;
    let size = fs::metadata(&snapshot)?.len();
    let build_memory = memory();
    let output = std::process::Command::new(std::env::current_exe()?)
        .args(["benchmark-read", "--iterations", &iterations.to_string()])
        .arg(&snapshot)
        .output()?;
    ensure!(
        output.status.success(),
        "benchmark query child failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let read: Value = serde_json::from_slice(&output.stdout)?;
    Ok(
        json!({"version":1,"dataset":"deterministic synthetic mixed Chinese/English filenames; no real files scanned","entries":entries,"build_ms":build_ms,"persist_ms":persist_ms,"snapshot_bytes":size,"bytes_per_entry":size as f64/entries as f64,"build_process_memory":build_memory,"read_process":read,"platform":std::env::consts::OS,"arch":std::env::consts::ARCH,"target_metrics_are_not_acceptance":true}),
    )
}
fn percentile(values: &[f64], fraction: f64) -> f64 {
    values[((values.len() as f64 * fraction).ceil() as usize)
        .saturating_sub(1)
        .min(values.len() - 1)]
}
fn benchmark_read(snapshot: &Path, iterations: usize) -> Result<Value> {
    ensure!((1..=100).contains(&iterations), "iterations must be 1..100");
    let before = memory();
    let start = Instant::now();
    let index = Index::open_snapshot(snapshot)?;
    let load_ms = start.elapsed().as_secs_f64() * 1000.;
    let after_load = memory();
    let queries = [
        "never_present_xyz",
        "0001234",
        "预算决算不存在",
        "干部",
        "project_budget_final_0000121",
        "name:report ext:pdf",
        "readme ext:rs",
        "budget | meeting",
    ];
    let mut rows = Vec::new();
    let mut first_screen = Vec::new();
    for query in queries {
        let mut preview_times = Vec::with_capacity(iterations);
        let mut partial_samples = 0;
        for _ in 0..iterations {
            let result = index.search_preview(
                query,
                &SearchOptions {
                    time_budget_ms: 8,
                    ..Default::default()
                },
                None,
            )?;
            preview_times.push(result.elapsed_ms);
            partial_samples += usize::from(!result.complete);
        }
        preview_times.sort_by(f64::total_cmp);
        first_screen.push(json!({"query":query,"p50_ms":percentile(&preview_times,0.5),"p95_ms":percentile(&preview_times,0.95),"p99_ms":percentile(&preview_times,0.99),"partial_samples":partial_samples}));
        let mut times = Vec::new();
        let mut summary = None;
        for _ in 0..iterations {
            let response = index.search(
                query,
                &SearchOptions {
                    time_budget_ms: 60000,
                    ..Default::default()
                },
                None,
            )?;
            times.push(response.elapsed_ms);
            summary = Some(response);
        }
        times.sort_by(f64::total_cmp);
        let s = summary.unwrap();
        rows.push(json!({"query":query,"p50_ms":percentile(&times,0.5),"p95_ms":percentile(&times,0.95),"p99_ms":percentile(&times,0.99),"total":s.total,"candidates":s.candidate_count,"examined":s.examined,"complete":s.complete}));
    }
    Ok(
        json!({"mapped":index.is_mapped(),"load_ms":load_ms,"load_note":"separate fresh process; OS page cache not forcibly evicted; includes CRC and structural validation","iterations":iterations,"baseline_memory":before,"after_load_memory":after_load,"after_queries_memory":memory(),"queries":rows,"first_screen_core_queries":first_screen,"first_screen_note":"core only; excludes input, IPC and presentation"}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use xs_core::CatalogMetadata;

    #[test]
    fn empty_import_replaces_its_identity_and_preserves_unrelated_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let mut builder = IndexBuilder::default();
        for source in [
            "offline:catalog",
            "offline:other",
            "offline:schema4:deleted",
            "offline:schema4:retained",
        ] {
            builder
                .add_with_metadata(
                    FileRecord {
                        path: format!("/virtual/{source}.txt"),
                        size: 1,
                        modified: 0,
                        is_dir: false,
                        source: source.into(),
                    },
                    Some(CatalogMetadata {
                        fields: BTreeMap::from([("Tag".into(), source.into())]),
                    }),
                )
                .unwrap();
        }
        store.publish(&builder.finish(1).unwrap()).unwrap();
        let response = merge_catalog(
            &store,
            IndexBuilder::default().finish(2).unwrap(),
            "offline:catalog",
            false,
        )
        .unwrap();
        assert_eq!(response["imported"], 0);
        assert_eq!(response["total"], 3);
        assert!(!store
            .load()
            .unwrap()
            .records()
            .any(|r| r.source == "offline:catalog"));

        let mut replacement = IndexBuilder::default();
        replacement
            .add(FileRecord {
                path: "/virtual/new.txt".into(),
                size: 2,
                modified: 1,
                is_dir: false,
                source: "offline:schema4:retained".into(),
            })
            .unwrap();
        merge_catalog(
            &store,
            replacement.finish(3).unwrap(),
            "offline:schema4:",
            true,
        )
        .unwrap();
        let index = store.load().unwrap();
        assert_eq!(index.len(), 2);
        assert!(!index
            .records()
            .any(|r| r.source == "offline:schema4:deleted"));
        let other = index
            .records()
            .enumerate()
            .find(|(_, r)| r.source == "offline:other")
            .unwrap()
            .0;
        assert_eq!(
            index.record_metadata(other as u32).unwrap().unwrap().fields["Tag"],
            "offline:other"
        );
    }

    #[test]
    fn parses_new_cli_subcommands_and_option_helpers() {
        assert_eq!(
            parse_ext_filter(&["PDF, .ofd ; docx".into(), "txt".into()]),
            Some(vec![
                "pdf".into(),
                "ofd".into(),
                "docx".into(),
                "txt".into()
            ])
        );
        assert_eq!(parse_ext_filter(&[" , ; ".into()]), None);
        assert_eq!(
            parse_match_scope("document").unwrap(),
            xs_content::MatchScope::Document
        );
        assert_eq!(
            parse_match_scope("segment").unwrap(),
            xs_content::MatchScope::Segment
        );
        assert!(parse_match_scope("paragraph").is_err());

        assert_eq!(
            parse_dupe_strategy("name").unwrap(),
            xs_core::DupeStrategy::Name
        );
        assert_eq!(
            parse_dupe_strategy("size").unwrap(),
            xs_core::DupeStrategy::Size
        );
        assert_eq!(
            parse_dupe_strategy("sha256").unwrap(),
            xs_core::DupeStrategy::SizeAndSha256
        );
        assert!(parse_dupe_strategy("unknown").is_err());

        assert_eq!(
            parse_carrier_kind("usb").unwrap(),
            xs_core::CarrierKind::UsbDrive
        );
        assert_eq!(
            parse_carrier_kind("hdd").unwrap(),
            xs_core::CarrierKind::ExternalHdd
        );
        assert_eq!(
            parse_carrier_kind("optical").unwrap(),
            xs_core::CarrierKind::OpticalDisc
        );
        assert_eq!(
            parse_carrier_kind("archive").unwrap(),
            xs_core::CarrierKind::ArchiveMedia
        );
        assert!(parse_carrier_kind("cloud").is_err());

        let policy = offline_policy_json();
        assert_eq!(policy["platform"], std::env::consts::OS);
        assert_eq!(policy["arch"], std::env::consts::ARCH);
        assert!(policy["policy_description"]
            .as_str()
            .is_some_and(|s| !s.is_empty()));

        // 验证所有新增子命令及参数能够被 Clap 正确解析
        let (_, command) = try_parse_cli([
            "xunshu",
            "content-search",
            "专项资金",
            "--hybrid",
            "--exclude-sensitive",
            "--ext",
            "pdf,ofd",
            "--path-prefix",
            "D:/Docs/财务",
            "--match-scope",
            "segment",
            "--file-filter",
            "size:>1MB dm:2025",
        ])
        .unwrap();
        assert!(matches!(
            command,
            Command::ContentSearch {
                hybrid: true,
                exclude_sensitive: true,
                ref path_prefix,
                ref match_scope,
                ref file_filter,
                ..
            } if path_prefix == &vec!["D:/Docs/财务".to_owned()]
                && match_scope == "segment"
                && file_filter.as_deref() == Some("size:>1MB dm:2025")
        ));
        let (_, accept_cmd) =
            try_parse_cli(["xunshu", "accept-root-identity", "--root", "D:/Docs"]).unwrap();
        assert!(matches!(
            accept_cmd,
            Command::AcceptRootIdentity { ref root } if root == Path::new("D:/Docs")
        ));
        assert!(try_parse_cli(["xunshu", "content-status"]).is_ok());

        let (_, command) = try_parse_cli([
            "xunshu",
            "content-rebuild",
            "--resilient",
            "--respect-battery",
        ])
        .unwrap();
        assert!(matches!(
            command,
            Command::ContentRebuild {
                resilient: true,
                respect_battery: true
            }
        ));

        assert!(try_parse_cli(["xunshu", "content-upsert", "a.txt"]).is_ok());
        assert!(try_parse_cli(["xunshu", "content-remove", "a.txt"]).is_ok());
        assert!(try_parse_cli(["xunshu", "content-dead-letters"]).is_ok());
        assert!(try_parse_cli(["xunshu", "content-gov-facets"]).is_ok());
        assert!(try_parse_cli(["xunshu", "content-gov-audit"]).is_ok());
        assert!(try_parse_cli([
            "xunshu",
            "content-similar",
            "a.docx",
            "--max-distance",
            "16"
        ])
        .is_ok());
        assert!(try_parse_cli(["xunshu", "content-diff", "a.docx", "b.docx"]).is_ok());
        assert!(try_parse_cli(["xunshu", "content-shred"]).is_ok());
        assert!(try_parse_cli(["xunshu", "dupe", "ext:pdf", "--by", "sha256"]).is_ok());
        assert!(try_parse_cli([
            "xunshu",
            "carrier-register",
            "E:/",
            "--label",
            "3号政务U盘",
            "--kind",
            "usb",
            "--notes",
            "归档"
        ])
        .is_ok());
        assert!(try_parse_cli(["xunshu", "carrier-list"]).is_ok());
        assert!(try_parse_cli(["xunshu", "carrier-remove", "c-1"]).is_ok());
        assert!(try_parse_cli(["xunshu", "explorer-menu", "status"]).is_ok());
        assert!(try_parse_cli(["xunshu", "service", "install", "--exe", "C:/xunshu.exe"]).is_ok());
        assert!(try_parse_cli([
            "xunshu",
            "compliance-report",
            "--markdown",
            "--export",
            "report.md"
        ])
        .is_ok());

        // 验证 SCM 服务启动参数 `service serve` 与旧版 `--service-pipe` 向下兼容解析。
        let (_, cmd) = try_parse_cli(["xunshu", "service", "serve"]).unwrap();
        assert!(matches!(
            cmd,
            Command::Service { ref action, exe: None } if action == "serve"
        ));

        let (data_dir, cmd) =
            try_parse_cli(["xunshu", "--data-dir", "C:/xs-data", "--service-pipe"]).unwrap();
        assert_eq!(data_dir, Some(PathBuf::from("C:/xs-data")));
        assert!(matches!(
            cmd,
            Command::Service { ref action, exe: None } if action == "serve"
        ));

        let (_, cmd) = try_parse_cli(["xunshu", "service", "serve", "--service-pipe"]).unwrap();
        assert!(matches!(
            cmd,
            Command::Service { ref action, exe: None } if action == "serve"
        ));

        // 缺少子命令且未传 `--service-pipe` 或与其他子命令混用时必须拒绝。
        assert!(try_parse_cli(["xunshu"]).is_err());
        assert!(try_parse_cli(["xunshu", "status", "--service-pipe"]).is_err());
    }

    #[test]
    fn initial_binding_skips_missing_and_never_adopts_a_replacement() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        let mut settings = Settings {
            roots: vec![Scope::new(root.to_string_lossy().into_owned())],
            ..Default::default()
        };
        assert!(!bind_initial_name_roots(&mut settings).unwrap());
        std::fs::create_dir(&root).unwrap();
        assert!(bind_initial_name_roots(&mut settings).unwrap());
        let expected = settings.root_identity(&root).unwrap();
        std::fs::rename(&root, tmp.path().join("old")).unwrap();
        std::fs::create_dir(&root).unwrap();
        assert!(!bind_initial_name_roots(&mut settings).unwrap());
        assert_eq!(settings.root_identity(&root), Some(expected));
    }

    #[test]
    fn accept_root_identity_updates_authorized_root_and_rejects_unauthorized_paths() {
        let fixture = tempfile::tempdir().unwrap();
        let data_dir = fixture.path().join("data");
        let root_a = fixture.path().join("root_a");
        let root_a_old = fixture.path().join("root_a_old");
        let outside = fixture.path().join("outside");
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(&root_a).unwrap();
        fs::create_dir_all(&outside).unwrap();

        let id_old = xs_platform::FileRevision::at_path(&root_a)
            .unwrap()
            .identity;
        let mut settings = Settings {
            roots: vec![Scope::new(root_a.to_str().unwrap())],
            ..Default::default()
        };
        settings.set_root_identity(&root_a, id_old).unwrap();
        operations::save_settings(&data_dir, &settings).unwrap();

        // 未授权路径必须拒绝。
        assert!(accept_root_identity(&data_dir, &outside).is_err());

        // 同路径替换为全新目录后，显式执行 accept-root-identity 必须更新持久化的新身份基线。
        fs::rename(&root_a, &root_a_old).unwrap();
        fs::create_dir_all(&root_a).unwrap();
        let id_new = xs_platform::FileRevision::at_path(&root_a)
            .unwrap()
            .identity;
        assert_ne!(id_old, id_new);

        let result = accept_root_identity(&data_dir, &root_a).unwrap();
        assert_eq!(result["ok"], true);
        let reloaded = operations::load_settings(&data_dir).unwrap();
        assert_eq!(reloaded.root_identity(&root_a), Some(id_new));
    }
}
