//! A single, bounded query implementation shared by every Xunshu search surface.
//!
//! Grammar: `!`/`NOT` binds first, `|`/`OR` second, and whitespace/`AND`
//! last, matching the documented common Everything syntax. Parentheses and
//! angle brackets allow explicit grouping. Unsupported functions are errors.
//! This is an independent implementation from public syntax documentation;
//! it includes no recovered keyword table or proprietary character mappings.

mod parser;
mod phonetic;
pub use phonetic::pinyin_initials;
mod predicates;

use regex::Regex;
use std::{borrow::Cow, cell::OnceCell, error::Error, fmt};
use unicode_normalization::UnicodeNormalization;

pub const MAX_QUERY_BYTES: usize = 8 * 1024;
pub const MAX_TOKENS: usize = 256;
pub const MAX_DEPTH: usize = 24;
pub const MAX_REGEX_BYTES: usize = 2048;
pub const MAX_REGEX_COUNT: usize = 16;
pub const MAX_PHONETIC_CHARS: usize = 128;

/// Borrowed file metadata. Query evaluation never opens a path or file.
#[derive(Debug, Clone, Copy)]
pub struct EntryRef<'a> {
    pub name: &'a str,
    pub path: &'a str,
    pub size: u64,
    /// Seconds from the Unix epoch, UTC.
    pub modified: i64,
    pub is_dir: bool,
    pub source: &'a str,
}

/// 索引的可选属性投影。导入数据缺失的数值保留为未知。
#[derive(Debug, Clone, Copy)]
pub struct QueryMetadata {
    pub size_known: bool,
    pub modified_known: bool,
    pub created: Option<i64>,
    pub attributes: Option<u64>,
}

impl Default for QueryMetadata {
    fn default() -> Self {
        Self {
            size_known: true,
            modified_known: true,
            created: None,
            attributes: None,
        }
    }
}

/// A conservative candidate filter, never a replacement for `Query::matches`.
/// Every returned literal has already passed through [`fold`]. `All` means the
/// query cannot safely narrow the filename index at that branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CandidatePlan {
    All,
    Literal(String),
    Ext(Vec<String>),
    Pinyin(String),
    And(Vec<CandidatePlan>),
    Or(Vec<CandidatePlan>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryError {
    /// UTF-8 byte offset into the original query.
    pub offset: usize,
    pub message: String,
}

impl QueryError {
    pub(crate) fn new(offset: usize, message: impl Into<String>) -> Self {
        Self {
            offset,
            message: message.into(),
        }
    }
}
impl fmt::Display for QueryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}（字节位置 {}）", self.message, self.offset)
    }
}
impl Error for QueryError {}

/// Unicode NFKC normalization followed by Unicode lowercase conversion.
/// This deliberately defines a reproducible public normalization rule rather
/// than claiming full Unicode case folding or accent-insensitive matching.
/// Use this function both when building grams and when looking them up.
pub fn fold(text: &str) -> String {
    if text.is_ascii() {
        return text.to_ascii_lowercase();
    }
    text.nfkc().flat_map(char::to_lowercase).collect()
}

/// 查重模式（对应 Everything 1.5 风格的 `dupe:` 语法）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DupeMode {
    /// 按折叠后的文件名查重（`dupe:name`）。
    Name,
    /// 按文件字节大小查重（`dupe:size`）。
    Size,
    /// 按文件大小与全量 SHA-256 内容查重（`dupe:size;sha256` / `dupe:sha256`）。
    SizeAndSha256,
}

#[derive(Debug, Clone)]
pub struct Query {
    expr: Expr,
    needs_metadata: bool,
    dupe_mode: Option<DupeMode>,
}

