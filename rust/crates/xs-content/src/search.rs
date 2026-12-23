//! SQLite WAL + FTS5 政务双通道正文检索、高级查询语法解析与两级量化向量检索。
//!
//! 特性：
//! - 双通道中文分词：保留有序单字流（保障短语与 `NEAR/N` 精确距离）并叠加 CJK 2-gram、
//!   常见政务词与发文字号归一化 token，大幅降低高频单字短语对齐开销；
//! - 高级查询语法：`AND` / `OR` / `|` / `NOT` / `-排除` / `"精确短语"` / `NEAR/N` /
//!   `ext:` / `docno:` / `issuer:` / `docdate:` / `urgency:` / `secret:` / `regex:`；
//! - 两阶段量化向量检索：库规模 ≤ 500 向量时全量 INT8 精排；> 500 时先用 64 字节 Binary
//!   硬件 POPCNT 粗筛 Top-300 文档候选，再用 INT8 反量化精确点积重排；
//! - 常驻语义模型空闲自动回收（默认 5 分钟空闲卸载 `xs-model-worker`）。

use crate::{
    existing_metadata,
    gov::{self, GovMeta, SensitivityLevel},
    inspect_meta_file_against_db, open_reader_db, semantic, stale_hints, table_has_column, Policy,
    WorkerOptions, CONTENT_META,
};
use anyhow::{anyhow, bail, ensure, Context, Result};
use regex::{Regex, RegexBuilder};
use rusqlite::{params, types::Value as SqlValue, Connection};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    thread,
    time::{Duration, Instant},
};
use unicode_normalization::UnicodeNormalization;
use unicode_segmentation::UnicodeSegmentation;
use xs_platform::{FileRevision, PlatformError};

const MAX_PAGE: usize = 200;
const MAX_QUERY_BYTES: usize = 1024;
const MAX_QUERY_TERMS: usize = 128;
const MAX_HIT_LOCATIONS: usize = 64;
const SMALL_VECTOR_EXACT_THRESHOLD: usize = 500;
const STAGE1_CANDIDATE_DOCS: usize = 300;
pub(crate) const DEFAULT_MODEL_IDLE: Duration = Duration::from_secs(300);

