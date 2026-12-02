//! SQLite FTS5 的有界正文查询。分页、精确索引计数和当前文件验证分开记录。

use crate::{load_db, semantic, snapshot::OpenSnapshot, Policy, WorkerOptions, CONTENT_DB};
use anyhow::{ensure, Context, Result};
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BinaryHeap, HashSet},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    thread,
    time::Duration,
};
use unicode_normalization::UnicodeNormalization;
use unicode_segmentation::UnicodeSegmentation;
use xs_platform::FileRevision;

const MAX_PAGE: usize = 200;
const MAX_QUERY_BYTES: usize = 1024;
const MAX_QUERY_TERMS: usize = 128;
// One bounded ranking prefix per reader. Only IDs/scores are retained, not text.
const MAX_LEXICAL_CACHE_RESULTS: usize = 16_384;
// One in-memory semantic/hybrid prefix per reader; no document text is cached.
const MAX_MODEL_CACHE_RESULTS: usize = 4096;
const MODEL_CACHE_LOOKAHEAD: usize = 256;
// 当前语义实现为精确线性扫描，预算超限时明确报错，绝不静默截断而谎报全库搜索。
const MAX_SEMANTIC_DOT_PRODUCTS: usize = 200_000;

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchMode {
    #[default]
    Lexical,
    Semantic,
    Hybrid,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct SearchOptions {
    pub offset: usize,
    pub limit: usize,
    pub extension_filter: Option<ExtensionFilter>,
}

impl Default for SearchOptions {
    fn default() -> Self {
        Self {
            offset: 0,
            limit: 40,
            extension_filter: None,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct ExtensionFilter {
    pub extensions: Vec<String>,
    pub exclude: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Highlight {
    /// 相对于 snippet 的 UTF-8 字节偏移，右边界不包含。
    pub start: usize,
    pub end: usize,
}

/// 可解释检索证据：仅描述确实参与排序的通道，不把相似度冒充确定性匹配。
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchEvidence {
    #[default]
    Lexical,
    DocumentNumber,
    Semantic,
    LexicalAndSemantic,
}

impl MatchEvidence {
    pub fn label(self) -> &'static str {
        match self {
            Self::Lexical => "正文关键词命中",
            Self::DocumentNumber => "公文字号命中",
            Self::Semantic => "离线语义相似",
            Self::LexicalAndSemantic => "关键词 + 语义共同命中",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ContentHit {
    pub path: String,
    pub location: crate::Location,
    pub snippet: String,
    pub highlights: Vec<Highlight>,
    pub score: f64,
    #[serde(default)]
    pub evidence: MatchEvidence,
    pub(crate) revision: FileRevision,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SearchResponse {
    pub generation: u64,
    pub mode: SearchMode,
    /// 当前快照内的匹配文档数。同一路径有多个匹配片段时只计一次。
    pub indexed_total: usize,
    /// 当前页中，因文件被替换、修改或失去授权而被省略的条目数。
    pub omitted_stale: usize,
    pub hits: Vec<ContentHit>,
    pub(crate) scope_token: String,
    pub(crate) settings_revision: FileRevision,
    pub(crate) catalog_revision: FileRevision,
    #[serde(default)]
    pub(crate) catalog_base_revision: Option<(u8, FileRevision)>,
}

struct Cached {
    revision: FileRevision,
    base_revision: Option<(u8, FileRevision)>,
    generation: u64,
    scope_token: String,
    model: Option<String>,
    db: Connection,
}

pub struct ContentReader {
    dir: PathBuf,
    cached: Option<Cached>,
    model: Option<semantic::ModelClient>,
    lexical_cache: Option<LexicalCache>,
    model_cache: Option<ModelRankCache>,
}

impl ContentReader {
    pub fn new(dir: &Path) -> Self {
        Self {
            dir: dir.into(),
            cached: None,
            model: None,
            lexical_cache: None,
            model_cache: None,
        }
    }

    pub fn release(&mut self) {
        self.cached = None;
        self.model = None;
        self.lexical_cache = None;
        self.model_cache = None;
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
        // SQLite 的安全回调需要独立所有权。外部借用标志在查询存续期转发。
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
        ensure!(
            options.extension_filter.as_ref().is_none_or(|filter| {
                mode == SearchMode::Lexical
                    && filter.extensions.len() <= 128
                    && filter.extensions.iter().all(|ext| ext.len() <= 32)
            }),
            "正文类型筛选需要关键词查询与有效的扩展名"
        );
        let terms = Terms::parse(query)?;
        ensure!(
            terms.document_number.is_none() || mode == SearchMode::Lexical,
            "公文字号使用精确检索"
        );
        let result = self.search_current(query, &terms, mode, options, &cancel);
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
        mode: SearchMode,
        options: &SearchOptions,
        cancel: &Arc<AtomicBool>,
    ) -> Result<SearchResponse> {
        let policy = Policy::load(&self.dir)?;
        let path = self.dir.join(CONTENT_DB);
        let snapshot = OpenSnapshot::open(&path)?;
        let stamp = snapshot.stamp;
        let revision = stamp.publication;
        if !self
            .cached
            .as_ref()
            .is_some_and(|db| db.revision == revision && db.base_revision == stamp.base)
        {
            self.release();
            let loaded = load_db(snapshot, cancel, false)?;
            self.cached = Some(Cached {
                revision,
                base_revision: stamp.base,
                generation: loaded.generation,
                scope_token: loaded.scope,
                model: loaded.model,
                db: loaded.connection,
            });
        }
        let catalog = self.cached.as_mut().expect("正文库已加载");
        ensure!(
            catalog.scope_token == policy.token,
            "正文索引版本、范围或检索功能开关已更改，请重建正文索引"
        );
        let mut cached_page = None;
        let vectors = if matches!(mode, SearchMode::Semantic | SearchMode::Hybrid) {
            ensure!(policy.settings.semantic_enabled, "语义搜索尚未启用");
            let fingerprint = catalog
                .model
                .as_deref()
                .context("正文库缺少语义向量，请重建")?;
            if self.model.is_none() {
                let executable = semantic::adjacent_to(&std::env::current_exe()?);
                self.model = Some(semantic::ModelClient::start(
                    &executable,
                    &WorkerOptions::default(),
                    cancel,
                )?);
            }
            let model = self.model.as_mut().context("语义进程未就绪")?;
            ensure!(
                model.fingerprint() == fingerprint,
                "语义模型已更新，请重建正文库"
            );
            cached_page = self
                .model_cache
                .as_ref()
                .and_then(|cache| cache.page(query, mode, options));
            if cached_page.is_some() {
                Vec::new()
            } else {
                match model.embed(query, cancel) {
                    Ok(vectors) => {
                        ensure!(!vectors.is_empty(), "查询未产生可用的语义向量");
                        vectors
                    }
                    Err(error) => {
                        self.model = None;
                        self.model_cache = None;
                        return Err(error);
                    }
                }
            }
        } else {
            Vec::new()
        };
        policy.verify(&self.dir)?;
        let signal = Arc::clone(cancel);
        catalog
            .db
            .progress_handler(1000, Some(move || signal.load(Ordering::Acquire)))?;
        let mut pending_cache = None;
        let search = (|| {
            let (total, ranked) = if let Some(page) = cached_page {
                page
            } else {
                let prefix = model_cache_options(mode, options);
                let rank_options = prefix.as_ref().unwrap_or(options);
                let (total, ranked) = match mode {
                    SearchMode::Lexical => cached_lexical_page(
                        catalog,
                        terms,
                        options,
                        cancel,
                        &mut self.lexical_cache,
                    )?,
                    SearchMode::Semantic => semantic_page(catalog, &vectors, rank_options, cancel)?,
                    SearchMode::Hybrid => {
                        // 两路必须先得到完整的文档排名再融合，不能用单页候选估计总数：
                        // 否则翻页超过 200 条会出现假空页，也会丢失深页中的双路命中。
                        let (_, lex) = lexical_ranked(catalog, terms, None, cancel)?;
                        let sem = semantic_ranked(catalog, &vectors, cancel)?;
                        rrf_fuse(&lex, &sem, rank_options, cancel)?
                    }
                };
                if prefix.is_some() {
                    let next = ModelRankCache {
                        query: query.to_owned(),
                        mode,
                        total,
                        prefix: ranked,
                    };
                    let page = next
                        .page(query, mode, options)
                        .context("语义排名缓存边界不一致")?;
                    pending_cache = Some(next);
                    page
                } else {
                    (total, ranked)
                }
            };
            let source = Ranking {
                total,
                ranked,
                mode,
            };
            collect_hits(catalog, terms, source, &policy, &self.dir, cancel)
        })();
        let reset = catalog.db.progress_handler(0, None::<fn() -> bool>);
        let response = search?;
        reset?;
        policy.verify(&self.dir)?;
        stamp.verify(&path)?;
        ensure!(!cancel.load(Ordering::Acquire), "正文查询已取消");
        if let Some(next) = pending_cache {
            self.model_cache = Some(next);
        }
        Ok(response)
    }
}

#[derive(Clone, Copy, Debug)]
struct Ranked {
    doc: i64,
    segment: i64,
    score: f64,
    window: Option<(usize, usize)>,
    evidence: MatchEvidence,
}

struct Ranking {
    total: usize,
    ranked: Vec<Ranked>,
    mode: SearchMode,
}

/// 对每份文档只保留 BM25 最强命中段落；无页数截断。
fn lexical_ranked(
    catalog: &Cached,
    terms: &Terms,
    page: Option<&SearchOptions>,
    cancel: &AtomicBool,
) -> Result<(usize, Vec<Ranked>)> {
    let sql = match &terms.document_number {
        Some(number) if number.agency.is_empty() => {
            "SELECT s.doc,s.id,0.0 FROM document_numbers n JOIN segments s ON s.id=n.segment
             WHERE n.year=?1 AND n.serial=?2 ORDER BY s.doc,s.id"
        }
        Some(_) => {
            "SELECT s.doc,s.id,0.0 FROM document_numbers n JOIN segments s ON s.id=n.segment
             WHERE n.year=?1 AND n.serial=?2 AND n.agency=?3 ORDER BY s.doc,s.id"
        }
        None => {
            "SELECT s.doc, s.id, bm25(terms) AS score
         FROM terms JOIN segments s ON s.id=terms.rowid
         WHERE terms MATCH ?1
         ORDER BY score, s.doc, s.id"
        }
    };
    let mut rank = catalog.db.prepare_cached(sql)?;
    let mut rows = match &terms.document_number {
        Some(number) if number.agency.is_empty() => {
            rank.query(params![number.year, number.serial])?
        }
        Some(number) => rank.query(params![number.year, number.serial, number.agency])?,
        None => rank.query([&terms.expression])?,
    };
    let mut docs = HashSet::new();
    let mut excluded = HashSet::new();
    let filter = page.and_then(|options| options.extension_filter.as_ref());
    let mut lookup = filter
        .map(|_| {
            catalog
                .db
                .prepare_cached("SELECT path FROM documents WHERE id=?")
        })
        .transpose()?;
    let mut ranked = Vec::new();
    while let Some(row) = rows.next()? {
        ensure!(!cancel.load(Ordering::Acquire), "正文查询已取消");
        let doc: i64 = row.get(0)?;
        if docs.contains(&doc) || excluded.contains(&doc) {
            continue;
        }
        if let (Some(filter), Some(lookup)) = (filter, lookup.as_mut()) {
            let path: String = lookup.query_row([doc], |row| row.get(0))?;
            let accepted = Path::new(&path)
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| {
                    filter
                        .extensions
                        .iter()
                        .any(|item| ext.eq_ignore_ascii_case(item))
                });
            if accepted == filter.exclude {
                excluded.insert(doc);
                continue;
            }
        }
        if docs.insert(doc) {
            let rank = docs.len() - 1;
            if page.is_none_or(|options| {
                rank >= options.offset && rank < options.offset + options.limit
            }) {
                ranked.push(Ranked {
                    doc,
                    segment: row.get(1)?,
                    score: -row.get::<_, f64>(2)?,
                    window: None,
                    evidence: if terms.document_number.is_some() {
                        MatchEvidence::DocumentNumber
                    } else {
                        MatchEvidence::Lexical
                    },
                });
            }
        }
    }
    Ok((docs.len(), ranked))
}

fn lexical_page(
    catalog: &Cached,
    terms: &Terms,
    options: &SearchOptions,
    cancel: &AtomicBool,
) -> Result<(usize, Vec<Ranked>)> {
    lexical_ranked(catalog, terms, Some(options), cancel)
}

struct LexicalCache {
    expression: String,
    extension_filter: Option<ExtensionFilter>,
    total: usize,
    prefix: Vec<Ranked>,
}

impl LexicalCache {
    fn page(&self, expression: &str, options: &SearchOptions) -> Option<(usize, Vec<Ranked>)> {
        if self.expression != expression || self.extension_filter != options.extension_filter {
            return None;
        }
        if options.offset >= self.total {
            return Some((self.total, Vec::new()));
        }
        let end = options.offset.saturating_add(options.limit).min(self.total);
        if end > self.prefix.len() {
            return None;
        }
        Some((self.total, self.prefix[options.offset..end].to_vec()))
    }
}

fn cached_lexical_page(
    catalog: &Cached,
    terms: &Terms,
    options: &SearchOptions,
    cancel: &AtomicBool,
    cache: &mut Option<LexicalCache>,
) -> Result<(usize, Vec<Ranked>)> {
    ensure!(!cancel.load(Ordering::Acquire), "正文查询已取消");
    if let Some(hit) = cache
        .as_ref()
        .and_then(|item| item.page(&terms.expression, options))
    {
        return Ok(hit);
    }
    // Very deep pages should not allocate a large prefix that cannot serve them.
    if options.offset.saturating_add(options.limit) > MAX_LEXICAL_CACHE_RESULTS {
        return lexical_page(catalog, terms, options, cancel);
    }
    let (total, prefix) = lexical_page(
        catalog,
        terms,
        &SearchOptions {
            offset: 0,
            limit: MAX_LEXICAL_CACHE_RESULTS,
            extension_filter: options.extension_filter.clone(),
        },
        cancel,
    )?;
    let next = LexicalCache {
        expression: terms.expression.clone(),
        extension_filter: options.extension_filter.clone(),
        total,
        prefix,
    };
    let page = next
        .page(&terms.expression, options)
        .context("正文排名缓存边界不一致")?;
    *cache = Some(next);
    Ok(page)
}

// This cache belongs to a verified snapshot and is cleared by ContentReader::release.
// Raw query (not normalized FTS terms) and mode are part of its key: embeddings
// depend on original text, while semantic and hybrid ranking differ.
struct ModelRankCache {
    query: String,
    mode: SearchMode,
    total: usize,
    prefix: Vec<Ranked>,
}

impl ModelRankCache {
    fn page(
        &self,
        query: &str,
        mode: SearchMode,
        options: &SearchOptions,
    ) -> Option<(usize, Vec<Ranked>)> {
        if self.query != query || self.mode != mode {
            return None;
        }
        if options.offset >= self.total {
            return Some((self.total, Vec::new()));
        }
        let end = options.offset.saturating_add(options.limit).min(self.total);
        if end > self.prefix.len() {
            return None;
        }
        Some((self.total, self.prefix[options.offset..end].to_vec()))
    }
}

fn model_cache_options(mode: SearchMode, options: &SearchOptions) -> Option<SearchOptions> {
    let end = options.offset.saturating_add(options.limit);
    if mode == SearchMode::Lexical || end > MAX_MODEL_CACHE_RESULTS {
        return None;
    }
    Some(SearchOptions {
        offset: 0,
        limit: end
            .saturating_add(MODEL_CACHE_LOOKAHEAD)
            .min(MAX_MODEL_CACHE_RESULTS),
        ..SearchOptions::default()
    })
}

/// 每份文档仅提交最佳语义窗口；流式处理避免对所有原始窗口排序。
fn semantic_document_winners(
    catalog: &Cached,
    vectors: &[semantic::Window],
    cancel: &AtomicBool,
    mut visit: impl FnMut(Ranked) -> Result<()>,
) -> Result<()> {
    let total_vectors: i64 = catalog
        .db
        .query_row("SELECT count(*) FROM vectors", [], |row| row.get(0))?;
    check_semantic_budget(usize::try_from(total_vectors)?, vectors.len())?;
    let prepared = semantic::PreparedQueries::new(vectors)?;
    let mut query = catalog.db.prepare_cached(
        "SELECT doc, segment, start, end, embedding FROM vectors ORDER BY doc,segment,start",
    )?;
    let mut rows = query.query([])?;
    let mut current: Option<Ranked> = None;
    while let Some(row) = rows.next()? {
        ensure!(!cancel.load(Ordering::Acquire), "语义查询已取消");
        let ranked = Ranked {
            doc: row.get(0)?,
            segment: row.get(1)?,
            score: prepared.cosine(row.get_ref(4)?.as_blob()?)?,
            window: Some((row.get(2)?, row.get(3)?)),
            evidence: MatchEvidence::Semantic,
        };
        if let Some(best) = current.as_mut() {
            if ranked.doc == best.doc {
                if ranked.score > best.score {
                    *best = ranked;
                }
                continue;
            }
        }
        if let Some(previous) = current.replace(ranked) {
            visit(previous)?;
        }
    }
    if let Some(previous) = current {
        visit(previous)?;
    }
    Ok(())
}

fn check_semantic_budget(rows: usize, query_windows: usize) -> Result<()> {
    ensure!(query_windows > 0, "语义查询没有有效向量");
    ensure!(rows <= MAX_SEMANTIC_DOT_PRODUCTS / query_windows,
        "当前索引的语义向量扫描超过离线资源预算，请改用关键词搜索或缩小授权范围；不会返回不完整的语义结果");
    Ok(())
}

#[cfg(test)]
mod semantic_budget_tests {
    use super::*;

    #[test]
    fn model_rank_cache_is_bounded_and_never_fakes_deep_pages() {
        let query = "预算 Budget";
        let options = SearchOptions {
            offset: 0,
            limit: 40,
            ..SearchOptions::default()
        };
        let prefix = model_cache_options(SearchMode::Semantic, &options).unwrap();
        assert_eq!(prefix.limit, 296);
        let cache = ModelRankCache {
            query: query.into(),
            mode: SearchMode::Semantic,
            total: 10_000,
            prefix: (0..prefix.limit as i64)
                .map(|doc| Ranked {
                    doc,
                    segment: doc,
                    score: 1.0,
                    window: None,
                    evidence: MatchEvidence::Semantic,
                })
                .collect(),
        };
        let (total, page) = cache
            .page(
                query,
                SearchMode::Semantic,
                &SearchOptions {
                    offset: 250,
                    limit: 40,
                    ..SearchOptions::default()
                },
            )
            .unwrap();
        assert_eq!(total, 10_000);
        assert_eq!(page.first().unwrap().doc, 250);
        assert_eq!(page.last().unwrap().doc, 289);
        assert!(cache.page(query, SearchMode::Hybrid, &options).is_none());
        assert!(cache
            .page("预算 budget", SearchMode::Semantic, &options)
            .is_none());
        assert!(cache
            .page(
                query,
                SearchMode::Semantic,
                &SearchOptions {
                    offset: 280,
                    limit: 40,
                    ..SearchOptions::default()
                }
            )
            .is_none());
        assert!(cache
            .page(
                query,
                SearchMode::Semantic,
                &SearchOptions {
                    offset: usize::MAX - 200,
                    limit: 200,
                    ..SearchOptions::default()
                }
            )
            .unwrap()
            .1
            .is_empty());
        assert!(model_cache_options(
            SearchMode::Semantic,
            &SearchOptions {
                offset: 4096,
                limit: 1,
                ..SearchOptions::default()
            }
        )
        .is_none());
        assert_eq!(
            model_cache_options(
                SearchMode::Hybrid,
                &SearchOptions {
                    offset: 4095,
                    limit: 1,
                    ..SearchOptions::default()
                }
            )
            .unwrap()
            .limit,
            MAX_MODEL_CACHE_RESULTS
        );
        assert!(model_cache_options(SearchMode::Lexical, &options).is_none());
        let mut reader = ContentReader::new(Path::new("/synthetic"));
        reader.model_cache = Some(cache);
        reader.release();
        assert!(reader.model_cache.is_none());
    }

    #[test]
    fn semantic_budget_never_silently_truncates() {
        assert!(check_semantic_budget(200_000, 1).is_ok());
        assert!(check_semantic_budget(100_000, 2).is_ok());
        assert!(check_semantic_budget(100_001, 2).is_err());
        assert!(check_semantic_budget(200_001, 1).is_err());
        assert!(check_semantic_budget(0, 0).is_err());
        assert!(check_semantic_budget(1, usize::MAX).is_err());
    }
}

/// 大数据量时的文档质量序：高相似度优先，同分以文档 ID 升序稳定排序。
#[derive(Clone, Copy, Debug)]
struct SemanticBest(Ranked);

impl PartialEq for SemanticBest {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}
impl Eq for SemanticBest {}
impl PartialOrd for SemanticBest {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for SemanticBest {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.0
            .score
            .total_cmp(&other.0.score)
            .then_with(|| other.0.doc.cmp(&self.0.doc))
    }
}

fn semantic_ranked(
    catalog: &Cached,
    vectors: &[semantic::Window],
    cancel: &AtomicBool,
) -> Result<Vec<Ranked>> {
    let mut winners = Vec::new();
    semantic_document_winners(catalog, vectors, cancel, |winner| {
        winners.push(winner);
        Ok(())
    })?;
    winners.sort_unstable_by(|left, right| {
        right
            .score
            .total_cmp(&left.score)
            .then(left.doc.cmp(&right.doc))
    });
    Ok(winners)
}

/// 单独语义模式不再对全库文档做排序：仅保存 offset+limit 个最佳文档。
/// 精确匹配文档总数仍完整计数，深页语义不会产生虚假的空页。
fn semantic_page(
    catalog: &Cached,
    vectors: &[semantic::Window],
    options: &SearchOptions,
    cancel: &AtomicBool,
) -> Result<(usize, Vec<Ranked>)> {
    let capacity = options.offset.saturating_add(options.limit);
    let mut heap = BinaryHeap::<std::cmp::Reverse<SemanticBest>>::new();
    let mut total = 0usize;
    semantic_document_winners(catalog, vectors, cancel, |winner| {
        total = total.checked_add(1).context("语义文档计数溢出")?;
        if capacity == 0 {
            return Ok(());
        }
        let item = SemanticBest(winner);
        if heap.len() < capacity {
            heap.push(std::cmp::Reverse(item));
        } else if heap.peek().is_some_and(|worst| item > worst.0) {
            heap.pop();
            heap.push(std::cmp::Reverse(item));
        }
        Ok(())
    })?;
    let mut page: Vec<_> = heap.into_iter().map(|entry| entry.0 .0).collect();
    page.sort_unstable_by(|left, right| {
        right
            .score
            .total_cmp(&left.score)
            .then(left.doc.cmp(&right.doc))
    });
    Ok((total, page.into_iter().skip(options.offset).collect()))
}

fn collect_hits(
    catalog: &Cached,
    terms: &Terms,
    ranking: Ranking,
    policy: &Policy,
    dir: &Path,
    cancel: &AtomicBool,
) -> Result<SearchResponse> {
    let mut response = SearchResponse {
        generation: catalog.generation,
        mode: ranking.mode,
        indexed_total: ranking.total,
        omitted_stale: 0,
        hits: Vec::with_capacity(ranking.ranked.len()),
        scope_token: catalog.scope_token.clone(),
        settings_revision: policy.revision,
        catalog_revision: catalog.revision,
        catalog_base_revision: catalog.base_revision,
    };
    let mut details = catalog.db.prepare_cached(
        "SELECT d.path, d.revision, s.location, s.body
         FROM segments s JOIN documents d ON d.id=s.doc
         WHERE s.id=?1",
    )?;
    for ranked in ranking.ranked {
        ensure!(!cancel.load(Ordering::Acquire), "正文查询已取消");
        let (path, revision, location, body): (String, String, String, String) = details
            .query_row(params![ranked.segment], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })?;
        let revision = serde_json::from_str(&revision)?;
        let file = Path::new(&path);
        if !policy.allows(dir, file)? || !crate::content_revision_readable(file, revision) {
            response.omitted_stale += 1;
            continue;
        }
        let body = match ranked.window {
            Some((start, end)) => body.get(start..end).context("正文库向量分窗位置无效")?,
            None => &body,
        };
        let (snippet, highlights) = terms.snippet(body);
        response.hits.push(ContentHit {
            path,
            location: serde_json::from_str(&location)?,
            snippet,
            highlights,
            score: ranked.score,
            evidence: ranked.evidence,
            revision,
        });
    }
    Ok(response)
}

struct Token {
    value: String,
    start: usize,
    end: usize,
}

/// 保留所选文档的页／段落顺序。语义独有命中沿用原邻近段落。
pub fn preview_matches(
    dir: &Path,
    response: &SearchResponse,
    row: usize,
    query: &str,
    cancel: &AtomicBool,
) -> Result<Vec<ContentHit>> {
    const LIMIT: usize = 200;
    let hit = response
        .hits
        .get(row)
        .context("正文结果已更新，请重新选择")?;
    crate::validate_response(dir, response)?;
    let terms = Terms::parse(query)?;
    let snapshot = OpenSnapshot::open(&dir.join(CONTENT_DB))?;
    ensure!(
        snapshot.stamp.publication == response.catalog_revision
            && snapshot.stamp.base == response.catalog_base_revision
            && snapshot.head.generation == response.generation,
        "正文索引已更新，请重新搜索"
    );
    let loaded = load_db(snapshot, cancel, false)?;
    let path = &hit.path;
    let (sql, number) = match terms.document_number.as_ref() {
        Some(number) => (
            "SELECT s.location,s.body FROM documents d JOIN segments s ON d.id=s.doc
             WHERE d.path=?1 AND EXISTS (SELECT 1 FROM document_numbers n
               WHERE n.segment=s.id AND n.year=?2 AND n.serial=?3 AND (?4='' OR n.agency=?4))
             ORDER BY s.id LIMIT ?5",
            Some(number),
        ),
        None => (
            "SELECT s.location,s.body FROM documents d JOIN segments s ON d.id=s.doc
             JOIN terms ON terms.rowid=s.id WHERE d.path=?1 AND terms MATCH ?2
             ORDER BY s.id LIMIT ?3",
            None,
        ),
    };
    let mut statement = loaded.connection.prepare(sql)?;
    let mut rows = match number {
        Some(n) => statement.query(params![path, n.year, n.serial, n.agency, LIMIT])?,
        None => statement.query(params![path, terms.expression, LIMIT])?,
    };
    let mut previews = Vec::new();
    while let Some(result) = rows.next()? {
        ensure!(!cancel.load(Ordering::Acquire), "正文预览已取消");
        let body: String = result.get(1)?;
        let (snippet, highlights) = terms.snippet(&body);
        previews.push(ContentHit {
            location: serde_json::from_str(&result.get::<_, String>(0)?)?,
            snippet,
            highlights,
            evidence: if number.is_some() {
                MatchEvidence::DocumentNumber
            } else {
                MatchEvidence::Lexical
            },
            ..hit.clone()
        });
    }
    if previews.is_empty() {
        previews.push(hit.clone());
    }
    crate::validate_response(dir, response)?;
    Ok(previews)
}

fn is_han(c: char) -> bool {
    matches!(c, '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}' | '\u{f900}'..='\u{faff}'
        | '\u{20000}'..='\u{2ffff}' | '\u{30000}'..='\u{323af}')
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
                    });
                }
            } else {
                let token = current.get_or_insert_with(|| Token {
                    value: String::new(),
                    start,
                    end,
                });
                token.value.push(ch);
                token.end = end;
            }
        }
    }
    result.extend(current);
    result
}