impl Query {
    /// 仅在名称精确检索确实为空时启用。保留类型约束，不放宽引号、路径、布尔运算及高级语法。
    pub fn relaxed_filename(&self, raw: &str) -> Option<Self> {
        if raw.contains(['"', '|', '!', '*', '?', '\\', '/']) || self.dupe_mode.is_some() {
            return None;
        }
        let mut next = self.clone();
        let parts = match &mut next.expr {
            Expr::And(items) => items.as_mut_slice(),
            single => std::slice::from_mut(single),
        };
        let mut changed = false;
        for part in parts {
            match part {
                Expr::Leaf(Leaf::Directory(_) | Leaf::Extension(_)) => continue,
                Expr::Leaf(Leaf::Text {
                    field: Field::Name,
                    pattern,
                }) => {
                    let Pattern::Literal {
                        needle,
                        case_sensitive: false,
                    } = pattern
                    else {
                        return None;
                    };
                    let compact: String = needle.chars().filter(|&c| !name_separator(c)).collect();
                    if !compact
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || ('一'..='鿿').contains(&c))
                        || !compact.chars().any(|c| ('一'..='鿿').contains(&c))
                        || !(4..=96).contains(&compact.chars().count())
                    {
                        return None;
                    }
                    // 数字和汉字相邻时允许段间顺序变化。每个数字段仍须完整命中。
                    let mut chunks = Vec::<String>::new();
                    let mut numeric = None;
                    for c in compact.chars() {
                        if numeric != Some(c.is_ascii_digit()) {
                            chunks.push(String::new());
                            numeric = Some(c.is_ascii_digit());
                        }
                        chunks.last_mut()?.push(c);
                    }
                    let anchor = chunks
                        .iter()
                        .filter(|s| s.chars().count() >= 2)
                        .max_by_key(|s| (s.is_ascii(), s.chars().count()))?;
                    let anchor: String = anchor.chars().take(2).collect();
                    *pattern = Pattern::Compact {
                        anchor,
                        chunks,
                        compact,
                    };
                    changed = true;
                }
                _ => return None,
            }
        }
        changed.then_some(next)
    }

    pub fn parse(text: &str) -> Result<Self, QueryError> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_secs().min(i64::MAX as u64) as i64)
            .unwrap_or(0);
        parser::parse(text, now, true).map(|parsed| Self {
            needs_metadata: parsed.expr.needs_metadata(),
            expr: parsed.expr,
            dupe_mode: parsed.dupe_mode,
        })
    }

    /// Deterministic entry point for date-dependent saved searches and tests.
    /// 注入固定时刻，日期边界与真实查询完全相同。
    pub fn parse_at(text: &str, now_unix_utc: i64) -> Result<Self, QueryError> {
        parser::parse(text, now_unix_utc, true).map(|parsed| Self {
            needs_metadata: parsed.expr.needs_metadata(),
            expr: parsed.expr,
            dupe_mode: parsed.dupe_mode,
        })
    }

    /// 若查询中包含 `dupe:` 查重指令，返回对应的查重模式；否则返回 `None`。
    pub fn dupe_mode(&self) -> Option<DupeMode> {
        self.dupe_mode
    }

    /// 普通名字查询可以跳过导入属性解析及附加属性读取。
    pub fn needs_metadata(&self) -> bool {
        self.needs_metadata
    }

    pub fn matches(&self, entry: &EntryRef<'_>) -> bool {
        self.expr
            .evaluate(&Evaluation::new(entry, None, QueryMetadata::default()))
            .score()
            .is_some()
    }

    /// Larger values rank first. Non-matches score -1. Filename/stem exact
    /// matches outrank prefixes, word boundaries and ordinary substrings;
    /// path depth only provides a small, deterministic tie-break feature.
    pub fn score(&self, entry: &EntryRef<'_>) -> i64 {
        self.matched_score(entry).unwrap_or(-1)
    }

    /// Evaluate and rank in one traversal, avoiding a separate matches/score
    /// pass in the resident engine.
    pub fn matched_score(&self, entry: &EntryRef<'_>) -> Option<i64> {
        self.matched_score_prepared(entry, None, path_depth(entry.path))
    }

    /// Whether a predicate requires the full path. When false, an engine may
    /// leave EntryRef::path empty if it supplies the real path depth to
    /// `matched_score_prepared`; filename/source/metadata semantics are unchanged.
    pub fn needs_path(&self) -> bool {
        self.expr.needs_path()
    }

    /// Evaluate with a borrowed normalization hint and precomputed path depth.
    ///
    /// `folded_name`, when Some, MUST equal `fold(entry.name)`. The caller must
    /// establish this invariant when building/validating its immutable index.
    /// `depth` must equal `path_depth(actual_full_path)`. A filename-only query
    /// does not otherwise require that full path to be allocated. Invalid hints
    /// can produce incorrect matches/ranking; they never trigger unsafe code.
    /// Passing None preserves ordinary on-demand normalization.
    pub fn matched_score_prepared(
        &self,
        entry: &EntryRef<'_>,
        folded_name: Option<&str>,
        depth: usize,
    ) -> Option<i64> {
        self.matched_score_with_metadata(entry, folded_name, depth, QueryMetadata::default())
    }

    /// 为导入记录及已索引属性执行统一的过滤和评分。
    pub fn matched_score_with_metadata(
        &self,
        entry: &EntryRef<'_>,
        folded_name: Option<&str>,
        depth: usize,
        metadata: QueryMetadata,
    ) -> Option<i64> {
        self.expr
            .evaluate(&Evaluation::new(entry, folded_name, metadata))
            .score()
            .map(|score| {
                score
                    .saturating_add(50)
                    .saturating_sub(depth.min(50) as i64)
            })
    }

    pub fn candidate_plan(&self) -> CandidatePlan {
        self.expr.candidate_plan()
    }
}