/// 常见政务高频复合词表，供双通道分词额外保留整词 token，提升政务查准率。
const GOV_COMPOUND_TERMS: &[&str] = &[
    "人民政府",
    "委员会",
    "办公厅",
    "办公室",
    "实施方案",
    "管理办法",
    "高质量发展",
    "政务服务",
    "营商环境",
    "安全生产",
    "乡村振兴",
    "财政预算",
    "会议纪要",
    "应急预案",
    "财政资金",
    "行政审批",
    "信息公开",
    "基层治理",
    "专项资金",
    "监督管理",
    "发展改革",
    "自然资源",
    "生态环境",
    "人力资源",
    "社会保障",
    "住房城乡建设",
    "交通运输",
    "农业农村",
    "卫生健康",
    "市场监督",
    "依法行政",
    "工作方案",
    "实施意见",
    "补贴标准",
    "内部资料",
    "注意保存",
    "国务院",
];

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchMode {
    #[default]
    Lexical,
    Semantic,
    Hybrid,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchScope {
    /// 同一文档满足全部正/负条件（默认；同段共现排序加权更高）。
    #[default]
    Document,
    /// 同一段落内同时满足全部正/负条件。
    Segment,
}

/// 来源过滤在排名和分页前执行，归档按成员计数。
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ContainerScope {
    #[default]
    All,
    FilesOnly,
    ArchivesOnly,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct SearchOptions {
    pub container_scope: ContainerScope,
    pub offset: usize,
    pub limit: usize,
    /// 一键屏蔽涉密与内部敏感文档（供 MCP 等外部通道防泄密使用）。
    #[serde(default)]
    pub exclude_sensitive: bool,
    /// 可选扩展名白名单过滤（小写不带点，如 `["pdf", "ofd"]`；`Some(vec![])` 表示合法空集合，严格返回 0）。
    #[serde(default)]
    pub ext_filter: Option<Vec<String>>,
    /// 可选目录前缀白名单过滤（满足任一前缀即保留，严格按目录边界匹配；`Some(vec![])` 表示合法空集合，严格返回 0）。
    #[serde(default)]
    pub path_prefixes: Option<Vec<String>>,
    /// 查询匹配作用域：默认文档级（`Document`），可选段落级（`Segment`）。
    #[serde(default)]
    pub match_scope: MatchScope,
    /// 可选文件属性过滤表达式（支持 `size:`、`dm:`、`dc:` 等 `xs-query` 语法，非法语法返回明确错误）。
    #[serde(default)]
    pub file_filter: Option<String>,
}

impl Default for SearchOptions {
    fn default() -> Self {
        Self {
            offset: 0,
            limit: 40,
            exclude_sensitive: false,
            ext_filter: None,
            path_prefixes: None,
            match_scope: MatchScope::Document,
            container_scope: ContainerScope::All,
            file_filter: None,
        }
    }
}

/// 规范化用于目录前缀比对的路径：统一分隔符、去除多余尾部分隔符（保留盘符根与根目录），Windows 下大小写折叠。
fn normalize_path_for_prefix(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut s = trimmed.replace('\\', "/");
    if let Some(rest) = s
        .strip_prefix("//?/UNC/")
        .or_else(|| s.strip_prefix("//?/unc/"))
    {
        s = format!("//{rest}");
    } else if let Some(rest) = s.strip_prefix("//?/") {
        s = rest.to_owned();
    }

    // 折叠连续分隔符，同时保留 UNC 路径前导 `//`
    let is_unc = s.starts_with("//");
    let mut collapsed = String::with_capacity(s.len());
    if is_unc {
        collapsed.push_str("//");
    }
    let body = if is_unc {
        s.trim_start_matches('/')
    } else {
        &s
    };
    let mut prev_slash = false;
    for ch in body.chars() {
        if ch == '/' {
            if !prev_slash {
                collapsed.push('/');
                prev_slash = true;
            }
        } else {
            collapsed.push(ch);
            prev_slash = false;
        }
    }

    // Windows 盘符根 `C:` 规范化为 `C:/`
    let bytes = collapsed.as_bytes();
    if bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        collapsed.push('/');
    }

    // 去除尾部分隔符，但保留 `/` 与 `X:/` 卷根
    while collapsed.len() > 1 && collapsed.ends_with('/') {
        let b = collapsed.as_bytes();
        let is_drive_root =
            b.len() == 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'/';
        if is_drive_root || collapsed == "//" {
            break;
        }
        collapsed.pop();
    }

    #[cfg(windows)]
    {
        Some(collapsed.to_lowercase())
    }
    #[cfg(not(windows))]
    {
        Some(collapsed)
    }
}

fn normalized_path_matches_prefix(norm_path: &str, norm_prefix: &str) -> bool {
    if norm_prefix.ends_with('/') {
        norm_path.starts_with(norm_prefix)
    } else {
        norm_path == norm_prefix
            || (norm_path.starts_with(norm_prefix)
                && norm_path.as_bytes().get(norm_prefix.len()) == Some(&b'/'))
    }
}

/// 判断给定路径是否命中任意目录前缀（严格按目录边界匹配，规范化 `/` 与 `\`，Windows 大小写不敏感）。
pub fn path_matches_any_prefix(path: &str, prefixes: &[String]) -> bool {
    let Some(norm_path) = normalize_path_for_prefix(path) else {
        return false;
    };
    prefixes.iter().any(|prefix| {
        normalize_path_for_prefix(prefix)
            .is_some_and(|norm_prefix| normalized_path_matches_prefix(&norm_path, &norm_prefix))
    })
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Highlight {
    /// 相对于 snippet 的 UTF-8 字节偏移，右边界不包含。
    pub start: usize,
    pub end: usize,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ContentHit {
    pub path: String,
    /// 外层源文件的提取缺口。旧索引没有此字段时保持未知。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partial_warning: Option<String>,
    pub location: crate::Location,
    pub snippet: String,
    pub highlights: Vec<Highlight>,
    pub score: f64,
    /// 该文档本次命中的总段落数。
    #[serde(default)]
    pub hit_count: usize,
    /// 该文档前 64 处命中位置，供界面 `F3` 跳转使用。
    #[serde(default)]
    pub all_locations: Vec<crate::Location>,
    /// 该文档的政务公文结构化元数据（非公文或无元数据时为 `None`）。
    #[serde(default)]
    pub gov: Option<GovMeta>,
    pub(crate) revision: FileRevision,
}

impl ContentHit {
    /// 返回该命中在索引时记录的底层文件对象修订版本，供上层界面做修订一致性绑定。
    pub fn revision(&self) -> &FileRevision {
        &self.revision
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SearchResponse {
    pub generation: u64,
    pub mode: SearchMode,
    /// 当前快照内的匹配逻辑文档数。同一归档内不同成员分别计数。
    pub indexed_total: usize,
    /// 当前页中，因文件被替换、修改或失去授权而被省略的条目数。
    pub omitted_stale: usize,
    pub hits: Vec<ContentHit>,
    /// 当前授权正文根在线状态：`"online"` / `"partial_offline"` / `"all_offline"`。
    #[serde(default)]
    pub scope_state: Option<String>,
    /// 本次查询时在线可访问的授权正文根路径列表。
    #[serde(default)]
    pub online_roots: Vec<String>,
    /// 本次查询时离线不可访问的授权正文根路径列表。
    #[serde(default)]
    pub offline_roots: Vec<String>,
    pub(crate) scope_token: String,
    pub(crate) settings_revision: FileRevision,
    pub(crate) catalog_revision: FileRevision,
}

struct Cached {
    revision: FileRevision,
    meta_revision: Option<FileRevision>,
    generation: u64,
    scope_token: String,
    model: Option<String>,
    ocr_enabled: bool,
    extractor_version: u32,
    db: Connection,
}

pub struct ContentReader {
    dir: PathBuf,
    cached: Option<Cached>,
    model: Option<semantic::ModelClient>,
    model_last_used: Option<Instant>,
}

impl ContentReader {
    pub fn new(dir: &Path) -> Self {
        Self {
            dir: dir.into(),
            cached: None,
            model: None,
            model_last_used: None,
        }
    }

    /// 立即以只读方式打开并核验正文库，不受 `content.meta.json` 暂时滞后或占用影响。
    pub fn open(dir: &Path) -> Result<Self> {
        let mut reader = Self::new(dir);
        let cancel = AtomicBool::new(false);
        let policy = Policy::load(dir)?;
        let _ = reader.reload_if_changed(&policy, &cancel)?;
        Ok(reader)
    }

    pub fn release(&mut self) {
        self.cached = None;
        self.model = None;
        self.model_last_used = None;
    }

    /// 核对 SQLite WAL 权威 `metadata.generation` 与策略/通知文件变化，必要时自动重载连接。
    fn reload_if_changed(&mut self, policy: &Policy, cancel: &AtomicBool) -> Result<&mut Cached> {
        let meta_path = self.dir.join(CONTENT_META);
        let current_meta_rev = FileRevision::at_path(&meta_path).ok();

        let reuse_valid = if let Some(cached) = self.cached.as_ref() {
            if cached.scope_token == policy.token
                && cached.ocr_enabled == policy.settings.ocr_enabled
                && cached.extractor_version == crate::EXTRACTOR_VERSION
                && cached.meta_revision == current_meta_rev
            {
                match existing_metadata(&cached.db)? {
                    Some(db_meta)
                        if db_meta.generation == cached.generation
                            && policy.accepts_read_snapshot(&db_meta)
                            && db_meta.extractor_version == crate::EXTRACTOR_VERSION =>
                    {
                        // 即便缓存代次未变，也轻量核对 content.meta.json，保证元数据损坏时立刻 fail-closed
                        inspect_meta_file_against_db(&self.dir, &db_meta, policy)?;
                        true
                    }
                    _ => false,
                }
            } else {
                false
            }
        } else {
            false
        };

        if !reuse_valid {
            self.cached = None;
            let loaded = open_reader_db(&self.dir, cancel)?;
            policy.verify(&self.dir)?;
            self.cached = Some(Cached {
                revision: loaded.catalog_revision,
                meta_revision: loaded.meta_revision,
                generation: loaded.generation,
                scope_token: policy.token.clone(),
                model: loaded.model,
                ocr_enabled: policy.settings.ocr_enabled,
                extractor_version: loaded.extractor_version,
                db: loaded.connection,
            });
        }
        Ok(self.cached.as_mut().expect("正文库已加载"))
    }

    /// 若常驻语义模型空闲时长达到 `max_idle`，自动关闭 `xs-model-worker` 释放内存。
    ///
    /// 返回 `true` 表示本次确实回收了模型进程。
    pub fn idle_evict(&mut self, max_idle: Duration) -> bool {
        if self.model.is_some()
            && self
                .model_last_used
                .is_some_and(|last| last.elapsed() >= max_idle)
        {
            self.model = None;
            self.model_last_used = None;
            true
        } else {
            false
        }
    }

    pub fn search(
        &mut self,
        query: &str,
        options: &SearchOptions,
        cancel: &AtomicBool,
    ) -> Result<SearchResponse> {
        self.search_mode(query, SearchMode::Lexical, options, cancel)
    }

    pub fn search_mode(
        &mut self,
        query: &str,
        mode: SearchMode,
        options: &SearchOptions,
        cancel: &AtomicBool,
    ) -> Result<SearchResponse> {
        ensure!(!cancel.load(Ordering::Acquire), "正文查询已取消");
        let shared = Arc::new(AtomicBool::new(false));
        let signal = Arc::clone(&shared);
        thread::scope(|scope| {
            let (done, wait) = mpsc::sync_channel::<()>(1);
            scope.spawn(move || {
                while let Err(mpsc::RecvTimeoutError::Timeout) =
                    wait.recv_timeout(Duration::from_millis(2))
                {
                    if cancel.load(Ordering::Acquire) {
                        signal.store(true, Ordering::Release);
                        break;
                    }
                }
            });
            let result = self.search_shared(query, mode, options, shared);
            let _ = done.send(());
            ensure!(!cancel.load(Ordering::Acquire), "正文查询已取消");
            result
        })
    }

    pub(crate) fn search_shared(
        &mut self,
        query: &str,
        mode: SearchMode,
        options: &SearchOptions,
        cancel: Arc<AtomicBool>,
    ) -> Result<SearchResponse> {
        ensure!(!cancel.load(Ordering::Acquire), "正文查询已取消");
        ensure!(
            (1..=MAX_PAGE).contains(&options.limit) && options.offset <= usize::MAX - MAX_PAGE,
            "正文分页大小应为 1–200"
        );
        let terms = Terms::parse(query)?;
        let doc_filter = DocFilter::from_query(&terms, options)?;
        let result = self.search_current(query, &terms, &doc_filter, mode, options, &cancel);
        if result.is_err() && !cancel.load(Ordering::Acquire) {
            self.release();
        }
        ensure!(!cancel.load(Ordering::Acquire), "正文查询已取消");
        result
    }

    fn search_current(
        &mut self,
        query: &str,
        terms: &Terms,
        doc_filter: &DocFilter,
        mode: SearchMode,
        options: &SearchOptions,
        cancel: &Arc<AtomicBool>,
    ) -> Result<SearchResponse> {
        // 词法查询期间顺带检查语义模型是否已空闲超期，及时释放模型内存。
        if mode == SearchMode::Lexical {
            self.idle_evict(DEFAULT_MODEL_IDLE);
        }

        let policy = Policy::load(&self.dir)?;
        let mut scoped_filter = doc_filter.clone();
        scoped_filter.office_ocr = policy.settings.ocr_enabled;
        let doc_filter = &scoped_filter;
        let _ = self.reload_if_changed(&policy, cancel)?;
        let (catalog_scope, catalog_model) = {
            let catalog = self.cached.as_ref().expect("正文库已加载");
            (catalog.scope_token.clone(), catalog.model.clone())
        };
        ensure!(
            catalog_scope == policy.token,
            "正文范围或检索功能开关已更改，请重建正文索引"
        );

        let vectors = if matches!(mode, SearchMode::Semantic | SearchMode::Hybrid) {
            ensure!(policy.settings.semantic_enabled, "语义搜索尚未启用");
            let fingerprint = catalog_model
                .as_deref()
                .context("正文库缺少语义向量，请重建")?;
            if self.model.is_none() {
                let executable = semantic::adjacent_to(&xs_runtime::application_exe()?);
                self.model = Some(semantic::ModelClient::start(
                    &executable,
                    &WorkerOptions::default(),
                    cancel,
                )?);
                self.model_last_used = Some(Instant::now());
            }
            let model = self.model.as_mut().context("语义进程未就绪")?;
            ensure!(
                model.fingerprint() == fingerprint,
                "语义模型已更新，请重建正文库"
            );
            let embed_text = if terms.semantic_text.is_empty() {
                query
            } else {
                &terms.semantic_text
            };
            match model.embed(embed_text, cancel) {
                Ok(vectors) => {
                    self.model_last_used = Some(Instant::now());
                    ensure!(!vectors.is_empty(), "查询未产生可用的语义向量");
                    vectors
                }
                Err(error) => {
                    self.model = None;
                    self.model_last_used = None;
                    return Err(error);
                }
            }
        } else {
            Vec::new()
        };

        policy.verify(&self.dir)?;
        let catalog = self.cached.as_mut().expect("正文库已加载");
        let signal = Arc::clone(cancel);
        catalog
            .db
            .progress_handler(1000, Some(move || signal.load(Ordering::Acquire)))?;
        // 在单一 SQLite WAL 只读快照事务（BEGIN DEFERRED）内执行全部元数据与全文查询，
        // 保证并发后台持续写入递交代次时，本次查询看到的 documents/segments/terms/metadata 100% 原子一致，
        // 消除并发写入窗口下误报“正文索引已更新，请重新搜索”的查询失败。
        catalog
            .db
            .execute_batch("BEGIN DEFERRED;")
            .context("无法开启正文库只读快照事务")?;
        let mut snapshot_meta_out = None;
        let search = (|| {
            let snap_meta =
                existing_metadata(&catalog.db)?.context("正文库缺少元数据记录，请重建")?;
            ensure!(
                policy.accepts_read_snapshot(&snap_meta)
                    && snap_meta.extractor_version == crate::EXTRACTOR_VERSION
                    && snap_meta.model == catalog_model,
                "正文范围或检索策略已更改，请重新搜索"
            );
            catalog.generation = snap_meta.generation;
            snapshot_meta_out = Some(snap_meta);
            let (total, ranked) = match mode {
                SearchMode::Lexical => lexical_ranked(
                    catalog,
                    terms,
                    doc_filter,
                    options.match_scope,
                    None,
                    cancel,
                )?,
                SearchMode::Semantic => {
                    let sem = semantic_ranked(catalog, &vectors, doc_filter, cancel)?;
                    (sem.len(), sem)
                }
                SearchMode::Hybrid => {
                    let (_, lex) = lexical_ranked(
                        catalog,
                        terms,
                        doc_filter,
                        options.match_scope,
                        None,
                        cancel,
                    )?;
                    let sem = semantic_ranked(catalog, &vectors, doc_filter, cancel)?;
                    let combined = rrf_fuse_ranked(&lex, &sem, terms);
                    (combined.len(), combined)
                }
            };
            let source = Ranking {
                total,
                ranked,
                mode,
            };
            collect_hits(catalog, terms, source, &policy, &self.dir, options, cancel)
        })();
        let _ = catalog.db.execute_batch("ROLLBACK;");
        let reset = catalog.db.progress_handler(0, None::<fn() -> bool>);
        let (response, missing_paths) = search?;
        reset?;
        policy.verify(&self.dir)?;
        // 事务结束后基于最新库代次核对 content.meta.json，防止真实回退异常同时兼容并发写入正常推进。
        if let Some(live_meta) = existing_metadata(&catalog.db)? {
            if policy.accepts_read_snapshot(&live_meta) {
                inspect_meta_file_against_db(&self.dir, &live_meta, &policy)?;
            }
            catalog.generation = live_meta.generation;
        } else if let Some(ref snap_meta) = snapshot_meta_out {
            inspect_meta_file_against_db(&self.dir, snap_meta, &policy)?;
        }
        // 结束 SQLite 只读事务后再写提示，避免跨进程提示锁延长 WAL 读快照。
        let _ = stale_hints::remember(&self.dir, &policy, missing_paths);
        Ok(response)
    }
}

#[derive(Clone, Debug)]
struct Ranked {
    doc: i64,
    segment: i64,
    score: f64,
    window: Option<(usize, usize)>,
    hit_count: usize,
    matched_segments: Vec<i64>,
}

struct Ranking {
    total: usize,
    ranked: Vec<Ranked>,
    mode: SearchMode,
}

#[cfg(test)]
fn page_ranked(ranked: Vec<Ranked>, options: &SearchOptions) -> (usize, Vec<Ranked>) {
    let total = ranked.len();
    let page = ranked
        .into_iter()
        .skip(options.offset)
        .take(options.limit)
        .collect();
    (total, page)
}

#[derive(Clone, Copy)]
enum FileMetaMode {
    None,
    Columns,
    RevisionFallback,
}

impl FileMetaMode {
    fn detect(db: &Connection, needed: bool) -> Result<Self> {
        if !needed {
            return Ok(Self::None);
        }
        if table_has_column(db, "documents", "file_size")?
            && table_has_column(db, "documents", "modified_secs")?
        {
            Ok(Self::Columns)
        } else {
            Ok(Self::RevisionFallback)
        }
    }

    fn sql_select_cols(self) -> &'static str {
        match self {
            Self::None => "0, 0, NULL",
            Self::Columns => "d.file_size, d.modified_secs, d.created_secs",
            Self::RevisionFallback => "0, 0, d.revision",
        }
    }

    fn read_from_row(
        self,
        row: &rusqlite::Row<'_>,
        col_size: usize,
        col_mod: usize,
        col_third: usize,
    ) -> Result<Option<(u64, i64, Option<i64>)>> {
        match self {
            Self::None => Ok(None),
            Self::Columns => {
                let size = row.get::<_, i64>(col_size)?.max(0) as u64;
                let modified = row.get::<_, i64>(col_mod)?;
                let created = row.get::<_, Option<i64>>(col_third)?;
                Ok(Some((size, modified, created)))
            }
            Self::RevisionFallback => {
                let rev_json: Option<String> = row.get(col_third)?;
                let Some(rev_json) = rev_json else {
                    return Ok(Some((0, 0, None)));
                };
                if let Ok(rev) = serde_json::from_str::<FileRevision>(&rev_json) {
                    Ok(Some((rev.size, rev.modified.seconds, None)))
                } else {
                    Ok(Some((0, 0, None)))
                }
            }
        }
    }
}

/// 合并查询字符串结构化过滤条件与 `SearchOptions` 级过滤条件。
#[derive(Clone, Debug, Default)]
struct DocFilter {
    office_ocr: bool,
    container_scope: ContainerScope,
    exclude_sensitive: bool,
    /// 可选扩展名白名单：`None` 表示不限制；`Some(vec![])` 表示合法空集合（严格返回 0）。
    exts: Option<Vec<String>>,
    /// 已规范化的目录前缀白名单：`None` 表示不限制；`Some(vec![])` 表示合法空集合（严格返回 0）。
    path_prefixes: Option<Vec<String>>,
    /// 由 `xs_query::Query::parse` 编译的文件属性过滤表达式（来自 `options.file_filter` 及查询串中的 `size:`/`dm:`/`dc:`）。
    file_queries: Vec<xs_query::Query>,
    doc_no: Option<String>,
    issuer: Option<String>,
    date_from: Option<String>,
    date_to: Option<String>,
    urgency: Option<String>,
    sensitivities: Option<Vec<SensitivityLevel>>,
    /// 当任一白名单显式传入空集合或交集为空时为 `true`，所有检索通道必须直接返回 0 条结果。
    impossible: bool,
}

impl DocFilter {
    fn from_query(terms: &Terms, options: &SearchOptions) -> Result<Self> {
        let mut impossible = false;
        let exts: Option<Vec<String>> = match (&options.ext_filter, terms.ext_filters.is_empty()) {
            (None, true) => None,
            (None, false) => Some(terms.ext_filters.clone()),
            (Some(opt_exts), query_empty) => {
                let mut clean_opts: Vec<String> = Vec::with_capacity(opt_exts.len());
                for ext in opt_exts {
                    let clean = ext.trim().trim_start_matches('.').to_ascii_lowercase();
                    if !clean.is_empty() && !clean_opts.contains(&clean) {
                        clean_opts.push(clean);
                    }
                }
                if !query_empty {
                    clean_opts.retain(|e| terms.ext_filters.contains(e));
                }
                if clean_opts.is_empty() {
                    impossible = true;
                }
                Some(clean_opts)
            }
        };

        let path_prefixes = options.path_prefixes.as_ref().map(|list| {
            let mut normalized = Vec::with_capacity(list.len());
            for p in list {
                if let Some(norm) = normalize_path_for_prefix(p) {
                    if !normalized.contains(&norm) {
                        normalized.push(norm);
                    }
                }
            }
            if normalized.is_empty() {
                impossible = true;
            }
            normalized
        });

        let mut file_queries = Vec::new();
        if let Some(q) = &terms.file_query {
            file_queries.push(q.clone());
        }
        if let Some(raw_filter) = options.file_filter.as_deref() {
            let trimmed = raw_filter.trim();
            if !trimmed.is_empty() {
                let parsed = xs_query::Query::parse(trimmed)
                    .map_err(|err| anyhow!("文件属性过滤表达式无效：{err}"))?;
                file_queries.push(parsed);
            }
        }

        if terms.sensitivity_filter.as_ref().is_some_and(Vec::is_empty) {
            impossible = true;
        }

        Ok(Self {
            exclude_sensitive: options.exclude_sensitive,
            office_ocr: false,
            container_scope: options.container_scope,
            exts,
            path_prefixes,
            file_queries,
            doc_no: terms.doc_no_filter.clone(),
            issuer: terms.issuer_filter.clone(),
            date_from: terms.doc_date_from.clone(),
            date_to: terms.doc_date_to.clone(),
            urgency: terms.urgency_filter.clone(),
            sensitivities: terms.sensitivity_filter.clone(),
            impossible,
        })
    }

    fn is_impossible(&self) -> bool {
        self.impossible
    }

    fn needs_file_meta(&self) -> bool {
        !self.file_queries.is_empty()
    }

    fn needs_row_check(&self) -> bool {
        self.path_prefixes.is_some() || !self.file_queries.is_empty()
    }

    fn matches_path(&self, path: &str) -> bool {
        let Some(prefixes) = &self.path_prefixes else {
            return true;
        };
        if prefixes.is_empty() {
            return false;
        }
        let Some(norm_path) = normalize_path_for_prefix(path) else {
            return false;
        };
        prefixes
            .iter()
            .any(|norm_prefix| normalized_path_matches_prefix(&norm_path, norm_prefix))
    }

    fn matches_file_meta(
        &self,
        path: &str,
        file_size: u64,
        modified_secs: i64,
        created_secs: Option<i64>,
    ) -> bool {
        if self.file_queries.is_empty() {
            return true;
        }
        let name = Path::new(path)
            .file_name()
            .and_then(std::ffi::OsStr::to_str)
            .unwrap_or(path);
        let entry = xs_query::EntryRef {
            name,
            path,
            size: file_size,
            modified: modified_secs,
            is_dir: false,
            source: "local",
        };
        let metadata = xs_query::QueryMetadata {
            size_known: true,
            modified_known: true,
            created: created_secs,
            attributes: None,
        };
        let depth = xs_query::path_depth(path);
        self.file_queries.iter().all(|q| {
            q.matched_score_with_metadata(&entry, None, depth, metadata)
                .is_some()
        })
    }

    fn matches_doc_row(&self, path: &str, file_meta: Option<(u64, i64, Option<i64>)>) -> bool {
        if !self.matches_path(path) {
            return false;
        }
        if !self.file_queries.is_empty() {
            let Some((size, modified, created)) = file_meta else {
                return false;
            };
            if !self.matches_file_meta(path, size, modified, created) {
                return false;
            }
        }
        true
    }

    /// 普通文本查询和路径过滤无需联结结构化元数据。
    fn member_gov_join(&self, db: &Connection) -> Result<&'static str> {
        let needs_gov = self.exclude_sensitive
            || self.doc_no.is_some()
            || self.issuer.is_some()
            || self.date_from.is_some()
            || self.date_to.is_some()
            || self.urgency.is_some()
            || self.sensitivities.is_some();
        Ok(
            if needs_gov && crate::archive_members::table_available(db)? {
                crate::archive_members::LEFT_JOIN
            } else {
                ""
            },
        )
    }

    /// 构造 SQLite 参数化 `WHERE` 条件片段。缺失的成员字段保持未知。
    fn append_sql_where(
        &self,
        clauses: &mut Vec<String>,
        binds: &mut Vec<SqlValue>,
        member_join: &str,
    ) {
        // 在排序和分页前隔离旧库非办公正文。空正文的归档成员只参与包内名称搜索。
        // 扩展名全部来自编译期列表，不拼接用户输入。
        let mut formats = crate::extract::OFFICE.to_vec();
        if self.office_ocr {
            formats.extend_from_slice(crate::extract::SCANS);
        }
        let ext_sql = formats.join("','");
        clauses.push(format!(
            "((s.member_id IS NULL AND d.ext IN ('{ext_sql}')) OR
            (s.member_id IS NOT NULL AND (s.member_ext IN ('{ext_sql}') OR s.body='')))"
        ));
        let field = |column| crate::archive_members::gov_field(column, !member_join.is_empty());
        match self.container_scope {
            ContainerScope::All => {}
            ContainerScope::FilesOnly => clauses.push("s.member_id IS NULL".into()),
            ContainerScope::ArchivesOnly => clauses.push("s.member_id IS NOT NULL".into()),
        }
        if self.impossible {
            clauses.push("0 = 1".to_owned());
            return;
        }
        if self.exclude_sensitive {
            clauses.push(format!("{} = 'none'", field("sensitivity")));
        }
        if let Some(exts) = &self.exts {
            if exts.is_empty() {
                clauses.push("0 = 1".to_owned());
            } else {
                let placeholders: Vec<String> = exts
                    .iter()
                    .map(|ext| {
                        binds.push(SqlValue::Text(ext.clone()));
                        format!("?{}", binds.len())
                    })
                    .collect();
                let args = placeholders.join(",");
                clauses.push(format!("(d.ext IN ({args}) OR s.member_ext IN ({args}))"));
            }
        }
        if let Some(doc_no) = &self.doc_no {
            binds.push(SqlValue::Text(doc_no.clone()));
            clauses.push(format!(
                "instr(COALESCE({}, ''), ?{}) > 0",
                field("doc_no"),
                binds.len()
            ));
        }
        if let Some(issuer) = &self.issuer {
            binds.push(SqlValue::Text(issuer.clone()));
            clauses.push(format!(
                "instr(COALESCE({}, ''), ?{}) > 0",
                field("issuer"),
                binds.len()
            ));
        }
        if let Some(from) = &self.date_from {
            binds.push(SqlValue::Text(from.clone()));
            clauses.push(format!("{} >= ?{}", field("doc_date"), binds.len()));
        }
        if let Some(to) = &self.date_to {
            binds.push(SqlValue::Text(to.clone()));
            clauses.push(format!("{} <= ?{}", field("doc_date"), binds.len()));
        }
        if let Some(urgency) = &self.urgency {
            binds.push(SqlValue::Text(urgency.clone()));
            clauses.push(format!("{} = ?{}", field("urgency"), binds.len()));
        }
        if let Some(levels) = &self.sensitivities {
            if levels.is_empty() {
                clauses.push("0 = 1".to_owned());
            } else {
                let placeholders: Vec<String> = levels
                    .iter()
                    .map(|lvl| {
                        binds.push(SqlValue::Text(lvl.as_str().to_owned()));
                        format!("?{}", binds.len())
                    })
                    .collect();
                clauses.push(format!(
                    "{} IN ({})",
                    field("sensitivity"),
                    placeholders.join(",")
                ));
            }
        }
    }

    fn allowed_doc_ids(&self, db: &Connection) -> Result<Option<HashSet<i64>>> {
        if self.impossible {
            return Ok(Some(HashSet::new()));
        }
        // 语义向量也必须先套用办公范围，不能让旧库源码占用候选名额。
        let mut clauses = Vec::new();
        let mut binds = Vec::new();
        let member_join = self.member_gov_join(db)?;
        self.append_sql_where(&mut clauses, &mut binds, member_join);
        let where_sql = if clauses.is_empty() {
            String::new()
        } else {
            format!(" WHERE {}", clauses.join(" AND "))
        };
        let need_row = self.needs_row_check();
        let file_meta_mode = FileMetaMode::detect(db, self.needs_file_meta())?;
        let path_col = if need_row { "d.path" } else { "''" };
        let meta_cols = file_meta_mode.sql_select_cols();
        let sql = format!(
            "SELECT DISTINCT COALESCE(s.member_id, d.id), {path_col}, {meta_cols}
             FROM documents d JOIN segments s ON s.doc=d.id {member_join}{where_sql}"
        );
        let mut stmt = db.prepare(&sql)?;
        let mut rows = stmt.query(rusqlite::params_from_iter(binds.iter()))?;
        let mut ids = HashSet::new();
        while let Some(row) = rows.next()? {
            let doc_id: i64 = row.get(0)?;
            if need_row {
                let doc_path: String = row.get(1)?;
                let file_meta = file_meta_mode.read_from_row(row, 2, 3, 4)?;
                if !self.matches_doc_row(&doc_path, file_meta) {
                    continue;
                }
            }
            ids.insert(doc_id);
        }
        Ok(Some(ids))
    }
}

const EXACT_HAN_BONUS: f64 = 20.0;
const SAME_SEGMENT_COOCCUR_BONUS: f64 = 100.0;

fn exact_han_match_bonus(body: &str, exact_han_terms: &[String]) -> f64 {
    exact_han_terms
        .iter()
        .map(|term| {
            let mut rank = 0.0_f64;
            for (at, _) in body.match_indices(term) {
                rank = EXACT_HAN_BONUS;
                // 姓名后紧邻称谓时提升真实提及。正文里反复出现同一词不会叠加这个权重。
                if matches!(term.chars().count(), 2..=4)
                    && body[at + term.len()..]
                        .trim_start_matches(is_inline_cjk_space)
                        .starts_with("同志")
                {
                    return rank + 8.0;
                }
            }
            rank
        })
        .sum()
}

/// 按已匹配文件的标题和文件名排序，召回由原有索引表达式决定。
struct LexicalMetadata {
    available: bool,
    member_table: bool,
    title_available: bool,
}

impl LexicalMetadata {
    fn new(db: &Connection, terms: &Terms) -> Result<Self> {
        let available = terms
            .groups
            .iter()
            .any(|(group, _)| is_metadata_term(group));
        Ok(Self {
            available,
            member_table: available && crate::archive_members::table_available(db)?,
            title_available: available && crate::table_has_column(db, "documents", "title")?,
        })
    }

    fn join<'a>(&self, otherwise: &'a str) -> &'a str {
        if self.member_table {
            crate::archive_members::LEFT_JOIN
        } else {
            otherwise
        }
    }

    fn columns(&self) -> String {
        if !self.available {
            return "NULL, NULL, NULL".to_owned();
        }
        let title = if self.title_available {
            crate::archive_members::gov_field("title", self.member_table)
        } else {
            "NULL".into()
        };
        format!(
            "CASE WHEN s.member_id IS NULL THEN d.path ELSE NULL END,
             CASE WHEN s.member_id IS NULL THEN NULL ELSE s.location END, {title}"
        )
    }

    fn score(&self, row: &rusqlite::Row<'_>, terms: &Terms) -> Result<f64> {
        if !self.available {
            return Ok(0.0);
        }
        let path: Option<String> = row.get(8)?;
        let location: Option<String> = row.get(9)?;
        let title: Option<String> = row.get(10)?;
        let location = location
            .as_deref()
            .and_then(|v| serde_json::from_str::<crate::Location>(v).ok());
        let name = path
            .as_deref()
            .or_else(|| location.as_ref().and_then(archive_member_name))
            .and_then(|p| Path::new(p).file_stem())
            .and_then(|v| v.to_str());
        Ok(title
            .as_deref()
            .map_or(0.0, |v| metadata_score(v, terms))
            .max(name.map_or(0.0, |v| metadata_score(v, terms))))
    }
}

fn archive_member_name(location: &crate::Location) -> Option<&str> {
    match location {
        crate::Location::ArchiveEntry { entry, inner } => {
            let extension = crate::archive::entry_extension(entry);
            if crate::archive::is_nested_archive(&extension)
                || crate::archive::is_external_archive(&extension)
            {
                if let Some(name) = archive_member_name(inner) {
                    return Some(name);
                }
            }
            entry.rsplit(['/', '\\']).next()
        }
        _ => None,
    }
}

fn is_metadata_term(group: &[String]) -> bool {
    group.len() > 1 || group.first().is_some_and(|word| word.chars().count() >= 3)
}