pub(crate) fn index_text(text: &str) -> String {
    tokenize(text)
        .into_iter()
        .map(|token| token.value)
        .collect::<Vec<_>>()
        .join(" ")
}

struct Terms {
    groups: Vec<Vec<String>>,
    expression: String,
    document_number: Option<xs_query::DocumentNumber>,
}

impl Terms {
    fn parse(query: &str) -> Result<Self> {
        ensure!(query.len() <= MAX_QUERY_BYTES, "正文查询超出长度限制");
        if let Some(document_number) = xs_query::DocumentNumber::from_query(query)? {
            return Ok(Self {
                groups: Vec::new(),
                expression: format!(
                    "#docno/{}/{}/{}",
                    document_number.agency, document_number.year, document_number.serial
                ),
                document_number: Some(document_number),
            });
        }
        let groups: Vec<Vec<String>> = query
            .split_whitespace()
            .map(|word| {
                tokenize(word)
                    .into_iter()
                    .map(|token| token.value)
                    .collect::<Vec<_>>()
            })
            .filter(|tokens| !tokens.is_empty())
            .collect();
        let count: usize = groups.iter().map(Vec::len).sum();
        ensure!(
            (1..=MAX_QUERY_TERMS).contains(&count),
            "正文查询应包含 1–128 个词项"
        );
        // 输入经词项拆分后只剩字母、数字和组合符，参数绑定同时隔离 SQL。
        let expression = groups
            .iter()
            .map(|tokens| format!("\"{}\"", tokens.join(" ")))
            .collect::<Vec<_>>()
            .join(" AND ");
        Ok(Self {
            groups,
            expression,
            document_number: None,
        })
    }