#[derive(Debug, Clone)]
pub(crate) enum Expr {
    All,
    And(Vec<Expr>),
    Or(Vec<Expr>),
    Not(Box<Expr>),
    Leaf(Leaf),
}

#[derive(Debug, Clone)]
pub(crate) enum Leaf {
    Text {
        field: Field,
        pattern: Pattern,
    },
    Directory(bool),
    Extension(Vec<String>),
    Size(predicates::SizePredicate),
    Modified(predicates::DatePredicate),
    Created(predicates::DatePredicate),
    Attributes(u64),
    DirectoryPath {
        path: String,
        case_sensitive: bool,
        recursive: bool,
    },
    DirectoryName {
        needle: String,
        case_sensitive: bool,
        recursive: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Field {
    Name,
    Path,
    Source,
}

#[derive(Debug, Clone)]
pub(crate) enum Pattern {
    Compact {
        anchor: String,
        chunks: Vec<String>,
        compact: String,
    },
    Literal {
        needle: String,
        case_sensitive: bool,
    },
    Glob {
        regex: Regex,
        case_sensitive: bool,
        required_literal: Option<String>,
    },
    Regex(Regex),
    Pinyin {
        needle: String,
        similar: bool,
    },
    Fuzzy(Vec<char>),
    Typo(Vec<char>),
    Smart {
        needle: String,
        chars: Vec<char>,
    },
}

enum EvalResult {
    Known(Option<i64>),
    Unknown,
}

impl EvalResult {
    fn score(self) -> Option<i64> {
        match self {
            Self::Known(score) => score,
            Self::Unknown => None,
        }
    }
}

impl Expr {
    fn needs_metadata(&self) -> bool {
        match self {
            Self::Leaf(
                Leaf::Size(_) | Leaf::Modified(_) | Leaf::Created(_) | Leaf::Attributes(_),
            ) => true,
            Self::And(parts) | Self::Or(parts) => parts.iter().any(Self::needs_metadata),
            Self::Not(part) => part.needs_metadata(),
            _ => false,
        }
    }
    pub(crate) fn and(parts: Vec<Self>) -> Self {
        let mut out = Vec::new();
        for part in parts {
            match part {
                Self::All => (),
                Self::And(children) => out.extend(children),
                other => out.push(other),
            }
        }
        match out.len() {
            0 => Self::All,
            1 => out.remove(0),
            _ => Self::And(out),
        }
    }

    pub(crate) fn or(parts: Vec<Self>) -> Self {
        let mut out = Vec::new();
        for part in parts {
            match part {
                Self::All => return Self::All,
                Self::Or(children) => out.extend(children),
                other => out.push(other),
            }
        }
        match out.len() {
            0 => Self::All,
            1 => out.remove(0),
            _ => Self::Or(out),
        }
    }

    fn evaluate(&self, evaluation: &Evaluation<'_, '_, '_>) -> EvalResult {
        use EvalResult::{Known, Unknown};
        match self {
            Self::All => Known(Some(0)),
            Self::And(parts) => {
                let mut sum = 0_i64;
                let mut unknown = false;
                for part in parts {
                    match part.evaluate(evaluation) {
                        Known(Some(score)) => sum = sum.saturating_add(score),
                        Known(None) => return Known(None),
                        Unknown => unknown = true,
                    }
                }
                if unknown { Unknown } else { Known(Some(sum)) }
            }
            Self::Or(parts) => {
                let mut best = None;
                let mut unknown = false;
                for part in parts {
                    match part.evaluate(evaluation) {
                        Known(score) => best = best.max(score),
                        Unknown => unknown = true,
                    }
                }
                if best.is_none() && unknown {
                    Unknown
                } else {
                    Known(best)
                }
            }
            Self::Not(part) => match part.evaluate(evaluation) {
                Known(score) => Known(score.is_none().then_some(0)),
                Unknown => Unknown,
            },
            Self::Leaf(leaf) => {
                if leaf.metadata_known(evaluation.metadata) {
                    Known(leaf.evaluate(evaluation))
                } else {
                    Unknown
                }
            }
        }
    }

    fn needs_path(&self) -> bool {
        match self {
            Self::Leaf(
                Leaf::DirectoryPath { .. }
                | Leaf::DirectoryName { .. }
                | Leaf::Text {
                    field: Field::Path, ..
                },
            ) => true,
            Self::And(parts) | Self::Or(parts) => parts.iter().any(Self::needs_path),
            Self::Not(part) => part.needs_path(),
            _ => false,
        }
    }

    fn candidate_plan(&self) -> CandidatePlan {
        match self {
            Self::All | Self::Not(_) => CandidatePlan::All,
            Self::Leaf(leaf) => leaf.candidate_plan(),
            Self::And(parts) => {
                let mut out = parts
                    .iter()
                    .map(Self::candidate_plan)
                    .filter(|p| *p != CandidatePlan::All)
                    .collect::<Vec<_>>();
                match out.len() {
                    0 => CandidatePlan::All,
                    1 => out.remove(0),
                    _ => CandidatePlan::And(out),
                }
            }
            Self::Or(parts) => {
                let mut out = Vec::new();
                for part in parts {
                    match part.candidate_plan() {
                        CandidatePlan::All => return CandidatePlan::All,
                        plan => out.push(plan),
                    }
                }
                match out.len() {
                    0 => CandidatePlan::All,
                    1 => out.remove(0),
                    _ => CandidatePlan::Or(out),
                }
            }
        }
    }
}

impl Leaf {
    fn metadata_known(&self, metadata: QueryMetadata) -> bool {
        match self {
            Self::Size(_) => metadata.size_known,
            Self::Modified(_) => metadata.modified_known,
            Self::Created(_) => metadata.created.is_some(),
            Self::Attributes(_) => metadata.attributes.is_some(),
            _ => true,
        }
    }

    fn evaluate(&self, evaluation: &Evaluation<'_, '_, '_>) -> Option<i64> {
        let entry = evaluation.entry;
        match self {
            Self::Directory(expected) => (entry.is_dir == *expected).then_some(0),
            Self::Extension(extensions) => {
                if entry.is_dir {
                    return None;
                }
                let ext = fold(extension(entry.name));
                extensions
                    .iter()
                    .any(|candidate| candidate == &ext)
                    .then_some(0)
            }
            Self::Size(predicate) => predicate.matches(entry.size).then_some(0),
            Self::Modified(predicate) => predicate.matches(entry.modified).then_some(0),
            Self::Created(predicate) => {
                predicate.matches(evaluation.metadata.created?).then_some(0)
            }
            Self::Attributes(mask) => {
                (evaluation.metadata.attributes? & mask == *mask).then_some(0)
            }
            Self::DirectoryPath {
                path,
                case_sensitive,
                recursive,
            } => {
                let candidate = comparable_path(parent_path(entry.path), *case_sensitive);
                let candidate = trim_directory_end(&candidate);
                let expected = trim_directory_end(path);
                (candidate == expected
                    || *recursive
                        && (expected == "/" && candidate.starts_with('/')
                            || candidate
                                .strip_prefix(expected)
                                .is_some_and(|tail| tail.starts_with('/'))))
                .then_some(0)
            }
            Self::DirectoryName {
                needle,
                case_sensitive,
                recursive,
            } => {
                let parent = canonical_separators(parent_path(entry.path));
                let mut components = parent.rsplit('/').filter(|part| !part.is_empty());
                let contains = |part: &str| {
                    if *case_sensitive {
                        part.contains(needle)
                    } else {
                        fold(part).contains(needle)
                    }
                };
                let matched = if *recursive {
                    components.any(contains)
                } else {
                    components.next().is_some_and(contains)
                };
                matched.then_some(0)
            }
            Self::Text { field, pattern } => {
                pattern.score(evaluation, *field).map(|score| match field {
                    Field::Name => score,
                    Field::Path => score.min(400),
                    Field::Source => 0,
                })
            }
        }
    }

    fn candidate_plan(&self) -> CandidatePlan {
        match self {
            Self::Text {
                field: Field::Name,
                pattern: Pattern::Compact { anchor, .. },
            } => CandidatePlan::Literal(anchor.clone()),
            Self::Text {
                field: Field::Name,
                pattern:
                    Pattern::Literal {
                        needle,
                        case_sensitive: false,
                    },
            } if !needle.is_empty() => CandidatePlan::Literal(needle.clone()),
            Self::Text {
                field: Field::Name,
                pattern:
                    Pattern::Glob {
                        required_literal: Some(required),
                        case_sensitive: false,
                        ..
                    },
            } if !required.is_empty() => CandidatePlan::Literal(required.clone()),
            Self::Extension(exts)
                if !exts.is_empty() && exts.len() <= 32 && exts.iter().all(|e| !e.is_empty()) =>
            {
                CandidatePlan::Ext(exts.clone())
            }
            Self::Text {
                field: Field::Name,
                pattern: Pattern::Smart { needle, .. },
            } if needle.len() >= 2 => {
                if needle.bytes().all(|b| b.is_ascii_lowercase()) {
                    CandidatePlan::Or(vec![
                        CandidatePlan::Literal(needle.clone()),
                        CandidatePlan::Pinyin(needle.clone()),
                    ])
                } else {
                    CandidatePlan::Literal(needle.clone())
                }
            }
            // A case-sensitive literal is deliberately All: normalization can
            // compose a combining mark across the matched substring boundary.
            // Treating fold(raw_substring) as required could lose such results.
            _ => CandidatePlan::All,
        }
    }
}

fn name_separator(c: char) -> bool {
    c.is_whitespace()
        || matches!(
            c,
            '-' | '_' | '—' | '–' | '·' | ',' | '、' | '.' | '(' | ')' | '[' | ']' | '【' | '】'
        )
}

impl Pattern {
    fn score(&self, evaluation: &Evaluation<'_, '_, '_>, field: Field) -> Option<i64> {
        let text = evaluation.raw(field, matches!(self, Self::Regex(_)));
        match self {
            Self::Compact {
                anchor,
                chunks,
                compact,
            } => {
                let hay = evaluation.folded(field);
                if !hay.contains(anchor.as_str()) {
                    return None;
                }
                let flat: String = hay.chars().filter(|&c| !name_separator(c)).collect();
                if flat.contains(compact.as_str()) {
                    return Some(690);
                }
                if chunks.len() != 2 || chunks.iter().any(|s| s.chars().count() < 2) {
                    return None;
                }
                chunks
                    .iter()
                    .all(|s| flat.contains(s.as_str()))
                    .then_some(580)
            }
            Self::Literal {
                needle,
                case_sensitive,
            } => {
                let haystack = if *case_sensitive {
                    text
                } else {
                    evaluation.folded(field)
                };
                let allow_extension = field == Field::Name && !evaluation.entry.is_dir;
                literal_score(haystack, needle, allow_extension)
            }
            Self::Glob {
                regex,
                case_sensitive,
                ..
            } => {
                let haystack = if *case_sensitive {
                    text
                } else {
                    evaluation.folded(field)
                };
                regex.is_match(haystack).then_some(700)
            }
            Self::Regex(regex) => regex.is_match(text).then_some(650),
            Self::Pinyin { needle, similar } => {
                phonetic::pinyin_matches(text, needle, *similar).then_some(550)
            }
            Self::Fuzzy(needle) => {
                phonetic::fuzzy_score(text, needle).map(|s| 500 + s.clamp(0, 450))
            }
            Self::Typo(needle) => {
                phonetic::fuzzy_score_typo_tolerant(text, needle, 1).map(|s| 460 + s.clamp(0, 450))
            }
            Self::Smart { needle, chars } => {
                let hay = evaluation.folded(field);
                let allow_extension = field == Field::Name && !evaluation.entry.is_dir;
                if hay.contains(needle.as_str()) {
                    if hay == needle.as_str() {
                        Some(1000)
                    } else if stem_of(hay) == needle.as_str() {
                        Some(920)
                    } else if hay.starts_with(needle.as_str()) {
                        Some(860)
                    } else if allow_extension && matches_exact_extension(hay, needle) {
                        Some(820)
                    } else if first_boundary_char_pos(hay, needle).is_some() {
                        Some(760)
                    } else {
                        Some(720)
                    }
                } else if phonetic::pinyin_matches(text, needle, true) {
                    Some(620)
                } else {
                    // 模糊容错分严格压低至 360..=560，绝不超过精确前缀、扩展名、子串或拼音。
                    phonetic::fuzzy_score_typo_tolerant(text, chars, 1)
                        .map(|s| 360 + (s.clamp(0, 450) * 200 / 450))
                }
            }
        }
    }
}

/// Per-evaluation lazy text cache: a multi-word query normalizes each field at
/// most once, while pure metadata filters allocate no folded filename at all.
struct Evaluation<'data, 'entry, 'prepared> {
    entry: &'entry EntryRef<'data>,
    prepared_name: Option<&'prepared str>,
    metadata: QueryMetadata,
    normalized_name: OnceCell<String>,
    normalized_path: OnceCell<String>,
    normalized_source: OnceCell<String>,
    path: OnceCell<Cow<'data, str>>,
}
impl<'data, 'entry, 'prepared> Evaluation<'data, 'entry, 'prepared> {
    fn new(
        entry: &'entry EntryRef<'data>,
        prepared_name: Option<&'prepared str>,
        metadata: QueryMetadata,
    ) -> Self {
        Self {
            entry,
            prepared_name,
            metadata,
            normalized_name: OnceCell::new(),
            normalized_path: OnceCell::new(),
            normalized_source: OnceCell::new(),
            path: OnceCell::new(),
        }
    }
    fn raw(&self, field: Field, regex: bool) -> &str {
        match field {
            Field::Name => self.entry.name,
            Field::Source => self.entry.source,
            Field::Path if regex => self.entry.path,
            Field::Path => self
                .path
                .get_or_init(|| canonical_separators(self.entry.path))
                .as_ref(),
        }
    }
    fn folded(&self, field: Field) -> &str {
        match field {
            Field::Name => self
                .prepared_name
                .unwrap_or_else(|| self.normalized_name.get_or_init(|| fold(self.entry.name))),
            Field::Source => self
                .normalized_source
                .get_or_init(|| fold(self.entry.source)),
            Field::Path => self
                .normalized_path
                .get_or_init(|| fold(self.raw(field, false))),
        }
    }
}

fn stem_of(text: &str) -> &str {
    text.rsplit_once('.')
        .map_or(text, |(head, _)| if head.is_empty() { text } else { head })
}

fn is_word_boundary_char(c: char) -> bool {
    c.is_whitespace() || !c.is_alphanumeric()
}

fn matches_exact_extension(hay: &str, needle: &str) -> bool {
    let ext_needle = needle.strip_prefix('.').unwrap_or(needle);
    !ext_needle.is_empty() && !ext_needle.contains(['.', '/', '\\']) && extension(hay) == ext_needle
}

fn first_boundary_char_pos(hay: &str, needle: &str) -> Option<usize> {
    if needle.is_empty() {
        return None;
    }
    hay.match_indices(needle).find_map(|(at, _)| {
        (at > 0
            && hay[..at]
                .chars()
                .next_back()
                .is_some_and(is_word_boundary_char))
        .then(|| hay[..at].chars().count())
    })
}

fn literal_score(text: &str, needle: &str, allow_extension: bool) -> Option<i64> {
    let at = text.find(needle)?;
    if text == needle {
        return Some(2000);
    }
    if stem_of(text) == needle {
        return Some(1800);
    }
    let exact_ext = allow_extension && matches_exact_extension(text, needle);
    if at == 0 {
        if needle.is_empty() {
            return Some(1500);
        }
        let boundary_after = text[needle.len()..]
            .chars()
            .next()
            .is_none_or(is_word_boundary_char);
        if boundary_after {
            return Some(1500);
        }
        // 精确扩展名命中给予合理边界加分，避免大量粘连前缀文件无条件把正常文档压出首页。
        return Some(if exact_ext { 1450 } else { 1400 });
    }
    if exact_ext {
        return Some(1450);
    }
    if let Some(boundary_pos) = first_boundary_char_pos(text, needle) {
        return Some(1100 - boundary_pos.min(200) as i64);
    }
    let position = text[..at].chars().count().min(200) as i64;
    Some(800 - position)
}

pub(crate) fn extension(name: &str) -> &str {
    name.rsplit_once('.')
        .filter(|(head, _)| !head.is_empty())
        .map_or("", |(_, tail)| tail)
}

pub(crate) fn is_windows_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
        || path.starts_with("\\\\")
        || path.starts_with("//")
}