fn metadata_score(text: &str, terms: &Terms) -> f64 {
    let tokens = tokenize(text);
    let mut best = 0.0_f64;
    for (group, strict_han) in &terms.groups {
        if !is_metadata_term(group) {
            continue;
        }
        if tokens.windows(group.len()).any(|candidate| {
            candidate
                .iter()
                .zip(group)
                .all(|(token, value)| token.value == *value)
                && (!strict_han || candidate.windows(2).all(|w| w[0].touches(&w[1])))
        }) {
            best = best.max(if tokens.len() == group.len() {
                32.0
            } else {
                18.0
            });
        }
    }
    best
}

/// 词法与结构化过滤检索：按 `MatchScope::Document`（默认）或 `MatchScope::Segment` 执行，
/// 按文档聚合全部命中段落，统计 `hit_count` 并保留前 64 处位置。
fn lexical_ranked(
    catalog: &Cached,
    terms: &Terms,
    filter: &DocFilter,
    match_scope: MatchScope,
    page: Option<&SearchOptions>,
    cancel: &AtomicBool,
) -> Result<(usize, Vec<Ranked>)> {
    if filter.is_impossible() {
        return Ok((0, Vec::new()));
    }

    let use_document_scope = match_scope == MatchScope::Document
        && (terms.conjuncts.len() > 1
            || !terms.excluded_atoms.is_empty()
            || (terms.regex.is_some() && !terms.conjuncts.is_empty()));
    if use_document_scope {
        return lexical_ranked_document(catalog, terms, filter, page, cancel);
    }

    let mut clauses = Vec::new();
    let mut binds: Vec<SqlValue> = Vec::new();
    let has_fts = !terms.expression.is_empty();
    let need_row = filter.needs_row_check();
    let file_meta_mode = FileMetaMode::detect(&catalog.db, filter.needs_file_meta())?;
    let need_exact_bonus = !terms.exact_han_terms.is_empty();
    let need_quoted_verify = !terms.quoted_phrases.is_empty();
    let need_body = terms.regex.is_some()
        || !terms.excluded_groups.is_empty()
        || need_exact_bonus
        || need_quoted_verify;
    let path_col = if need_row || need_quoted_verify {
        "d.path"
    } else {
        "''"
    };
    let body_col = if need_body || !has_fts {
        "s.body"
    } else {
        "''"
    };
    let meta_cols = file_meta_mode.sql_select_cols();
    let lexical_metadata = LexicalMetadata::new(&catalog.db, terms)?;
    let member_join = lexical_metadata.join(filter.member_gov_join(&catalog.db)?);
    let rank_columns = lexical_metadata.columns();

    let sql = if has_fts {
        binds.push(SqlValue::Text(terms.expression.clone()));
        clauses.push(format!("terms MATCH ?{}", binds.len()));
        filter.append_sql_where(&mut clauses, &mut binds, member_join);
        format!(
            "SELECT COALESCE(s.member_id, s.doc), s.id, bm25(terms) AS score, {body_col}, {path_col}, {meta_cols}, {rank_columns}
             FROM terms
             JOIN segments s ON s.id = terms.rowid
             JOIN documents d ON d.id = s.doc
             {member_join}
             WHERE {}",
            clauses.join(" AND ")
        )
    } else {
        // 纯结构化/正则/文件属性过滤查询（不含 FTS 关键词）
        filter.append_sql_where(&mut clauses, &mut binds, member_join);
        let where_sql = if clauses.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", clauses.join(" AND "))
        };
        format!(
            "SELECT COALESCE(s.member_id, s.doc), s.id, -1.0 AS score, {body_col}, {path_col}, {meta_cols}, {rank_columns}
             FROM segments s
             JOIN documents d ON d.id = s.doc
             {member_join}
             {where_sql}
             ORDER BY d.id, s.id"
        )
    };

    let mut stmt = catalog.db.prepare(&sql)?;
    let mut rows = stmt.query(rusqlite::params_from_iter(binds.iter()))?;

    let mut doc_order: Vec<i64> = Vec::new();
    let mut doc_map: HashMap<i64, (Ranked, f64)> = HashMap::new();
    let mut excluded_docs: HashSet<i64> = HashSet::new();

    while let Some(row) = rows.next()? {
        ensure!(!cancel.load(Ordering::Acquire), "正文查询已取消");
        let doc: i64 = row.get(0)?;
        if excluded_docs.contains(&doc) {
            continue;
        }
        if need_row && !doc_map.contains_key(&doc) {
            let doc_path: String = row.get(4)?;
            let file_meta = file_meta_mode.read_from_row(row, 5, 6, 7)?;
            if !filter.matches_doc_row(&doc_path, file_meta) {
                excluded_docs.insert(doc);
                continue;
            }
        }
        let seg_id: i64 = row.get(1)?;
        let raw_score: f64 = row.get(2)?;
        let mut score = -raw_score;

        if need_body {
            let body: String = row.get(3)?;
            if !terms.excluded_groups.is_empty()
                && body_matches_any_group(&body, &terms.excluded_groups)
            {
                if match_scope == MatchScope::Document {
                    excluded_docs.insert(doc);
                    doc_map.remove(&doc);
                }
                continue;
            }
            if let Some(re) = &terms.regex {
                if !re.is_match(&body) {
                    continue;
                }
            }
            if need_quoted_verify {
                let doc_path: String = row.get(4)?;
                let loc_json: Option<String> = if doc < 0 {
                    catalog
                        .db
                        .prepare_cached("SELECT location FROM segments WHERE id = ?1")?
                        .query_row([seg_id], |r| r.get::<_, String>(0))
                        .ok()
                } else {
                    None
                };
                if !terms.conjuncts_match_quoted_in_segment(&body, loc_json.as_deref(), &doc_path) {
                    continue;
                }
            }
            if need_exact_bonus {
                score += exact_han_match_bonus(&body, &terms.exact_han_terms);
            }
        }

        match doc_map.get_mut(&doc) {
            Some((entry, _)) => {
                entry.hit_count += 1;
                if score > entry.score || (score == entry.score && seg_id < entry.segment) {
                    entry.score = score;
                    entry.segment = seg_id;
                }
                if entry.matched_segments.len() < MAX_HIT_LOCATIONS {
                    entry.matched_segments.push(seg_id);
                }
            }
            None => {
                doc_order.push(doc);
                doc_map.insert(
                    doc,
                    (
                        Ranked {
                            doc,
                            segment: seg_id,
                            score,
                            window: None,
                            hit_count: 1,
                            matched_segments: vec![seg_id],
                        },
                        lexical_metadata.score(row, terms)?,
                    ),
                );
            }
        }
    }

    let mut ordered: Vec<Ranked> = doc_order
        .into_iter()
        .filter_map(|doc_id| doc_map.remove(&doc_id))
        .map(|(mut ranked, title_bonus)| {
            ranked.score += title_bonus;
            ranked.matched_segments.retain(|&id| id != ranked.segment);
            ranked.matched_segments.truncate(MAX_HIT_LOCATIONS - 1);
            ranked.matched_segments.sort_unstable();
            ranked.matched_segments.insert(0, ranked.segment);
            ranked
        })
        .collect();
    if has_fts {
        ordered.sort_by(|a, b| b.score.total_cmp(&a.score).then(a.doc.cmp(&b.doc)));
    }
    let total = ordered.len();
    let result = match page {
        Some(opts) => ordered
            .into_iter()
            .skip(opts.offset)
            .take(opts.limit)
            .collect(),
        None => ordered,
    };
    Ok((total, result))
}

/// 文档级（`MatchScope::Document`）多正词跨段 AND 与整篇文档否定排除求值。
/// - 多个正向合取条件（如 `陈知远 沈澜`）可在同一文档不同段落分别命中；同段共现文档获得更高排序加权；
/// - 任意否定排除词（如 `-沈澜` / `NOT 沈澜`）只要出现在文档任意段落，即排除整篇文档。
fn lexical_ranked_document(
    catalog: &Cached,
    terms: &Terms,
    filter: &DocFilter,
    page: Option<&SearchOptions>,
    cancel: &AtomicBool,
) -> Result<(usize, Vec<Ranked>)> {
    let need_row = filter.needs_row_check();
    let file_meta_mode = FileMetaMode::detect(&catalog.db, filter.needs_file_meta())?;
    let meta_cols = file_meta_mode.sql_select_cols();
    let need_exact_bonus = !terms.exact_han_terms.is_empty();
    let lexical_metadata = LexicalMetadata::new(&catalog.db, terms)?;
    let member_join = lexical_metadata.join(filter.member_gov_join(&catalog.db)?);
    let rank_columns = lexical_metadata.columns();

    // 步骤 1：查出全库中任意段落命中任意排除词的文档 ID，整篇排除
    let mut excluded_docs: HashSet<i64> = HashSet::new();
    if !terms.excluded_atoms.is_empty() {
        let excl_expr = terms
            .excluded_atoms
            .iter()
            .map(|a| a.fts_clause.as_str())
            .collect::<Vec<_>>()
            .join(" OR ");
        let mut clauses = Vec::new();
        let mut binds: Vec<SqlValue> = Vec::new();
        binds.push(SqlValue::Text(excl_expr));
        clauses.push(format!("terms MATCH ?{}", binds.len()));
        filter.append_sql_where(&mut clauses, &mut binds, member_join);
        let sql = format!(
            "SELECT DISTINCT COALESCE(s.member_id, s.doc)
             FROM terms
             JOIN segments s ON s.id = terms.rowid
             JOIN documents d ON d.id = s.doc
             {member_join}
             WHERE {}",
            clauses.join(" AND ")
        );
        let mut stmt = catalog.db.prepare(&sql)?;
        let mut rows = stmt.query(rusqlite::params_from_iter(binds.iter()))?;
        while let Some(row) = rows.next()? {
            ensure!(!cancel.load(Ordering::Acquire), "正文查询已取消");
            excluded_docs.insert(row.get(0)?);
        }
    }

    // 每个文档累积：命中段 ID -> (覆盖的合取条件掩码/计数, 累计分数)
    struct DocAccum {
        /// 每个段落命中的合取条件序号集合（用于精确判断同段共现与汇总 all_locations）
        seg_conjuncts: HashMap<i64, Vec<usize>>,
        /// 每个段落累计分（含 BM25 与精确连续中文匹配加权）
        seg_scores: HashMap<i64, f64>,
        /// 文档已满足的合取条件计数
        satisfied_conjuncts: usize,
        title_score: f64,
    }

    let mut docs: HashMap<i64, DocAccum> = HashMap::new();
    let mut path_rejected: HashSet<i64> = HashSet::new();

    if !terms.conjuncts.is_empty() {
        let path_col = if need_row { "d.path" } else { "''" };
        let need_quoted_verify = !terms.quoted_phrases.is_empty();
        let body_col = if need_exact_bonus || need_quoted_verify {
            "s.body"
        } else {
            "''"
        };
        let doc_path_col = if need_row || need_quoted_verify {
            "d.path"
        } else {
            path_col
        };

        for (c_idx, conjunct) in terms.conjuncts.iter().enumerate() {
            let fts_expr = conjunct.fts_expression();
            let mut clauses = Vec::new();
            let mut binds: Vec<SqlValue> = Vec::new();
            binds.push(SqlValue::Text(fts_expr));
            clauses.push(format!("terms MATCH ?{}", binds.len()));
            filter.append_sql_where(&mut clauses, &mut binds, member_join);
            let sql = format!(
                "SELECT COALESCE(s.member_id, s.doc), s.id, bm25(terms) AS score, {body_col}, {doc_path_col}, {meta_cols}, {rank_columns}
                 FROM terms
                 JOIN segments s ON s.id = terms.rowid
                 JOIN documents d ON d.id = s.doc
                 {member_join}
                 WHERE {}
                 ORDER BY score, s.doc, s.id",
                clauses.join(" AND ")
            );
            let mut stmt = catalog.db.prepare(&sql)?;
            let mut rows = stmt.query(rusqlite::params_from_iter(binds.iter()))?;
            let mut matched_this_conjunct: HashSet<i64> = HashSet::new();

            while let Some(row) = rows.next()? {
                ensure!(!cancel.load(Ordering::Acquire), "正文查询已取消");
                let doc: i64 = row.get(0)?;
                if excluded_docs.contains(&doc) || path_rejected.contains(&doc) {
                    continue;
                }
                if c_idx > 0 && !docs.contains_key(&doc) {
                    continue;
                }
                if need_row && !docs.contains_key(&doc) {
                    let doc_path: String = row.get(4)?;
                    let file_meta = file_meta_mode.read_from_row(row, 5, 6, 7)?;
                    if !filter.matches_doc_row(&doc_path, file_meta) {
                        path_rejected.insert(doc);
                        continue;
                    }
                }
                let seg_id: i64 = row.get(1)?;
                let raw_score: f64 = row.get(2)?;
                let mut seg_score = -raw_score;
                if need_exact_bonus || conjunct.has_quoted_phrase() {
                    let body: String = row.get(3)?;
                    if conjunct.has_quoted_phrase() {
                        let doc_path: String = row.get(4)?;
                        let loc_json: Option<String> = if doc < 0 {
                            catalog
                                .db
                                .prepare_cached("SELECT location FROM segments WHERE id = ?1")?
                                .query_row([seg_id], |r| r.get::<_, String>(0))
                                .ok()
                        } else {
                            None
                        };
                        if !conjunct.matches_quoted_in_segment(
                            &body,
                            loc_json.as_deref(),
                            &doc_path,
                        ) {
                            continue;
                        }
                    }
                    if need_exact_bonus {
                        seg_score += exact_han_match_bonus(&body, &conjunct.exact_han_terms());
                    }
                }

                let acc = match docs.entry(doc) {
                    std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                    std::collections::hash_map::Entry::Vacant(entry) => entry.insert(DocAccum {
                        seg_conjuncts: HashMap::new(),
                        seg_scores: HashMap::new(),
                        satisfied_conjuncts: 0,
                        title_score: lexical_metadata.score(row, terms)?,
                    }),
                };
                if matched_this_conjunct.insert(doc) {
                    acc.satisfied_conjuncts += 1;
                }
                let cov = acc.seg_conjuncts.entry(seg_id).or_default();
                if !cov.contains(&c_idx) {
                    cov.push(c_idx);
                }
                acc.seg_scores
                    .entry(seg_id)
                    .and_modify(|s| *s += seg_score)
                    .or_insert(seg_score);
            }

            // 剪枝：只保留满足当前合取条件的文档
            docs.retain(|doc_id, _| matched_this_conjunct.contains(doc_id));
            if docs.is_empty() {
                return Ok((0, Vec::new()));
            }
        }
    } else {
        // 无正向 FTS 词项（如纯 `-排除 ext:docx` 或 `regex:... -排除`）
        let mut clauses = Vec::new();
        let mut binds: Vec<SqlValue> = Vec::new();
        filter.append_sql_where(&mut clauses, &mut binds, member_join);
        let where_sql = if clauses.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", clauses.join(" AND "))
        };
        let path_col = if need_row { "d.path" } else { "''" };
        let body_col = if terms.regex.is_some() {
            "s.body"
        } else {
            "''"
        };
        let sql = format!(
            "SELECT COALESCE(s.member_id, s.doc), s.id, {body_col}, {path_col}, {meta_cols}
             FROM segments s
             JOIN documents d ON d.id = s.doc
             {member_join}
             {where_sql}
             ORDER BY d.id, s.id"
        );
        let mut stmt = catalog.db.prepare(&sql)?;
        let mut rows = stmt.query(rusqlite::params_from_iter(binds.iter()))?;
        while let Some(row) = rows.next()? {
            ensure!(!cancel.load(Ordering::Acquire), "正文查询已取消");
            let doc: i64 = row.get(0)?;
            if excluded_docs.contains(&doc) || path_rejected.contains(&doc) {
                continue;
            }
            if need_row && !docs.contains_key(&doc) {
                let doc_path: String = row.get(3)?;
                let file_meta = file_meta_mode.read_from_row(row, 4, 5, 6)?;
                if !filter.matches_doc_row(&doc_path, file_meta) {
                    path_rejected.insert(doc);
                    continue;
                }
            }
            let seg_id: i64 = row.get(1)?;
            if let Some(re) = &terms.regex {
                let body: String = row.get(2)?;
                if !re.is_match(&body) {
                    continue;
                }
            }
            let acc = docs.entry(doc).or_insert_with(|| DocAccum {
                seg_conjuncts: HashMap::new(),
                seg_scores: HashMap::new(),
                satisfied_conjuncts: 0,
                title_score: 0.0,
            });
            acc.seg_conjuncts.entry(seg_id).or_default();
            acc.seg_scores.entry(seg_id).or_insert(1.0);
        }
    }

    // 若同时存在正向 FTS 词项与 `regex:`，文档级校验至少有一段匹配正则
    if !terms.conjuncts.is_empty() {
        if let Some(re) = &terms.regex {
            let mut seg_stmt = catalog
                .db
                .prepare_cached("SELECT id, body FROM segments WHERE (doc = ?1 AND member_id IS NULL) OR member_id = ?1 ORDER BY id ASC")?;
            let mut regex_matched_segs: HashMap<i64, Vec<i64>> = HashMap::new();
            for &doc_id in docs.keys() {
                ensure!(!cancel.load(Ordering::Acquire), "正文查询已取消");
                let mut rows = seg_stmt.query([doc_id])?;
                let mut hits = Vec::new();
                while let Some(row) = rows.next()? {
                    let sid: i64 = row.get(0)?;
                    let body: String = row.get(1)?;
                    if re.is_match(&body) {
                        hits.push(sid);
                    }
                }
                if !hits.is_empty() {
                    regex_matched_segs.insert(doc_id, hits);
                }
            }
            docs.retain(|doc_id, acc| {
                if let Some(r_segs) = regex_matched_segs.get(doc_id) {
                    for &sid in r_segs {
                        acc.seg_scores.entry(sid).or_insert(0.5);
                        acc.seg_conjuncts.entry(sid).or_default();
                    }
                    true
                } else {
                    false
                }
            });
        }
    }

    let required_conjuncts = terms.conjuncts.len();
    let mut ranked: Vec<Ranked> = Vec::with_capacity(docs.len());

    for (doc, acc) in docs {
        if required_conjuncts > 0 && acc.satisfied_conjuncts < required_conjuncts {
            continue;
        }
        let mut seg_ids: Vec<i64> = acc.seg_scores.keys().copied().collect();
        seg_ids.sort_unstable();

        // 选取主段落：优先覆盖最多合取条件的段落（同段共现优先），再按段落得分高者优先
        let mut best_seg = seg_ids[0];
        let mut best_cov = 0_usize;
        let mut best_seg_score = f64::NEG_INFINITY;
        let mut doc_total_score = 0.0_f64;

        for &sid in &seg_ids {
            let cov = acc.seg_conjuncts.get(&sid).map_or(0, Vec::len);
            let s = acc.seg_scores.get(&sid).copied().unwrap_or(0.0);
            doc_total_score += s;
            let better = cov > best_cov
                || (cov == best_cov && s.total_cmp(&best_seg_score).is_gt())
                || (cov == best_cov && s.total_cmp(&best_seg_score).is_eq() && sid < best_seg);
            if better {
                best_seg = sid;
                best_cov = cov;
                best_seg_score = s;
            }
        }

        // 保留重复命中的有限加分，避免长公文、重复页眉等压倒更直接的匹配。
        if required_conjuncts > 0 {
            doc_total_score = best_seg_score
                + (doc_total_score - best_seg_score).clamp(0.0, 20.0) * 0.12
                + acc.title_score;
        }
        // 同段共现所有正条件时给予显著加权，使同段共现文档稳定排在跨段命中文档之前
        if required_conjuncts > 1 && best_cov >= required_conjuncts {
            doc_total_score += SAME_SEGMENT_COOCCUR_BONUS;
        }

        let hit_count = seg_ids.len();
        let mut matched_segments = Vec::with_capacity(hit_count.min(MAX_HIT_LOCATIONS));
        matched_segments.push(best_seg);
        for sid in seg_ids {
            if sid != best_seg && matched_segments.len() < MAX_HIT_LOCATIONS {
                matched_segments.push(sid);
            }
        }

        ranked.push(Ranked {
            doc,
            segment: best_seg,
            score: doc_total_score,
            window: None,
            hit_count,
            matched_segments,
        });
    }

    ranked.sort_by(|a, b| b.score.total_cmp(&a.score).then(a.doc.cmp(&b.doc)));
    let total = ranked.len();
    let result = match page {
        Some(opts) => ranked
            .into_iter()
            .skip(opts.offset)
            .take(opts.limit)
            .collect(),
        None => ranked,
    };
    Ok((total, result))
}