    fn snippet(&self, body: &str) -> (String, Vec<Highlight>) {
        let mut spans = Vec::new();
        if let Some(number) = &self.document_number {
            spans.extend(
                xs_query::DocumentNumber::in_text(body)
                    .filter(|(actual, _)| number.matches(actual))
                    .map(|(_, span)| (span.start, span.end)),
            );
        } else {
            let tokens = tokenize(body);
            // 保留 BM25 的重复词语义，仅在生成高亮时合并重复词项。
            let mut groups: Vec<_> = self.groups.iter().collect();
            groups.sort_unstable();
            groups.dedup();
            for group in groups {
                for slice in tokens.windows(group.len()) {
                    if slice
                        .iter()
                        .zip(group)
                        .all(|(token, term)| &token.value == term)
                    {
                        spans.push((slice[0].start, slice[slice.len() - 1].end));
                    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use xs_platform::{FileIdentity, FileTimestamp};

    #[test]
    fn semantic_ranking_considers_last_document_and_every_window() {
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE vectors(doc INTEGER,segment INTEGER,start INTEGER,end INTEGER,embedding BLOB,
                                  PRIMARY KEY(doc, segment, start)) WITHOUT ROWID;",
        ).unwrap();
        let mut weak = vec![0.0; semantic::DIMENSION];
        weak[0] = 1.0;
        let mut strong = vec![0.0; semantic::DIMENSION];
        strong[1] = 1.0;
        let query = semantic::Window {
            start: 0,
            end: 1,
            vector: strong,
        };
        let weak = semantic::Window {
            start: 0,
            end: 1,
            vector: weak,
        }
        .bytes();
        let strong = query.bytes();
        let tx = db.transaction().unwrap();
        {
            let mut insert = tx
                .prepare("INSERT INTO vectors VALUES (?1,?1,?2,?3,?4)")
                .unwrap();
            for doc in 1..=20_001 {
                insert.execute(params![doc, 0, 1, &weak]).unwrap();
            }
            insert.execute(params![20_001, 1, 2, &strong]).unwrap();
        }
        tx.commit().unwrap();
        let stamp = FileTimestamp {
            seconds: 0,
            nanoseconds: 0,
        };
        let catalog = Cached {
            revision: FileRevision {
                identity: FileIdentity {
                    volume: 0,
                    object: [0; 16],
                },
                size: 0,
                modified: stamp,
                changed: stamp,
            },
            base_revision: None,
            generation: 1,
            scope_token: String::new(),
            model: None,
            db,
        };
        let (count, page) = semantic_page(
            &catalog,
            &[query],
            &SearchOptions {
                limit: 1,
                offset: 0,
                ..SearchOptions::default()
            },
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(count, 20_001);
        assert_eq!(page[0].doc, 20_001);
        assert_eq!(page[0].segment, 20_001);
        assert_eq!(page[0].window, Some((1, 2)));
        assert_eq!(page[0].score, 1.0);
    }
}

#[cfg(test)]
mod semantic_topk_tests {
    use super::*;
    use xs_platform::{FileIdentity, FileTimestamp};

    #[test]
    fn top_k_matches_full_sort_with_ties_and_multiple_windows() {
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE vectors(doc INTEGER,segment INTEGER,start INTEGER,end INTEGER,embedding BLOB,PRIMARY KEY(doc,segment,start)) WITHOUT ROWID;").unwrap();
        let mut query_vector = vec![0.0f32; semantic::DIMENSION];
        query_vector[0] = 1.0;
        let query = semantic::Window {
            start: 0,
            end: 1,
            vector: query_vector,
        };
        let mut weak = vec![0.0f32; semantic::DIMENSION];
        weak[1] = 1.0;
        let weak = semantic::Window {
            start: 0,
            end: 1,
            vector: weak,
        }
        .bytes();
        let strong = query.bytes();
        let tx = db.transaction().unwrap();
        {
            let mut insert = tx
                .prepare("INSERT INTO vectors VALUES (?1, ?2, ?3, ?4, ?5)")
                .unwrap();
            for doc in 1..=500 {
                insert.execute(params![doc, doc * 10, 0, 1, &weak]).unwrap();
                if doc % 7 == 0 {
                    insert
                        .execute(params![doc, doc * 10 + 1, 1, 2, &strong])
                        .unwrap();
                }
            }
        }
        tx.commit().unwrap();
        let stamp = FileTimestamp {
            seconds: 0,
            nanoseconds: 0,
        };
        let catalog = Cached {
            revision: FileRevision {
                identity: FileIdentity {
                    volume: 0,
                    object: [0; 16],
                },
                size: 0,
                modified: stamp,
                changed: stamp,
            },
            base_revision: None,
            generation: 1,
            scope_token: String::new(),
            model: None,
            db,
        };
        let cancel = AtomicBool::new(false);
        let expected = semantic_ranked(&catalog, std::slice::from_ref(&query), &cancel).unwrap();
        assert_eq!(expected.len(), 500);
        assert_eq!(expected[0].doc, 7);
        for offset in [0, 1, 7, 100, 301, 499, 500] {
            let options = SearchOptions {
                offset,
                limit: 17,
                ..SearchOptions::default()
            };
            let (total, page) =
                semantic_page(&catalog, std::slice::from_ref(&query), &options, &cancel).unwrap();
            assert_eq!(total, expected.len());
            let want: Vec<_> = expected
                .iter()
                .skip(offset)
                .take(17)
                .map(|r| (r.doc, r.segment, r.score))
                .collect();
            let got: Vec<_> = page.iter().map(|r| (r.doc, r.segment, r.score)).collect();
            assert_eq!(got, want, "offset={offset}");
        }
        cancel.store(true, Ordering::Release);
        assert!(semantic_page(&catalog, &[query], &SearchOptions::default(), &cancel).is_err());
    }
}

/// RRF 在文档 ID 级融合，而非正文片段 ID 级。强词法命中保留可高亮的原段落。
fn rrf_fuse(
    lexical: &[Ranked],
    semantic: &[Ranked],
    options: &SearchOptions,
    cancel: &AtomicBool,
) -> Result<(usize, Vec<Ranked>)> {
    use std::collections::HashMap;
    const RRF_K: f64 = 60.0;
    let mut fused: HashMap<i64, Ranked> = HashMap::new();
    for (rank, item) in lexical.iter().enumerate() {
        if rank.is_multiple_of(128) {
            ensure!(!cancel.load(Ordering::Acquire), "混合查询已取消");
        }
        // 词法和语义分数不同尺度，创建条目时不得沿用原始分数。
        let entry = fused.entry(item.doc).or_insert(Ranked {
            score: 0.0,
            ..*item
        });
        entry.score += 1.0 / (RRF_K + rank as f64 + 1.0);
    }
    for (rank, item) in semantic.iter().enumerate() {
        if rank.is_multiple_of(128) {
            ensure!(!cancel.load(Ordering::Acquire), "混合查询已取消");
        }
        let entry = fused.entry(item.doc).or_insert(Ranked {
            score: 0.0,
            ..*item
        });
        entry.score += 1.0 / (RRF_K + rank as f64 + 1.0);
        if entry.evidence == MatchEvidence::Lexical {
            entry.evidence = MatchEvidence::LexicalAndSemantic;
        }
        // 词法命中优先作展示证据，确保摘要能高亮输入的原词。
        // 纯语义命中展示语义得分最强的分窗。
    }
    ensure!(!cancel.load(Ordering::Acquire), "混合查询已取消");
    let total = fused.len();
    if options.offset >= total || options.limit == 0 {
        return Ok((total, Vec::new()));
    }
    let capacity = options.offset.saturating_add(options.limit).min(total);
    let mut heap = BinaryHeap::<std::cmp::Reverse<SemanticBest>>::new();
    for (n, item) in fused.into_values().enumerate() {
        if n.is_multiple_of(128) {
            ensure!(!cancel.load(Ordering::Acquire), "混合查询已取消");
        }
        let item = SemanticBest(item);
        if heap.len() < capacity {
            heap.push(std::cmp::Reverse(item));
        } else if heap.peek().is_some_and(|worst| item > worst.0) {
            heap.pop();
            heap.push(std::cmp::Reverse(item));
        }
    }
    let mut page: Vec<_> = heap.into_iter().map(|entry| entry.0 .0).collect();
    page.sort_unstable_by(|a, b| b.score.total_cmp(&a.score).then(a.doc.cmp(&b.doc)));
    ensure!(!cancel.load(Ordering::Acquire), "混合查询已取消");
    Ok((total, page.into_iter().skip(options.offset).collect()))
}

#[cfg(test)]
mod hybrid_rrf_tests {
    use super::*;

    #[test]
    fn rrf_fuses_distinct_segments_of_same_document() {
        let lex = vec![
            Ranked {
                doc: 1,
                segment: 11,
                score: 10.0,
                window: None,
                evidence: MatchEvidence::Lexical,
            },
            Ranked {
                doc: 2,
                segment: 21,
                score: 8.0,
                window: None,
                evidence: MatchEvidence::Lexical,
            },
        ];
        let sem = vec![
            Ranked {
                doc: 2,
                segment: 22,
                score: 0.92,
                window: Some((0, 32)),
                evidence: MatchEvidence::Semantic,
            },
            Ranked {
                doc: 3,
                segment: 31,
                score: 0.90,
                window: Some((0, 32)),
                evidence: MatchEvidence::Semantic,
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
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(total, 3);
        assert_eq!(page[0].doc, 2);
        assert_eq!(
            page[0].segment, 21,
            "词法证据可高亮，跨段落命中不能产生两个文件"
        );
        assert!(page[0].window.is_none());
        assert_eq!(page[0].evidence, MatchEvidence::LexicalAndSemantic);
        assert_eq!(page[1].evidence, MatchEvidence::Lexical);
        assert_eq!(page[2].evidence, MatchEvidence::Semantic);
        assert_eq!(page.iter().filter(|hit| hit.doc == 2).count(), 1);
    }

    #[test]
    fn hybrid_top_k_matches_full_reference_sort() {
        let make = |doc, evidence| Ranked {
            doc,
            segment: doc,
            score: 1.0,
            window: None,
            evidence,
        };
        let lex: Vec<_> = (0..3000)
            .filter(|doc| doc % 3 != 0)
            .map(|doc| make(doc, MatchEvidence::Lexical))
            .collect();
        let sem: Vec<_> = (0..3000)
            .rev()
            .filter(|doc| doc % 5 != 0)
            .map(|doc| make(doc, MatchEvidence::Semantic))
            .collect();
        let mut scores = std::collections::BTreeMap::<i64, f64>::new();
        for source in [&lex, &sem] {
            for (rank, hit) in source.iter().enumerate() {
                *scores.entry(hit.doc).or_default() += 1.0 / (61.0 + rank as f64);
            }
        }
        let mut expected: Vec<_> = scores.into_iter().collect();
        expected.sort_unstable_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        for offset in [0, 1, 199, 1000, 2799, 3000, usize::MAX - 200] {
            let (total, actual) = rrf_fuse(
                &lex,
                &sem,
                &SearchOptions {
                    offset,
                    limit: 200,
                    ..SearchOptions::default()
                },
                &AtomicBool::new(false),
            )
            .unwrap();
            assert_eq!(total, expected.len());
            assert_eq!(
                actual
                    .iter()
                    .map(|hit| (hit.doc, hit.score))
                    .collect::<Vec<_>>(),
                expected
                    .iter()
                    .skip(offset)
                    .take(200)
                    .copied()
                    .collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn repeated_terms_preserve_snippet_highlights() {
        let body = format!("前缀{}后缀", "中文报告 budget ".repeat(200));
        let one = Terms::parse("报告 budget").unwrap();
        let many = Terms::parse(&"报告 budget ".repeat(40)).unwrap();
        let (a, ah) = one.snippet(&body);
        let (b, bh) = many.snippet(&body);
        assert_eq!(a, b);
        assert_eq!(
            ah.iter().map(|h| (h.start, h.end)).collect::<Vec<_>>(),
            bh.iter().map(|h| (h.start, h.end)).collect::<Vec<_>>()
        );
        assert_ne!(one.expression, many.expression);
    }

    #[test]
    fn hybrid_deep_pagination_has_no_artificial_200_document_ceiling() {
        let lex: Vec<Ranked> = (0..350)
            .map(|doc| Ranked {
                doc,
                segment: doc * 10,
                score: 1.0,
                window: None,
                evidence: MatchEvidence::Lexical,
            })
            .collect();
        let sem: Vec<Ranked> = (100..450)
            .map(|doc| Ranked {
                doc,
                segment: doc * 10 + 1,
                score: 0.8,
                window: Some((0, 1)),
                evidence: MatchEvidence::Semantic,
            })
            .collect();
        let mut ids = std::collections::HashSet::new();
        for offset in (0..450).step_by(37) {
            let (total, page) = rrf_fuse(
                &lex,
                &sem,
                &SearchOptions {
                    offset,
                    limit: 37,
                    ..SearchOptions::default()
                },
                &AtomicBool::new(false),
            )
            .unwrap();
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
            &AtomicBool::new(false),
        )
        .unwrap();
        assert!(past_end.is_empty());
        assert!(rrf_fuse(
            &lex,
            &sem,
            &SearchOptions::default(),
            &AtomicBool::new(true)
        )
        .is_err());
    }
}

#[cfg(test)]
mod lexical_cache_tests {
    use super::*;

    #[test]
    fn cache_preserves_total_and_never_claims_missing_prefix_is_empty() {
        let prefix = (0..10)
            .map(|doc| Ranked {
                doc,
                segment: doc,
                score: 1.0,
                window: None,
                evidence: MatchEvidence::Lexical,
            })
            .collect();
        let cache = LexicalCache {
            extension_filter: None,
            expression: "query".into(),
            total: 100,
            prefix,
        };
        let (total, page) = cache
            .page(
                "query",
                &SearchOptions {
                    offset: 8,
                    limit: 2,
                    ..SearchOptions::default()
                },
            )
            .unwrap();
        assert_eq!(total, 100);
        assert_eq!(
            page.iter().map(|row| row.doc).collect::<Vec<_>>(),
            vec![8, 9]
        );
        assert!(cache
            .page(
                "query",
                &SearchOptions {
                    offset: 8,
                    limit: 3,
                    ..SearchOptions::default()
                }
            )
            .is_none());
        assert!(cache.page("other", &SearchOptions::default()).is_none());
        assert!(cache
            .page(
                "query",
                &SearchOptions {
                    offset: 100,
                    limit: 1,
                    ..SearchOptions::default()
                }
            )
            .unwrap()
            .1
            .is_empty());
    }
}