pub(crate) fn canonical_separators(path: &str) -> Cow<'_, str> {
    if is_windows_path(path) && path.contains('\\') {
        Cow::Owned(path.replace('\\', "/"))
    } else {
        Cow::Borrowed(path)
    }
}

fn comparable_path(path: &str, case_sensitive: bool) -> String {
    let path = canonical_separators(path);
    if case_sensitive {
        path.into_owned()
    } else {
        fold(&path)
    }
}

fn trim_directory_end(path: &str) -> &str {
    let minimum = if path.starts_with('/') { 1 } else { 0 };
    let trimmed = path.trim_end_matches('/');
    if trimmed.len() < minimum {
        "/"
    } else {
        trimmed
    }
}

pub(crate) fn parent_path(path: &str) -> &str {
    let windows = is_windows_path(path);
    let path = path.trim_end_matches(|c| c == '/' || windows && c == '\\');
    match path.rfind(|c| c == '/' || windows && c == '\\') {
        Some(0) => &path[..1],
        Some(2) if windows && path.as_bytes().get(1) == Some(&b':') => &path[..3],
        Some(at) => &path[..at],
        None => "",
    }
}

/// Count path separators using the path's lexical flavor, independently of the
/// host OS. A backslash in a POSIX filename is not a directory separator.
/// For a valid filename with no separators, this equals the depth of its
/// interned parent prefix, allowing engines to cache the value per directory.
pub fn path_depth(path: &str) -> usize {
    let windows = is_windows_path(path);
    path.chars()
        .filter(|c| *c == '/' || windows && *c == '\\')
        .count()
}