fn body_matches_any_group(body: &str, groups: &[Vec<String>]) -> bool {
    let tokens = tokenize(body);
    for group in groups {
        if group.is_empty() {
            continue;
        }
        if tokens.windows(group.len()).any(|slice| {
            slice
                .iter()
                .zip(group)
                .all(|(tok, term)| &tok.value == term)
        }) {
            return true;
        }
    }
    false
}

#[cfg(test)]
fn lexical_page(
    catalog: &Cached,
    terms: &Terms,
    filter: &DocFilter,
    options: &SearchOptions,
    cancel: &AtomicBool,
) -> Result<(usize, Vec<Ranked>)> {
    lexical_ranked(
        catalog,
        terms,
        filter,
        options.match_scope,
        Some(options),
        cancel,
    )
}

/// 两阶段量化语义检索：
/// - 当向量总数 ≤ 500 时直接全量 INT8 精排，保证小库 100% 精确；
/// - 当向量总数 > 500 时：阶段 1 扫描 64 字节 Binary 向量用硬件 POPCNT 筛出 Top-300 候选文档，
///   阶段 2 仅对候选文档解 INT8 计算精确点积重排。
fn semantic_ranked(
    catalog: &Cached,
    vectors: &[semantic::Window],
    filter: &DocFilter,
    cancel: &AtomicBool,
) -> Result<Vec<Ranked>> {
    if filter.is_impossible() {
        return Ok(Vec::new());
    }
    let queries: Vec<semantic::QueryEmbedding> = vectors
        .iter()
        .map(semantic::QueryEmbedding::from_window)
        .collect();
    if queries.is_empty() {
        return Ok(Vec::new());
    }
    let allowed = filter.allowed_doc_ids(&catalog.db)?;
    if allowed.as_ref().is_some_and(HashSet::is_empty) {
        return Ok(Vec::new());
    }

    let total_vectors: i64 = catalog
        .db
        .query_row("SELECT COUNT(*) FROM vectors", [], |r| r.get(0))?;
    if total_vectors == 0 {
        return Ok(Vec::new());
    }

    if (total_vectors as usize) <= SMALL_VECTOR_EXACT_THRESHOLD {
        // 小库直走全量 INT8 精排，100% 精确
        let mut stmt = catalog.db.prepare_cached(
            "SELECT COALESCE(s.member_id,v.doc) AS logical_doc, segment, start, end, int8_q, scale, offset
             FROM vectors v JOIN segments s ON s.id=v.segment
             ORDER BY logical_doc, segment, start",
        )?;
        let mut rows = stmt.query([])?;
        let mut winners = Vec::new();
        let mut current: Option<Ranked> = None;
        while let Some(row) = rows.next()? {
            ensure!(!cancel.load(Ordering::Acquire), "语义查询已取消");
            let doc: i64 = row.get(0)?;
            if allowed.as_ref().is_some_and(|set| !set.contains(&doc)) {
                continue;
            }
            let segment: i64 = row.get(1)?;
            let start: usize = row.get(2)?;
            let end: usize = row.get(3)?;
            let int8_blob = row.get_ref(4)?.as_blob()?;
            let scale = row.get::<_, f64>(5)? as f32;
            let offset = row.get::<_, f64>(6)? as f32;
            let score = semantic::dot_int8(int8_blob, scale, offset, &queries)?;
            let candidate = Ranked {
                doc,
                segment,
                score,
                window: Some((start, end)),
                hit_count: 1,
                matched_segments: vec![segment],
            };
            if let Some(best) = current.as_mut() {
                if candidate.doc == best.doc {
                    if candidate.score > best.score {
                        *best = candidate;
                    }
                    continue;
                }
            }
            winners.extend(current.replace(candidate));
        }
        winners.extend(current);
        winners.sort_unstable_by(|a, b| b.score.total_cmp(&a.score).then(a.doc.cmp(&b.doc)));
        return Ok(winners);
    }

    // 阶段 1：扫描紧凑 64 字节 Binary 向量，利用 u64::count_ones() 硬件 POPCNT 粗筛 Top-300 文档
    let mut stage1 = catalog
        .db
        .prepare_cached("SELECT COALESCE(s.member_id,v.doc), binary_q FROM vectors v JOIN segments s ON s.id=v.segment")?;
    let mut rows = stage1.query([])?;
    let mut doc_min_dist: HashMap<i64, u32> = HashMap::new();
    while let Some(row) = rows.next()? {
        ensure!(!cancel.load(Ordering::Acquire), "语义查询已取消");
        let doc: i64 = row.get(0)?;
        if allowed.as_ref().is_some_and(|set| !set.contains(&doc)) {
            continue;
        }
        let dist = semantic::min_binary_hamming(row.get_ref(1)?.as_blob()?, &queries)?;
        doc_min_dist
            .entry(doc)
            .and_modify(|cur| *cur = (*cur).min(dist))
            .or_insert(dist);
    }

    let mut candidates: Vec<(i64, u32)> = doc_min_dist.into_iter().collect();
    if candidates.len() > STAGE1_CANDIDATE_DOCS {
        candidates.select_nth_unstable_by(STAGE1_CANDIDATE_DOCS, |a, b| {
            a.1.cmp(&b.1).then(a.0.cmp(&b.0))
        });
        candidates.truncate(STAGE1_CANDIDATE_DOCS);
    }

    // 阶段 2：对 Top-300 候选文档取 INT8 量化向量做精确点积重排
    let mut stage2 = catalog.db.prepare_cached(
        "SELECT segment, start, end, int8_q, scale, offset
         FROM vectors v JOIN segments s ON s.id=v.segment
         WHERE (v.doc = ?1 AND s.member_id IS NULL) OR s.member_id = ?1
         ORDER BY segment, start",
    )?;
    let mut winners = Vec::with_capacity(candidates.len());
    for (doc, _) in candidates {
        ensure!(!cancel.load(Ordering::Acquire), "语义查询已取消");
        let mut vrows = stage2.query([doc])?;
        let mut best: Option<Ranked> = None;
        while let Some(row) = vrows.next()? {
            let segment: i64 = row.get(0)?;
            let start: usize = row.get(1)?;
            let end: usize = row.get(2)?;
            let int8_blob = row.get_ref(3)?.as_blob()?;
            let scale = row.get::<_, f64>(4)? as f32;
            let offset = row.get::<_, f64>(5)? as f32;
            let score = semantic::dot_int8(int8_blob, scale, offset, &queries)?;
            let item = Ranked {
                doc,
                segment,
                score,
                window: Some((start, end)),
                hit_count: 1,
                matched_segments: vec![segment],
            };
            if best.as_ref().is_none_or(|b| item.score > b.score) {
                best = Some(item);
            }
        }
        winners.extend(best);
    }
    winners.sort_unstable_by(|a, b| b.score.total_cmp(&a.score).then(a.doc.cmp(&b.doc)));
    Ok(winners)
}

#[cfg(test)]
fn semantic_page(
    catalog: &Cached,
    vectors: &[semantic::Window],
    filter: &DocFilter,
    options: &SearchOptions,
    cancel: &AtomicBool,
) -> Result<(usize, Vec<Ranked>)> {
    Ok(page_ranked(
        semantic_ranked(catalog, vectors, filter, cancel)?,
        options,
    ))
}

/// 检测当前策略授权的所有 `content_roots` 在线/离线状态。
fn inspect_content_roots_status(policy: &Policy) -> (Option<String>, Vec<String>, Vec<String>) {
    let mut online_roots = Vec::new();
    let mut offline_roots = Vec::new();
    for scope in &policy.settings.content_roots {
        let root_path = Path::new(&scope.path);
        let is_online = xs_platform::validate_local_path(root_path, false).is_ok()
            && fs::metadata(root_path).is_ok_and(|meta| meta.is_dir());
        if is_online {
            online_roots.push(scope.path.clone());
        } else {
            offline_roots.push(scope.path.clone());
        }
    }
    let scope_state = if offline_roots.is_empty() {
        Some("online".to_owned())
    } else if online_roots.is_empty() {
        Some("all_offline".to_owned())
    } else {
        Some("partial_offline".to_owned())
    };
    (scope_state, online_roots, offline_roots)
}

/// 在分页切片之前完成失效/失权实时核验，保证翻页不漏不重、前页失效时仍可顺延填满本页。
fn collect_hits(
    catalog: &Cached,
    terms: &Terms,
    ranking: Ranking,
    policy: &Policy,
    dir: &Path,
    options: &SearchOptions,
    cancel: &AtomicBool,
) -> Result<(SearchResponse, Vec<PathBuf>)> {
    let (scope_state, online_roots, offline_roots) = inspect_content_roots_status(policy);
    let mut response = SearchResponse {
        generation: catalog.generation,
        mode: ranking.mode,
        indexed_total: ranking.total,
        omitted_stale: 0,
        hits: Vec::with_capacity(options.limit.min(ranking.ranked.len())),
        scope_state,
        online_roots,
        offline_roots,
        scope_token: catalog.scope_token.clone(),
        settings_revision: policy.revision,
        catalog_revision: catalog.revision,
    };
    let member_table = crate::archive_members::table_available(&catalog.db)?;
    let member_join = if member_table {
        crate::archive_members::LEFT_JOIN
    } else {
        ""
    };
    let gov_columns = [
        "doc_no",
        "issuer",
        "recipients",
        "doc_date",
        "urgency",
        "title",
        "sensitivity",
        "sensitivity_evidence",
    ]
    .map(|column| crate::archive_members::gov_field(column, member_table));
    let warning_column = if crate::table_has_column(&catalog.db, "documents", "partial_warning")? {
        "NULLIF(d.partial_warning, '')"
    } else {
        "NULL"
    };
    let sql = format!(
        "SELECT d.path, d.revision, s.location, s.body, {}, {warning_column}
         FROM segments s JOIN documents d ON d.id = s.doc
         {member_join}
         WHERE s.id = ?1",
        gov_columns.join(", ")
    );
    let mut details = catalog.db.prepare_cached(&sql)?;
    let mut seg_loc = catalog
        .db
        .prepare_cached("SELECT location FROM segments WHERE id = ?1")?;

    // 同一压缩包内有多个成员命中时，对同一物理外层路径的授权与修订核验按路径缓存，避免重复 stat。
    let mut path_validity_cache: HashMap<String, bool> = HashMap::new();
    let mut missing_paths = Vec::new();
    let mut valid_seen = 0_usize;
    let mut exhausted = true;

    for ranked in ranking.ranked {
        if response.hits.len() >= options.limit {
            exhausted = false;
            break;
        }
        ensure!(!cancel.load(Ordering::Acquire), "正文查询已取消");
        let (path, revision_json, location_json, body, gov_meta, partial_warning): (
            String,
            String,
            String,
            String,
            GovMeta,
            Option<String>,
        ) = details.query_row(params![ranked.segment], |row| {
            let sensitivity_str: Option<String> = row.get(10)?;
            let meta = GovMeta {
                doc_no: row.get(4)?,
                issuer: row.get(5)?,
                recipients: row.get(6)?,
                doc_date: row.get(7)?,
                urgency: row.get(8)?,
                title: row.get(9)?,
                sensitivity: sensitivity_str
                    .as_deref()
                    .map_or(SensitivityLevel::None, SensitivityLevel::from_db),
                sensitivity_evidence: row.get(11)?,
            };
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                meta,
                row.get(12)?,
            ))
        })?;
        let revision: FileRevision = serde_json::from_str(&revision_json)?;
        let is_valid = if let Some(&cached) = path_validity_cache.get(&path) {
            cached
        } else {
            let file = Path::new(&path);
            let ok = if policy.allows(dir, file)? {
                match FileRevision::at_path(file) {
                    Ok(current) => current == revision,
                    Err(PlatformError::Io { source, .. })
                        if source.kind() == ErrorKind::NotFound =>
                    {
                        if missing_paths.len() < stale_hints::MAX_STALE_HINTS
                            && path_matches_any_prefix(&path, &response.online_roots)
                            && !path_matches_any_prefix(&path, &response.offline_roots)
                        {
                            missing_paths.push(file.to_path_buf());
                        }
                        false
                    }
                    Err(_) => false,
                }
            } else {
                false
            };
            path_validity_cache.insert(path.clone(), ok);
            ok
        };
        if !is_valid {
            response.omitted_stale += 1;
            continue;
        }
        valid_seen += 1;
        if valid_seen <= options.offset {
            continue;
        }
        let body = match ranked.window {
            Some((start, end)) => body.get(start..end).context("正文库向量分窗位置无效")?,
            None => &body,
        };
        let (snippet, highlights) = if body.is_empty() && ranked.doc < 0 {
            ("仅命中包内文件名，正文未收录".to_owned(), Vec::new())
        } else {
            terms.snippet(body)
        };
        let primary_location: crate::Location = serde_json::from_str(&location_json)?;

        let mut all_locations =
            Vec::with_capacity(ranked.matched_segments.len().min(MAX_HIT_LOCATIONS));
        for &sid in ranked.matched_segments.iter().take(MAX_HIT_LOCATIONS) {
            if sid == ranked.segment {
                all_locations.push(primary_location.clone());
            } else if let Ok(loc_str) = seg_loc.query_row(params![sid], |r| r.get::<_, String>(0)) {
                if let Ok(loc) = serde_json::from_str::<crate::Location>(&loc_str) {
                    all_locations.push(loc);
                }
            }
        }
        if all_locations.is_empty() {
            all_locations.push(primary_location.clone());
        }

        response.hits.push(ContentHit {
            path,
            partial_warning,
            location: primary_location,
            snippet,
            highlights,
            score: ranked.score,
            hit_count: ranked.hit_count.max(1),
            all_locations,
            gov: (!gov_meta.is_empty()).then_some(gov_meta),
            revision,
        });
    }
    response.indexed_total = if exhausted {
        valid_seen
    } else {
        ranking.total.saturating_sub(response.omitted_stale)
    };
    Ok((response, missing_paths))
}

#[derive(Debug)]
struct Token {
    value: String,
    start: usize,
    end: usize,
    is_han: bool,
}

impl Token {
    // NFKC 会把“㍿”等一个原文字素展开成多个汉字。它们共用原始字节区间，
    // 逻辑上相邻，原文中没有间隙。保留原始坐标才能将整组命中高亮到同一个字素。
    fn touches(&self, next: &Self) -> bool {
        self.end >= next.start
    }

    fn gap_to<'a>(&self, next: &Self, text: &'a str) -> &'a str {
        &text[self.end.min(next.start)..next.start]
    }
}

fn is_han(c: char) -> bool {
    matches!(
        c,
        '\u{3400}'..='\u{4dbf}'
            | '\u{4e00}'..='\u{9fff}'
            | '\u{f900}'..='\u{faff}'
            | '\u{20000}'..='\u{2ffff}'
            | '\u{30000}'..='\u{323af}'
    )
}

fn tokenize(text: &str) -> Vec<Token> {
    let mut result = Vec::new();
    let mut current: Option<Token> = None;
    for (start, grapheme) in text.grapheme_indices(true) {
        let end = start + grapheme.len();
        for ch in grapheme.nfkc().flat_map(char::to_lowercase) {
            if is_han(ch)
                || !(ch.is_alphanumeric() || unicode_normalization::char::is_combining_mark(ch))
            {
                result.extend(current.take());
                if is_han(ch) {
                    result.push(Token {
                        value: ch.to_string(),
                        start,
                        end,
                        is_han: true,
                    });
                }
            } else {
                let token = current.get_or_insert_with(|| Token {
                    value: String::new(),
                    start,
                    end,
                    is_han: false,
                });
                token.value.push(ch);
                token.end = end;
            }
        }
    }
    result.extend(current);
    result
}

fn is_inline_cjk_space(c: char) -> bool {
    matches!(c, ' ' | '\u{3000}' | '\u{00A0}')
}

/// 判断两个相邻汉字之间的原文间隔是否为 1–3 个内联排版空白符（严格排除换行、制表符与标点）。
fn is_valid_han_gap(gap: &str) -> bool {
    if gap.is_empty() {
        return false;
    }
    let mut count = 0_usize;
    for ch in gap.chars() {
        if !is_inline_cjk_space(ch) {
            return false;
        }
        count += 1;
        if count > 3 {
            return false;
        }
    }
    (1..=3).contains(&count)
}

/// 判断间隔是否为显著的中文排版对齐空白（2–3 个半角空格，或 1–3 个全角空格/不换行空格），
/// 用于识别句中内嵌的排版加空格两字人名/词组（如 `以及陆  微同志`、`通　知`），同时避免误拼普通单空格分隔的双词（如 `张三 李四`）。
fn is_strong_cjk_padding_gap(gap: &str) -> bool {
    if !is_valid_han_gap(gap) {
        return false;
    }
    let char_count = gap.chars().count();
    char_count >= 2 || gap.contains('\u{3000}') || gap.contains('\u{00A0}')
}