#[cfg(test)]
mod smart_query_tests {
    use super::*;

    #[test]
    fn smart_and_typo_operators_unify_literal_pinyin_and_typo_recall() {
        let cn = EntryRef {
            name: "寻枢设计方案.docx",
            path: "/docs/寻枢设计方案.docx",
            size: 1024,
            modified: 0,
            is_dir: false,
            source: "local",
        };
        let en = EntryRef {
            name: "report_final_2026.pdf",
            path: "/docs/report_final_2026.pdf",
            size: 2048,
            modified: 0,
            is_dir: false,
            source: "local",
        };
        assert!(Query::parse("smart:xssj").unwrap().matches(&cn));
        assert!(Query::parse("smart:xunshu").unwrap().matches(&cn));
        assert!(Query::parse("smart:reprt").unwrap().matches(&en));
        assert!(Query::parse("typo:repxrt").unwrap().matches(&en));
        assert!(!Query::parse("smart:totallyunrelated").unwrap().matches(&cn));
    }

    #[test]
    fn dupe_directives_parse_and_preserve_underlying_filters() {
        let pdf = EntryRef {
            name: "通知.pdf",
            path: "/docs/通知.pdf",
            size: 4096,
            modified: 0,
            is_dir: false,
            source: "local",
        };
        let txt = EntryRef {
            name: "notes.txt",
            path: "/docs/notes.txt",
            size: 4096,
            modified: 0,
            is_dir: false,
            source: "local",
        };

        assert_eq!(Query::parse("report").unwrap().dupe_mode(), None);
        assert_eq!(
            Query::parse("dupe:name").unwrap().dupe_mode(),
            Some(DupeMode::Name)
        );
        assert_eq!(
            Query::parse("dupe:size").unwrap().dupe_mode(),
            Some(DupeMode::Size)
        );
        assert_eq!(
            Query::parse("dupe:sha256").unwrap().dupe_mode(),
            Some(DupeMode::SizeAndSha256)
        );
        assert_eq!(
            Query::parse("dupe:size;sha256").unwrap().dupe_mode(),
            Some(DupeMode::SizeAndSha256)
        );
        assert_eq!(
            Query::parse("dupe:SHA256;SIZE").unwrap().dupe_mode(),
            Some(DupeMode::SizeAndSha256)
        );

        let combined = Query::parse("ext:pdf dupe:size;sha256").unwrap();
        assert_eq!(combined.dupe_mode(), Some(DupeMode::SizeAndSha256));
        assert_eq!(
            combined.candidate_plan(),
            CandidatePlan::Ext(vec!["pdf".into()])
        );
        assert!(combined.matches(&pdf));
        assert!(!combined.matches(&txt));

        // 异常与冲突的 dupe: 语法必须显式拒绝
        for bad in [
            "dupe:",
            "dupe:md5",
            "dupe:name;size",
            "!dupe:size",
            "regex:dupe:size",
            "dupe:name dupe:size",
        ] {
            assert!(Query::parse(bad).is_err(), "expected error for {bad}");
        }
    }

    fn file_entry<'a>(name: &'a str, path: &'a str) -> EntryRef<'a> {
        EntryRef {
            name,
            path,
            size: 1024,
            modified: 0,
            is_dir: false,
            source: "local",
        }
    }

    #[test]
    fn smart_ranking_is_strictly_monotonic_without_fuzzy_inversion() {
        let query = Query::parse("smart:xssj").unwrap();
        let ordered = [
            ("xssj", "/docs/xssj"),
            ("xssj.pdf", "/docs/xssj.pdf"),
            ("xssj_plan.pdf", "/docs/xssj_plan.pdf"),
            ("方案.xssj", "/docs/方案.xssj"),
            ("项目_xssj_终稿.pdf", "/docs/项目_xssj_终稿.pdf"),
            ("myxssjdoc.pdf", "/docs/myxssjdoc.pdf"),
            ("寻枢设计.docx", "/docs/寻枢设计.docx"),
            ("xs_demo_sj.txt", "/docs/xs_demo_sj.txt"),
        ];
        let scores: Vec<i64> = ordered
            .iter()
            .map(|(name, path)| query.score(&file_entry(name, path)))
            .collect();
        for (idx, pair) in scores.windows(2).enumerate() {
            assert!(
                pair[0] > pair[1],
                "层级 {idx} ({}) 应严格高于层级 {} ({})，scores={scores:?}",
                ordered[idx].0,
                idx + 1,
                ordered[idx + 1].0
            );
        }
        // 即便模糊匹配位于极浅路径、精确子串/拼音位于深层目录，也不得发生评分倒挂。
        let shallow_fuzzy = query.score(&file_entry("xs_demo_sj.txt", "/xs_demo_sj.txt"));
        let deep_pinyin = query.score(&file_entry(
            "寻枢设计.docx",
            "/a/b/c/d/e/f/g/h/i/j/k/l/寻枢设计.docx",
        ));
        assert!(
            deep_pinyin > shallow_fuzzy,
            "deep_pinyin={deep_pinyin} must outrank shallow_fuzzy={shallow_fuzzy}"
        );
    }