/// 政务双通道中文索引分词：
/// - 通道 1（有序位置流）：保留全部单字与拉丁/数字词项的原始顺序，确保精确短语和 `NEAR/N` 距离正确；
/// - 通道 2（加速词项流）：补充相邻 CJK 2-gram、同段同行内由 1–3 个内联空白隔开的 2–4 字排版空格汉字词元
///   （如 `陆  微` -> `陆微`、`陈 知 远` -> `陈知`/`知远`/`陈知远`，绝不跨行或跨单元格拼接）、
///   高频政务复合词及发文字号归一化 token。
pub(crate) fn index_text(text: &str) -> String {
    let tokens = tokenize(text);
    if tokens.is_empty() {
        return String::new();
    }

    let mut out = String::with_capacity(text.len() * 2);
    // 通道 1：有序单字/词项流
    for (idx, tok) in tokens.iter().enumerate() {
        if idx > 0 {
            out.push(' ');
        }
        out.push_str(&tok.value);
    }

    // 通道 2：去重后的 CJK 2-gram + 排版空格折叠词元 + 常见政务词 + 归一化发文字号
    let mut extras: HashSet<String> = HashSet::new();
    let mut push_extra = |token: String| {
        if !token.is_empty() && extras.insert(token.clone()) {
            out.push(' ');
            out.push_str(&token);
        }
    };

    for pair in tokens.windows(2) {
        if pair[0].is_han && pair[1].is_han && pair[0].touches(&pair[1]) {
            let mut bigram = String::with_capacity(pair[0].value.len() + pair[1].value.len());
            bigram.push_str(&pair[0].value);
            bigram.push_str(&pair[1].value);
            push_extra(bigram);
        }
    }

    // 中文排版空格归一化：
    // 仅识别同段同行内、由 1–3 个内联空白符（ASCII 空格、全角空格、NBSP）隔开的 2–4 个孤立单汉字序列
    // （如 `陆  微`、`陈 知 远`、`欧 阳 修 明`），绝不跨换行/制表符/标点拼接，也不拼接两个紧邻词（如 `张三 李四`）。
    let is_isolated_han = |idx: usize| -> bool {
        if !tokens[idx].is_han {
            return false;
        }
        let prev_touching =
            idx > 0 && tokens[idx - 1].is_han && tokens[idx - 1].touches(&tokens[idx]);
        let next_touching = idx + 1 < tokens.len()
            && tokens[idx + 1].is_han
            && tokens[idx].touches(&tokens[idx + 1]);
        !prev_touching && !next_touching
    };

    let mut idx = 0;
    while idx < tokens.len() {
        if !is_isolated_han(idx) {
            idx += 1;
            continue;
        }
        let mut end_idx = idx;
        while end_idx + 1 < tokens.len() && is_isolated_han(end_idx + 1) {
            let gap = tokens[end_idx].gap_to(&tokens[end_idx + 1], text);
            if is_valid_han_gap(gap) {
                end_idx += 1;
            } else {
                break;
            }
        }
        let run_len = end_idx - idx + 1;
        if (2..=4).contains(&run_len) {
            let run = &tokens[idx..=end_idx];
            for pair in run.windows(2) {
                let mut bigram = String::with_capacity(pair[0].value.len() + pair[1].value.len());
                bigram.push_str(&pair[0].value);
                bigram.push_str(&pair[1].value);
                push_extra(bigram);
            }
            let mut joined = String::with_capacity(run_len * 3);
            for tok in run {
                joined.push_str(&tok.value);
            }
            push_extra(joined);
        }
        idx = end_idx + 1;
    }

    // 句中内嵌的中文排版对齐空白（2–3 半角空格或全角/不换行空格，如 `以及陆  微同志`、`通　知`），
    // 以及公文称谓前后单半角空格隔开的两字人名（如 `关于陆 微同志`、`任命王 伟主任`）：
    // 补充跨该对齐空白的折叠 2-gram，同时严格不跨换行/制表符/标点，且绝不误拼普通单空格分隔双词（如 `张三 李四`）。
    const NAME_HONORIFIC_SUFFIXES: &[&str] = &[
        "同志", "主任", "书记", "局长", "处长", "科长", "部长", "委员", "代表", "先生", "女士",
        "经理", "院长", "校长", "老师", "教授",
    ];
    for (pair_idx, pair) in tokens.windows(2).enumerate() {
        if pair[0].is_han && pair[1].is_han {
            let gap = pair[0].gap_to(&pair[1], text);
            let followed_by_honorific = gap == " "
                && NAME_HONORIFIC_SUFFIXES
                    .iter()
                    .any(|suf| text[pair[1].end..].starts_with(suf));
            let isolated_pair = pair_idx == 0
                || !(tokens[pair_idx - 1].is_han && tokens[pair_idx - 1].touches(&pair[0]));
            let next_free = pair_idx + 2 >= tokens.len()
                || !(tokens[pair_idx + 2].is_han && pair[1].touches(&tokens[pair_idx + 2]));
            if is_strong_cjk_padding_gap(gap)
                || followed_by_honorific
                || (gap == " " && isolated_pair && next_free)
            {
                let mut bigram = String::with_capacity(pair[0].value.len() + pair[1].value.len());
                bigram.push_str(&pair[0].value);
                bigram.push_str(&pair[1].value);
                push_extra(bigram);
            }
        }
    }

    for &term in GOV_COMPOUND_TERMS {
        if text.contains(term) {
            push_extra(term.to_owned());
        }
    }

    // 归一化文号 token（如 国发[2026]15号 -> 国发202615号），屏蔽括号样式差异
    if let Some(doc_no) = gov::normalize_doc_no(text) {
        let compact = doc_no.replace(['〔', '〕'], "");
        push_extra(compact);
    }

    out
}

/// 将单个词项转为利用双通道索引的高效 FTS5 匹配子句。
fn encode_term_for_fts(raw: &str, tokens: &[Token], force_channel1_phrase: bool) -> String {
    if tokens.is_empty() {
        return String::new();
    }
    if force_channel1_phrase {
        let seq = tokens
            .iter()
            .map(|t| t.value.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        return format!("\"{seq}\"");
    }

    // 发文字号完整查询时优先用归一化无括号 token，并联合通道 1 顺序短语，避免同段多个文号漏检
    if let Some(doc_no) = gov::normalize_doc_no(raw) {
        let compact = doc_no.replace(['〔', '〕'], "");
        if !compact.is_empty() {
            let exact = tokens
                .iter()
                .map(|t| t.value.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            return format!("(\"{compact}\" OR \"{exact}\")");
        }
    }

    let all_han = tokens.iter().all(|t| t.is_han);
    let contiguous_han = tokens.windows(2).all(|pair| pair[0].touches(&pair[1]));
    if all_han && contiguous_han {
        if tokens.len() == 1 {
            return format!("\"{}\"", tokens[0].value);
        }
        if tokens.len() == 2 {
            // 2 字连续中文词直接命中通道 2 的 2-gram 倒排项，避免双单字短语对齐
            return format!("\"{}{}\"", tokens[0].value, tokens[1].value);
        }
        // 3+ 字连续中文词：先用所有 2-gram 快速求交过滤，再用通道 1 校验精确邻接顺序
        let mut parts = Vec::with_capacity(tokens.len());
        for pair in tokens.windows(2) {
            parts.push(format!("\"{}{}\"", pair[0].value, pair[1].value));
        }
        let exact = tokens
            .iter()
            .map(|t| t.value.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        parts.push(format!("\"{exact}\""));
        return format!("({})", parts.join(" AND "));
    }

    let exact = tokens
        .iter()
        .map(|t| t.value.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    format!("\"{exact}\"")
}

#[derive(Debug)]
enum QueryPiece {
    Word(String),
    Quoted(String),
}

fn split_query_pieces(query: &str) -> Result<Vec<QueryPiece>> {
    let mut pieces = Vec::new();
    let mut chars = query.chars().peekable();
    while let Some(&ch) = chars.peek() {
        if ch.is_whitespace() {
            chars.next();
            continue;
        }
        if ch == '"' {
            chars.next();
            let mut phrase = String::new();
            let mut closed = false;
            for c in chars.by_ref() {
                if c == '"' {
                    closed = true;
                    break;
                }
                phrase.push(c);
            }
            ensure!(closed, "正文查询中的双引号未闭合");
            if !phrase.trim().is_empty() {
                pieces.push(QueryPiece::Quoted(phrase));
            }
            continue;
        }
        // 支持 `-"短语"` 或 `regex:"..."`
        let mut word = String::new();
        while let Some(&c) = chars.peek() {
            if c.is_whitespace() {
                break;
            }
            if c == '"' {
                chars.next();
                let mut inner = String::new();
                let mut closed = false;
                for qc in chars.by_ref() {
                    if qc == '"' {
                        closed = true;
                        break;
                    }
                    inner.push(qc);
                }
                ensure!(closed, "正文查询中的双引号未闭合");
                word.push('"');
                word.push_str(&inner);
                word.push('"');
                break;
            }
            word.push(c);
            chars.next();
        }
        if !word.is_empty() {
            pieces.push(QueryPiece::Word(word));
        }
    }
    Ok(pieces)
}

#[derive(Debug)]
enum ExprToken {
    Term {
        raw: String,
        tokens: Vec<Token>,
        quoted: bool,
    },
    And,
    Or,
    Not,
    Near(u32),
}

#[derive(Clone, Debug)]
struct FtsAtom {
    fts_clause: String,
    exact_han: Option<String>,
    /// 若该原子来自用户显式双引号短语，记录规范化词项序列与是否全汉字，用于过滤跨标点/跨换行假阳性。
    quoted_phrase: Option<(Vec<String>, bool)>,
}

#[derive(Clone, Debug)]
struct Conjunct {
    alternatives: Vec<FtsAtom>,
}

impl Conjunct {
    fn fts_expression(&self) -> String {
        if self.alternatives.len() == 1 {
            self.alternatives[0].fts_clause.clone()
        } else {
            let joined = self
                .alternatives
                .iter()
                .map(|a| a.fts_clause.as_str())
                .collect::<Vec<_>>()
                .join(" OR ");
            format!("({joined})")
        }
    }

    fn exact_han_terms(&self) -> Vec<String> {
        self.alternatives
            .iter()
            .filter_map(|a| a.exact_han.clone())
            .collect()
    }

    fn has_quoted_phrase(&self) -> bool {
        self.alternatives.iter().any(|a| a.quoted_phrase.is_some())
    }

    /// 校验当前 `Conjunct`（内部为 OR）在给定段落/成员名/外层归档名中是否满足其显式双引号短语边界。
    fn matches_quoted_in_segment(
        &self,
        body: &str,
        location_json: Option<&str>,
        doc_path: &str,
    ) -> bool {
        // 只要 OR 分支中有任一非引号分支，或有任一引号分支通过原文边界校验即放行。
        self.alternatives
            .iter()
            .any(|atom| match &atom.quoted_phrase {
                None => true,
                Some((seq, all_han)) => {
                    text_matches_quoted_phrase(body, seq, *all_han)
                        || location_json
                            .is_some_and(|loc| text_matches_quoted_phrase(loc, seq, *all_han))
                        || Path::new(doc_path)
                            .file_name()
                            .and_then(|n| n.to_str())
                            .is_some_and(|name| text_matches_quoted_phrase(name, seq, *all_han))
                }
            })
    }
}

/// 校验原文是否真正包含连续的双引号短语，严格拒绝跨标点、跨换行及普通双词单空格误拼（如 `"三李"` 命中 `张三 李四`）。
fn text_matches_quoted_phrase(text: &str, seq: &[String], all_han: bool) -> bool {
    if seq.is_empty() {
        return true;
    }
    let tokens = tokenize(text);
    if tokens.len() < seq.len() {
        return false;
    }
    const NAME_HONORIFIC_SUFFIXES: &[&str] = &[
        "同志", "主任", "书记", "局长", "处长", "科长", "部长", "委员", "代表", "先生", "女士",
        "经理", "院长", "校长", "老师", "教授",
    ];
    for start in 0..=tokens.len() - seq.len() {
        let slice = &tokens[start..start + seq.len()];
        if !slice.iter().zip(seq).all(|(tok, q)| &tok.value == q) {
            continue;
        }
        let mut gaps_ok = true;
        for (offset, pair) in slice.windows(2).enumerate() {
            let gap = pair[0].gap_to(&pair[1], text);
            if gap.is_empty() {
                continue;
            }
            if all_han {
                if !is_valid_han_gap(gap) {
                    gaps_ok = false;
                    break;
                }
                // 单半角空格仅在排版对齐（2+空格/全角空格）、称谓前缀或非双词粘连边界时放行，
                // 彻底拦截 `"三李"` 误命中 `张三 李四`。
                if !is_strong_cjk_padding_gap(gap) {
                    let abs_idx = start + offset;
                    let prev_touching = abs_idx > 0
                        && tokens[abs_idx - 1].is_han
                        && tokens[abs_idx - 1].touches(&pair[0]);
                    let next_touching = abs_idx + 2 < tokens.len()
                        && tokens[abs_idx + 2].is_han
                        && pair[1].touches(&tokens[abs_idx + 2]);
                    let followed_by_honorific = NAME_HONORIFIC_SUFFIXES
                        .iter()
                        .any(|suf| text[pair[1].end..].starts_with(suf));
                    if prev_touching && next_touching && !followed_by_honorific {
                        gaps_ok = false;
                        break;
                    }
                }
            } else {
                // 非纯汉字短语允许常规空白或连字符，但拒绝跨换行和句子标点。
                if gap.chars().any(|c| {
                    matches!(
                        c,
                        '\n' | '\r'
                            | '\t'
                            | ','
                            | '，'
                            | '。'
                            | '；'
                            | ';'
                            | '：'
                            | ':'
                            | '!'
                            | '！'
                            | '?'
                            | '？'
                            | '、'
                    )
                }) {
                    gaps_ok = false;
                    break;
                }
            }
        }
        if gaps_ok {
            return true;
        }
    }
    false
}

fn extract_exact_han_term(tokens: &[Token]) -> Option<String> {
    if tokens.len() >= 2
        && tokens.iter().all(|t| t.is_han)
        && tokens.windows(2).all(|p| p[0].touches(&p[1]))
    {
        let mut s = String::with_capacity(tokens.len() * 3);
        for tok in tokens {
            s.push_str(&tok.value);
        }
        Some(s)
    } else {
        None
    }
}

struct Terms {
    /// 正向高亮词组列表（单字/词项序列，以及是否为原始连续纯汉字词——若是则高亮只允许紧邻或 1–3 内联空格）。
    groups: Vec<(Vec<String>, bool)>,
    /// 排除词组（用于纯过滤或无正向 FTS 项时的二次核验）。
    excluded_groups: Vec<Vec<String>>,
    /// 编译好的安全 FTS5 MATCH 表达式（段落级，为空表示纯结构化/正则查询）。
    expression: String,
    /// 文档级查询合取条件列表（每个 `Conjunct` 内部为 `OR`，各项之间为 `AND`）。
    conjuncts: Vec<Conjunct>,
    /// 文档级排除原子列表（任意段落命中即排除整篇文档）。
    excluded_atoms: Vec<FtsAtom>,
    /// 查询中的连续多字中文正词（用于在原文精确连续匹配与带空格排版匹配间提升精确匹配排序权重）。
    exact_han_terms: Vec<String>,
    /// 用户显式双引号短语列表（用于复核原文连续边界，消除跨标点/跨换行假阳性）。
    quoted_phrases: Vec<(Vec<String>, bool)>,
    /// 提取出的纯语义查询文本（剥离结构化前缀与操作符）。
    semantic_text: String,
    ext_filters: Vec<String>,
    doc_no_filter: Option<String>,
    issuer_filter: Option<String>,
    doc_date_from: Option<String>,
    doc_date_to: Option<String>,
    urgency_filter: Option<String>,
    sensitivity_filter: Option<Vec<SensitivityLevel>>,
    regex: Option<Regex>,
    /// 从原始查询串中提取并经 `xs_query::Query::parse` 校验的文件属性过滤器（`size:`/`dm:`/`dc:`）。
    file_query: Option<xs_query::Query>,
}

impl Terms {
    fn parse(query: &str) -> Result<Self> {
        ensure!(query.len() <= MAX_QUERY_BYTES, "正文查询超出长度限制");
        let pieces = split_query_pieces(query)?;

        let mut ext_filters = Vec::new();
        let mut doc_no_filter = None;
        let mut issuer_filter = None;
        let mut doc_date_from = None;
        let mut doc_date_to = None;
        let mut urgency_filter = None;
        let mut sensitivity_filter = None;
        let mut regex: Option<Regex> = None;
        let mut file_filter_parts: Vec<String> = Vec::new();

        let mut expr_tokens: Vec<ExprToken> = Vec::new();
        let mut semantic_parts: Vec<String> = Vec::new();
        let mut term_count: usize = 0;

        for piece in pieces {
            match piece {
                QueryPiece::Quoted(phrase) => {
                    let toks = tokenize(&phrase);
                    if !toks.is_empty() {
                        term_count += toks.len();
                        semantic_parts.push(phrase.clone());
                        expr_tokens.push(ExprToken::Term {
                            raw: phrase,
                            tokens: toks,
                            quoted: true,
                        });
                    }
                }
                QueryPiece::Word(word) => {
                    if word.eq_ignore_ascii_case("AND") {
                        expr_tokens.push(ExprToken::And);
                        continue;
                    }
                    if word.eq_ignore_ascii_case("OR") || word == "|" {
                        expr_tokens.push(ExprToken::Or);
                        continue;
                    }
                    if word.eq_ignore_ascii_case("NOT") {
                        expr_tokens.push(ExprToken::Not);
                        continue;
                    }
                    if let Some(dist) = parse_near_operator(&word) {
                        expr_tokens.push(ExprToken::Near(dist));
                        continue;
                    }
                    if let Some(mut file_expr) = split_file_filter_word(&word) {
                        if matches!(expr_tokens.last(), Some(ExprToken::Not)) {
                            expr_tokens.pop();
                            if !file_expr.starts_with('!') {
                                file_expr.insert(0, '!');
                            }
                        }
                        file_filter_parts.push(file_expr);
                        continue;
                    }
                    if let Some((prefix, val)) = split_filter_prefix(&word) {
                        let clean_val = val.trim_matches('"');
                        match prefix {
                            "ext" => {
                                for e in clean_val.split([',', ';']) {
                                    let ext = e.trim().trim_start_matches('.').to_ascii_lowercase();
                                    if !ext.is_empty() && !ext_filters.contains(&ext) {
                                        ext_filters.push(ext);
                                    }
                                }
                            }
                            "docno" => {
                                if !clean_val.is_empty() {
                                    let norm = normalize_docno_filter(clean_val);
                                    doc_no_filter = Some(norm);
                                }
                            }
                            "issuer" => {
                                if !clean_val.is_empty() {
                                    issuer_filter = Some(clean_val.to_owned());
                                }
                            }
                            "docdate" => {
                                let (from, to) = parse_date_range(clean_val)?;
                                doc_date_from = from;
                                doc_date_to = to;
                            }
                            "urgency" => {
                                if !clean_val.is_empty() {
                                    urgency_filter = Some(clean_val.to_owned());
                                }
                            }
                            "secret" => {
                                let levels = SensitivityLevel::from_query_filter(clean_val)
                                    .with_context(|| {
                                        format!("无法识别的密级过滤值：{clean_val}")
                                    })?;
                                sensitivity_filter = Some(levels);
                            }
                            "regex" => {
                                ensure!(!clean_val.is_empty(), "regex 过滤表达式不能为空");
                                let compiled = RegexBuilder::new(clean_val)
                                    .size_limit(1 << 20)
                                    .build()
                                    .context("正文查询中的正则表达式无效")?;
                                regex = Some(compiled);
                            }
                            _ => unreachable!(),
                        }
                        continue;
                    }

                    // 处理 `-排除词` 或 `-"排除短语"`
                    if let Some(rest) = word.strip_prefix('-') {
                        let clean = rest.trim_matches('"');
                        let toks = tokenize(clean);
                        if !toks.is_empty() {
                            term_count += toks.len();
                            expr_tokens.push(ExprToken::Not);
                            expr_tokens.push(ExprToken::Term {
                                raw: clean.to_owned(),
                                tokens: toks,
                                quoted: rest.starts_with('"'),
                            });
                            continue;
                        }
                    }

                    let toks = tokenize(&word);
                    if !toks.is_empty() {
                        term_count += toks.len();
                        semantic_parts.push(word.clone());
                        expr_tokens.push(ExprToken::Term {
                            raw: word,
                            tokens: toks,
                            quoted: false,
                        });
                    }
                }
            }
        }

        let file_query = if file_filter_parts.is_empty() {
            None
        } else {
            let joined = file_filter_parts.join(" ");
            Some(
                xs_query::Query::parse(&joined)
                    .map_err(|err| anyhow!("文件属性过滤表达式无效：{err}"))?,
            )
        };

        let has_filter = !ext_filters.is_empty()
            || doc_no_filter.is_some()
            || issuer_filter.is_some()
            || doc_date_from.is_some()
            || doc_date_to.is_some()
            || urgency_filter.is_some()
            || sensitivity_filter.is_some()
            || regex.is_some()
            || file_query.is_some();

        ensure!(
            term_count <= MAX_QUERY_TERMS && (term_count >= 1 || has_filter),
            "正文查询应包含 1–128 个词项"
        );

        let mut groups = Vec::new();
        let mut excluded_groups = Vec::new();
        let mut fts_parts: Vec<String> = Vec::new();
        let mut conjuncts: Vec<Conjunct> = Vec::new();
        let mut excluded_atoms: Vec<FtsAtom> = Vec::new();
        let mut exact_han_terms: Vec<String> = Vec::new();
        let mut quoted_phrases: Vec<(Vec<String>, bool)> = Vec::new();
        let mut pending_op: Option<&'static str> = None;
        let mut pending_not = false;

        let mut i = 0;
        while i < expr_tokens.len() {
            match &expr_tokens[i] {
                ExprToken::And => {
                    pending_op = Some("AND");
                    i += 1;
                }
                ExprToken::Or => {
                    pending_op = Some("OR");
                    i += 1;
                }
                ExprToken::Not => {
                    pending_not = true;
                    i += 1;
                }
                ExprToken::Near(_) => {
                    bail!("NEAR/N 操作符前缺少左侧词项");
                }
                ExprToken::Term {
                    raw,
                    tokens,
                    quoted,
                } => {
                    // 检测 `A NEAR/N B` 二元临近查询（始终在单段内计算）
                    if i + 2 < expr_tokens.len() {
                        if let (
                            ExprToken::Near(dist),
                            ExprToken::Term {
                                tokens: rhs_tokens, ..
                            },
                        ) = (&expr_tokens[i + 1], &expr_tokens[i + 2])
                        {
                            let lhs_phrase = encode_term_for_fts(raw, tokens, true);
                            let rhs_phrase = encode_term_for_fts("", rhs_tokens, true);
                            let near_expr = format!("NEAR({lhs_phrase} {rhs_phrase}, {dist})");
                            if !fts_parts.is_empty() {
                                fts_parts.push(pending_op.unwrap_or("AND").to_owned());
                            }
                            fts_parts.push(near_expr.clone());
                            let atom = FtsAtom {
                                fts_clause: near_expr,
                                exact_han: None,
                                quoted_phrase: None,
                            };
                            if pending_op == Some("OR") {
                                if let Some(last) = conjuncts.last_mut() {
                                    last.alternatives.push(atom);
                                } else {
                                    conjuncts.push(Conjunct {
                                        alternatives: vec![atom],
                                    });
                                }
                            } else {
                                conjuncts.push(Conjunct {
                                    alternatives: vec![atom],
                                });
                            }
                            let lhs_strict = extract_exact_han_term(tokens).is_some();
                            let rhs_strict = extract_exact_han_term(rhs_tokens).is_some();
                            groups.push((
                                tokens.iter().map(|t| t.value.clone()).collect(),
                                lhs_strict,
                            ));
                            groups.push((
                                rhs_tokens.iter().map(|t| t.value.clone()).collect(),
                                rhs_strict,
                            ));
                            pending_op = None;
                            pending_not = false;
                            i += 3;
                            continue;
                        }
                    }

                    let values: Vec<String> = tokens.iter().map(|t| t.value.clone()).collect();
                    let clause = encode_term_for_fts(raw, tokens, *quoted);
                    let exact_han = extract_exact_han_term(tokens);
                    let all_han = !tokens.is_empty() && tokens.iter().all(|t| t.is_han);
                    let quoted_phrase =
                        (*quoted && tokens.len() >= 2).then(|| (values.clone(), all_han));
                    if pending_not {
                        excluded_groups.push(values);
                        excluded_atoms.push(FtsAtom {
                            fts_clause: clause.clone(),
                            exact_han: None,
                            quoted_phrase: None,
                        });
                        if !fts_parts.is_empty() {
                            fts_parts.push("NOT".to_owned());
                            fts_parts.push(clause);
                        }
                        pending_not = false;
                        pending_op = None;
                    } else {
                        let strict_han = exact_han.is_some();
                        groups.push((values, strict_han));
                        if let Some(han) = &exact_han {
                            if !exact_han_terms.contains(han) {
                                exact_han_terms.push(han.clone());
                            }
                        }
                        if let Some(ref qp) = quoted_phrase {
                            quoted_phrases.push(qp.clone());
                        }
                        let atom = FtsAtom {
                            fts_clause: clause.clone(),
                            exact_han,
                            quoted_phrase,
                        };
                        if pending_op == Some("OR") {
                            if let Some(last) = conjuncts.last_mut() {
                                last.alternatives.push(atom);
                            } else {
                                conjuncts.push(Conjunct {
                                    alternatives: vec![atom],
                                });
                            }
                        } else {
                            conjuncts.push(Conjunct {
                                alternatives: vec![atom],
                            });
                        }
                        if !fts_parts.is_empty() {
                            fts_parts.push(pending_op.unwrap_or("AND").to_owned());
                        }
                        fts_parts.push(clause);
                        pending_op = None;
                    }
                    i += 1;
                }
            }
        }

        // 统一 Segment 与 Document 作用域的布尔优先级：用带括号合取式生成 FTS5 表达式，
        // 使 `A OR B C` 始终等价于 `(A OR B) AND C` 而不会在 SQLite 中分裂为 `A OR (B AND C)`。
        let expression = if conjuncts.is_empty() {
            fts_parts.join(" ")
        } else {
            let mut expr = conjuncts
                .iter()
                .map(Conjunct::fts_expression)
                .collect::<Vec<_>>()
                .join(" AND ");
            for exc in &excluded_atoms {
                expr.push_str(" NOT ");
                expr.push_str(&exc.fts_clause);
            }
            expr
        };
        Ok(Self {
            groups,
            excluded_groups,
            expression,
            conjuncts,
            excluded_atoms,
            exact_han_terms,
            quoted_phrases,
            semantic_text: semantic_parts.join(" "),
            ext_filters,
            doc_no_filter,
            issuer_filter,
            doc_date_from,
            doc_date_to,
            urgency_filter,
            sensitivity_filter,
            regex,
            file_query,
        })
    }

    fn conjuncts_match_quoted_in_segment(
        &self,
        body: &str,
        location_json: Option<&str>,
        doc_path: &str,
    ) -> bool {
        self.conjuncts
            .iter()
            .filter(|c| c.has_quoted_phrase())
            .all(|c| c.matches_quoted_in_segment(body, location_json, doc_path))
    }

    fn snippet(&self, body: &str) -> (String, Vec<Highlight>) {
        let tokens = tokenize(body);
        let mut spans = Vec::new();
        for (group, strict_han_gap) in &self.groups {
            if group.is_empty() {
                continue;
            }
            for slice in tokens.windows(group.len()) {
                if slice
                    .iter()
                    .zip(group)
                    .all(|(token, term)| &token.value == term)
                {
                    if *strict_han_gap {
                        let valid_gaps = slice.windows(2).all(|pair| {
                            let gap = pair[0].gap_to(&pair[1], body);
                            gap.is_empty() || is_valid_han_gap(gap)
                        });
                        if !valid_gaps {
                            continue;
                        }
                    }
                    spans.push((slice[0].start, slice[slice.len() - 1].end));
                }
            }
        }
        if let Some(re) = &self.regex {
            for mat in re.find_iter(body).take(32) {
                if mat.start() < mat.end() {
                    spans.push((mat.start(), mat.end()));
                }
            }
        }
        spans.sort_unstable();
        let (first_start, first_end) = spans.first().copied().unwrap_or_default();
        let start = body[..first_start]
            .char_indices()
            .rev()
            .nth(63)
            .map_or(0, |(at, _)| at);
        let end = body[first_end..]
            .char_indices()
            .nth(192)
            .map_or(body.len(), |(at, _)| at + first_end);
        let mut highlights: Vec<Highlight> = Vec::new();
        for (left, right) in spans {
            if left >= start && right <= end {
                let left = left - start;
                let right = right - start;
                if let Some(last) = highlights.last_mut().filter(|last| left <= last.end) {
                    last.end = last.end.max(right);
                } else {
                    highlights.push(Highlight {
                        start: left,
                        end: right,
                    });
                }
            }
        }
        (body[start..end].to_owned(), highlights)
    }
}

fn parse_near_operator(word: &str) -> Option<u32> {
    let upper = word.to_ascii_uppercase();
    let num = upper.strip_prefix("NEAR/")?;
    let n: u32 = num.parse().ok()?;
    (1..=1000).contains(&n).then_some(n)
}

fn split_file_filter_word(word: &str) -> Option<String> {
    let (negated, body) = if let Some(rest) = word.strip_prefix('!') {
        (true, rest)
    } else if let Some(rest) = word.strip_prefix('-') {
        (true, rest)
    } else {
        (false, word)
    };
    let (prefix, val) = body.split_once(':')?;
    let canonical = match prefix.to_ascii_lowercase().as_str() {
        "size" => "size",
        "dm" | "mtime" | "date-modified" => "dm",
        "dc" | "ctime" | "date-created" => "dc",
        _ => return None,
    };
    let clean_val = val.trim_matches('"');
    if negated {
        Some(format!("!{canonical}:{clean_val}"))
    } else {
        Some(format!("{canonical}:{clean_val}"))
    }
}

fn split_filter_prefix(word: &str) -> Option<(&'static str, &str)> {
    let (prefix, val) = word.split_once(':')?;
    let matched = match prefix.to_ascii_lowercase().as_str() {
        "ext" => "ext",
        "docno" => "docno",
        "issuer" => "issuer",
        "docdate" => "docdate",
        "urgency" => "urgency",
        "secret" => "secret",
        "regex" => "regex",
        _ => return None,
    };
    Some((matched, val))
}

fn normalize_docno_filter(raw: &str) -> String {
    if let Some(full) = gov::normalize_doc_no(raw) {
        return full;
    }
    raw.replace(['[', '(', '（', '【', '﹝', '〈', '<'], "〔")
        .replace([']', ')', '）', '】', '﹞', '〉', '>'], "〕")
}

fn parse_date_range(spec: &str) -> Result<(Option<String>, Option<String>)> {
    if let Some((left, right)) = spec.split_once("..") {
        let from = if left.trim().is_empty() {
            None
        } else {
            Some(expand_date_bound(left.trim(), true)?)
        };
        let to = if right.trim().is_empty() {
            None
        } else {
            Some(expand_date_bound(right.trim(), false)?)
        };
        ensure!(from.is_some() || to.is_some(), "docdate 区间不能为空");
        return Ok((from, to));
    }
    let trimmed = spec.trim();
    Ok((
        Some(expand_date_bound(trimmed, true)?),
        Some(expand_date_bound(trimmed, false)?),
    ))
}

fn expand_date_bound(part: &str, is_start: bool) -> Result<String> {
    if part.len() == 4 && part.bytes().all(|b| b.is_ascii_digit()) {
        return Ok(if is_start {
            format!("{part}-01-01")
        } else {
            format!("{part}-12-31")
        });
    }
    if part.len() == 7 && part.as_bytes()[4] == b'-' {
        return Ok(if is_start {
            format!("{part}-01")
        } else {
            format!("{part}-31")
        });
    }
    if part.len() == 10 && part.as_bytes()[4] == b'-' && part.as_bytes()[7] == b'-' {
        return Ok(part.to_owned());
    }
    bail!("不支持的 docdate 日期格式：{part}（请使用 YYYY、YYYY-MM 或 YYYY-MM-DD）")
}

/// RRF 在文档 ID 级融合，而非正文片段 ID 级。强词法命中保留可高亮的原段落，
/// 并对精确词法/精确人名/引号短语赋予保护权重，避免纯语义噪声压过精确词法命中。
fn rrf_fuse_ranked(lexical: &[Ranked], semantic: &[Ranked], terms: &Terms) -> Vec<Ranked> {
    const RRF_K: f64 = 60.0;
    let lex_weight = if !terms.quoted_phrases.is_empty() || !terms.exact_han_terms.is_empty() {
        1.85
    } else {
        1.65
    };
    const SEM_WEIGHT: f64 = 0.85;
    let mut fused: HashMap<i64, Ranked> = HashMap::new();
    for (rank, item) in lexical.iter().enumerate() {
        let entry = fused.entry(item.doc).or_insert_with(|| Ranked {
            score: 0.0,
            ..item.clone()
        });
        entry.score += lex_weight / (RRF_K + rank as f64 + 1.0);
    }
    for (rank, item) in semantic.iter().enumerate() {
        let entry = fused.entry(item.doc).or_insert_with(|| Ranked {
            score: 0.0,
            ..item.clone()
        });
        entry.score += SEM_WEIGHT / (RRF_K + rank as f64 + 1.0);
    }
    let mut combined: Vec<Ranked> = fused.into_values().collect();
    combined.sort_unstable_by(|a, b| b.score.total_cmp(&a.score).then(a.doc.cmp(&b.doc)));
    combined
}

#[cfg(test)]
fn rrf_fuse(
    lexical: &[Ranked],
    semantic: &[Ranked],
    options: &SearchOptions,
) -> (usize, Vec<Ranked>) {
    let dummy_terms = Terms {
        groups: Vec::new(),
        excluded_groups: Vec::new(),
        expression: String::new(),
        conjuncts: Vec::new(),
        excluded_atoms: Vec::new(),
        exact_han_terms: Vec::new(),
        quoted_phrases: Vec::new(),
        semantic_text: String::new(),
        ext_filters: Vec::new(),
        doc_no_filter: None,
        issuer_filter: None,
        doc_date_from: None,
        doc_date_to: None,
        urgency_filter: None,
        sensitivity_filter: None,
        regex: None,
        file_query: None,
    };
    let combined = rrf_fuse_ranked(lexical, semantic, &dummy_terms);
    page_ranked(combined, options)
}

#[cfg(test)]
mod tests {
    use super::*;
    use xs_platform::{FileIdentity, FileTimestamp};

    fn dummy_cached(db: Connection) -> Cached {
        let stamp = FileTimestamp {
            seconds: 0,
            nanoseconds: 0,
        };
        Cached {
            revision: FileRevision {
                identity: FileIdentity {
                    volume: 0,
                    object: [0; 16],
                },
                size: 0,
                modified: stamp,
                changed: stamp,
            },
            meta_revision: None,
            generation: 1,
            scope_token: String::new(),
            model: None,
            ocr_enabled: false,
            extractor_version: crate::EXTRACTOR_VERSION,
            db,
        }
    }

    #[test]
    fn semantic_two_stage_quantized_ranking_finds_last_document_window() {
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE documents(id INTEGER PRIMARY KEY, ext TEXT DEFAULT 'txt');
             CREATE TABLE segments(id INTEGER PRIMARY KEY, doc INTEGER, member_id INTEGER, member_ext TEXT, body TEXT);
             CREATE TABLE vectors(
                doc INTEGER NOT NULL,
                segment INTEGER NOT NULL,
                start INTEGER NOT NULL,
                end INTEGER NOT NULL,
                binary_q BLOB NOT NULL,
                int8_q BLOB NOT NULL,
                scale REAL NOT NULL,
                offset REAL NOT NULL,
                PRIMARY KEY(doc, segment, start)
             ) WITHOUT ROWID;",
        )
        .unwrap();

        let mut weak = vec![0.0_f32; semantic::DIMENSION];
        weak[0] = 1.0;
        let mut strong = vec![0.0_f32; semantic::DIMENSION];
        strong[1] = 1.0;

        let query = semantic::Window {
            start: 0,
            end: 1,
            vector: strong.clone(),
        };
        let weak_win = semantic::Window {
            start: 0,
            end: 1,
            vector: weak,
        };
        let (w_bin, w_i8, w_s, w_o) = weak_win.quantize();
        let (s_bin, s_i8, s_s, s_o) = query.quantize();

        let tx = db.transaction().unwrap();
        {
            let mut insert = tx
                .prepare("INSERT INTO vectors VALUES (?1,?1,?2,?3,?4,?5,?6,?7)")
                .unwrap();
            for doc in 1..=2001_i64 {
                tx.execute("INSERT INTO documents(id) VALUES (?1)", [doc])
                    .unwrap();
                tx.execute("INSERT INTO segments(id,doc) VALUES (?1,?1)", [doc])
                    .unwrap();
                insert
                    .execute(params![
                        doc,
                        0,
                        1,
                        &w_bin[..],
                        &w_i8[..],
                        f64::from(w_s),
                        f64::from(w_o)
                    ])
                    .unwrap();
            }
            insert
                .execute(params![
                    2001_i64,
                    1,
                    2,
                    &s_bin[..],
                    &s_i8[..],
                    f64::from(s_s),
                    f64::from(s_o)
                ])
                .unwrap();
        }
        tx.commit().unwrap();

        let catalog = dummy_cached(db);
        let (count, page) = semantic_page(
            &catalog,
            &[query],
            &DocFilter::default(),
            &SearchOptions {
                limit: 1,
                offset: 0,
                ..SearchOptions::default()
            },
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(count, STAGE1_CANDIDATE_DOCS);
        assert_eq!(page[0].doc, 2001);
        assert_eq!(page[0].segment, 2001);
        assert_eq!(page[0].window, Some((1, 2)));
        assert!(
            (page[0].score - 1.0).abs() < 0.01,
            "score={}",
            page[0].score
        );
    }

    #[test]
    fn parses_advanced_query_syntax_boolean_near_and_filters() {
        let t = Terms::parse(
            r#"补贴 NEAR/20 申领 OR 拨付 -作废 ext:pdf,ofd docno:国发[2026] issuer:财政 docdate:2025..2026 urgency:特急 secret:机密 regex:第\d+条"#,
        )
        .unwrap();
        assert!(t.expression.contains(r#"NEAR("补 贴" "申 领", 20)"#));
        assert!(t.expression.contains("OR"));
        assert!(t.expression.contains("NOT"));
        assert_eq!(t.ext_filters, vec!["pdf", "ofd"]);
        assert_eq!(t.doc_no_filter.as_deref(), Some("国发〔2026〕"));
        assert_eq!(t.issuer_filter.as_deref(), Some("财政"));
        assert_eq!(t.doc_date_from.as_deref(), Some("2025-01-01"));
        assert_eq!(t.doc_date_to.as_deref(), Some("2026-12-31"));
        assert_eq!(t.urgency_filter.as_deref(), Some("特急"));
        assert_eq!(
            t.sensitivity_filter,
            Some(vec![SensitivityLevel::Confidential])
        );
        assert!(t.regex.is_some());
    }

    #[test]
    fn expanded_han_graphemes_preserve_original_offsets_and_phrase_matching() {
        for (source, expanded) in [("㍿", "株式会社"), ("㍻", "平成"), ("㋿", "令和")] {
            let body = format!("材料 {source} 归档");
            let indexed = index_text(&body);
            let seq: Vec<_> = expanded.chars().map(|c| c.to_string()).collect();
            assert!(indexed.contains(&seq.join(" ")));
            assert!(indexed.contains(&seq[..2].concat()));
            assert!(text_matches_quoted_phrase(&body, &seq, true));
            let parsed = Terms::parse(expanded).unwrap();
            let (snippet, highlights) = parsed.snippet(&body);
            assert!(highlights
                .iter()
                .any(|hl| &snippet[hl.start..hl.end] == source));
        }
        assert!(!text_matches_quoted_phrase(
            "㍻\n令",
            &["平".into(), "成".into(), "令".into()],
            true
        ));
    }

    #[test]
    fn dual_channel_index_supports_bigrams_docno_and_near() {
        let tokens = index_text("国发[2026]15号：农业补贴资金将于下月开放申领。");
        assert!(tokens.contains("补 贴"));
        assert!(tokens.contains("补贴"));
        assert!(tokens.contains("申领"));
        assert!(tokens.contains("国发202615号"));
    }

    #[test]
    fn fts_matches_single_han_identifiers_delimited_terms_and_highlights_precisely() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE VIRTUAL TABLE terms USING fts5(tokens, tokenize='unicode61 remove_diacritics 0');",
        )
        .unwrap();
        let body = "依据 GB/T 9704 与公文/通知规范，引擎模块 xs_content 版本 12580.5 支持国发[2025]1号及国发〔2026〕15号核验，单字测验：枢。";
        let indexed = index_text(body);
        db.execute(
            "INSERT INTO terms(rowid, tokens) VALUES (1, ?1)",
            [&indexed],
        )
        .unwrap();

        for (query, expected_hl) in [
            ("枢", "枢"),
            ("GB/T 9704", "GB/T"),
            ("\"GB/T 9704\"", "GB/T 9704"),
            ("xs_content", "xs_content"),
            ("12580.5", "12580.5"),
            ("公文/通知", "公文/通知"),
            ("国发[2026]15号", "国发〔2026〕15号"),
        ] {
            let parsed = Terms::parse(query).unwrap();
            let count: i64 = db
                .query_row(
                    "SELECT COUNT(*) FROM terms WHERE terms MATCH ?1",
                    [&parsed.expression],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                count, 1,
                "查询 {query} 未命中 FTS5，expr={}",
                parsed.expression
            );

            let (snippet, highlights) = parsed.snippet(body);
            assert!(
                highlights
                    .iter()
                    .any(|hl| &snippet[hl.start..hl.end] == expected_hl),
                "查询 {query} 高亮未精确匹配 {expected_hl}，snippet={snippet:?}, hl={highlights:?}"
            );
        }
    }

    #[test]
    fn rrf_fuses_distinct_segments_of_same_document() {
        let lex = vec![
            Ranked {
                doc: 1,
                segment: 11,
                score: 10.0,
                window: None,
                hit_count: 2,
                matched_segments: vec![11, 12],
            },
            Ranked {
                doc: 2,
                segment: 21,
                score: 8.0,
                window: None,
                hit_count: 1,
                matched_segments: vec![21],
            },
        ];
        let sem = vec![
            Ranked {
                doc: 2,
                segment: 22,
                score: 0.92,
                window: Some((0, 32)),
                hit_count: 1,
                matched_segments: vec![22],
            },
            Ranked {
                doc: 3,
                segment: 31,
                score: 0.90,
                window: Some((0, 32)),
                hit_count: 1,
                matched_segments: vec![31],
            },
        ];
        let (total, page) = rrf_fuse(
            &lex,
            &sem,
            &SearchOptions {
                offset: 0,
                limit: 10,
                ..SearchOptions::default()
            },
        );
        assert_eq!(total, 3);
        assert_eq!(page[0].doc, 2);
        assert_eq!(
            page[0].segment, 21,
            "词法证据可高亮，跨段落命中不能产生两个文件"
        );
        assert!(page[0].window.is_none());
        assert_eq!(page.iter().filter(|hit| hit.doc == 2).count(), 1);
    }

    #[test]
    fn hybrid_deep_pagination_has_no_artificial_200_document_ceiling() {
        let lex: Vec<Ranked> = (0..350)
            .map(|doc| Ranked {
                doc,
                segment: doc * 10,
                score: 1.0,
                window: None,
                hit_count: 1,
                matched_segments: vec![doc * 10],
            })
            .collect();
        let sem: Vec<Ranked> = (100..450)
            .map(|doc| Ranked {
                doc,
                segment: doc * 10 + 1,
                score: 0.8,
                window: Some((0, 1)),
                hit_count: 1,
                matched_segments: vec![doc * 10 + 1],
            })
            .collect();
        let mut ids = HashSet::new();
        for offset in (0..450).step_by(37) {
            let (total, page) = rrf_fuse(
                &lex,
                &sem,
                &SearchOptions {
                    offset,
                    limit: 37,
                    ..SearchOptions::default()
                },
            );
            assert_eq!(total, 450);
            for hit in page {
                assert!(ids.insert(hit.doc), "分页重复文档");
            }
        }
        assert_eq!(ids.len(), 450);
        let (_, past_end) = rrf_fuse(
            &lex,
            &sem,
            &SearchOptions {
                offset: 450,
                limit: 37,
                ..SearchOptions::default()
            },
        );
        assert!(past_end.is_empty());
    }

    #[test]
    fn path_matches_any_prefix_enforces_directory_boundaries_and_normalization() {
        let prefixes = vec![r"C:\项目\财务".to_owned()];
        assert!(path_matches_any_prefix(r"C:\项目\财务", &prefixes));
        assert!(path_matches_any_prefix(
            r"C:\项目\财务\账本.docx",
            &prefixes
        ));
        assert!(path_matches_any_prefix(
            "C:/项目/财务/2026/预算.txt",
            &prefixes
        ));
        assert!(path_matches_any_prefix(
            r"\\?\C:\项目\财务\台账.txt",
            &prefixes
        ));
        assert!(!path_matches_any_prefix(
            r"C:\项目\财务2\账本.docx",
            &prefixes
        ));
        assert!(!path_matches_any_prefix(
            r"C:\项目\财务_归档\账本.docx",
            &prefixes
        ));
        assert!(!path_matches_any_prefix(r"C:\项目\科室纪要.txt", &prefixes));
        assert!(!path_matches_any_prefix(r"C:\项目\财务\账本.docx", &[]));

        // 卷根与尾部分隔符规范化
        let drive_root = vec![r"C:\".to_owned()];
        assert!(path_matches_any_prefix(
            r"C:\任意目录\文档.txt",
            &drive_root
        ));
        assert!(!path_matches_any_prefix(
            r"D:\任意目录\文档.txt",
            &drive_root
        ));

        let trailing = vec!["C:/项目/财务///".to_owned(), r"D:\公文\".to_owned()];
        assert!(path_matches_any_prefix(r"C:\项目\财务\报告.pdf", &trailing));
        assert!(path_matches_any_prefix(r"D:\公文\通知.ofd", &trailing));
        assert!(!path_matches_any_prefix(r"D:\公文2\通知.ofd", &trailing));

        #[cfg(windows)]
        {
            let mixed_case = vec![r"c:\Project\Über\财务".to_owned()];
            assert!(path_matches_any_prefix(
                r"C:\PROJECT\über\财务\明细.txt",
                &mixed_case
            ));
            assert!(!path_matches_any_prefix(
                r"C:\PROJECT\über\财务2\明细.txt",
                &mixed_case
            ));
        }
    }

    #[test]
    fn semantic_page_respects_path_prefixes_filter() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE documents(
                id INTEGER PRIMARY KEY,
                path TEXT NOT NULL,
                ext TEXT NOT NULL DEFAULT 'txt',
                doc_no TEXT,
                issuer TEXT,
                doc_date TEXT,
                urgency TEXT,
                sensitivity TEXT NOT NULL DEFAULT 'none'
             );
             CREATE TABLE segments(id INTEGER PRIMARY KEY, doc INTEGER NOT NULL, member_id INTEGER, member_ext TEXT, body TEXT);
             CREATE TABLE vectors(
                doc INTEGER NOT NULL,
                segment INTEGER NOT NULL,
                start INTEGER NOT NULL,
                end INTEGER NOT NULL,
                binary_q BLOB NOT NULL,
                int8_q BLOB NOT NULL,
                scale REAL NOT NULL,
                offset REAL NOT NULL,
                PRIMARY KEY(doc, segment, start)
             ) WITHOUT ROWID;",
        )
        .unwrap();

        let mut vec_unit = vec![0.0_f32; semantic::DIMENSION];
        vec_unit[0] = 1.0;
        let win = semantic::Window {
            start: 0,
            end: 10,
            vector: vec_unit,
        };
        let (bin_q, i8_q, scale, offset) = win.quantize();

        let rows = [
            (1_i64, r"C:\root\dir_a\a.txt"),
            (2_i64, r"C:\root\dir_b\b.txt"),
            (3_i64, r"C:\root\dir_a2\a2.txt"),
        ];
        for (doc, path) in rows {
            db.execute(
                "INSERT INTO documents(id, path) VALUES (?1, ?2)",
                params![doc, path],
            )
            .unwrap();
            db.execute("INSERT INTO segments(id,doc) VALUES (?1,?1)", [doc])
                .unwrap();
            db.execute(
                "INSERT INTO vectors VALUES (?1, ?1, 0, 10, ?2, ?3, ?4, ?5)",
                params![
                    doc,
                    &bin_q[..],
                    &i8_q[..],
                    f64::from(scale),
                    f64::from(offset)
                ],
            )
            .unwrap();
        }

        let catalog = dummy_cached(db);
        let terms = Terms::parse("测试").unwrap();
        let opts = SearchOptions {
            path_prefixes: Some(vec![r"C:\root\dir_a".to_owned()]),
            ..SearchOptions::default()
        };
        let filter = DocFilter::from_query(&terms, &opts).unwrap();
        let (total, page) = semantic_page(
            &catalog,
            std::slice::from_ref(&win),
            &filter,
            &opts,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(total, 1);
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].doc, 1);

        let empty_opts = SearchOptions {
            path_prefixes: Some(vec![r"C:\root\empty_dir".to_owned()]),
            ..SearchOptions::default()
        };
        let empty_filter = DocFilter::from_query(&terms, &empty_opts).unwrap();
        let (empty_total, empty_page) = semantic_page(
            &catalog,
            std::slice::from_ref(&win),
            &empty_filter,
            &empty_opts,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(empty_total, 0);
        assert!(empty_page.is_empty());

        // 显式空集合 Some(vec![]) 绝不退化为“不限制”，必须严格返回 0
        let empty_vec_opts = SearchOptions {
            path_prefixes: Some(vec![]),
            ..SearchOptions::default()
        };
        let empty_vec_filter = DocFilter::from_query(&terms, &empty_vec_opts).unwrap();
        let (zero_total, zero_page) = semantic_page(
            &catalog,
            std::slice::from_ref(&win),
            &empty_vec_filter,
            &empty_vec_opts,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(zero_total, 0);
        assert!(zero_page.is_empty());

        let empty_ext_opts = SearchOptions {
            ext_filter: Some(vec![]),
            ..SearchOptions::default()
        };
        let empty_ext_filter = DocFilter::from_query(&terms, &empty_ext_opts).unwrap();
        let (zero_ext_total, zero_ext_page) = semantic_page(
            &catalog,
            std::slice::from_ref(&win),
            &empty_ext_filter,
            &empty_ext_opts,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(zero_ext_total, 0);
        assert!(zero_ext_page.is_empty());
    }

    #[test]
    fn cjk_spacing_tolerance_matches_highlights_and_respects_boundaries() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE documents(
                id INTEGER PRIMARY KEY,
                path TEXT NOT NULL,
                ext TEXT NOT NULL DEFAULT 'txt',
                doc_no TEXT,
                issuer TEXT,
                doc_date TEXT,
                urgency TEXT,
                sensitivity TEXT NOT NULL DEFAULT 'none'
             );
             CREATE TABLE segments(
                id INTEGER PRIMARY KEY,
                doc INTEGER NOT NULL,
                location TEXT NOT NULL,
                member_id INTEGER, member_ext TEXT,
                body TEXT NOT NULL
             );
             CREATE VIRTUAL TABLE terms USING fts5(tokens, tokenize='unicode61 remove_diacritics 0');",
        )
        .unwrap();

        let cases = [
            (1_i64, "exact.txt", "审批人：陆微（精确连续原文）"),
            (2_i64, "ascii_space.txt", "审批人：陆  微（双半角空格排版）"),
            (
                3_i64,
                "fullwidth_space.txt",
                "审批人：陆\u{3000}微（全角空格排版）",
            ),
            (
                8_i64,
                "inline_sentence.txt",
                "签订合同编号 XY-26/0017 以及陆  微同志",
            ),
            (4_i64, "three_char_space.txt", "副科长：陈 知 远 同志"),
            (5_i64, "cross_line.txt", "第一行：陆\n微（跨换行绝不拼接）"),
            (
                6_i64,
                "two_names.txt",
                "参会人员：张三 李四（两个紧邻词绝不跨空格误拼）",
            ),
            (7_i64, "punct.txt", "签发：陆，微（跨标点绝不拼接）"),
        ];
        for (id, path, body) in cases {
            db.execute(
                "INSERT INTO documents(id, path) VALUES (?1, ?2)",
                params![id, path],
            )
            .unwrap();
            db.execute(
                "INSERT INTO segments(id, doc, location, body) VALUES (?1, ?1, '{}', ?2)",
                params![id, body],
            )
            .unwrap();
            db.execute(
                "INSERT INTO terms(rowid, tokens) VALUES (?1, ?2)",
                params![id, index_text(body)],
            )
            .unwrap();
        }

        let catalog = dummy_cached(db);
        let cancel = AtomicBool::new(false);
        let opts = SearchOptions::default();

        // 1. 搜“陆微”命中 1、2、3、8，绝不命中跨换行 5 或跨标点 7，且精确原文 1 排在带空格之前
        let t_lu = Terms::parse("陆微").unwrap();
        let (total_lu, ranked_lu) = lexical_page(
            &catalog,
            &t_lu,
            &DocFilter::from_query(&t_lu, &opts).unwrap(),
            &opts,
            &cancel,
        )
        .unwrap();
        assert_eq!(total_lu, 4, "ranked={ranked_lu:?}");
        assert_eq!(ranked_lu[0].doc, 1, "原文精确连续匹配必须排在首位");
        let hit_ids: HashSet<i64> = ranked_lu.iter().map(|r| r.doc).collect();
        assert!(hit_ids.contains(&2) && hit_ids.contains(&3) && hit_ids.contains(&8));
        assert!(!hit_ids.contains(&5) && !hit_ids.contains(&7));

        // 2. 高亮精确覆盖原始带空格子串“陆  微”
        let (snip, hls) = t_lu.snippet("审批人：陆  微（双半角空格排版）");
        assert!(
            hls.iter().any(|h| &snip[h.start..h.end] == "陆  微"),
            "snippet={snip:?}, hls={hls:?}"
        );

        // 3. 3 字排版空格“陈 知 远”命中“陈知远”
        let t_chen = Terms::parse("陈知远").unwrap();
        let (total_chen, ranked_chen) = lexical_page(
            &catalog,
            &t_chen,
            &DocFilter::from_query(&t_chen, &opts).unwrap(),
            &opts,
            &cancel,
        )
        .unwrap();
        assert_eq!(total_chen, 1);
        assert_eq!(ranked_chen[0].doc, 4);

        // 4. “张三 李四”绝不误拼出“三李”
        let t_false = Terms::parse("三李").unwrap();
        let (total_false, _) = lexical_page(
            &catalog,
            &t_false,
            &DocFilter::from_query(&t_false, &opts).unwrap(),
            &opts,
            &cancel,
        )
        .unwrap();
        assert_eq!(total_false, 0);
    }

    #[test]
    fn match_scope_document_vs_segment_and_empty_filter_semantics() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE documents(
                id INTEGER PRIMARY KEY,
                path TEXT NOT NULL,
                ext TEXT NOT NULL DEFAULT 'docx',
                doc_no TEXT,
                issuer TEXT,
                doc_date TEXT,
                urgency TEXT,
                sensitivity TEXT NOT NULL DEFAULT 'none'
             );
             CREATE TABLE segments(
                id INTEGER PRIMARY KEY,
                doc INTEGER NOT NULL,
                location TEXT NOT NULL,
                member_id INTEGER, member_ext TEXT,
                body TEXT NOT NULL
             );
             CREATE VIRTUAL TABLE terms USING fts5(tokens, tokenize='unicode61 remove_diacritics 0');",
        )
        .unwrap();

        // 文档 1（跨段）：第 3 段含陈知远，第 4 段含沈澜
        db.execute(
            "INSERT INTO documents(id, path) VALUES (1, 'notice_split.docx')",
            [],
        )
        .unwrap();
        // 文档 2（同段共现）：第 1 段同时含陈知远和沈澜
        db.execute(
            "INSERT INTO documents(id, path) VALUES (2, 'notice_same.docx')",
            [],
        )
        .unwrap();
        // 文档 3（仅含陈知远）
        db.execute(
            "INSERT INTO documents(id, path) VALUES (3, 'notice_only_chen.docx')",
            [],
        )
        .unwrap();

        let segs = [
            (10_i64, 1_i64, "任命陈知远同志为资料科科长。"),
            (11_i64, 1_i64, "任命沈澜同志为档案科副科长。"),
            (20_i64, 2_i64, "经研究，陈知远与沈澜共同负责归档核验。"),
            (30_i64, 3_i64, "由陈知远同志牵头起草年度总结。"),
        ];
        for (sid, did, body) in segs {
            db.execute(
                "INSERT INTO segments(id, doc, location, body) VALUES (?1, ?2, '{}', ?3)",
                params![sid, did, body],
            )
            .unwrap();
            db.execute(
                "INSERT INTO terms(rowid, tokens) VALUES (?1, ?2)",
                params![sid, index_text(body)],
            )
            .unwrap();
        }

        let catalog = dummy_cached(db);
        let cancel = AtomicBool::new(false);

        // 1. Document 模式（默认）："陈知远 沈澜" 同时命中文档 2 与文档 1，同段共现文档 2 排在跨段文档 1 前面
        let t_both = Terms::parse("陈知远 沈澜").unwrap();
        let doc_opts = SearchOptions::default();
        assert_eq!(doc_opts.match_scope, MatchScope::Document);
        let (total_doc, res_doc) = lexical_page(
            &catalog,
            &t_both,
            &DocFilter::from_query(&t_both, &doc_opts).unwrap(),
            &doc_opts,
            &cancel,
        )
        .unwrap();
        assert_eq!(total_doc, 2, "{res_doc:?}");
        assert_eq!(res_doc[0].doc, 2, "同段共现文档应排在首位");
        assert_eq!(res_doc[1].doc, 1, "跨段共现文档应命中");
        assert_eq!(res_doc[1].hit_count, 2);
        assert_eq!(res_doc[1].matched_segments.len(), 2);

        // 2. Segment 模式："陈知远 沈澜" 仅命中同段文档 2
        let seg_opts = SearchOptions {
            match_scope: MatchScope::Segment,
            ..SearchOptions::default()
        };
        let (total_seg, res_seg) = lexical_page(
            &catalog,
            &t_both,
            &DocFilter::from_query(&t_both, &seg_opts).unwrap(),
            &seg_opts,
            &cancel,
        )
        .unwrap();
        assert_eq!(total_seg, 1);
        assert_eq!(res_seg[0].doc, 2);

        // 3. Document 模式："陈知远 -沈澜" 整篇排除文档 1 和文档 2，只剩文档 3
        let t_excl = Terms::parse("陈知远 -沈澜").unwrap();
        let (total_excl_doc, res_excl_doc) = lexical_page(
            &catalog,
            &t_excl,
            &DocFilter::from_query(&t_excl, &doc_opts).unwrap(),
            &doc_opts,
            &cancel,
        )
        .unwrap();
        assert_eq!(total_excl_doc, 1, "{res_excl_doc:?}");
        assert_eq!(res_excl_doc[0].doc, 3);

        // 4. Segment 模式："陈知远 -沈澜" 保留文档 1（第 3 段不含沈澜）与文档 3
        let (total_excl_seg, res_excl_seg) = lexical_page(
            &catalog,
            &t_excl,
            &DocFilter::from_query(&t_excl, &seg_opts).unwrap(),
            &seg_opts,
            &cancel,
        )
        .unwrap();
        assert_eq!(total_excl_seg, 2, "{res_excl_seg:?}");
        let excl_seg_ids: HashSet<i64> = res_excl_seg.iter().map(|r| r.doc).collect();
        assert!(excl_seg_ids.contains(&1) && excl_seg_ids.contains(&3));

        // 5. 空集合过滤语义：Some(vec![]) 在 Lexical 与 Regex 下均严格返回 0
        for opts in [
            SearchOptions {
                path_prefixes: Some(vec![]),
                ..SearchOptions::default()
            },
            SearchOptions {
                ext_filter: Some(vec![]),
                ..SearchOptions::default()
            },
        ] {
            let (z1, r1) = lexical_page(
                &catalog,
                &t_both,
                &DocFilter::from_query(&t_both, &opts).unwrap(),
                &opts,
                &cancel,
            )
            .unwrap();
            assert_eq!(z1, 0);
            assert!(r1.is_empty());

            let t_re = Terms::parse("regex:陈知远").unwrap();
            let (z2, r2) = lexical_page(
                &catalog,
                &t_re,
                &DocFilter::from_query(&t_re, &opts).unwrap(),
                &opts,
                &cancel,
            )
            .unwrap();
            assert_eq!(z2, 0);
            assert!(r2.is_empty());
        }
    }

    #[test]
    fn file_filter_enforced_before_ranking_and_pagination_across_lexical_regex_semantic_and_hybrid()
    {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE documents(
                id INTEGER PRIMARY KEY,
                path TEXT NOT NULL,
                ext TEXT NOT NULL DEFAULT 'txt',
                doc_no TEXT,
                issuer TEXT,
                doc_date TEXT,
                urgency TEXT,
                sensitivity TEXT NOT NULL DEFAULT 'none',
                file_size INTEGER NOT NULL DEFAULT 0,
                modified_secs INTEGER NOT NULL DEFAULT 0,
                created_secs INTEGER
             );
             CREATE TABLE segments(
                id INTEGER PRIMARY KEY,
                doc INTEGER NOT NULL,
                location TEXT NOT NULL,
                member_id INTEGER, member_ext TEXT,
                body TEXT NOT NULL
             );
             CREATE VIRTUAL TABLE terms USING fts5(tokens, tokenize='unicode61 remove_diacritics 0');
             CREATE TABLE vectors(
                doc INTEGER NOT NULL,
                segment INTEGER NOT NULL,
                start INTEGER NOT NULL,
                end INTEGER NOT NULL,
                binary_q BLOB NOT NULL,
                int8_q BLOB NOT NULL,
                scale REAL NOT NULL,
                offset REAL NOT NULL,
                PRIMARY KEY(doc, segment, start)
             ) WITHOUT ROWID;",
        )
        .unwrap();

        let mut unit = vec![0.0_f32; semantic::DIMENSION];
        unit[0] = 1.0;
        let query_win = semantic::Window {
            start: 0,
            end: 8,
            vector: unit,
        };
        let (bin_q, i8_q, scale, offset) = query_win.quantize();

        // 2025-06-15T00:00:00Z = 1749945600, 2022-03-10T00:00:00Z = 1646870400, 2019-01-05T00:00:00Z = 1546646400
        let docs = [
            (
                1_i64,
                r"C:\root\small.txt",
                64_i64,
                1_749_945_600_i64,
                Some(1_749_945_600_i64),
                "云帆台账第一份记录",
            ),
            (
                2_i64,
                r"C:\root\medium.txt",
                4096_i64,
                1_646_870_400_i64,
                Some(1_646_870_400_i64),
                "云帆台账第二份记录",
            ),
            (
                3_i64,
                r"C:\root\large.txt",
                2 * 1024 * 1024_i64,
                1_546_646_400_i64,
                Some(1_546_646_400_i64),
                "云帆台账第三份记录",
            ),
        ];
        for (id, path, fsize, mtime, ctime, body) in docs {
            db.execute(
                "INSERT INTO documents(id, path, file_size, modified_secs, created_secs) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![id, path, fsize, mtime, ctime],
            )
            .unwrap();
            db.execute(
                "INSERT INTO segments(id, doc, location, body) VALUES (?1, ?1, '{}', ?2)",
                params![id, body],
            )
            .unwrap();
            db.execute(
                "INSERT INTO terms(rowid, tokens) VALUES (?1, ?2)",
                params![id, index_text(body)],
            )
            .unwrap();
            db.execute(
                "INSERT INTO vectors VALUES (?1, ?1, 0, 8, ?2, ?3, ?4, ?5)",
                params![
                    id,
                    &bin_q[..],
                    &i8_q[..],
                    f64::from(scale),
                    f64::from(offset)
                ],
            )
            .unwrap();
        }

        let catalog = dummy_cached(db);
        let cancel = AtomicBool::new(false);

        // 1. 非法表达式必须严格报错（无论内联 query 还是 SearchOptions.file_filter）
        assert!(Terms::parse("size:abc 云帆台账").is_err());
        let valid_terms = Terms::parse("云帆台账").unwrap();
        assert!(DocFilter::from_query(
            &valid_terms,
            &SearchOptions {
                file_filter: Some("size:abc".to_owned()),
                ..SearchOptions::default()
            }
        )
        .is_err());

        // 2. size:>1GB 在 Lexical / Regex / Semantic / Hybrid 下全为 0
        for q_str in ["size:>1GB 云帆台账", "size:>1GB regex:云帆台账"] {
            let t = Terms::parse(q_str).unwrap();
            let opts = SearchOptions::default();
            let f = DocFilter::from_query(&t, &opts).unwrap();
            let (lt, lr) = lexical_page(&catalog, &t, &f, &opts, &cancel).unwrap();
            assert_eq!(lt, 0, "{q_str}");
            assert!(lr.is_empty());
            let (st, sr) = semantic_page(
                &catalog,
                std::slice::from_ref(&query_win),
                &f,
                &opts,
                &cancel,
            )
            .unwrap();
            assert_eq!(st, 0, "{q_str}");
            assert!(sr.is_empty());
            let (ht, hr) = rrf_fuse(&lr, &sr, &opts);
            assert_eq!(ht, 0);
            assert!(hr.is_empty());
        }

        // 3. size:<=100B 精确只命中文档 1（Lexical / Regex / Semantic / Hybrid）
        let t_small = Terms::parse("size:<=100B 云帆台账").unwrap();
        let opts_small = SearchOptions::default();
        let f_small = DocFilter::from_query(&t_small, &opts_small).unwrap();
        let (lt, lr) = lexical_page(&catalog, &t_small, &f_small, &opts_small, &cancel).unwrap();
        assert_eq!(lt, 1);
        assert_eq!(lr[0].doc, 1);
        let (st, sr) = semantic_page(
            &catalog,
            std::slice::from_ref(&query_win),
            &f_small,
            &opts_small,
            &cancel,
        )
        .unwrap();
        assert_eq!(st, 1);
        assert_eq!(sr[0].doc, 1);
        let (ht, hr) = rrf_fuse(&lr, &sr, &opts_small);
        assert_eq!(ht, 1);
        assert_eq!(hr[0].doc, 1);

        // 4. dm:2099-12-01 全路径归零；dm:2020-01-01..2030-12-31 命中文档 1 与 2（分页前生效）
        let opts_future = SearchOptions {
            file_filter: Some("dm:2099-12-01".to_owned()),
            ..SearchOptions::default()
        };
        let f_future = DocFilter::from_query(&valid_terms, &opts_future).unwrap();
        assert_eq!(
            lexical_page(&catalog, &valid_terms, &f_future, &opts_future, &cancel)
                .unwrap()
                .0,
            0
        );
        assert_eq!(
            semantic_page(
                &catalog,
                std::slice::from_ref(&query_win),
                &f_future,
                &opts_future,
                &cancel
            )
            .unwrap()
            .0,
            0
        );

        let opts_range_p0 = SearchOptions {
            file_filter: Some("dm:2020-01-01..2030-12-31".to_owned()),
            limit: 1,
            offset: 0,
            ..SearchOptions::default()
        };
        let opts_range_p1 = SearchOptions {
            offset: 1,
            ..opts_range_p0.clone()
        };
        let f_range = DocFilter::from_query(&valid_terms, &opts_range_p0).unwrap();
        let (lex_total_p0, lex_p0) =
            lexical_page(&catalog, &valid_terms, &f_range, &opts_range_p0, &cancel).unwrap();
        let (lex_total_p1, lex_p1) =
            lexical_page(&catalog, &valid_terms, &f_range, &opts_range_p1, &cancel).unwrap();
        assert_eq!(lex_total_p0, 2);
        assert_eq!(lex_total_p1, 2);
        assert_eq!(lex_p0.len(), 1);
        assert_eq!(lex_p1.len(), 1);
        assert_ne!(lex_p0[0].doc, lex_p1[0].doc);
        assert!(lex_p0[0].doc != 3 && lex_p1[0].doc != 3);

        // 5. Hybrid 路径分页前过滤（dc:2025-01-01..2025-12-31 仅保留文档 1）
        let t_dc = Terms::parse("dc:2025-01-01..2025-12-31 云帆台账").unwrap();
        let f_dc = DocFilter::from_query(&t_dc, &SearchOptions::default()).unwrap();
        let (_, lex_all) =
            lexical_ranked(&catalog, &t_dc, &f_dc, MatchScope::Document, None, &cancel).unwrap();
        let sem_all =
            semantic_ranked(&catalog, std::slice::from_ref(&query_win), &f_dc, &cancel).unwrap();
        let (hyb_total, hyb_page) = rrf_fuse(
            &lex_all,
            &sem_all,
            &SearchOptions {
                limit: 1,
                offset: 0,
                ..SearchOptions::default()
            },
        );
        assert_eq!(hyb_total, 1);
        assert_eq!(hyb_page.len(), 1);
        assert_eq!(hyb_page[0].doc, 1);
    }

    #[test]
    fn r21_quoted_phrase_boundaries_honorific_space_or_precedence_and_ext_semicolon() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE documents(
                id INTEGER PRIMARY KEY,
                path TEXT NOT NULL,
                ext TEXT NOT NULL DEFAULT 'txt',
                doc_no TEXT,
                issuer TEXT,
                doc_date TEXT,
                urgency TEXT,
                sensitivity TEXT NOT NULL DEFAULT 'none',
                file_size INTEGER NOT NULL DEFAULT 0,
                modified_secs INTEGER NOT NULL DEFAULT 0,
                created_secs INTEGER
             );
             CREATE TABLE segments(
                id INTEGER PRIMARY KEY,
                doc INTEGER NOT NULL,
                location TEXT NOT NULL,
                member_id INTEGER,
                member_ext TEXT,
                body TEXT NOT NULL
             );
             CREATE VIRTUAL TABLE terms USING fts5(tokens, tokenize='unicode61 remove_diacritics 0');",
        )
        .unwrap();

        let docs: &[(i64, &str, &str, &str)] = &[
            (1, "C:\\docs\\punct.txt", "txt", "陆，微在会议中发言"),
            (2, "C:\\docs\\newline.txt", "txt", "陆\n微在次行继续"),
            (3, "C:\\docs\\twoword.txt", "txt", "参会人员：张三 李四"),
            (
                4,
                "C:\\docs\\honorific.doc",
                "doc",
                "关于陆 微同志任职的通知",
            ),
            (5, "C:\\docs\\or_both.docx", "docx", "甲方案 预算审批"),
            (6, "C:\\docs\\or_miss.docx", "docx", "乙方案 仅有标题"),
            (7, "C:\\docs\\or_hit.docx", "docx", "乙方案 预算审批"),
        ];
        for &(id, path, ext, body) in docs {
            db.execute(
                "INSERT INTO documents(id, path, ext) VALUES (?1, ?2, ?3)",
                params![id, path, ext],
            )
            .unwrap();
            db.execute(
                "INSERT INTO segments(id, doc, location, body) VALUES (?1, ?1, '{\"Text\":{\"line\":1}}', ?2)",
                params![id, body],
            )
            .unwrap();
            db.execute(
                "INSERT INTO terms(rowid, tokens) VALUES (?1, ?2)",
                params![id, index_text(body)],
            )
            .unwrap();
        }
        let catalog = dummy_cached(db);
        let cancel = AtomicBool::new(false);

        // 1. 双引号短语严格拒绝跨标点("陆，微")、跨换行("陆\n微")、普通双词单空格误拼("三李" 命中 "张三 李四")，
        //    但允许公文称谓前缀中的单空格二字姓名("关于陆 微同志")。
        for scope in [MatchScope::Document, MatchScope::Segment] {
            let opts = SearchOptions {
                match_scope: scope,
                ..SearchOptions::default()
            };
            let t_luwei = Terms::parse("\"陆微\"").unwrap();
            let f_luwei = DocFilter::from_query(&t_luwei, &opts).unwrap();
            let (tot, res) = lexical_page(&catalog, &t_luwei, &f_luwei, &opts, &cancel).unwrap();
            assert_eq!(tot, 1, "scope={scope:?} res={res:?}");
            assert_eq!(res[0].doc, 4);

            let t_sanli = Terms::parse("\"三李\"").unwrap();
            let f_sanli = DocFilter::from_query(&t_sanli, &opts).unwrap();
            let (tot_sl, res_sl) =
                lexical_page(&catalog, &t_sanli, &f_sanli, &opts, &cancel).unwrap();
            assert_eq!(
                tot_sl, 0,
                "scope={scope:?} 不应误命中 张三 李四: {res_sl:?}"
            );
        }

        // 2. Segment 与 Document 模式对 `A OR B C` 统一按 `(A OR B) AND C` 优先级求值
        let t_or = Terms::parse("甲方案 OR 乙方案 预算审批").unwrap();
        for scope in [MatchScope::Document, MatchScope::Segment] {
            let opts = SearchOptions {
                match_scope: scope,
                ..SearchOptions::default()
            };
            let f_or = DocFilter::from_query(&t_or, &opts).unwrap();
            let (tot, res) = lexical_page(&catalog, &t_or, &f_or, &opts, &cancel).unwrap();
            assert_eq!(tot, 2, "scope={scope:?} res={res:?}");
            let ids: HashSet<i64> = res.iter().map(|r| r.doc).collect();
            assert!(ids.contains(&5) && ids.contains(&7) && !ids.contains(&6));
        }

        // 3. `ext:doc;docx` 分号多后缀解析
        let t_ext = Terms::parse("ext:doc;docx 预算审批").unwrap();
        assert_eq!(t_ext.ext_filters, vec!["doc", "docx"]);
        let opts = SearchOptions::default();
        let f_ext = DocFilter::from_query(&t_ext, &opts).unwrap();
        let (tot_ext, _) = lexical_page(&catalog, &t_ext, &f_ext, &opts, &cancel).unwrap();
        assert_eq!(tot_ext, 2);
    }
}