    #[test]
    fn chinese_numeric_queries_and_prefix_vs_fuzzy_rank_correctly() {
        // 1. smart:2027管综：精确前缀/子串必须严格高于中间插入字符的模糊容错命中。
        let smart_2027 = Query::parse("smart:2027管综").unwrap();
        let smart_names = [
            "2027管综",
            "2027管综.pdf",
            "2027管综数学公式小册子.pdf",
            "复习_2027管综.pdf",
            "某年2027管综讲义.pdf",
            "2027年管综复习资料.pdf",
        ];
        let smart_scores: Vec<i64> = smart_names
            .iter()
            .map(|name| smart_2027.score(&file_entry(name, "/study/file")))
            .collect();
        for pair in smart_scores.windows(2) {
            assert!(pair[0] > pair[1], "smart:2027管综 scores={smart_scores:?}");
        }

        // 2. 管综2027：精确主名 > 词边界前缀 > 粘连前缀 > 词边界子串 > 内部子串；
        //    放宽模式能召回跨段重排的 2027管综数学公式小册子 且同序紧凑匹配排前。
        let gz_2027 = Query::parse("管综2027").unwrap();
        let gz_names = [
            "管综2027.pdf",
            "管综2027_真题.pdf",
            "管综2027数学讲义.pdf",
            "复习-管综2027.pdf",
            "复习管综2027.pdf",
        ];
        let gz_scores: Vec<i64> = gz_names
            .iter()
            .map(|name| gz_2027.score(&file_entry(name, "/study/file")))
            .collect();
        for pair in gz_scores.windows(2) {
            assert!(pair[0] > pair[1], "管综2027 scores={gz_scores:?}");
        }
        let relaxed = gz_2027.relaxed_filename("管综2027").unwrap();
        let same_order = relaxed.score(&file_entry("管综-2027.pdf", "/study/管综-2027.pdf"));
        let swapped = relaxed.score(&file_entry(
            "2027管综数学公式小册子.pdf",
            "/study/2027管综数学公式小册子.pdf",
        ));
        assert!(same_order > swapped && swapped >= 0);

        // 3. 2027管综数学公式小册子：主名精确命中 > 词边界前缀 > 粘连前缀 > 词边界子串。
        let booklet = Query::parse("2027管综数学公式小册子").unwrap();
        let booklet_names = [
            "2027管综数学公式小册子.pdf",
            "2027管综数学公式小册子_终版.pdf",
            "2027管综数学公式小册子汇总.pdf",
            "资料_2027管综数学公式小册子.pdf",
        ];
        let booklet_scores: Vec<i64> = booklet_names
            .iter()
            .map(|name| booklet.score(&file_entry(name, "/study/file")))
            .collect();
        for pair in booklet_scores.windows(2) {
            assert!(
                pair[0] > pair[1],
                "2027管综数学公式小册子 scores={booklet_scores:?}"
            );
        }
    }

    #[test]
    fn literal_and_smart_extension_boundary_weighting_rank_documents_properly() {
        // 验证纯通用词边界与扩展名加权（不含任何样本词硬编码）：
        // 精确全名 > 精确主名 > 词边界前缀 > 精确扩展名 > 粘连前缀 > 词边界子串 > 内部子串。
        for (query_text, names) in [
            (
                "wps",
                [
                    "wps",
                    "wps.exe",
                    "wps_使用说明.docx",
                    "2026年度工作总结.wps",
                    "wpscloudsvr.dll",
                    "backup_wps_old.txt",
                    "mywpsfile.txt",
                ],
            ),
            (
                "csv",
                [
                    "csv",
                    "csv.py",
                    "csv_export.txt",
                    "2026季度销售明细.csv",
                    "csvparser.dll",
                    "raw_csv_dump.txt",
                    "mycsvfile.txt",
                ],
            ),
        ] {
            let query = Query::parse(query_text).unwrap();
            let scores: Vec<i64> = names
                .iter()
                .map(|name| query.score(&file_entry(name, "/docs/file")))
                .collect();
            for pair in scores.windows(2) {
                assert!(
                    pair[0] > pair[1],
                    "query={query_text} names={names:?} scores={scores:?}"
                );
            }
        }

        // Smart 模式下精确前缀 > 精确扩展名 > 词边界子串 > 内部子串。
        let smart_wps = Query::parse("smart:wps").unwrap();
        let smart_wps_names = [
            "wps",
            "wps.exe",
            "wps_使用说明.docx",
            "2026年度工作总结.wps",
            "backup-wps-old.txt",
            "mywpsfile.txt",
        ];
        let smart_wps_scores: Vec<i64> = smart_wps_names
            .iter()
            .map(|name| smart_wps.score(&file_entry(name, "/docs/file")))
            .collect();
        for pair in smart_wps_scores.windows(2) {
            assert!(pair[0] > pair[1], "smart:wps scores={smart_wps_scores:?}");
        }
    }
}
