//! 统一查询计划（单一事实源）：保证文件名轨道与正文轨道遵守完全一致的路径、扩展名、对象类型与授权范围约束。
//!
//! 设计原则：
//! - 严格区分 `Unrestricted`（未指定路径）、`Prefixes(non-empty)`（有效目录交集）、
//!   `EmptyImpossible`（路径合法但解析或交集为空，必须返回 0）与 `Unauthorized`（超出已授权范围，必须返回 0）；
//! - 绝对禁止把无法解析或交集为空的路径/扩展名条件退化为“无限制”；
//! - 相对路径（如 `path:财务`、`path:子目录\财务`、`path:绝不存在的目录`）按完整路径分量精确匹配，
//!   严格区分 `财务` 与 `财务2`；
//! - `Filter::Folders`（仅文件夹）与 `folder:` 语法严格阻断文档正文命中；
//! - 工作区预设（政务公文 / 统计表格 / 扫描与图片）与 `ext:` 取严格交集并同步覆盖正文。

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;
use xs_content::MatchScope;

use crate::{omnibox_tools, Filter, WorkspacePreset};

/// 主窗口并行融合正文最大展示条数。
pub(crate) const PLAN_MAIN_CONTENT_LIMIT: usize = 8;
/// 快捷搜索并行融合正文最大展示条数。
pub(crate) const PLAN_QUICK_CONTENT_LIMIT: usize = 5;
/// 仅正文模式（`c:` 或 Tab 切换）最大展示条数。
pub(crate) const PLAN_CONTENT_ONLY_LIMIT: usize = 10;

/// 统一路径约束状态：绝不把空集合或越权路径静默降级为无限制。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PathConstraint {
    /// 未指定路径限制（按当前已授权根检索）。
    Unrestricted,
    /// 已解析出的有效目录前缀交集（至少 1 个合法路径）。
    Prefixes(Vec<String>),
    /// 目录索引尚未建完且降级磁盘遍历已触及安全上限，暂无法确认目标相对目录是否存在。
    PendingIndex { reason: String },
    /// 路径条件合法但解析/交集为空（如 `path:绝不存在的目录` 或空交集），必须严格返回 0 命中。
    EmptyImpossible { reason: String },
    /// 路径超出当前已授权目录范围，必须严格返回 0 命中并提示未授权。
    Unauthorized { reason: String },
}

impl PathConstraint {
    /// 转换为传给 `xs_content::SearchOptions.path_prefixes` 的参数：
    /// - `Unrestricted` -> `None`
    /// - `Prefixes(v)` -> `Some(v)`
    /// - `PendingIndex` / `EmptyImpossible` / `Unauthorized` -> `Some(vec![])`（严格返回 0，绝不退回不限制）
    pub fn to_content_prefixes(&self) -> Option<Vec<String>> {
        match self {
            Self::Unrestricted => None,
            Self::Prefixes(prefixes) => Some(prefixes.clone()),
            Self::PendingIndex { .. }
            | Self::EmptyImpossible { .. }
            | Self::Unauthorized { .. } => Some(Vec::new()),
        }
    }

    pub fn block_reason(&self) -> Option<&str> {
        match self {
            Self::PendingIndex { reason }
            | Self::EmptyImpossible { reason }
            | Self::Unauthorized { reason } => Some(reason.as_str()),
            Self::Unrestricted | Self::Prefixes(_) => None,
        }
    }
}

/// 统一查询计划输入上下文。
#[derive(Clone, Debug)]
pub struct QueryPlanInput<'a> {
    pub raw_query: &'a str,
    pub filter: Filter,
    pub workspace: WorkspacePreset,
    pub smart_mode: bool,
    pub content_enabled: bool,
    pub quick_view: bool,
    pub quick_content_only: bool,
    pub match_scope: MatchScope,
    /// 当前已授权的文件名根列表。
    pub name_roots: &'a [String],
    /// 当前已授权的正文根列表（启用正文时有效）。
    pub content_roots: &'a [String],
    /// 若提供授权校验上下文，则绝对路径必须与已授权根相交；为 `false` 时仅在无根上下文下做纯语法规划。
    pub enforce_authorized_roots: bool,
}

/// 跨入口复用的单一事实源查询计划（主框、快捷框、仅正文、正文工作台、展开全部、分页、`--folder` 统一复用）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnifiedQueryPlan {
    pub raw_query: String,
    /// 供正文引擎使用的纯正文检索词（已剥离 `path:`/`ancestor:`/`ext:`/`file:`/`folder:` 等结构化条件）。
    pub clean_content_query: String,
    /// 供文件名引擎使用的规范化查询表达式（相对路径已解析为精确 `ancestor:"..."`，并合并工作区与对象筛选）。
    pub effective_name_query: String,
    /// 仅正文模式（`c:` 前缀或快捷框 Tab 仅正文）。
    pub content_only: bool,
    /// 正文返回条数上限。
    pub content_limit: usize,
    /// 正文匹配作用域（同文档 / 同段落）。
    pub match_scope: MatchScope,
    /// 统一路径约束（同时作用于文件名与正文）。
    pub path_constraint: PathConstraint,
    /// 合并工作区预设与 `ext:` 后的严格扩展名白名单；`Some(vec![])` 表示交集为空，严格返回 0。
    pub ext_filter: Option<Vec<String>>,
    /// 当扩展名交集为空时的中文解释。
    pub ext_impossible_reason: Option<String>,
    /// 提取并校验通过的文件属性筛选表达式（`size:`/`dm:`/`dc:` 及其别名与否定形式），同步透传给正文引擎。
    pub file_filter: Option<String>,
    /// 当 `size:`/`dm:`/`dc:` 语法非法时的明确中文错误提示（显式阻断，绝不静默丢弃）。
    pub file_filter_error: Option<String>,
    /// 当文件名轨道被路径/扩展名/属性语法/仅正文等条件阻断时的原因。
    pub name_blocked_reason: Option<String>,
    /// 当正文轨道被仅文件夹/路径/扩展名/属性语法/查重等条件阻断时的原因。
    pub content_blocked_reason: Option<String>,
    /// 是否实际执行文件名检索。
    pub should_run_name: bool,
    /// 是否实际执行正文检索。
    pub should_run_content: bool,
    /// 是否显式或通过界面选择了仅文件夹筛选。
    pub folders_only: bool,
    /// 是否处于查重模式。
    pub is_dupe: bool,
}

impl UnifiedQueryPlan {
    /// 获取传给正文引擎的 `path_prefixes`（阻断态返回 `Some(vec![])`，绝不退化为 `None`）。
    pub fn content_path_prefixes(&self) -> Option<Vec<String>> {
        self.path_constraint.to_content_prefixes()
    }

    /// 若存在影响双通道的范围或属性语法阻断原因，返回首个明确提示。
    pub fn scope_block_reason(&self) -> Option<&str> {
        self.file_filter_error
            .as_deref()
            .or_else(|| self.path_constraint.block_reason())
            .or(self.ext_impossible_reason.as_deref())
    }
}

/// 目录解析抽象：生产环境优先由已加载内存文件名索引 + 正文库目录索引直接提供全深度目录集合（零磁盘遍历、无深度与数量截断）；
/// 索引未就绪时可降级到本地文件系统受限遍历并显式上报是否截断；单元测试可注入内存目录树实现确定性断言。
pub trait DirectoryResolver {
    /// 检查给定路径是否为存在的目录（可选优化，允许返回已知子目录）。
    fn is_dir(&self, path: &str) -> bool;
    /// 列举某已授权根下的子目录列表（用于精确分量匹配相对路径）。
    fn list_subdirs(&self, root: &str) -> Vec<String>;
    /// 从索引按相对目录末段查找候选，避免复制全量目录。布尔值表示仍有未完成的覆盖范围。
    fn find_indexed_dirs(
        &self,
        _rel_parts: &[String],
        _roots: &[String],
    ) -> Option<(Vec<String>, bool)> {
        None
    }
    /// 降级列举某已授权根下的子目录并返回是否触及遍历安全上限（`truncated = true` 时严禁断言相对目录不存在）。
    fn list_subdirs_checked(&self, root: &str) -> (Vec<String>, bool) {
        (self.list_subdirs(root), false)
    }
}

/// 仅常驻一份显示路径。按末段摘要查找候选，完整路径在命中时复核，摘要碰撞不改变结果。
#[derive(Default)]
pub struct DirectoryCatalog {
    by_leaf: Vec<(u64, Box<str>)>,
}

impl DirectoryCatalog {
    fn leaf_key(name: &str) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut digest = std::collections::hash_map::DefaultHasher::new();
        name.to_lowercase().hash(&mut digest);
        digest.finish()
    }

    pub fn new(paths: Vec<String>) -> Self {
        let mut catalog = Self {
            by_leaf: Vec::with_capacity(paths.len()),
        };
        for dir in paths {
            // 本地索引中绝大多数路径已经符合显示格式。直接移交原字符串，避免每次
            // 后台换代都为十几万个目录反复构造斜杠替换、折叠和格式化的临时副本。
            let display = if matches!(dir.as_bytes(), [b'A'..=b'Z', b':', b'\\', ..])
                && !dir.ends_with(['\\', '"'])
                && !dir.ends_with(char::is_whitespace)
                && !dir.contains('/')
                && !dir.contains("\\\\")
            {
                dir
            } else if let Some(display) = canonical_display_path(&dir) {
                display
            } else {
                continue;
            };
            if let Some(leaf) = display
                .trim_end_matches(['/', '\\'])
                .rsplit(['/', '\\'])
                .next()
            {
                catalog
                    .by_leaf
                    .push((Self::leaf_key(leaf), display.into_boxed_str()));
            }
        }
        catalog.by_leaf.sort_unstable_by_key(|row| row.0);
        catalog
    }

    fn find(&self, rel_parts: &[String], root_keys: &[String], out: &mut Vec<String>) {
        let Some(leaf) = rel_parts.last() else {
            return;
        };
        let hash = Self::leaf_key(leaf);
        let begin = self.by_leaf.partition_point(|row| row.0 < hash);
        let candidates = self.by_leaf[begin..].iter().take_while(|row| row.0 == hash);
        let suffix = rel_parts.join("/");
        let folded = suffix.to_lowercase();
        for (_, display) in candidates {
            let Some(key) = normalize_compare_key(display) else {
                continue;
            };
            let expected = if cfg!(windows) || is_windows_style_path(display) {
                &folded
            } else {
                &suffix
            };
            let trimmed_key = key.trim_end_matches('/');
            if (trimmed_key == expected
                || trimmed_key
                    .strip_suffix(expected)
                    .is_some_and(|prefix| prefix.ends_with('/')))
                && root_keys
                    .iter()
                    .any(|root| normalized_path_is_within(&key, root))
            {
                out.push(display.to_string());
            }
        }
    }
}

/// 查询线程复用两份不可变目录快照，无需拼接全量目录或遍历磁盘。
pub struct IndexBackedDirectoryResolver {
    name: Option<Arc<DirectoryCatalog>>,
    content: Option<Arc<DirectoryCatalog>>,
    coverage_pending: bool,
    allow_fs_fallback: bool,
}

impl IndexBackedDirectoryResolver {
    pub fn snapshots(
        name: Option<Arc<DirectoryCatalog>>,
        content: Option<Arc<DirectoryCatalog>>,
        coverage_pending: bool,
    ) -> Self {
        Self {
            name,
            content,
            coverage_pending,
            allow_fs_fallback: false,
        }
    }

    #[cfg(test)]
    pub fn from_sources(name: Option<Vec<String>>, content: Option<Vec<String>>) -> Self {
        Self {
            name: name.map(|paths| Arc::new(DirectoryCatalog::new(paths))),
            content: content.map(|paths| Arc::new(DirectoryCatalog::new(paths))),
            coverage_pending: false,
            allow_fs_fallback: true,
        }
    }
}

impl DirectoryResolver for IndexBackedDirectoryResolver {
    fn is_dir(&self, path: &str) -> bool {
        self.allow_fs_fallback && FsDirectoryResolver.is_dir(path)
    }

    fn list_subdirs(&self, root: &str) -> Vec<String> {
        self.list_subdirs_checked(root).0
    }

    fn find_indexed_dirs(
        &self,
        rel_parts: &[String],
        roots: &[String],
    ) -> Option<(Vec<String>, bool)> {
        if self.allow_fs_fallback && self.name.is_none() && self.content.is_none() {
            return None;
        }
        let root_keys: Vec<_> = roots
            .iter()
            .filter_map(|root| normalize_compare_key(root))
            .collect();
        let mut matched = Vec::new();
        for catalog in [&self.name, &self.content].into_iter().flatten() {
            catalog.find(rel_parts, &root_keys, &mut matched);
        }
        Some((matched, self.coverage_pending))
    }

    fn list_subdirs_checked(&self, root: &str) -> (Vec<String>, bool) {
        if self.allow_fs_fallback {
            FsDirectoryResolver.list_subdirs_checked(root)
        } else {
            (Vec::new(), true)
        }
    }
}

/// 面向真实本机目录的降级轻量级目录解析器（仅在索引尚未就绪时使用；限制深度与最大遍历目录数并明确回报是否截断）。
pub struct FsDirectoryResolver;

const MAX_REL_WALK_DEPTH: usize = 4;
const MAX_REL_WALK_DIRS: usize = 1024;

impl DirectoryResolver for FsDirectoryResolver {
    fn is_dir(&self, path: &str) -> bool {
        let p = Path::new(path);
        xs_platform::validate_local_path(p, false).is_ok()
            && std::fs::symlink_metadata(p).is_ok_and(|m| m.is_dir())
    }

    fn list_subdirs(&self, root: &str) -> Vec<String> {
        self.list_subdirs_checked(root).0
    }

    fn list_subdirs_checked(&self, root: &str) -> (Vec<String>, bool) {
        let root_path = Path::new(root);
        if xs_platform::validate_local_path(root_path, false).is_err()
            || !std::fs::symlink_metadata(root_path).is_ok_and(|m| m.is_dir())
        {
            return (Vec::new(), false);
        }
        let mut out = Vec::new();
        let mut truncated = false;
        let mut queue = std::collections::VecDeque::new();
        queue.push_back((root_path.to_path_buf(), 0_usize));
        while let Some((dir, depth)) = queue.pop_front() {
            if out.len() >= MAX_REL_WALK_DIRS {
                truncated = true;
                break;
            }
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let Ok(file_type) = entry.file_type() else {
                    continue;
                };
                if file_type.is_dir() && !file_type.is_symlink() {
                    if depth >= MAX_REL_WALK_DEPTH {
                        truncated = true;
                        break;
                    }
                    if out.len() >= MAX_REL_WALK_DIRS {
                        truncated = true;
                        break;
                    }
                    let child = entry.path();
                    if let Some(text) = child.to_str() {
                        out.push(text.to_owned());
                        queue.push_back((child, depth + 1));
                    }
                }
            }
        }
        (out, truncated)
    }
}

/// 跨平台判断字符串是否形如绝对路径（Windows 盘符 `C:\...`/`C:/...`、UNC 或 Unix `/...`）。
pub(crate) fn looks_like_absolute_path(path: &str) -> bool {
    let p = path.trim();
    if p.is_empty() {
        return false;
    }
    let bytes = p.as_bytes();
    let is_win_drive = bytes.len() >= 2
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes.len() == 2 || matches!(bytes[2], b'\\' | b'/'));
    let is_unc = p.starts_with(r"\\") || p.starts_with("//");
    is_win_drive || is_unc || p.starts_with('/')
}

/// 判断字符串是否包含至少 1 个 CJK 汉字（用于允许单汉字直接触发正文融合查询）。
pub(crate) fn has_cjk_char(text: &str) -> bool {
    text.chars().any(|c| {
        matches!(
            c as u32,
            0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF | 0x20000..=0x2CEAF
        )
    })
}

/// 提取统一搜索框中的 `c:` 正文跳转前缀（兼容大小写与中文冒号）。
pub(crate) fn extract_content_prefix(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    trimmed
        .strip_prefix("c:")
        .or_else(|| trimmed.strip_prefix("C:"))
        .or_else(|| trimmed.strip_prefix("c："))
        .or_else(|| trimmed.strip_prefix("C："))
        .map(str::trim)
}

/// 判断路径是否为 Windows 盘符或 UNC 路径（用于跨平台测试一致地执行大小写不敏感比对）。
fn is_windows_style_path(path: &str) -> bool {
    let b = path.as_bytes();
    (b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':')
        || path.starts_with(r"\\")
        || path.starts_with("//")
}

/// 规范化路径用于展示与传参：去除 `\\?\`、折叠连续分隔符、去除多余尾部分隔符（保留卷根 `C:\` / `/`）。
pub(crate) fn canonical_display_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_matches('"').trim();
    if trimmed.is_empty() {
        return None;
    }
    let is_win = is_windows_style_path(trimmed);
    let mut s = trimmed.replace('\\', "/");
    if let Some(rest) = s
        .strip_prefix("//?/UNC/")
        .or_else(|| s.strip_prefix("//?/unc/"))
    {
        s = format!("//{rest}");
    } else if let Some(rest) = s.strip_prefix("//?/") {
        s = rest.to_owned();
    }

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

    let bytes = collapsed.as_bytes();
    if bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        collapsed.push('/');
    }
    while collapsed.len() > 1 && collapsed.ends_with('/') {
        let b = collapsed.as_bytes();
        let is_drive_root =
            b.len() == 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'/';
        if is_drive_root || collapsed == "//" {
            break;
        }
        collapsed.pop();
    }

    if is_win {
        // Windows 风格盘符统一大写并保持反斜杠，方便界面展示与 xs-query / content-serve 一致
        let mut chars = collapsed.chars();
        let mut out = String::with_capacity(collapsed.len());
        if let Some(first) = chars.next() {
            if collapsed.as_bytes().get(1) == Some(&b':') && first.is_ascii_alphabetic() {
                out.push(first.to_ascii_uppercase());
            } else {
                out.push(first);
            }
            for ch in chars {
                out.push(if ch == '/' { '\\' } else { ch });
            }
        }
        Some(out)
    } else {
        Some(collapsed)
    }
}

/// 生成用于目录边界比对的规范化键（统一 `/` 分隔符，Windows 路径大小写折叠）。
pub(crate) fn normalize_compare_key(raw: &str) -> Option<String> {
    let display = canonical_display_path(raw)?;
    let slash = display.replace('\\', "/");
    if cfg!(windows) || is_windows_style_path(&display) {
        Some(slash.to_lowercase())
    } else {
        Some(slash)
    }
}

/// 严格按目录边界判断 `child` 是否等于或位于 `parent` 之下（严格区分 `财务` 与 `财务2`）。
pub(crate) fn path_is_within(child: &str, parent: &str) -> bool {
    let (Some(c), Some(p)) = (normalize_compare_key(child), normalize_compare_key(parent)) else {
        return false;
    };
    normalized_path_is_within(&c, &p)
}

fn normalized_path_is_within(child: &str, parent: &str) -> bool {
    if parent.ends_with('/') {
        child.starts_with(parent)
    } else {
        child == parent
            || (child.starts_with(parent) && child.as_bytes().get(parent.len()) == Some(&b'/'))
    }
}

/// 检查路径字符串中是否包含相对父目录逃逸段（`..`）。
fn contains_parent_traversal(raw: &str) -> bool {
    raw.split(['/', '\\']).any(|seg| seg.trim() == "..")
}

/// 拆分路径为非空路径分量（用于相对路径精确后缀匹配）。
fn path_components_lower(path: &str, case_insensitive: bool) -> Vec<String> {
    path.split(['/', '\\'])
        .filter(|seg| !seg.is_empty() && *seg != ".")
        .map(|seg| {
            if case_insensitive {
                seg.to_lowercase()
            } else {
                seg.to_owned()
            }
        })
        .collect()
}

/// 检查目标目录路径的末尾分量是否精确匹配相对路径分量序列（绝不将 `财务2` 误匹配为 `财务`）。
fn path_ends_with_components(candidate_dir: &str, rel_parts: &[String]) -> bool {
    if rel_parts.is_empty() {
        return false;
    }
    let case_insensitive = cfg!(windows) || is_windows_style_path(candidate_dir);
    let cand_parts = path_components_lower(candidate_dir, case_insensitive);
    if cand_parts.len() < rel_parts.len() {
        return false;
    }
    let offset = cand_parts.len() - rel_parts.len();
    cand_parts[offset..]
        .iter()
        .zip(rel_parts.iter())
        .all(|(a, b)| {
            if case_insensitive {
                a == &b.to_lowercase()
            } else {
                a == b
            }
        })
}

/// 合并并去重目录前缀集合（若 B 已被 A 包含且是并集语境，保留更宽的 A；若完全相同则去重）。
fn deduplicate_union_prefixes(mut paths: Vec<String>) -> Vec<String> {
    let mut normalized = Vec::new();
    for raw in paths.drain(..) {
        if let Some(canon) = canonical_display_path(&raw) {
            if !normalized.iter().any(|existing: &String| {
                normalize_compare_key(existing) == normalize_compare_key(&canon)
            }) {
                normalized.push(canon);
            }
        }
    }
    normalized.sort_by_key(|p| (p.len(), p.clone()));
    let mut out: Vec<String> = Vec::new();
    for candidate in normalized {
        if !out.iter().any(|wider| path_is_within(&candidate, wider)) {
            out.push(candidate);
        }
    }
    out
}

/// 计算两组目录前缀集合的交集：`A ∩ B = { a ∩ b | a ∈ A, b ∈ B }`。
fn intersect_prefix_sets(a: &[String], b: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for left in a {
        for right in b {
            if path_is_within(left, right) {
                out.push(left.clone());
            } else if path_is_within(right, left) {
                out.push(right.clone());
            }
        }
    }
    deduplicate_union_prefixes(out)
}

/// 统一查询计划词法单元：保留引号、括号分组与布尔运算符，避免限定表达泄漏进正文搜索词。
#[derive(Clone, Debug, PartialEq, Eq)]
enum PlanToken {
    Open(char),
    Close(char),
    Or(String),
    And(String),
    Not(String),
    Word(String),
}

fn is_comparison_prefix(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    [
        "size:",
        "dm:",
        "mtime:",
        "date-modified:",
        "dc:",
        "ctime:",
        "date-created:",
        "year:",
    ]
    .iter()
    .any(|suffix| lower.ends_with(suffix))
}

/// 将查询词法化为保留引号、分组括号与布尔运算符的词元流。
fn lex_plan_tokens(raw: &str) -> Vec<PlanToken> {
    let mut tokens = Vec::new();
    let mut cursor = 0;
    while cursor < raw.len() {
        let ch = raw[cursor..].chars().next().unwrap();
        if ch.is_whitespace() {
            cursor += ch.len_utf8();
            continue;
        }
        match ch {
            '|' => {
                tokens.push(PlanToken::Or("|".to_owned()));
                cursor += 1;
            }
            '(' | '<' => {
                tokens.push(PlanToken::Open(ch));
                cursor += 1;
            }
            ')' | '>' => {
                tokens.push(PlanToken::Close(ch));
                cursor += 1;
            }
            '!' => {
                let next = raw[cursor + 1..].chars().next();
                if next
                    .is_none_or(|c| c.is_whitespace() || matches!(c, '(' | '<' | ')' | '>' | '|'))
                {
                    tokens.push(PlanToken::Not("!".to_owned()));
                    cursor += 1;
                } else {
                    let (word, end) = lex_plan_word(raw, cursor);
                    tokens.push(PlanToken::Word(word));
                    cursor = end;
                }
            }
            _ => {
                let (word, end) = lex_plan_word(raw, cursor);
                let has_quote = word.contains('"');
                if !has_quote {
                    match word.as_str() {
                        "AND" => tokens.push(PlanToken::And(word)),
                        "OR" => tokens.push(PlanToken::Or(word)),
                        "NOT" => tokens.push(PlanToken::Not(word)),
                        _ => tokens.push(PlanToken::Word(word)),
                    }
                } else {
                    tokens.push(PlanToken::Word(word));
                }
                cursor = end;
            }
        }
    }
    tokens
}

fn lex_plan_word(raw: &str, start: usize) -> (String, usize) {
    let mut cursor = start;
    let mut value = String::new();
    let mut quoted = false;
    let mut quoted_closed = false;
    let mut first_quote_at = None;
    let mut regex_mode = false;
    let mut regex_depth = 0_usize;
    let mut regex_class = false;

    while cursor < raw.len() {
        let ch = raw[cursor..].chars().next().unwrap();
        if ch == '\\' && regex_mode && !quoted {
            value.push(ch);
            cursor += 1;
            if let Some(escaped) = raw[cursor..].chars().next() {
                value.push(escaped);
                cursor += escaped.len_utf8();
            }
            continue;
        }
        if ch == '"' {
            first_quote_at.get_or_insert(value.len());
            quoted_closed |= quoted;
            quoted = !quoted;
            value.push(ch);
            cursor += 1;
            continue;
        }
        if !quoted {
            if ch.is_whitespace() {
                break;
            }
            if regex_mode {
                if quoted_closed && matches!(ch, '|' | '(' | ')' | '<' | '>') {
                    break;
                }
                if ch == '[' {
                    regex_class = true;
                } else if ch == ']' {
                    regex_class = false;
                }
                if !regex_class {
                    if ch == '(' {
                        regex_depth += 1;
                    } else if ch == ')' {
                        if regex_depth == 0 {
                            break;
                        }
                        regex_depth -= 1;
                    } else if matches!(ch, '<' | '>') && regex_depth == 0 {
                        break;
                    }
                }
            } else if matches!(ch, '|' | '(' | ')' | '<' | '>') {
                let is_cmp = matches!(ch, '<' | '>') && is_comparison_prefix(&value);
                if !is_cmp {
                    break;
                }
            }
        }
        value.push(ch);
        cursor += ch.len_utf8();
        if ch == ':' && !quoted && first_quote_at.is_none() {
            regex_mode = value
                .trim_start_matches(['!', '-'])
                .split(':')
                .any(|piece| piece.eq_ignore_ascii_case("regex"));
        }
    }
    (value, cursor)
}

fn find_matching_close(tokens: &[PlanToken], open_idx: usize) -> Option<usize> {
    let open_ch = match tokens.get(open_idx) {
        Some(PlanToken::Open(c)) => *c,
        _ => return None,
    };
    let expected_close = if open_ch == '(' { ')' } else { '>' };
    let mut stack = vec![expected_close];
    for (idx, tok) in tokens.iter().enumerate().skip(open_idx + 1) {
        match tok {
            PlanToken::Open(c) => stack.push(if *c == '(' { ')' } else { '>' }),
            PlanToken::Close(c) => {
                if stack.last() == Some(c) {
                    stack.pop();
                    if stack.is_empty() {
                        return Some(idx);
                    }
                } else {
                    return None;
                }
            }
            _ => {}
        }
    }
    None
}

fn format_plan_tokens(tokens: &[PlanToken]) -> String {
    let mut out = String::new();
    let mut prev: Option<&PlanToken> = None;
    for tok in tokens {
        let needs_space = match (prev, tok) {
            (None, _) => false,
            (Some(PlanToken::Open(_)), _) => false,
            (_, PlanToken::Close(_)) => false,
            (Some(PlanToken::Not(n)), PlanToken::Open(_)) if n == "!" => false,
            _ => true,
        };
        if needs_space {
            out.push(' ');
        }
        match tok {
            PlanToken::Open(c) | PlanToken::Close(c) => out.push(*c),
            PlanToken::Or(s) | PlanToken::And(s) | PlanToken::Not(s) | PlanToken::Word(s) => {
                out.push_str(s);
            }
        }
        prev = Some(tok);
    }
    out
}

/// 工作区预设对应的扩展名集合（`None` 表示预设不限制扩展名）。
pub(crate) fn preset_extensions(preset: WorkspacePreset) -> Option<Vec<String>> {
    // 正文和文件名共用同一份扩展名，避免新增表格或演示格式时只在一栏生效。
    preset
        .filter_expr()
        .strip_prefix("ext:")
        .map(|s| s.split(';').map(str::to_owned).collect())
}

/// 解析单个目录条件（来自 `ancestor:` 或 `path:`）相对于已授权根列表的有效前缀集合。
fn resolve_single_path_clause(
    raw_value: &str,
    authorized_roots: &[String],
    enforce_authorized_roots: bool,
    resolver: &dyn DirectoryResolver,
) -> PathConstraint {
    let val = raw_value.trim().trim_matches('"').trim();
    if val.is_empty() {
        return PathConstraint::EmptyImpossible {
            reason: "路径筛选条件为空，请填写有效目录路径".into(),
        };
    }
    if contains_parent_traversal(val) {
        return PathConstraint::Unauthorized {
            reason: format!("路径条件不允许包含上级目录跳转（..）：{val}"),
        };
    }

    if looks_like_absolute_path(val) {
        let Some(abs) = canonical_display_path(val) else {
            return PathConstraint::EmptyImpossible {
                reason: format!("无法解析路径条件：{val}"),
            };
        };
        if !enforce_authorized_roots || authorized_roots.is_empty() {
            return PathConstraint::Prefixes(vec![abs]);
        }
        let canon_roots: Vec<String> = authorized_roots
            .iter()
            .filter_map(|r| canonical_display_path(r))
            .collect();
        let narrowed = intersect_prefix_sets(std::slice::from_ref(&abs), &canon_roots);
        if narrowed.is_empty() {
            return PathConstraint::Unauthorized {
                reason: format!("路径超出当前已授权收录范围：{abs}"),
            };
        }
        return PathConstraint::Prefixes(narrowed);
    }

    // 相对路径（如 `path:财务`、`path:2026\财务`、`path:绝不存在的目录`）
    let rel_parts: Vec<String> = val
        .split(['/', '\\'])
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != ".")
        .map(str::to_owned)
        .collect();
    if rel_parts.is_empty() {
        return PathConstraint::EmptyImpossible {
            reason: format!("路径条件未匹配到已收录目录：{val}"),
        };
    }
    if authorized_roots.is_empty() {
        return PathConstraint::EmptyImpossible {
            reason: format!("路径条件未匹配到已收录目录：{val}"),
        };
    }

    let mut matched = Vec::new();
    let canon_roots: Vec<String> = authorized_roots
        .iter()
        .filter_map(|r| canonical_display_path(r))
        .collect();

    // 优先使用已加载索引的全深度目录集合（零磁盘遍历、无 4 层深度与 1,024 目录数截断）
    if let Some((indexed_dirs, incomplete)) = resolver.find_indexed_dirs(&rel_parts, &canon_roots) {
        for root in &canon_roots {
            if path_ends_with_components(root, &rel_parts) {
                matched.push(root.clone());
            }
        }
        matched.extend(indexed_dirs);
        let deduped = deduplicate_union_prefixes(matched);
        return if deduped.is_empty() {
            if incomplete {
                PathConstraint::PendingIndex {
                    reason: format!("目录索引尚未覆盖此范围，暂时无法确认相对目录：{val}"),
                }
            } else {
                PathConstraint::EmptyImpossible {
                    reason: format!("路径条件未匹配到已收录目录：{val}"),
                }
            }
        } else {
            PathConstraint::Prefixes(deduped)
        };
    }

    // 索引尚未加载完成时的降级路径：受限深度遍历并记录是否截断，截断且未找到时绝不误报“不存在”
    let mut any_truncated = false;
    for root in &canon_roots {
        // 1. 根自身末尾分量精确匹配（例如根为 `D:\测试\财务`，查询 `path:财务` 或 `path:测试\财务`）
        if path_ends_with_components(root, &rel_parts) {
            matched.push(root.clone());
        }
        // 2. 直接拼接 `root / rel_parts` 若存在且为目录则命中
        let sep = if is_windows_style_path(root) {
            '\\'
        } else {
            '/'
        };
        let joined_raw = if root.ends_with(['\\', '/']) {
            format!("{root}{}", rel_parts.join(&sep.to_string()))
        } else {
            format!("{root}{sep}{}", rel_parts.join(&sep.to_string()))
        };
        if resolver.is_dir(&joined_raw) {
            if let Some(canon) = canonical_display_path(&joined_raw) {
                matched.push(canon);
            }
        }
        // 3. 在已授权根的受限深度子目录中查找所有末尾分量精确匹配的目录
        let (subdirs, truncated) = resolver.list_subdirs_checked(root);
        if truncated {
            any_truncated = true;
        }
        for subdir in subdirs {
            if path_ends_with_components(&subdir, &rel_parts) {
                if let Some(canon) = canonical_display_path(&subdir) {
                    matched.push(canon);
                }
            }
        }
    }

    let deduped = deduplicate_union_prefixes(matched);
    if deduped.is_empty() {
        if any_truncated {
            PathConstraint::PendingIndex {
                reason: format!(
                    "目录索引尚未建完，暂无法确认目录「{val}」是否存在（已遍历至安全上限），请稍候索引完成后重试"
                ),
            }
        } else {
            PathConstraint::EmptyImpossible {
                reason: format!("路径条件未匹配到已收录目录：{val}"),
            }
        }
    } else {
        PathConstraint::Prefixes(deduped)
    }
}

/// 合并两个 `PathConstraint`（取交集，绝不退化为 `Unrestricted`）。
fn combine_path_constraints(left: PathConstraint, right: PathConstraint) -> PathConstraint {
    match (left, right) {
        (PathConstraint::Unauthorized { reason }, _)
        | (_, PathConstraint::Unauthorized { reason }) => PathConstraint::Unauthorized { reason },
        (PathConstraint::EmptyImpossible { reason }, _)
        | (_, PathConstraint::EmptyImpossible { reason }) => {
            PathConstraint::EmptyImpossible { reason }
        }
        (PathConstraint::PendingIndex { reason }, _)
        | (_, PathConstraint::PendingIndex { reason }) => PathConstraint::PendingIndex { reason },
        (PathConstraint::Unrestricted, other) | (other, PathConstraint::Unrestricted) => other,
        (PathConstraint::Prefixes(a), PathConstraint::Prefixes(b)) => {
            let intersection = intersect_prefix_sets(&a, &b);
            if intersection.is_empty() {
                PathConstraint::EmptyImpossible {
                    reason: "多个路径筛选条件的交集为空，没有同时满足条件的已收录目录".into(),
                }
            } else {
                PathConstraint::Prefixes(intersection)
            }
        }
    }
}

/// 合并同一括号析取组内多个路径条件（取并集）。
fn union_path_constraints(clauses: Vec<PathConstraint>) -> PathConstraint {
    let mut prefixes = Vec::new();
    let mut pending: Option<String> = None;
    let mut unauthorized: Option<String> = None;
    let mut empty: Option<String> = None;
    for clause in clauses {
        match clause {
            PathConstraint::Unrestricted => return PathConstraint::Unrestricted,
            PathConstraint::Prefixes(list) => prefixes.extend(list),
            PathConstraint::PendingIndex { reason } => {
                pending.get_or_insert(reason);
            }
            PathConstraint::Unauthorized { reason } => {
                unauthorized.get_or_insert(reason);
            }
            PathConstraint::EmptyImpossible { reason } => {
                empty.get_or_insert(reason);
            }
        }
    }
    let deduped = deduplicate_union_prefixes(prefixes);
    if !deduped.is_empty() {
        PathConstraint::Prefixes(deduped)
    } else if let Some(reason) = pending {
        PathConstraint::PendingIndex { reason }
    } else if let Some(reason) = unauthorized {
        PathConstraint::Unauthorized { reason }
    } else {
        PathConstraint::EmptyImpossible {
            reason: empty.unwrap_or_else(|| "路径筛选条件未匹配到已收录目录".into()),
        }
    }
}

/// 剥离未加引号词元的前导否定符（`!` 或 `-`），同时保留引号短语原貌。
fn strip_unquoted_negation(token: &str) -> Option<(bool, &str)> {
    if token.starts_with('"') {
        return None;
    }
    let (negated, body) = if let Some(rest) = token.strip_prefix('!') {
        (true, rest)
    } else if let Some(rest) = token.strip_prefix('-') {
        (true, rest)
    } else {
        (false, token)
    };
    if body.is_empty() || body.starts_with('"') {
        return None;
    }
    Some((negated, body))
}

fn parse_ext_values(val: &str) -> BTreeSet<String> {
    let clean = val.trim().trim_matches('"').trim();
    let mut set = BTreeSet::new();
    for part in clean.split([';', ',']) {
        let ext = part.trim().trim_start_matches('.').to_ascii_lowercase();
        if !ext.is_empty() {
            set.insert(ext);
        }
    }
    set
}

/// 将 `ext:` 扩展名筛选规范化为 `xs-query` 兼容格式（分号分隔）。
fn format_ext_clause(negated: bool, val: &str) -> String {
    let clean = val.trim().trim_matches('"').trim();
    let normalized = clean
        .split([';', ','])
        .map(|part| part.trim().trim_start_matches('.'))
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(";");
    let body = if normalized.is_empty() {
        clean.to_owned()
    } else {
        normalized
    };
    if negated {
        format!("!ext:{body}")
    } else {
        format!("ext:{body}")
    }
}

/// 识别 `ext:` 词元（支持正向与 `!`/`-` 否定形式，排除带前导引号短语）。
fn extract_ext_clause(token: &str) -> Option<(bool, &str)> {
    let (negated, body) = strip_unquoted_negation(token)?;
    let (prefix, val) = body.split_once(':')?;
    prefix.eq_ignore_ascii_case("ext").then_some((negated, val))
}

/// 识别 `path:` / `ancestor:` 词元（支持正向与 `!`/`-` 否定形式）。
fn extract_path_clause(token: &str) -> Option<(bool, &'static str, &str)> {
    let (negated, body) = strip_unquoted_negation(token)?;
    let (prefix, val) = body.split_once(':')?;
    if prefix.eq_ignore_ascii_case("ancestor") {
        Some((negated, "ancestor", val))
    } else if prefix.eq_ignore_ascii_case("path") {
        Some((negated, "path", val))
    } else {
        None
    }
}

/// 识别并规范化文件大小/日期/年份/属性筛选词（支持 `size:`、`dm:`/`mtime:`/`date-modified:`、`dc:`/`ctime:`/`date-created:`、`year:`、`attr:`/`attrib:`/`attributes:` 及其 `!`/`-` 否定形式）。
fn extract_file_filter_clause(token: &str) -> Option<String> {
    let (negated, body) = strip_unquoted_negation(token)?;
    let (prefix, val) = body.split_once(':')?;
    let canonical = match prefix.to_ascii_lowercase().as_str() {
        "size" => "size",
        "dm" | "mtime" | "date-modified" | "year" => "dm",
        "dc" | "ctime" | "date-created" => "dc",
        "attr" | "attrib" | "attributes" => "attr",
        _ => return None,
    };
    let clean_val = val.trim_matches('"');
    if negated {
        Some(format!("!{canonical}:{clean_val}"))
    } else {
        Some(format!("{canonical}:{clean_val}"))
    }
}

/// 识别目录名、包名/归档名、文件类别及名称限定词（如 `archive:`/`package:`/`pkg:`/`parent:`/`parent-name:`/`ancestor-name:`/`name:`/`source:`/`doc:` 等，含 `!`/`-` 否定形式）。
fn extract_structured_name_qualifier(token: &str) -> Option<String> {
    let (negated, body) = strip_unquoted_negation(token)?;
    let (prefix, val) = body.split_once(':')?;
    let canonical = match prefix.to_ascii_lowercase().as_str() {
        "parent" => "parent",
        "parent-name" => "parent-name",
        "ancestor-name" => "ancestor-name",
        "archive" | "compressed" | "zip" | "package" | "pkg" => "archive",
        "name" => "name",
        "source" => "source",
        "audio" => "audio",
        "doc" | "document" => "doc",
        "exe" | "executable" => "exe",
        "pic" | "picture" => "pic",
        "video" => "video",
        _ => return None,
    };
    if negated {
        Some(format!("!{canonical}:{val}"))
    } else {
        Some(format!("{canonical}:{val}"))
    }
}

/// 识别仅作用于正文公文元数据的限定词（如 `docdate:`、`docno:`、`issuer:`、`urgency:`、`secret:`）。
fn is_content_gov_qualifier(token: &str) -> bool {
    let Some((_, body)) = strip_unquoted_negation(token) else {
        return false;
    };
    let Some((prefix, _)) = body.split_once(':') else {
        return false;
    };
    matches!(
        prefix.to_ascii_lowercase().as_str(),
        "docdate" | "docno" | "issuer" | "urgency" | "secret"
    )
}

/// 识别仅作用于文件名检索的纯模式修饰符（不泄漏进正文关键词）。
fn is_name_only_modifier_word(token: &str) -> bool {
    let Some((negated, body)) = strip_unquoted_negation(token) else {
        return false;
    };
    let Some((prefix, _)) = body.split_once(':') else {
        return false;
    };
    let lower = prefix.to_ascii_lowercase();
    if negated {
        matches!(lower.as_str(), "folder" | "dir")
    } else {
        matches!(
            lower.as_str(),
            "file"
                | "smart"
                | "pinyin"
                | "py"
                | "pinyin-fuzzy"
                | "pyf"
                | "fuzzy"
                | "typo"
                | "case"
                | "nocase"
        )
    }
}

/// 解析否定路径条件并重写为 `xs-query` 合法表达式（同步透传给文件名和正文 `file_filter`）。
fn resolve_negated_path_expression(
    kind: &str,
    val: &str,
    authorized_roots: &[String],
    enforce_authorized_roots: bool,
    resolver: &dyn DirectoryResolver,
) -> String {
    let clause =
        resolve_single_path_clause(val, authorized_roots, enforce_authorized_roots, resolver);
    match clause {
        PathConstraint::Prefixes(prefixes) => {
            let expr = format_prefixes_for_name_query(&prefixes);
            if expr.is_empty() {
                format!("!{kind}:{val}")
            } else {
                format!("!{expr}")
            }
        }
        _ => {
            if kind == "ancestor" && !looks_like_absolute_path(val.trim().trim_matches('"')) {
                format!("!path:{val}")
            } else {
                format!("!{kind}:{val}")
            }
        }
    }
}

/// 检查括号分组是否仅由正向 `ext:` 及 `|`/`OR`（或嵌套括号）构成；若是则返回所有扩展名的并集与规范化表达。
fn try_extract_positive_ext_group(inner: &[PlanToken]) -> Option<(BTreeSet<String>, String)> {
    if inner.is_empty() {
        return None;
    }
    let mut union = BTreeSet::new();
    let mut rebuilt = Vec::with_capacity(inner.len());
    let mut saw_ext = false;
    let mut expect_operand = true;
    for tok in inner {
        match tok {
            PlanToken::Open(c) if expect_operand => rebuilt.push(PlanToken::Open(*c)),
            PlanToken::Close(c) if !expect_operand => rebuilt.push(PlanToken::Close(*c)),
            PlanToken::Or(_) if !expect_operand => {
                rebuilt.push(PlanToken::Or("|".to_owned()));
                expect_operand = true;
            }
            PlanToken::Word(w) if expect_operand => {
                let (negated, val) = extract_ext_clause(w)?;
                if negated {
                    return None;
                }
                let exts = parse_ext_values(val);
                if exts.is_empty() {
                    return None;
                }
                union.extend(exts);
                rebuilt.push(PlanToken::Word(format_ext_clause(false, val)));
                saw_ext = true;
                expect_operand = false;
            }
            _ => return None,
        }
    }
    if !saw_ext || expect_operand {
        return None;
    }
    Some((union, format!("({})", format_plan_tokens(&rebuilt))))
}

/// 检查括号分组是否仅由正向 `path:`/`ancestor:` 及 `|`/`OR` 构成；若是则返回并集路径约束。
fn try_extract_positive_path_group(
    inner: &[PlanToken],
    authorized_roots: &[String],
    enforce_authorized_roots: bool,
    resolver: &dyn DirectoryResolver,
) -> Option<PathConstraint> {
    if inner.is_empty() {
        return None;
    }
    let mut clauses = Vec::new();
    let mut expect_operand = true;
    for tok in inner {
        match tok {
            PlanToken::Open(_) if expect_operand => {}
            PlanToken::Close(_) if !expect_operand => {}
            PlanToken::Or(_) if !expect_operand => expect_operand = true,
            PlanToken::Word(w) if expect_operand => {
                let (negated, _, val) = extract_path_clause(w)?;
                if negated {
                    return None;
                }
                clauses.push(resolve_single_path_clause(
                    val,
                    authorized_roots,
                    enforce_authorized_roots,
                    resolver,
                ));
                expect_operand = false;
            }
            _ => return None,
        }
    }
    if clauses.is_empty() || expect_operand {
        return None;
    }
    Some(union_path_constraints(clauses))
}

/// 检查括号分组是否完全由结构化限定词构成（不含任何正文普通词、公文专有词或 `dupe:`），
/// 若是则重写为合法的 `xs-query` 表达式以便双通道严格生效且零泄漏至正文关键词。
fn try_normalize_qualifier_only_group(
    inner: &[PlanToken],
    negated: bool,
    authorized_roots: &[String],
    enforce_authorized_roots: bool,
    resolver: &dyn DirectoryResolver,
) -> Option<String> {
    if inner.is_empty() {
        return None;
    }
    let mut rebuilt = Vec::with_capacity(inner.len());
    let mut saw_qualifier = false;
    for tok in inner {
        match tok {
            PlanToken::Open(c) => rebuilt.push(PlanToken::Open(*c)),
            PlanToken::Close(c) => rebuilt.push(PlanToken::Close(*c)),
            PlanToken::Or(_) => rebuilt.push(PlanToken::Or("|".to_owned())),
            PlanToken::And(a) => rebuilt.push(PlanToken::And(a.clone())),
            PlanToken::Not(_) => rebuilt.push(PlanToken::Not("!".to_owned())),
            PlanToken::Word(w) => {
                let lower = w.to_ascii_lowercase();
                if lower.starts_with("dupe:") || is_content_gov_qualifier(w) {
                    return None;
                }
                if let Some((neg, val)) = extract_ext_clause(w) {
                    rebuilt.push(PlanToken::Word(format_ext_clause(neg, val)));
                    saw_qualifier = true;
                } else if let Some(clause) = extract_file_filter_clause(w) {
                    rebuilt.push(PlanToken::Word(clause));
                    saw_qualifier = true;
                } else if let Some(clause) = extract_structured_name_qualifier(w) {
                    rebuilt.push(PlanToken::Word(clause));
                    saw_qualifier = true;
                } else if let Some((neg, kind, val)) = extract_path_clause(w) {
                    if neg {
                        rebuilt.push(PlanToken::Word(resolve_negated_path_expression(
                            kind,
                            val,
                            authorized_roots,
                            enforce_authorized_roots,
                            resolver,
                        )));
                    } else {
                        let resolved = resolve_single_path_clause(
                            val,
                            authorized_roots,
                            enforce_authorized_roots,
                            resolver,
                        );
                        let expr = match resolved {
                            PathConstraint::Prefixes(prefixes) => {
                                let formatted = format_prefixes_for_name_query(&prefixes);
                                if formatted.is_empty() {
                                    w.clone()
                                } else {
                                    formatted
                                }
                            }
                            _ => {
                                if kind == "ancestor"
                                    && !looks_like_absolute_path(val.trim().trim_matches('"'))
                                {
                                    format!("path:{val}")
                                } else {
                                    w.clone()
                                }
                            }
                        };
                        rebuilt.push(PlanToken::Word(expr));
                    }
                    saw_qualifier = true;
                } else if is_name_only_modifier_word(w)
                    || lower == "folder:"
                    || lower.starts_with("folder:")
                    || lower == "dir:"
                    || lower.starts_with("dir:")
                {
                    rebuilt.push(PlanToken::Word(w.clone()));
                    saw_qualifier = true;
                } else {
                    return None;
                }
            }
        }
    }
    if !saw_qualifier {
        return None;
    }
    let body = format!("({})", format_plan_tokens(&rebuilt));
    if negated {
        Some(format!("!{body}"))
    } else {
        Some(body)
    }
}

/// 清理因限定词被剥离后残留于正文关键词首尾或相邻处的孤立 `AND` 连接符。
fn cleanup_dangling_content_and(tokens: &mut Vec<String>) {
    while tokens
        .first()
        .is_some_and(|t| t.eq_ignore_ascii_case("AND"))
    {
        tokens.remove(0);
    }
    while tokens.last().is_some_and(|t| t.eq_ignore_ascii_case("AND")) {
        tokens.pop();
    }
    let mut compact: Vec<String> = Vec::with_capacity(tokens.len());
    for tok in tokens.drain(..) {
        if tok.eq_ignore_ascii_case("AND")
            && compact
                .last()
                .is_some_and(|prev| prev.eq_ignore_ascii_case("AND"))
        {
            continue;
        }
        compact.push(tok);
    }
    *tokens = compact;
}

/// 清理从括号表达式内抽出路径后可能遗留在文件名端首尾的孤立 `AND`。
fn cleanup_dangling_name_and(tokens: &mut Vec<String>) {
    while tokens
        .first()
        .is_some_and(|t| t.eq_ignore_ascii_case("AND"))
    {
        tokens.remove(0);
    }
    while tokens.last().is_some_and(|t| t.eq_ignore_ascii_case("AND")) {
        tokens.pop();
    }
}

fn format_ancestor_clause(path: &str) -> String {
    if path.chars().any(char::is_whitespace) {
        format!("ancestor:\"{path}\"")
    } else {
        format!("ancestor:{path}")
    }
}

fn format_prefixes_for_name_query(prefixes: &[String]) -> String {
    match prefixes {
        [] => String::new(),
        [only] => format_ancestor_clause(only),
        many => {
            let joined = many
                .iter()
                .map(|p| format_ancestor_clause(p))
                .collect::<Vec<_>>()
                .join(" | ");
            format!("<{joined}>")
        }
    }
}

/// 使用默认本地文件系统解析器构造统一查询计划。
pub fn build_unified_query_plan(input: &QueryPlanInput<'_>) -> UnifiedQueryPlan {
    build_unified_query_plan_with_resolver(input, &FsDirectoryResolver)
}

/// 使用可注入目录解析器构造统一查询计划（支持纯单元测试与生产运行复用同一套核心逻辑）。
pub fn build_unified_query_plan_with_resolver(
    input: &QueryPlanInput<'_>,
    resolver: &dyn DirectoryResolver,
) -> UnifiedQueryPlan {
    let raw_trimmed = input.raw_query.trim();
    if omnibox_tools::evaluate_quick_tool(raw_trimmed).is_some() {
        return UnifiedQueryPlan {
            raw_query: input.raw_query.to_owned(),
            clean_content_query: String::new(),
            effective_name_query: String::new(),
            content_only: false,
            content_limit: 0,
            match_scope: input.match_scope,
            path_constraint: PathConstraint::Unrestricted,
            ext_filter: None,
            ext_impossible_reason: None,
            file_filter: None,
            file_filter_error: None,
            name_blocked_reason: None,
            content_blocked_reason: None,
            should_run_name: false,
            should_run_content: false,
            folders_only: false,
            is_dupe: false,
        };
    }

    let explicit_content_prefix = extract_content_prefix(raw_trimmed);
    let content_only =
        explicit_content_prefix.is_some() || (input.quick_view && input.quick_content_only);
    let body_raw = explicit_content_prefix.unwrap_or(raw_trimmed);

    // 合并授权根集合：仅正文时以正文根为主，综合查询时取名称根与正文根去重并集（但不越出二者已授权集合）
    let mut authorized_roots = Vec::new();
    let root_iter: Box<dyn Iterator<Item = &String>> = if content_only {
        Box::new(input.content_roots.iter())
    } else if input.content_enabled {
        Box::new(input.name_roots.iter().chain(input.content_roots.iter()))
    } else {
        Box::new(input.name_roots.iter())
    };
    for root in root_iter {
        if let Some(canon) = canonical_display_path(root) {
            if !authorized_roots.iter().any(|existing: &String| {
                normalize_compare_key(existing) == normalize_compare_key(&canon)
            }) {
                authorized_roots.push(canon);
            }
        }
    }

    let tokens = lex_plan_tokens(body_raw);
    let mut clean_content_tokens = Vec::new();
    let mut name_tokens_without_paths = Vec::new();
    let mut file_filter_tokens = Vec::new();
    let mut path_constraint = PathConstraint::Unrestricted;
    let mut ext_sets: Vec<BTreeSet<String>> = Vec::new();
    let mut explicit_folders_only = false;
    let mut explicit_dupe = false;
    let mut has_content_only_gov_qualifier = false;

    if !input.quick_view && input.workspace == WorkspacePreset::Duplicates {
        explicit_dupe = true;
    }
    if !input.quick_view {
        if let Some(preset_exts) = preset_extensions(input.workspace) {
            ext_sets.push(preset_exts.into_iter().collect());
        }
    }

    let mut idx = 0;
    while idx < tokens.len() {
        let mut pending_not: Option<&str> = None;
        if let PlanToken::Not(raw_not) = &tokens[idx] {
            if idx + 1 < tokens.len() {
                pending_not = Some(raw_not.as_str());
            }
        }

        // 1. 括号分组（支持正向分组与前置 `!`/`NOT` 否定分组）
        let group_open_idx = if pending_not.is_some() { idx + 1 } else { idx };
        if matches!(tokens.get(group_open_idx), Some(PlanToken::Open(_))) {
            if let Some(close_idx) = find_matching_close(&tokens, group_open_idx) {
                let inner = &tokens[group_open_idx + 1..close_idx];
                if pending_not.is_none() {
                    if let Some((union_exts, group_expr)) = try_extract_positive_ext_group(inner) {
                        ext_sets.push(union_exts);
                        name_tokens_without_paths.push(group_expr);
                        idx = close_idx + 1;
                        continue;
                    }
                    if let Some(union_path) = try_extract_positive_path_group(
                        inner,
                        &authorized_roots,
                        input.enforce_authorized_roots,
                        resolver,
                    ) {
                        path_constraint = combine_path_constraints(path_constraint, union_path);
                        idx = close_idx + 1;
                        continue;
                    }
                }
                if let Some(qual_expr) = try_normalize_qualifier_only_group(
                    inner,
                    pending_not.is_some(),
                    &authorized_roots,
                    input.enforce_authorized_roots,
                    resolver,
                ) {
                    file_filter_tokens.push(qual_expr.clone());
                    name_tokens_without_paths.push(qual_expr);
                    idx = close_idx + 1;
                    continue;
                }
                // 含普通正文词的分组：原样保留引号与布尔结构，绝不静默拆解或放宽
                let slice = &tokens[idx..=close_idx];
                let formatted = format_plan_tokens(slice);
                if inner
                    .iter()
                    .any(|t| matches!(t, PlanToken::Word(w) if is_content_gov_qualifier(w)))
                {
                    has_content_only_gov_qualifier = true;
                } else {
                    name_tokens_without_paths.push(formatted.clone());
                }
                clean_content_tokens.push(formatted);
                idx = close_idx + 1;
                continue;
            }
        }

        // 2. 独立否定前缀 `NOT` / `!` 修饰紧随其后的单个限定词（避免孤立 NOT 泄漏至正文）
        let word_idx = if pending_not.is_some() { idx + 1 } else { idx };
        if let Some(PlanToken::Word(word)) = tokens.get(word_idx) {
            let leading_neg = pending_not.is_some();

            if let Some((word_neg, kind, rest)) = extract_path_clause(word) {
                let effective_neg = leading_neg ^ word_neg;
                if effective_neg {
                    let clause = resolve_negated_path_expression(
                        kind,
                        rest,
                        &authorized_roots,
                        input.enforce_authorized_roots,
                        resolver,
                    );
                    file_filter_tokens.push(clause.clone());
                    name_tokens_without_paths.push(clause);
                } else {
                    let clause = resolve_single_path_clause(
                        rest,
                        &authorized_roots,
                        input.enforce_authorized_roots,
                        resolver,
                    );
                    path_constraint = combine_path_constraints(path_constraint, clause);
                }
                idx = word_idx + 1;
                continue;
            }

            if let Some((word_neg, rest)) = extract_ext_clause(word) {
                let effective_neg = leading_neg ^ word_neg;
                let normalized = format_ext_clause(effective_neg, rest);
                if effective_neg {
                    file_filter_tokens.push(normalized.clone());
                } else {
                    ext_sets.push(parse_ext_values(rest));
                }
                name_tokens_without_paths.push(normalized);
                idx = word_idx + 1;
                continue;
            }

            let lower = word.to_ascii_lowercase();
            if !word.starts_with('"')
                && (lower == "folder:"
                    || lower.starts_with("folder:")
                    || lower == "dir:"
                    || lower.starts_with("dir:"))
            {
                if leading_neg {
                    name_tokens_without_paths.push(format!("!{word}"));
                } else {
                    explicit_folders_only = true;
                    name_tokens_without_paths.push(word.clone());
                }
                idx = word_idx + 1;
                continue;
            }

            if !word.starts_with('"') && lower.starts_with("!file:") {
                explicit_folders_only = true;
                name_tokens_without_paths.push(word.clone());
                idx = word_idx + 1;
                continue;
            }
            if leading_neg && !word.starts_with('"') && lower.starts_with("file:") {
                explicit_folders_only = true;
                name_tokens_without_paths.push(format!("!{word}"));
                idx = word_idx + 1;
                continue;
            }

            if !leading_neg && !word.starts_with('"') && lower.starts_with("dupe:") {
                explicit_dupe = true;
                name_tokens_without_paths.push(word.clone());
                idx = word_idx + 1;
                continue;
            }

            if let Some(mut file_clause) = extract_file_filter_clause(word) {
                if leading_neg {
                    if let Some(stripped) = file_clause.strip_prefix('!') {
                        file_clause = stripped.to_owned();
                    } else {
                        file_clause.insert(0, '!');
                    }
                }
                file_filter_tokens.push(file_clause.clone());
                name_tokens_without_paths.push(file_clause);
                idx = word_idx + 1;
                continue;
            }

            if let Some(mut qual_clause) = extract_structured_name_qualifier(word) {
                if leading_neg {
                    if let Some(stripped) = qual_clause.strip_prefix('!') {
                        qual_clause = stripped.to_owned();
                    } else {
                        qual_clause.insert(0, '!');
                    }
                }
                file_filter_tokens.push(qual_clause.clone());
                name_tokens_without_paths.push(qual_clause);
                idx = word_idx + 1;
                continue;
            }

            if is_name_only_modifier_word(word) {
                if leading_neg {
                    name_tokens_without_paths.push(format!("!{word}"));
                } else {
                    name_tokens_without_paths.push(word.clone());
                }
                idx = word_idx + 1;
                continue;
            }

            if is_content_gov_qualifier(word) {
                has_content_only_gov_qualifier = true;
                if let Some(raw_not) = pending_not {
                    clean_content_tokens.push(raw_not.to_owned());
                }
                clean_content_tokens.push(word.clone());
                idx = word_idx + 1;
                continue;
            }

            // 普通关键词（含引号短语、`-排除词`、`regex:`、`NEAR/N` 等）：完整保留
            if let Some(raw_not) = pending_not {
                name_tokens_without_paths.push(raw_not.to_owned());
                clean_content_tokens.push(raw_not.to_owned());
            }
            name_tokens_without_paths.push(word.clone());
            clean_content_tokens.push(word.clone());
            idx = word_idx + 1;
            continue;
        }

        // 3. 独立运算符或未闭合括号：原样保留，绝不静默丢弃或放宽
        let raw_tok = match &tokens[idx] {
            PlanToken::Open(c) | PlanToken::Close(c) => c.to_string(),
            PlanToken::Or(s) | PlanToken::And(s) | PlanToken::Not(s) | PlanToken::Word(s) => {
                s.clone()
            }
        };
        name_tokens_without_paths.push(raw_tok.clone());
        clean_content_tokens.push(raw_tok);
        idx += 1;
    }

    cleanup_dangling_content_and(&mut clean_content_tokens);
    cleanup_dangling_name_and(&mut name_tokens_without_paths);

    // 校验提取出的大小/日期/扩展名排除/包名限定语法：合法时透传给双通道，非法时显式阻断绝不静默丢弃
    let (file_filter, file_filter_error) = if file_filter_tokens.is_empty() {
        (None, None)
    } else {
        let expr = file_filter_tokens.join(" ");
        match xs_query::Query::parse(&expr) {
            Ok(_) => (Some(expr), None),
            Err(err) => (None, Some(format!("文件属性筛选条件无效（{expr}）：{err}"))),
        }
    };

    let folders_only = input.filter == Filter::Folders || explicit_folders_only;
    let is_dupe = explicit_dupe;

    // 合并所有扩展名集合（工作区预设 ∩ 每个 ext: 条件）
    let (ext_filter, ext_impossible_reason): (Option<Vec<String>>, Option<String>) =
        if ext_sets.is_empty() {
            (None, None)
        } else {
            let mut iter = ext_sets.into_iter();
            let mut acc = iter.next().unwrap_or_default();
            for set in iter {
                acc = acc.intersection(&set).cloned().collect();
            }
            if acc.is_empty() {
                (
                    Some(Vec::new()),
                    Some("当前类型预设与扩展名筛选条件交集为空，没有同时满足的文件".into()),
                )
            } else {
                (Some(acc.into_iter().collect()), None)
            }
        };

    // 构造规范化文件名查询表达式：把已解析的 path:/ancestor: 统一重写为精确 ancestor:"..."
    let mut name_parts = Vec::new();
    if let PathConstraint::Prefixes(prefixes) = &path_constraint {
        let clause = format_prefixes_for_name_query(prefixes);
        if !clause.is_empty() {
            name_parts.push(clause);
        }
    }
    let raw_non_path_name = name_tokens_without_paths.join(" ");
    let base_name = if name_parts.is_empty() {
        crate::apply_smart_mode(&raw_non_path_name, input.smart_mode)
    } else if raw_non_path_name.trim().is_empty() {
        String::new()
    } else {
        crate::apply_smart_mode(&raw_non_path_name, input.smart_mode)
    };
    if !base_name.is_empty() {
        name_parts.push(base_name);
    }
    let combined_name = name_parts.join(" ");
    let workspace_name = if !input.quick_view {
        input.workspace.apply(&combined_name)
    } else {
        combined_name
    };
    let effective_name_query = input.filter.query(&workspace_name);

    // 判定文件名轨道阻断与可执行性
    let mut name_blocked_reason = None;
    if content_only {
        name_blocked_reason = Some("仅正文模式".into());
    } else if has_content_only_gov_qualifier {
        name_blocked_reason = Some("包含公文正文专有筛选条件，仅在正文结果中匹配".into());
    } else if let Some(reason) = &file_filter_error {
        name_blocked_reason = Some(reason.clone());
    } else if let Some(reason) = path_constraint.block_reason() {
        name_blocked_reason = Some(reason.to_owned());
    } else if let Some(reason) = &ext_impossible_reason {
        name_blocked_reason = Some(reason.clone());
    }
    let should_run_name =
        name_blocked_reason.is_none() && (!input.quick_view || !raw_trimmed.is_empty());

    // 判定正文轨道阻断与可执行性
    let clean_content_query = clean_content_tokens.join(" ");
    let content_limit = if content_only {
        PLAN_CONTENT_ONLY_LIMIT
    } else if input.quick_view {
        PLAN_QUICK_CONTENT_LIMIT
    } else {
        PLAN_MAIN_CONTENT_LIMIT
    };

    let mut content_blocked_reason = None;
    let should_run_content = if !input.content_enabled {
        false
    } else if is_dupe {
        content_blocked_reason = Some("查重模式仅针对文件名与文件大小/哈希".into());
        false
    } else if folders_only {
        content_blocked_reason = Some("已筛选“仅文件夹”，不展示文档正文".into());
        false
    } else if let Some(reason) = &file_filter_error {
        content_blocked_reason = Some(reason.clone());
        false
    } else if let Some(reason) = path_constraint.block_reason() {
        content_blocked_reason = Some(reason.to_owned());
        false
    } else if let Some(reason) = &ext_impossible_reason {
        content_blocked_reason = Some(reason.clone());
        false
    } else if content_only {
        !clean_content_query.trim().is_empty()
    } else {
        let min_len_ok = if has_cjk_char(&clean_content_query) {
            clean_content_query.chars().count() >= 1
        } else {
            clean_content_query.chars().count() >= 2
        };
        min_len_ok
    };

    UnifiedQueryPlan {
        raw_query: input.raw_query.to_owned(),
        clean_content_query,
        effective_name_query,
        content_only,
        content_limit,
        match_scope: input.match_scope,
        path_constraint,
        ext_filter,
        ext_impossible_reason,
        file_filter,
        file_filter_error,
        name_blocked_reason,
        content_blocked_reason,
        should_run_name,
        should_run_content,
        folders_only,
        is_dupe,
    }
}

/// 使用统一查询计划对候选路径集合 `(path, is_dir)` 执行双通道模拟过滤（用于严格验证范围外误入 = 0 且应命中遗漏 = 0）。
#[cfg(test)]
pub(crate) fn filter_candidates_by_plan(
    plan: &UnifiedQueryPlan,
    candidates: &[(&str, bool)],
    for_content: bool,
) -> Vec<String> {
    if for_content && !plan.should_run_content {
        return Vec::new();
    }
    if !for_content && !plan.should_run_name {
        return Vec::new();
    }

    let prefixes = match &plan.path_constraint {
        PathConstraint::Unrestricted => None,
        PathConstraint::Prefixes(v) => Some(v.as_slice()),
        PathConstraint::PendingIndex { .. }
        | PathConstraint::EmptyImpossible { .. }
        | PathConstraint::Unauthorized { .. } => {
            return Vec::new();
        }
    };

    if let Some(exts) = &plan.ext_filter {
        if exts.is_empty() {
            return Vec::new();
        }
    }

    let mut out = Vec::new();
    for &(path, is_dir) in candidates {
        if for_content && is_dir {
            continue;
        }
        if plan.folders_only && !is_dir {
            continue;
        }
        if let Some(prefixes) = prefixes {
            if !prefixes.iter().any(|prefix| path_is_within(path, prefix)) {
                continue;
            }
        }
        if let Some(exts) = &plan.ext_filter {
            if is_dir {
                continue;
            }
            let ext = Path::new(path)
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.to_ascii_lowercase())
                .unwrap_or_default();
            if !exts.iter().any(|allowed| allowed == &ext) {
                continue;
            }
        }
        out.push(path.to_owned());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 基于内存虚拟目录树的确定性解析器，用于参数化验证 100+ 组正反例。
    struct MockResolver {
        dirs: Vec<String>,
    }

    impl MockResolver {
        fn new(dirs: &[&str]) -> Self {
            Self {
                dirs: dirs
                    .iter()
                    .filter_map(|d| canonical_display_path(d))
                    .collect(),
            }
        }
    }

    impl DirectoryResolver for MockResolver {
        fn is_dir(&self, path: &str) -> bool {
            let Some(key) = normalize_compare_key(path) else {
                return false;
            };
            self.dirs
                .iter()
                .any(|d| normalize_compare_key(d).as_deref() == Some(key.as_str()))
        }

        fn list_subdirs(&self, root: &str) -> Vec<String> {
            let Some(root_key) = normalize_compare_key(root) else {
                return Vec::new();
            };
            self.dirs
                .iter()
                .filter(|d| {
                    let Some(k) = normalize_compare_key(d) else {
                        return false;
                    };
                    k != root_key && path_is_within(d, root)
                })
                .cloned()
                .collect()
        }
    }

    struct Case {
        name: &'static str,
        query: &'static str,
        filter: Filter,
        workspace: WorkspacePreset,
        quick_view: bool,
        quick_content_only: bool,
        roots: Vec<&'static str>,
        expected_content_paths: Vec<&'static str>,
        expected_name_paths: Vec<&'static str>,
        expect_constraint_kind: &'static str, // "unrestricted" | "prefixes" | "empty" | "unauthorized"
    }

    fn sample_dirs() -> Vec<&'static str> {
        vec![
            r"D:\测试",
            r"D:\测试\财务",
            r"D:\测试\财务\2026",
            r"D:\测试\财务\2026\凭证",
            r"D:\测试\财务2",
            r"D:\测试\财务2\2026",
            r"D:\测试\项目 2026",
            r"D:\测试\项目 2026\合同 归档",
            r"D:\测试\仅查此处",
            r"D:\测试\综合办",
            r"D:\测试\综合办\财务",
            r"D:\另一根",
            r"D:\另一根\公文",
            r"D:\另一根\报表",
            r"D:\嵌套根",
            r"D:\嵌套根\子项目",
            r"D:\嵌套根\子项目\财务",
            r"C:\工作区",
            r"C:\工作区\Alpha Beta",
        ]
    }

    fn sample_candidates() -> Vec<(&'static str, bool)> {
        vec![
            (r"D:\测试\财务\对照清册.txt", false),
            (r"D:\测试\财务\2026\预算.xlsx", false),
            (r"D:\测试\财务\2026\凭证\通知.docx", false),
            (r"D:\测试\财务2\对照清册.txt", false),
            (r"D:\测试\财务2\2026\预算.pdf", false),
            (r"D:\测试\项目 2026\合同 归档\采购.ofd", false),
            (r"D:\测试\项目 2026\扫描件.png", false),
            (r"D:\测试\综合办\财务\纪要.docx", false),
            (r"D:\测试\财务", true),
            (r"D:\测试\财务2", true),
            (r"D:\测试\仅查此处", true),
            (r"D:\另一根\公文\任免.docx", false),
            (r"D:\另一根\报表\统计.csv", false),
            (r"D:\嵌套根\子项目\财务\台账.txt", false),
            (r"C:\工作区\Alpha Beta\notes.md", false),
            (r"E:\未授权目录\机密.docx", false),
        ]
    }

    fn run_case(case: &Case, resolver: &MockResolver, candidates: &[(&str, bool)]) {
        let roots: Vec<String> = case.roots.iter().map(|s| (*s).to_owned()).collect();
        let input = QueryPlanInput {
            raw_query: case.query,
            filter: case.filter,
            workspace: case.workspace,
            smart_mode: true,
            content_enabled: true,
            quick_view: case.quick_view,
            quick_content_only: case.quick_content_only,
            match_scope: MatchScope::Document,
            name_roots: &roots,
            content_roots: &roots,
            enforce_authorized_roots: true,
        };
        let plan = build_unified_query_plan_with_resolver(&input, resolver);

        let actual_kind = match &plan.path_constraint {
            PathConstraint::Unrestricted => "unrestricted",
            PathConstraint::Prefixes(_) => "prefixes",
            PathConstraint::PendingIndex { .. } => "pending",
            PathConstraint::EmptyImpossible { .. } => "empty",
            PathConstraint::Unauthorized { .. } => "unauthorized",
        };
        assert_eq!(
            actual_kind, case.expect_constraint_kind,
            "[{}] PathConstraint 类型不符: {:?} (query={:?})",
            case.name, plan.path_constraint, case.query
        );

        // 严格核对：当路径阻断时，传给正文引擎的 path_prefixes 必须是 Some(vec![])，绝不可为 None！
        if matches!(
            plan.path_constraint,
            PathConstraint::EmptyImpossible { .. } | PathConstraint::Unauthorized { .. }
        ) {
            assert_eq!(
                plan.content_path_prefixes(),
                Some(Vec::new()),
                "[{}] 阻断态必须传递 Some(vec![]) 而非 None",
                case.name
            );
            assert!(
                !plan.should_run_content,
                "[{}] 阻断态不得运行正文检索",
                case.name
            );
            assert!(
                !plan.should_run_name,
                "[{}] 阻断态不得运行文件名检索",
                case.name
            );
        }

        // 仅在候选集限定于已授权根内执行模拟过滤（真实索引内只包含已授权根下条目）
        let indexed_candidates: Vec<(&str, bool)> = candidates
            .iter()
            .copied()
            .filter(|(p, _)| roots.iter().any(|r| path_is_within(p, r)))
            .collect();

        let actual_content = filter_candidates_by_plan(&plan, &indexed_candidates, true);
        let expected_content: Vec<String> = case
            .expected_content_paths
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        assert_eq!(
            actual_content, expected_content,
            "[{}] 正文预期路径集合不符 (query={:?}, plan={:?})",
            case.name, case.query, plan
        );

        let actual_name = filter_candidates_by_plan(&plan, &indexed_candidates, false);
        let expected_name: Vec<String> = case
            .expected_name_paths
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        assert_eq!(
            actual_name, expected_name,
            "[{}] 文件名预期路径集合不符 (query={:?}, plan={:?})",
            case.name, case.query, plan
        );

        // 当文件名轨道可执行时，生成的 effective_name_query 必须能被 xs_query::Query::parse 无报错解析！
        if plan.should_run_name && !plan.effective_name_query.trim().is_empty() {
            assert!(
                xs_query::Query::parse(&plan.effective_name_query).is_ok(),
                "[{}] effective_name_query 无法被 xs-query 解析: {:?}",
                case.name,
                plan.effective_name_query
            );
        }
    }

    #[test]
    fn unified_query_plan_110_positive_and_negative_matrix() {
        let resolver = MockResolver::new(&sample_dirs());
        let candidates = sample_candidates();
        let root_test = vec![r"D:\测试"];
        let two_roots = vec![r"D:\测试", r"D:\另一根"];
        let nested_roots = vec![r"D:\嵌套根", r"D:\嵌套根\子项目"];
        let all_roots = vec![r"D:\测试", r"D:\另一根", r"D:\嵌套根", r"C:\工作区"];

        let mut cases: Vec<Case> = vec![
            // === 1-10: 绝对路径与财务 vs 财务2 边界 ===
            Case {
                name: "001_abs_ancestor_cw_only",
                query: r"ancestor:D:\测试\财务 云帆台账",
                filter: Filter::All,
                workspace: WorkspacePreset::All,
                quick_view: false,
                quick_content_only: false,
                roots: root_test.clone(),
                expected_content_paths: vec![
                    r"D:\测试\财务\对照清册.txt",
                    r"D:\测试\财务\2026\预算.xlsx",
                    r"D:\测试\财务\2026\凭证\通知.docx",
                ],
                expected_name_paths: vec![
                    r"D:\测试\财务\对照清册.txt",
                    r"D:\测试\财务\2026\预算.xlsx",
                    r"D:\测试\财务\2026\凭证\通知.docx",
                    r"D:\测试\财务",
                ],
                expect_constraint_kind: "prefixes",
            },
            Case {
                name: "002_abs_ancestor_cw2_only",
                query: r"ancestor:D:\测试\财务2 云帆台账",
                filter: Filter::All,
                workspace: WorkspacePreset::All,
                quick_view: false,
                quick_content_only: false,
                roots: root_test.clone(),
                expected_content_paths: vec![
                    r"D:\测试\财务2\对照清册.txt",
                    r"D:\测试\财务2\2026\预算.pdf",
                ],
                expected_name_paths: vec![
                    r"D:\测试\财务2\对照清册.txt",
                    r"D:\测试\财务2\2026\预算.pdf",
                    r"D:\测试\财务2",
                ],
                expect_constraint_kind: "prefixes",
            },
            Case {
                name: "003_abs_path_cw_forward_slash",
                query: "path:D:/测试/财务 云帆台账",
                filter: Filter::All,
                workspace: WorkspacePreset::All,
                quick_view: false,
                quick_content_only: false,
                roots: root_test.clone(),
                expected_content_paths: vec![
                    r"D:\测试\财务\对照清册.txt",
                    r"D:\测试\财务\2026\预算.xlsx",
                    r"D:\测试\财务\2026\凭证\通知.docx",
                ],
                expected_name_paths: vec![
                    r"D:\测试\财务\对照清册.txt",
                    r"D:\测试\财务\2026\预算.xlsx",
                    r"D:\测试\财务\2026\凭证\通知.docx",
                    r"D:\测试\财务",
                ],
                expect_constraint_kind: "prefixes",
            },
            Case {
                name: "004_abs_path_lowercase_drive_trailing_slash",
                query: r"path:d:\测试\财务\ 云帆台账",
                filter: Filter::All,
                workspace: WorkspacePreset::All,
                quick_view: false,
                quick_content_only: false,
                roots: root_test.clone(),
                expected_content_paths: vec![
                    r"D:\测试\财务\对照清册.txt",
                    r"D:\测试\财务\2026\预算.xlsx",
                    r"D:\测试\财务\2026\凭证\通知.docx",
                ],
                expected_name_paths: vec![
                    r"D:\测试\财务\对照清册.txt",
                    r"D:\测试\财务\2026\预算.xlsx",
                    r"D:\测试\财务\2026\凭证\通知.docx",
                    r"D:\测试\财务",
                ],
                expect_constraint_kind: "prefixes",
            },
            Case {
                name: "005_abs_path_quoted_with_spaces",
                query: r#"ancestor:"D:\测试\项目 2026\合同 归档" 采购"#,
                filter: Filter::All,
                workspace: WorkspacePreset::All,
                quick_view: false,
                quick_content_only: false,
                roots: root_test.clone(),
                expected_content_paths: vec![r"D:\测试\项目 2026\合同 归档\采购.ofd"],
                expected_name_paths: vec![r"D:\测试\项目 2026\合同 归档\采购.ofd"],
                expect_constraint_kind: "prefixes",
            },
            Case {
                name: "006_abs_empty_dir_only_here",
                query: r"ancestor:D:\测试\仅查此处 云帆台账",
                filter: Filter::All,
                workspace: WorkspacePreset::All,
                quick_view: false,
                quick_content_only: false,
                roots: root_test.clone(),
                expected_content_paths: vec![],
                expected_name_paths: vec![r"D:\测试\仅查此处"],
                expect_constraint_kind: "prefixes",
            },
            Case {
                name: "007_abs_deep_subdir_2026_voucher",
                query: r"ancestor:D:\测试\财务\2026\凭证 通知",
                filter: Filter::All,
                workspace: WorkspacePreset::All,
                quick_view: false,
                quick_content_only: false,
                roots: root_test.clone(),
                expected_content_paths: vec![r"D:\测试\财务\2026\凭证\通知.docx"],
                expected_name_paths: vec![r"D:\测试\财务\2026\凭证\通知.docx"],
                expect_constraint_kind: "prefixes",
            },
            Case {
                name: "008_abs_wider_than_root_clamps_to_root",
                query: r"ancestor:D:\ 云帆台账",
                filter: Filter::All,
                workspace: WorkspacePreset::All,
                quick_view: false,
                quick_content_only: false,
                roots: vec![r"D:\测试\财务"],
                expected_content_paths: vec![
                    r"D:\测试\财务\对照清册.txt",
                    r"D:\测试\财务\2026\预算.xlsx",
                    r"D:\测试\财务\2026\凭证\通知.docx",
                ],
                expected_name_paths: vec![
                    r"D:\测试\财务\对照清册.txt",
                    r"D:\测试\财务\2026\预算.xlsx",
                    r"D:\测试\财务\2026\凭证\通知.docx",
                    r"D:\测试\财务",
                ],
                expect_constraint_kind: "prefixes",
            },
            Case {
                name: "009_abs_unauthorized_drive_e",
                query: r"ancestor:E:\未授权目录 机密",
                filter: Filter::All,
                workspace: WorkspacePreset::All,
                quick_view: false,
                quick_content_only: false,
                roots: root_test.clone(),
                expected_content_paths: vec![],
                expected_name_paths: vec![],
                expect_constraint_kind: "unauthorized",
            },
            Case {
                name: "010_abs_unauthorized_sibling_dir",
                query: r"path:D:\另一根\公文 任免",
                filter: Filter::All,
                workspace: WorkspacePreset::All,
                quick_view: false,
                quick_content_only: false,
                roots: root_test.clone(),
                expected_content_paths: vec![],
                expected_name_paths: vec![],
                expect_constraint_kind: "unauthorized",
            },
            // === 11-22: 相对路径解析与反例 ===
            Case {
                name: "011_rel_nonexistent_dir_must_return_zero",
                query: "path:绝不存在的目录 云帆台账",
                filter: Filter::All,
                workspace: WorkspacePreset::All,
                quick_view: false,
                quick_content_only: false,
                roots: root_test.clone(),
                expected_content_paths: vec![],
                expected_name_paths: vec![],
                expect_constraint_kind: "empty",
            },
            Case {
                name: "012_rel_ancestor_nonexistent_must_return_zero",
                query: "ancestor:绝不存在的目录 云帆台账",
                filter: Filter::All,
                workspace: WorkspacePreset::All,
                quick_view: false,
                quick_content_only: false,
                roots: root_test.clone(),
                expected_content_paths: vec![],
                expected_name_paths: vec![],
                expect_constraint_kind: "empty",
            },
            Case {
                name: "013_rel_cw_matches_exact_component_not_cw2",
                query: "path:财务 云帆台账",
                filter: Filter::All,
                workspace: WorkspacePreset::All,
                quick_view: false,
                quick_content_only: false,
                roots: root_test.clone(),
                expected_content_paths: vec![
                    r"D:\测试\财务\对照清册.txt",
                    r"D:\测试\财务\2026\预算.xlsx",
                    r"D:\测试\财务\2026\凭证\通知.docx",
                    r"D:\测试\综合办\财务\纪要.docx",
                ],
                expected_name_paths: vec![
                    r"D:\测试\财务\对照清册.txt",
                    r"D:\测试\财务\2026\预算.xlsx",
                    r"D:\测试\财务\2026\凭证\通知.docx",
                    r"D:\测试\综合办\财务\纪要.docx",
                    r"D:\测试\财务",
                ],
                expect_constraint_kind: "prefixes",
            },
            Case {
                name: "014_rel_cw2_excludes_cw",
                query: "path:财务2 云帆台账",
                filter: Filter::All,
                workspace: WorkspacePreset::All,
                quick_view: false,
                quick_content_only: false,
                roots: root_test.clone(),
                expected_content_paths: vec![
                    r"D:\测试\财务2\对照清册.txt",
                    r"D:\测试\财务2\2026\预算.pdf",
                ],
                expected_name_paths: vec![
                    r"D:\测试\财务2\对照清册.txt",
                    r"D:\测试\财务2\2026\预算.pdf",
                    r"D:\测试\财务2",
                ],
                expect_constraint_kind: "prefixes",
            },
            Case {
                name: "015_rel_multi_level_zonghe_cw",
                query: r"path:综合办\财务 纪要",
                filter: Filter::All,
                workspace: WorkspacePreset::All,
                quick_view: false,
                quick_content_only: false,
                roots: root_test.clone(),
                expected_content_paths: vec![r"D:\测试\综合办\财务\纪要.docx"],
                expected_name_paths: vec![r"D:\测试\综合办\财务\纪要.docx"],
                expect_constraint_kind: "prefixes",
            },
            Case {
                name: "016_rel_multi_level_forward_slash",
                query: "path:财务/2026/凭证 通知",
                filter: Filter::All,
                workspace: WorkspacePreset::All,
                quick_view: false,
                quick_content_only: false,
                roots: root_test.clone(),
                expected_content_paths: vec![r"D:\测试\财务\2026\凭证\通知.docx"],
                expected_name_paths: vec![r"D:\测试\财务\2026\凭证\通知.docx"],
                expect_constraint_kind: "prefixes",
            },
            Case {
                name: "017_rel_quoted_spaces",
                query: r#"path:"项目 2026\合同 归档" 采购"#,
                filter: Filter::All,
                workspace: WorkspacePreset::All,
                quick_view: false,
                quick_content_only: false,
                roots: root_test.clone(),
                expected_content_paths: vec![r"D:\测试\项目 2026\合同 归档\采购.ofd"],
                expected_name_paths: vec![r"D:\测试\项目 2026\合同 归档\采购.ofd"],
                expect_constraint_kind: "prefixes",
            },
            Case {
                name: "018_rel_root_self_name_matches",
                query: "path:财务 台账",
                filter: Filter::All,
                workspace: WorkspacePreset::All,
                quick_view: false,
                quick_content_only: false,
                roots: vec![r"D:\测试\财务"],
                expected_content_paths: vec![
                    r"D:\测试\财务\对照清册.txt",
                    r"D:\测试\财务\2026\预算.xlsx",
                    r"D:\测试\财务\2026\凭证\通知.docx",
                ],
                expected_name_paths: vec![
                    r"D:\测试\财务\对照清册.txt",
                    r"D:\测试\财务\2026\预算.xlsx",
                    r"D:\测试\财务\2026\凭证\通知.docx",
                    r"D:\测试\财务",
                ],
                expect_constraint_kind: "prefixes",
            },
            Case {
                name: "019_rel_partial_component_prefix_must_not_match",
                query: "path:财 云帆台账",
                filter: Filter::All,
                workspace: WorkspacePreset::All,
                quick_view: false,
                quick_content_only: false,
                roots: root_test.clone(),
                expected_content_paths: vec![],
                expected_name_paths: vec![],
                expect_constraint_kind: "empty",
            },
            Case {
                name: "020_rel_parent_traversal_rejected_unauthorized",
                query: r"path:..\另一根 任免",
                filter: Filter::All,
                workspace: WorkspacePreset::All,
                quick_view: false,
                quick_content_only: false,
                roots: root_test.clone(),
                expected_content_paths: vec![],
                expected_name_paths: vec![],
                expect_constraint_kind: "unauthorized",
            },
            Case {
                name: "021_rel_empty_value_must_return_zero",
                query: "path: 云帆台账",
                filter: Filter::All,
                workspace: WorkspacePreset::All,
                quick_view: false,
                quick_content_only: false,
                roots: root_test.clone(),
                expected_content_paths: vec![],
                expected_name_paths: vec![],
                expect_constraint_kind: "empty",
            },
            Case {
                name: "022_rel_english_case_insensitive_spaces",
                query: r#"path:"alpha beta" notes"#,
                filter: Filter::All,
                workspace: WorkspacePreset::All,
                quick_view: false,
                quick_content_only: false,
                roots: all_roots.clone(),
                expected_content_paths: vec![r"C:\工作区\Alpha Beta\notes.md"],
                expected_name_paths: vec![r"C:\工作区\Alpha Beta\notes.md"],
                expect_constraint_kind: "prefixes",
            },
            // === 23-32: 多路径条件交集、嵌套根与撤销范围 ===
            Case {
                name: "023_multi_path_intersection_valid",
                query: r"ancestor:D:\测试 path:综合办\财务 纪要",
                filter: Filter::All,
                workspace: WorkspacePreset::All,
                quick_view: false,
                quick_content_only: false,
                roots: root_test.clone(),
                expected_content_paths: vec![r"D:\测试\综合办\财务\纪要.docx"],
                expected_name_paths: vec![r"D:\测试\综合办\财务\纪要.docx"],
                expect_constraint_kind: "prefixes",
            },
            Case {
                name: "024_multi_path_disjoint_intersection_empty",
                query: r"ancestor:D:\测试\财务 ancestor:D:\测试\财务2 云帆台账",
                filter: Filter::All,
                workspace: WorkspacePreset::All,
                quick_view: false,
                quick_content_only: false,
                roots: root_test.clone(),
                expected_content_paths: vec![],
                expected_name_paths: vec![],
                expect_constraint_kind: "empty",
            },
            Case {
                name: "025_nested_roots_rel_cw",
                query: "path:财务 台账",
                filter: Filter::All,
                workspace: WorkspacePreset::All,
                quick_view: false,
                quick_content_only: false,
                roots: nested_roots.clone(),
                expected_content_paths: vec![r"D:\嵌套根\子项目\财务\台账.txt"],
                expected_name_paths: vec![r"D:\嵌套根\子项目\财务\台账.txt"],
                expect_constraint_kind: "prefixes",
            },
            Case {
                name: "026_two_roots_rel_gongwen",
                query: "path:公文 任免",
                filter: Filter::All,
                workspace: WorkspacePreset::All,
                quick_view: false,
                quick_content_only: false,
                roots: two_roots.clone(),
                expected_content_paths: vec![r"D:\另一根\公文\任免.docx"],
                expected_name_paths: vec![r"D:\另一根\公文\任免.docx"],
                expect_constraint_kind: "prefixes",
            },
            Case {
                name: "027_revoked_root_immediately_unauthorized",
                query: r"ancestor:D:\另一根\公文 任免",
                filter: Filter::All,
                workspace: WorkspacePreset::All,
                quick_view: false,
                quick_content_only: false,
                roots: vec![r"D:\测试"], // D:\另一根 已被撤销
                expected_content_paths: vec![],
                expected_name_paths: vec![],
                expect_constraint_kind: "unauthorized",
            },
            Case {
                name: "028_revoked_root_rel_path_empty",
                query: "path:公文 任免",
                filter: Filter::All,
                workspace: WorkspacePreset::All,
                quick_view: false,
                quick_content_only: false,
                roots: vec![r"D:\测试"],
                expected_content_paths: vec![],
                expected_name_paths: vec![],
                expect_constraint_kind: "empty",
            },
            // === 29-38: 对象类型 Filter::Folders 与 folder: 严格禁正文 ===
            Case {
                name: "029_filter_folders_blocks_docx_content",
                query: "云帆台账",
                filter: Filter::Folders,
                workspace: WorkspacePreset::All,
                quick_view: false,
                quick_content_only: false,
                roots: root_test.clone(),
                expected_content_paths: vec![],
                expected_name_paths: vec![r"D:\测试\财务", r"D:\测试\财务2", r"D:\测试\仅查此处"],
                expect_constraint_kind: "unrestricted",
            },
            Case {
                name: "030_filter_folders_with_abs_path_blocks_content",
                query: r"ancestor:D:\测试\财务 通知",
                filter: Filter::Folders,
                workspace: WorkspacePreset::All,
                quick_view: false,
                quick_content_only: false,
                roots: root_test.clone(),
                expected_content_paths: vec![],
                expected_name_paths: vec![r"D:\测试\财务"],
                expect_constraint_kind: "prefixes",
            },
            Case {
                name: "031_explicit_folder_token_blocks_content",
                query: "folder: 财务",
                filter: Filter::All,
                workspace: WorkspacePreset::All,
                quick_view: false,
                quick_content_only: false,
                roots: root_test.clone(),
                expected_content_paths: vec![],
                expected_name_paths: vec![r"D:\测试\财务", r"D:\测试\财务2", r"D:\测试\仅查此处"],
                expect_constraint_kind: "unrestricted",
            },
            // === 32-44: 工作区预设与 ext: 交集（同步覆盖正文！）===
            Case {
                name: "032_preset_govdocs_filters_content_and_name",
                query: "通知",
                filter: Filter::All,
                workspace: WorkspacePreset::GovDocs,
                quick_view: false,
                quick_content_only: false,
                roots: root_test.clone(),
                expected_content_paths: vec![
                    r"D:\测试\财务\2026\凭证\通知.docx",
                    r"D:\测试\财务2\2026\预算.pdf",
                    r"D:\测试\项目 2026\合同 归档\采购.ofd",
                    r"D:\测试\综合办\财务\纪要.docx",
                ],
                expected_name_paths: vec![
                    r"D:\测试\财务\2026\凭证\通知.docx",
                    r"D:\测试\财务2\2026\预算.pdf",
                    r"D:\测试\项目 2026\合同 归档\采购.ofd",
                    r"D:\测试\综合办\财务\纪要.docx",
                ],
                expect_constraint_kind: "unrestricted",
            },
            Case {
                name: "033_preset_govdocs_intersect_ext_docx",
                query: "ext:docx 通知",
                filter: Filter::All,
                workspace: WorkspacePreset::GovDocs,
                quick_view: false,
                quick_content_only: false,
                roots: root_test.clone(),
                expected_content_paths: vec![
                    r"D:\测试\财务\2026\凭证\通知.docx",
                    r"D:\测试\综合办\财务\纪要.docx",
                ],
                expected_name_paths: vec![
                    r"D:\测试\财务\2026\凭证\通知.docx",
                    r"D:\测试\综合办\财务\纪要.docx",
                ],
                expect_constraint_kind: "unrestricted",
            },
            Case {
                name: "034_preset_govdocs_intersect_ext_txt_empty_must_zero",
                query: "ext:txt 通知",
                filter: Filter::All,
                workspace: WorkspacePreset::GovDocs,
                quick_view: false,
                quick_content_only: false,
                roots: root_test.clone(),
                expected_content_paths: vec![],
                expected_name_paths: vec![],
                expect_constraint_kind: "unrestricted",
            },
            Case {
                name: "035_preset_spreadsheets_filters_content",
                query: "预算",
                filter: Filter::All,
                workspace: WorkspacePreset::Spreadsheets,
                quick_view: false,
                quick_content_only: false,
                roots: two_roots.clone(),
                expected_content_paths: vec![
                    r"D:\测试\财务\2026\预算.xlsx",
                    r"D:\另一根\报表\统计.csv",
                ],
                expected_name_paths: vec![
                    r"D:\测试\财务\2026\预算.xlsx",
                    r"D:\另一根\报表\统计.csv",
                ],
                expect_constraint_kind: "unrestricted",
            },
            Case {
                name: "036_preset_scans_and_images_filters_content",
                query: "北辰档案",
                filter: Filter::All,
                workspace: WorkspacePreset::ScansAndImages,
                quick_view: false,
                quick_content_only: false,
                roots: root_test.clone(),
                expected_content_paths: vec![r"D:\测试\项目 2026\扫描件.png"],
                expected_name_paths: vec![r"D:\测试\项目 2026\扫描件.png"],
                expect_constraint_kind: "unrestricted",
            },
            Case {
                name: "037_two_ext_clauses_disjoint_zero",
                query: "ext:pdf ext:docx 通知",
                filter: Filter::All,
                workspace: WorkspacePreset::All,
                quick_view: false,
                quick_content_only: false,
                roots: root_test.clone(),
                expected_content_paths: vec![],
                expected_name_paths: vec![],
                expect_constraint_kind: "unrestricted",
            },
            Case {
                name: "038_two_ext_clauses_overlap_pdf",
                query: "ext:pdf;docx ext:pdf;txt 预算",
                filter: Filter::All,
                workspace: WorkspacePreset::All,
                quick_view: false,
                quick_content_only: false,
                roots: root_test.clone(),
                expected_content_paths: vec![r"D:\测试\财务2\2026\预算.pdf"],
                expected_name_paths: vec![r"D:\测试\财务2\2026\预算.pdf"],
                expect_constraint_kind: "unrestricted",
            },
            Case {
                name: "039_single_cjk_char_with_abs_path",
                query: r"ancestor:D:\测试\财务 帆",
                filter: Filter::All,
                workspace: WorkspacePreset::All,
                quick_view: false,
                quick_content_only: false,
                roots: root_test.clone(),
                expected_content_paths: vec![
                    r"D:\测试\财务\对照清册.txt",
                    r"D:\测试\财务\2026\预算.xlsx",
                    r"D:\测试\财务\2026\凭证\通知.docx",
                ],
                expected_name_paths: vec![
                    r"D:\测试\财务\对照清册.txt",
                    r"D:\测试\财务\2026\预算.xlsx",
                    r"D:\测试\财务\2026\凭证\通知.docx",
                    r"D:\测试\财务",
                ],
                expect_constraint_kind: "prefixes",
            },
            Case {
                name: "040_single_cjk_char_with_nonexistent_rel_path",
                query: "path:不存在目录 帆",
                filter: Filter::All,
                workspace: WorkspacePreset::All,
                quick_view: false,
                quick_content_only: false,
                roots: root_test.clone(),
                expected_content_paths: vec![],
                expected_name_paths: vec![],
                expect_constraint_kind: "empty",
            },
            Case {
                name: "041_content_prefix_with_path_and_ext",
                query: r"c:ancestor:D:\测试\财务 ext:txt 帆",
                filter: Filter::All,
                workspace: WorkspacePreset::All,
                quick_view: false,
                quick_content_only: false,
                roots: root_test.clone(),
                expected_content_paths: vec![r"D:\测试\财务\对照清册.txt"],
                expected_name_paths: vec![],
                expect_constraint_kind: "prefixes",
            },
            Case {
                name: "042_content_prefix_with_nonexistent_path_zero",
                query: "c:path:无此目录 帆",
                filter: Filter::All,
                workspace: WorkspacePreset::All,
                quick_view: false,
                quick_content_only: false,
                roots: root_test.clone(),
                expected_content_paths: vec![],
                expected_name_paths: vec![],
                expect_constraint_kind: "empty",
            },
            Case {
                name: "043_quick_content_only_with_path_and_ext",
                query: r"path:财务2 ext:pdf 预算",
                filter: Filter::All,
                workspace: WorkspacePreset::All,
                quick_view: true,
                quick_content_only: true,
                roots: root_test.clone(),
                expected_content_paths: vec![r"D:\测试\财务2\2026\预算.pdf"],
                expected_name_paths: vec![],
                expect_constraint_kind: "prefixes",
            },
            Case {
                name: "044_dupe_preset_disables_content_only",
                query: "预算",
                filter: Filter::All,
                workspace: WorkspacePreset::Duplicates,
                quick_view: false,
                quick_content_only: false,
                roots: root_test.clone(),
                expected_content_paths: vec![],
                expected_name_paths: vec![
                    r"D:\测试\财务\对照清册.txt",
                    r"D:\测试\财务\2026\预算.xlsx",
                    r"D:\测试\财务\2026\凭证\通知.docx",
                    r"D:\测试\财务2\对照清册.txt",
                    r"D:\测试\财务2\2026\预算.pdf",
                    r"D:\测试\项目 2026\合同 归档\采购.ofd",
                    r"D:\测试\项目 2026\扫描件.png",
                    r"D:\测试\综合办\财务\纪要.docx",
                    r"D:\测试\财务",
                    r"D:\测试\财务2",
                    r"D:\测试\仅查此处",
                ],
                expect_constraint_kind: "unrestricted",
            },
        ];

        // === 45-114: 参数化批量生成 70 组多维正反例（覆盖路径变体、引号、尾斜杠、大小写、相对路径、扩展名组合、越权、仅文件夹）===
        let cw_variants = [
            ("045_var_cw_bs", r"ancestor:D:\测试\财务 通知"),
            ("046_var_cw_fs", "ancestor:D:/测试/财务 通知"),
            ("047_var_cw_lower", r"ancestor:d:\测试\财务 通知"),
            ("048_var_cw_trail_bs", r"ancestor:D:\测试\财务\ 通知"),
            ("049_var_cw_trail_fs", "ancestor:D:/测试/财务/ 通知"),
            ("050_var_cw_quoted", r#"ancestor:"D:\测试\财务" 通知"#),
            (
                "051_var_cw_quoted_trail",
                r#"ancestor:"D:\测试\财务\" 通知"#,
            ),
            ("052_var_cw_path_bs", r"path:D:\测试\财务 通知"),
            ("053_var_cw_path_fs", "path:D:/测试/财务 通知"),
            ("054_var_cw_path_unc_prefix", r"path:\\?\D:\测试\财务 通知"),
            ("055_var_cw_double_slash", r"path:D:\\测试\\财务 通知"),
            ("056_var_cw_upper_prefix", r"ANCESTOR:D:\测试\财务 通知"),
            ("057_var_cw_mixed_prefix", r"Path:d:/测试\财务/ 通知"),
            ("058_var_cw_after_kw", r"通知 ancestor:D:\测试\财务"),
        ];
        for (name, query) in cw_variants {
            cases.push(Case {
                name,
                query,
                filter: Filter::All,
                workspace: WorkspacePreset::All,
                quick_view: false,
                quick_content_only: false,
                roots: root_test.clone(),
                expected_content_paths: vec![
                    r"D:\测试\财务\对照清册.txt",
                    r"D:\测试\财务\2026\预算.xlsx",
                    r"D:\测试\财务\2026\凭证\通知.docx",
                ],
                expected_name_paths: vec![
                    r"D:\测试\财务\对照清册.txt",
                    r"D:\测试\财务\2026\预算.xlsx",
                    r"D:\测试\财务\2026\凭证\通知.docx",
                    r"D:\测试\财务",
                ],
                expect_constraint_kind: "prefixes",
            });
        }

        let nonexistent_rel_variants = [
            ("059_miss_rel_1", "path:不存在的目录 云帆台账"),
            ("060_miss_rel_2", "path:财务3 云帆台账"),
            ("061_miss_rel_3", "path:财务2026 云帆台账"),
            ("062_miss_rel_4", r"path:财务\不存在 云帆台账"),
            ("063_miss_rel_5", r"path:财务2\凭证 云帆台账"),
            ("064_miss_rel_6", r#"path:"不存在 空格目录" 云帆台账"#),
            ("065_miss_rel_7", "ancestor:不存在目录 云帆台账"),
            ("066_miss_rel_8", "path:2025 云帆台账"),
            ("067_miss_rel_9", "path:公文 云帆台账"),
            ("068_miss_rel_10", "path:报表 云帆台账"),
            ("069_miss_rel_11", "path:凭证2 云帆台账"),
            ("070_miss_rel_12", "path:项目 通知"),
            ("071_miss_rel_13", "path:合同 通知"),
            ("072_miss_rel_14", r"path:综合办\财务2 通知"),
            ("073_miss_rel_15", "path:Alpha notes"),
            ("074_miss_rel_16", "path:Beta notes"),
        ];
        for (name, query) in nonexistent_rel_variants {
            cases.push(Case {
                name,
                query,
                filter: Filter::All,
                workspace: WorkspacePreset::All,
                quick_view: false,
                quick_content_only: false,
                roots: root_test.clone(),
                expected_content_paths: vec![],
                expected_name_paths: vec![],
                expect_constraint_kind: "empty",
            });
        }

        let unauthorized_variants = [
            ("075_unauth_1", r"ancestor:C:\Windows\System32 云帆台账"),
            ("076_unauth_2", r"ancestor:E:\秘密 云帆台账"),
            ("077_unauth_3", r"path:F:\备份\财务 云帆台账"),
            ("078_unauth_4", r"ancestor:D:\测试2 云帆台账"),
            ("079_unauth_5", r"ancestor:D:\测试备份\财务 云帆台账"),
            ("080_unauth_6", r"path:D:\另一根 任免"),
            ("081_unauth_7", r"path:D:\嵌套根 台账"),
            ("082_unauth_8", r"path:C:\工作区 notes"),
            ("083_unauth_9", r"path:../测试 云帆台账"),
            ("084_unauth_10", r"path:财务\..\..\另一根 任免"),
            ("085_unauth_11", r"ancestor:\\server\share\docs 云帆台账"),
            ("086_unauth_12", r"path://server/share/docs 云帆台账"),
            ("087_unauth_13", r"ancestor:/etc/passwd 通知"),
            ("088_unauth_14", r"path:/var/log 通知"),
        ];
        for (name, query) in unauthorized_variants {
            cases.push(Case {
                name,
                query,
                filter: Filter::All,
                workspace: WorkspacePreset::All,
                quick_view: false,
                quick_content_only: false,
                roots: root_test.clone(),
                expected_content_paths: vec![],
                expected_name_paths: vec![],
                expect_constraint_kind: "unauthorized",
            });
        }

        let ext_and_path_combos: Vec<(
            &'static str,
            &'static str,
            WorkspacePreset,
            Vec<&'static str>,
        )> = vec![
            (
                "089_combo_cw_txt",
                r"ancestor:D:\测试\财务 ext:txt 清册",
                WorkspacePreset::All,
                vec![r"D:\测试\财务\对照清册.txt"],
            ),
            (
                "090_combo_cw_xlsx",
                r"ancestor:D:\测试\财务 ext:xlsx 预算",
                WorkspacePreset::All,
                vec![r"D:\测试\财务\2026\预算.xlsx"],
            ),
            (
                "091_combo_cw_docx",
                r"ancestor:D:\测试\财务 ext:docx 通知",
                WorkspacePreset::All,
                vec![r"D:\测试\财务\2026\凭证\通知.docx"],
            ),
            (
                "092_combo_cw_govdocs",
                r"ancestor:D:\测试\财务 通知",
                WorkspacePreset::GovDocs,
                vec![r"D:\测试\财务\2026\凭证\通知.docx"],
            ),
            (
                "093_combo_cw_spreadsheets",
                r"ancestor:D:\测试\财务 预算",
                WorkspacePreset::Spreadsheets,
                vec![r"D:\测试\财务\2026\预算.xlsx"],
            ),
            (
                "094_combo_cw_scans_empty_hits",
                r"ancestor:D:\测试\财务 扫描",
                WorkspacePreset::ScansAndImages,
                vec![],
            ),
            (
                "095_combo_cw2_pdf",
                r"path:财务2 ext:pdf 预算",
                WorkspacePreset::GovDocs,
                vec![r"D:\测试\财务2\2026\预算.pdf"],
            ),
            (
                "096_combo_cw2_txt",
                r"path:财务2 ext:txt 清册",
                WorkspacePreset::All,
                vec![r"D:\测试\财务2\对照清册.txt"],
            ),
            (
                "097_combo_cw2_txt_vs_govdocs_disjoint",
                r"path:财务2 ext:txt 清册",
                WorkspacePreset::GovDocs,
                vec![],
            ),
            (
                "098_combo_proj_ofd",
                r#"path:"项目 2026" ext:ofd 采购"#,
                WorkspacePreset::GovDocs,
                vec![r"D:\测试\项目 2026\合同 归档\采购.ofd"],
            ),
            (
                "099_combo_proj_png",
                r#"path:"项目 2026" ext:png 扫描"#,
                WorkspacePreset::ScansAndImages,
                vec![r"D:\测试\项目 2026\扫描件.png"],
            ),
            (
                "100_combo_proj_png_vs_spreadsheets_disjoint",
                r#"path:"项目 2026" ext:png 扫描"#,
                WorkspacePreset::Spreadsheets,
                vec![],
            ),
            (
                "101_combo_rel_2026_xlsx",
                r"path:2026 ext:xlsx 预算",
                WorkspacePreset::All,
                vec![r"D:\测试\财务\2026\预算.xlsx"],
            ),
            (
                "102_combo_rel_2026_pdf",
                r"path:2026 ext:pdf 预算",
                WorkspacePreset::All,
                vec![r"D:\测试\财务2\2026\预算.pdf"],
            ),
            (
                "103_combo_rel_2026_docx",
                r"path:2026 ext:docx 通知",
                WorkspacePreset::All,
                vec![r"D:\测试\财务\2026\凭证\通知.docx"],
            ),
            (
                "104_combo_rel_2026_govdocs",
                r"path:2026 预算",
                WorkspacePreset::GovDocs,
                vec![
                    r"D:\测试\财务\2026\凭证\通知.docx",
                    r"D:\测试\财务2\2026\预算.pdf",
                ],
            ),
            (
                "105_combo_ext_dot_and_upper",
                r"path:财务 ext:.DOCX,.TXT 清册",
                WorkspacePreset::All,
                vec![
                    r"D:\测试\财务\对照清册.txt",
                    r"D:\测试\财务\2026\凭证\通知.docx",
                    r"D:\测试\综合办\财务\纪要.docx",
                ],
            ),
            (
                "106_combo_single_cjk_rel_cw_txt",
                r"path:财务 ext:txt 帆",
                WorkspacePreset::All,
                vec![r"D:\测试\财务\对照清册.txt"],
            ),
            (
                "107_combo_multi_root_ext_docx",
                r"ext:docx 通知",
                WorkspacePreset::GovDocs,
                vec![
                    r"D:\测试\财务\2026\凭证\通知.docx",
                    r"D:\测试\综合办\财务\纪要.docx",
                    r"D:\另一根\公文\任免.docx",
                ],
            ),
            (
                "108_combo_multi_root_ext_csv",
                r"path:报表 ext:csv 统计",
                WorkspacePreset::Spreadsheets,
                vec![r"D:\另一根\报表\统计.csv"],
            ),
            (
                "109_combo_multi_root_disjoint_path_and_root",
                r"ancestor:D:\测试 ancestor:D:\另一根 通知",
                WorkspacePreset::All,
                vec![],
            ),
            (
                "110_combo_multi_root_nested_and_ext",
                r"ancestor:D:\嵌套根 path:财务 ext:txt 台账",
                WorkspacePreset::All,
                vec![r"D:\嵌套根\子项目\财务\台账.txt"],
            ),
        ];

        for (idx, (name, query, workspace, expected)) in ext_and_path_combos.into_iter().enumerate()
        {
            let roots = if idx >= 18 {
                all_roots.clone()
            } else {
                root_test.clone()
            };
            let kind = if name.contains("disjoint_path") {
                "empty"
            } else if query.contains("path:") || query.contains("ancestor:") {
                "prefixes"
            } else {
                "unrestricted"
            };
            cases.push(Case {
                name,
                query,
                filter: Filter::All,
                workspace,
                quick_view: false,
                quick_content_only: false,
                roots,
                expected_content_paths: expected.clone(),
                expected_name_paths: expected,
                expect_constraint_kind: kind,
            });
        }

        // === 111-114: 快捷搜索与 Filter::Files / Filter::Folders 补充矩阵 ===
        cases.push(Case {
            name: "111_quick_rel_nonexistent_zero",
            query: "path:绝不存在 云帆台账",
            filter: Filter::All,
            workspace: WorkspacePreset::All,
            quick_view: true,
            quick_content_only: false,
            roots: root_test.clone(),
            expected_content_paths: vec![],
            expected_name_paths: vec![],
            expect_constraint_kind: "empty",
        });
        cases.push(Case {
            name: "112_quick_rel_cw_strict_boundary",
            query: "path:财务 云帆台账",
            filter: Filter::All,
            workspace: WorkspacePreset::All,
            quick_view: true,
            quick_content_only: false,
            roots: root_test.clone(),
            expected_content_paths: vec![
                r"D:\测试\财务\对照清册.txt",
                r"D:\测试\财务\2026\预算.xlsx",
                r"D:\测试\财务\2026\凭证\通知.docx",
                r"D:\测试\综合办\财务\纪要.docx",
            ],
            expected_name_paths: vec![
                r"D:\测试\财务\对照清册.txt",
                r"D:\测试\财务\2026\预算.xlsx",
                r"D:\测试\财务\2026\凭证\通知.docx",
                r"D:\测试\综合办\财务\纪要.docx",
                r"D:\测试\财务",
            ],
            expect_constraint_kind: "prefixes",
        });
        cases.push(Case {
            name: "113_filter_files_with_abs_cw",
            query: r"ancestor:D:\测试\财务 预算",
            filter: Filter::Files,
            workspace: WorkspacePreset::All,
            quick_view: false,
            quick_content_only: false,
            roots: root_test.clone(),
            expected_content_paths: vec![
                r"D:\测试\财务\对照清册.txt",
                r"D:\测试\财务\2026\预算.xlsx",
                r"D:\测试\财务\2026\凭证\通知.docx",
            ],
            expected_name_paths: vec![
                r"D:\测试\财务\对照清册.txt",
                r"D:\测试\财务\2026\预算.xlsx",
                r"D:\测试\财务\2026\凭证\通知.docx",
                r"D:\测试\财务",
            ],
            expect_constraint_kind: "prefixes",
        });
        cases.push(Case {
            name: "114_folders_with_govdocs_blocks_all_content",
            query: r"ancestor:D:\测试\财务 通知",
            filter: Filter::Folders,
            workspace: WorkspacePreset::GovDocs,
            quick_view: false,
            quick_content_only: false,
            roots: root_test.clone(),
            expected_content_paths: vec![],
            expected_name_paths: vec![],
            expect_constraint_kind: "prefixes",
        });

        assert!(
            cases.len() >= 100,
            "必须覆盖至少 100 组参数化正反例，当前仅 {} 组",
            cases.len()
        );
        for case in &cases {
            run_case(case, &resolver, &candidates);
        }
    }

    #[test]
    fn real_fs_resolver_resolves_relative_and_rejects_missing_and_boundary_collision() {
        let tmp = tempfile::tempdir().unwrap();
        let cw = tmp.path().join("财务");
        let cw2 = tmp.path().join("财务2");
        let sub = cw.join("子账册");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::create_dir_all(&cw2).unwrap();

        let root_str = tmp.path().to_string_lossy().into_owned();
        let roots = vec![root_str];

        // 正例：path:财务 精确命中 财务，不命中 财务2
        let plan_cw = build_unified_query_plan(&QueryPlanInput {
            raw_query: "path:财务 云帆台账",
            filter: Filter::All,
            workspace: WorkspacePreset::All,
            smart_mode: true,
            content_enabled: true,
            quick_view: false,
            quick_content_only: false,
            match_scope: MatchScope::Document,
            name_roots: &roots,
            content_roots: &roots,
            enforce_authorized_roots: true,
        });
        let prefixes = plan_cw.content_path_prefixes().unwrap();
        assert_eq!(prefixes.len(), 1);
        assert!(path_is_within(
            &cw.join("a.txt").to_string_lossy(),
            &prefixes[0]
        ));
        assert!(!path_is_within(
            &cw2.join("a.txt").to_string_lossy(),
            &prefixes[0]
        ));

        // 反例：path:绝不存在的目录 严格返回 EmptyImpossible 和 Some(vec![])
        let plan_miss = build_unified_query_plan(&QueryPlanInput {
            raw_query: "path:绝不存在的目录 云帆台账",
            filter: Filter::All,
            workspace: WorkspacePreset::All,
            smart_mode: true,
            content_enabled: true,
            quick_view: false,
            quick_content_only: false,
            match_scope: MatchScope::Document,
            name_roots: &roots,
            content_roots: &roots,
            enforce_authorized_roots: true,
        });
        assert!(matches!(
            plan_miss.path_constraint,
            PathConstraint::EmptyImpossible { .. }
        ));
        assert_eq!(plan_miss.content_path_prefixes(), Some(Vec::new()));
        assert!(!plan_miss.should_run_content);
        assert!(!plan_miss.should_run_name);
    }

    #[test]
    fn index_backed_resolver_handles_deep_5_and_8_levels_and_over_1500_dirs_with_exact_equivalence()
    {
        let root = r"D:\政务库";
        let deep5 = r"D:\政务库\a\b\c\d\盲测深层";
        let deep5_sibling_prefix = r"D:\政务库\a\b\c\d\盲测深层2";
        let deep5_same_name_other = r"D:\政务库\另一条\x\y\z\盲测深层";
        let deep8 = r"D:\政务库\l1\l2\l3\l4\l5\l6\l7\八层归档";
        let mut all_dirs = Vec::with_capacity(1600);
        all_dirs.push(root.to_owned());
        for i in 0..1520 {
            all_dirs.push(format!(r"D:\政务库\批量批次\dir_{i:04}"));
        }
        all_dirs.push(deep5.to_owned());
        all_dirs.push(deep5_sibling_prefix.to_owned());
        all_dirs.push(deep5_same_name_other.to_owned());
        all_dirs.push(deep8.to_owned());
        all_dirs.push(r"E:\未授权盘\a\b\c\d\盲测深层".to_owned());

        let resolver = IndexBackedDirectoryResolver::from_sources(Some(all_dirs), None);
        let roots = vec![root.to_owned()];

        // 1. 第 5 层与同名目录命中，且严格排除同前缀目录 `盲测深层2` 与未授权盘
        let plan_rel5 = build_unified_query_plan_with_resolver(
            &QueryPlanInput {
                raw_query: "path:盲测深层 温桐归档码",
                filter: Filter::All,
                workspace: WorkspacePreset::All,
                smart_mode: true,
                content_enabled: true,
                quick_view: false,
                quick_content_only: false,
                match_scope: MatchScope::Document,
                name_roots: &roots,
                content_roots: &roots,
                enforce_authorized_roots: true,
            },
            &resolver,
        );
        assert!(plan_rel5.should_run_content);
        assert!(plan_rel5.should_run_name);
        let prefixes5 = plan_rel5.content_path_prefixes().unwrap();
        assert_eq!(prefixes5.len(), 2);
        assert!(prefixes5.iter().any(|p| path_is_within(deep5, p)));
        assert!(prefixes5
            .iter()
            .any(|p| path_is_within(deep5_same_name_other, p)));
        assert!(!prefixes5
            .iter()
            .any(|p| path_is_within(deep5_sibling_prefix, p)));
        assert!(!prefixes5
            .iter()
            .any(|p| path_is_within(r"E:\未授权盘\a\b\c\d\盲测深层", p)));

        // 2. 精确多级相对路径 `path:a\b\c\d\盲测深层` 与 `ancestor:"D:\政务库\a\b\c\d\盲测深层"` 完全等价
        let plan_rel_exact = build_unified_query_plan_with_resolver(
            &QueryPlanInput {
                raw_query: r"path:a\b\c\d\盲测深层 温桐归档码",
                filter: Filter::All,
                workspace: WorkspacePreset::All,
                smart_mode: true,
                content_enabled: true,
                quick_view: false,
                quick_content_only: false,
                match_scope: MatchScope::Document,
                name_roots: &roots,
                content_roots: &roots,
                enforce_authorized_roots: true,
            },
            &resolver,
        );
        let plan_abs_exact = build_unified_query_plan_with_resolver(
            &QueryPlanInput {
                raw_query: r#"ancestor:"D:\政务库\a\b\c\d\盲测深层" 温桐归档码"#,
                filter: Filter::All,
                workspace: WorkspacePreset::All,
                smart_mode: true,
                content_enabled: true,
                quick_view: false,
                quick_content_only: false,
                match_scope: MatchScope::Document,
                name_roots: &roots,
                content_roots: &roots,
                enforce_authorized_roots: true,
            },
            &resolver,
        );
        assert_eq!(
            plan_rel_exact.path_constraint,
            plan_abs_exact.path_constraint
        );
        assert_eq!(
            plan_rel_exact.content_path_prefixes(),
            plan_abs_exact.content_path_prefixes()
        );
        assert_eq!(
            plan_rel_exact.effective_name_query,
            plan_abs_exact.effective_name_query
        );
        assert_eq!(
            plan_rel_exact.clean_content_query,
            plan_abs_exact.clean_content_query
        );

        // 3. 第 8 层与 >1,500 目录编号精准命中
        let plan_deep8 = build_unified_query_plan_with_resolver(
            &QueryPlanInput {
                raw_query: "path:八层归档 归档码",
                filter: Filter::All,
                workspace: WorkspacePreset::All,
                smart_mode: true,
                content_enabled: true,
                quick_view: false,
                quick_content_only: false,
                match_scope: MatchScope::Document,
                name_roots: &roots,
                content_roots: &roots,
                enforce_authorized_roots: true,
            },
            &resolver,
        );
        assert_eq!(
            plan_deep8.content_path_prefixes(),
            Some(vec![deep8.to_owned()])
        );

        let plan_dir1519 = build_unified_query_plan_with_resolver(
            &QueryPlanInput {
                raw_query: "path:dir_1519 归档码",
                filter: Filter::All,
                workspace: WorkspacePreset::All,
                smart_mode: true,
                content_enabled: true,
                quick_view: false,
                quick_content_only: false,
                match_scope: MatchScope::Document,
                name_roots: &roots,
                content_roots: &roots,
                enforce_authorized_roots: true,
            },
            &resolver,
        );
        assert_eq!(
            plan_dir1519.content_path_prefixes(),
            Some(vec![r"D:\政务库\批量批次\dir_1519".to_owned()])
        );
    }

    #[test]
    fn fallback_fs_resolver_returns_pending_index_instead_of_nonexistent_when_depth_truncated() {
        let tmp = tempfile::tempdir().unwrap();
        let deep5 = tmp
            .path()
            .join("a")
            .join("b")
            .join("c")
            .join("d")
            .join("盲测深层");
        std::fs::create_dir_all(&deep5).unwrap();
        let roots = vec![tmp.path().to_string_lossy().into_owned()];

        // 索引尚未就绪（降级到 FsDirectoryResolver）且目录位于第 5 层（超出 4 层深度上限）：
        // 绝不可误报为 EmptyImpossible，必须返回 PendingIndex！
        let pending_resolver = IndexBackedDirectoryResolver::from_sources(None, None);
        let plan_pending = build_unified_query_plan_with_resolver(
            &QueryPlanInput {
                raw_query: "path:盲测深层 温桐归档码",
                filter: Filter::All,
                workspace: WorkspacePreset::All,
                smart_mode: true,
                content_enabled: true,
                quick_view: false,
                quick_content_only: false,
                match_scope: MatchScope::Document,
                name_roots: &roots,
                content_roots: &roots,
                enforce_authorized_roots: true,
            },
            &pending_resolver,
        );
        assert!(
            matches!(
                plan_pending.path_constraint,
                PathConstraint::PendingIndex { .. }
            ),
            "深度截断且未找到时必须返回 PendingIndex，实际：{:?}",
            plan_pending.path_constraint
        );
        assert_eq!(plan_pending.content_path_prefixes(), Some(Vec::new()));
        assert!(!plan_pending.should_run_content);
        assert!(!plan_pending.should_run_name);

        // 一旦正文或文件名索引就绪，立即可零磁盘遍历 100% 精准定位第 5 层
        let ready_resolver = IndexBackedDirectoryResolver::from_sources(
            None,
            Some(vec![deep5.to_string_lossy().into_owned()]),
        );
        let plan_ready = build_unified_query_plan_with_resolver(
            &QueryPlanInput {
                raw_query: "path:盲测深层 温桐归档码",
                filter: Filter::All,
                workspace: WorkspacePreset::All,
                smart_mode: true,
                content_enabled: true,
                quick_view: false,
                quick_content_only: false,
                match_scope: MatchScope::Document,
                name_roots: &roots,
                content_roots: &roots,
                enforce_authorized_roots: true,
            },
            &ready_resolver,
        );
        assert!(matches!(
            plan_ready.path_constraint,
            PathConstraint::Prefixes(_)
        ));
        assert!(plan_ready.should_run_content);
    }

    #[test]
    fn file_filters_size_dm_dc_are_preserved_validated_and_never_silently_dropped() {
        let resolver = IndexBackedDirectoryResolver::from_sources(
            Some(vec![r"D:\测试".into(), r"D:\测试\财务".into()]),
            None,
        );
        let roots = vec![r"D:\测试".to_owned()];

        // 1. 合法 size:>1GB + dm:2099-12-01 + 否定形式 -dc:2020-01-01 同步进入正文 file_filter 与文件名查询
        let plan_valid = build_unified_query_plan_with_resolver(
            &QueryPlanInput {
                raw_query: "path:财务 size:>1GB dm:2099-12-01 -dc:2020-01-01 云帆台账",
                filter: Filter::All,
                workspace: WorkspacePreset::All,
                smart_mode: true,
                content_enabled: true,
                quick_view: false,
                quick_content_only: false,
                match_scope: MatchScope::Document,
                name_roots: &roots,
                content_roots: &roots,
                enforce_authorized_roots: true,
            },
            &resolver,
        );
        assert!(plan_valid.file_filter_error.is_none());
        assert_eq!(
            plan_valid.file_filter.as_deref(),
            Some("size:>1GB dm:2099-12-01 !dc:2020-01-01")
        );
        assert_eq!(plan_valid.clean_content_query, "云帆台账");
        assert!(plan_valid.should_run_content);
        assert!(plan_valid.should_run_name);
        assert!(xs_query::Query::parse(&plan_valid.effective_name_query).is_ok());

        // 2. 别名 mtime: / date-modified: / ctime: / date-created: 与仅正文 c: 前缀同样生效
        let plan_aliases = build_unified_query_plan_with_resolver(
            &QueryPlanInput {
                raw_query: "c:mtime:2026-01-01..2026-12-31 !size:<1KB 专项资金",
                filter: Filter::All,
                workspace: WorkspacePreset::All,
                smart_mode: true,
                content_enabled: true,
                quick_view: false,
                quick_content_only: false,
                match_scope: MatchScope::Document,
                name_roots: &roots,
                content_roots: &roots,
                enforce_authorized_roots: true,
            },
            &resolver,
        );
        assert!(plan_aliases.content_only);
        assert_eq!(
            plan_aliases.file_filter.as_deref(),
            Some("dm:2026-01-01..2026-12-31 !size:<1KB")
        );
        assert_eq!(plan_aliases.clean_content_query, "专项资金");
        assert!(plan_aliases.should_run_content);

        // 3. 非法语法 size:abc 与 dm:9999-99-99 必须显式阻断，绝不静默丢弃后返回宽泛结果
        for bad in [
            "size:abc 云帆台账",
            "dm:9999-99-99 云帆台账",
            "dc:not-a-date 通知",
        ] {
            let plan_bad = build_unified_query_plan_with_resolver(
                &QueryPlanInput {
                    raw_query: bad,
                    filter: Filter::All,
                    workspace: WorkspacePreset::All,
                    smart_mode: true,
                    content_enabled: true,
                    quick_view: false,
                    quick_content_only: false,
                    match_scope: MatchScope::Document,
                    name_roots: &roots,
                    content_roots: &roots,
                    enforce_authorized_roots: true,
                },
                &resolver,
            );
            assert!(
                plan_bad.file_filter_error.is_some(),
                "非法筛选条件必须报错阻断：{bad}"
            );
            assert!(
                !plan_bad.should_run_content,
                "非法筛选条件不得放行正文：{bad}"
            );
            assert!(
                !plan_bad.should_run_name,
                "非法筛选条件不得放行文件名：{bad}"
            );
            assert!(plan_bad.scope_block_reason().is_some());
        }
    }

    #[test]
    fn bracketed_and_negated_qualifiers_never_leak_into_content_query_or_relax_semantics() {
        let resolver = IndexBackedDirectoryResolver::from_sources(
            Some(vec![
                r"D:\测试".into(),
                r"D:\测试\财务".into(),
                r"D:\测试\财务2".into(),
                r"D:\测试\公文".into(),
            ]),
            None,
        );
        let roots = vec![r"D:\测试".to_owned()];
        let build = |q: &str| {
            build_unified_query_plan_with_resolver(
                &QueryPlanInput {
                    raw_query: q,
                    filter: Filter::All,
                    workspace: WorkspacePreset::All,
                    smart_mode: true,
                    content_enabled: true,
                    quick_view: false,
                    quick_content_only: false,
                    match_scope: MatchScope::Document,
                    name_roots: &roots,
                    content_roots: &roots,
                    enforce_authorized_roots: true,
                },
                &resolver,
            )
        };

        // 1. 否定扩展名 `!ext:tmp` / `-ext:bak` / `NOT ext:log` 不得泄漏进正文，并经 file_filter 严格生效
        let p_neg_ext = build("!ext:tmp -ext:bak NOT ext:log 预算通知");
        assert_eq!(p_neg_ext.clean_content_query, "预算通知");
        assert_eq!(
            p_neg_ext.file_filter.as_deref(),
            Some("!ext:tmp !ext:bak !ext:log")
        );
        assert!(p_neg_ext.should_run_content && p_neg_ext.should_run_name);
        assert!(xs_query::Query::parse(&p_neg_ext.effective_name_query).is_ok());

        // 2. 括号扩展名分组 `(ext:pdf | ext:docx)` 与 `ext:doc;docx` 零泄漏且合并为合法扩展名过滤
        let p_group_ext = build("(ext:pdf | ext:docx) 补贴细则");
        assert_eq!(p_group_ext.clean_content_query, "补贴细则");
        assert_eq!(
            p_group_ext.ext_filter,
            Some(vec!["docx".to_owned(), "pdf".to_owned()])
        );
        assert!(p_group_ext.file_filter.is_none());
        assert!(p_group_ext.should_run_content && p_group_ext.should_run_name);
        assert!(xs_query::Query::parse(&p_group_ext.effective_name_query).is_ok());

        let p_semi_ext = build("ext:doc;docx 细则");
        assert_eq!(p_semi_ext.clean_content_query, "细则");
        assert_eq!(
            p_semi_ext.ext_filter,
            Some(vec!["doc".to_owned(), "docx".to_owned()])
        );
        assert!(xs_query::Query::parse(&p_semi_ext.effective_name_query).is_ok());

        // 3. 否定括号扩展名分组 `!(ext:tmp | ext:bak)` 不泄漏且保留引号与布尔正文词
        let p_neg_group = build(r#"!(ext:tmp | ext:bak) "专项资金" OR 预算"#);
        assert_eq!(p_neg_group.clean_content_query, r#""专项资金" OR 预算"#);
        assert_eq!(
            p_neg_group.file_filter.as_deref(),
            Some("!(ext:tmp | ext:bak)")
        );
        assert!(xs_query::Query::parse(&p_neg_group.effective_name_query).is_ok());

        // 4. 年份、括号目录并集与包名限定词组合：零泄漏且全部严格下推
        let p_combo = build("year:2026 (path:财务 | path:公文) archive:报送包 !path:财务2 通知");
        assert_eq!(p_combo.clean_content_query, "通知");
        assert_eq!(
            p_combo.content_path_prefixes(),
            Some(vec![r"D:\测试\公文".to_owned(), r"D:\测试\财务".to_owned()])
        );
        assert_eq!(
            p_combo.file_filter.as_deref(),
            Some(r"dm:2026 archive:报送包 !ancestor:D:\测试\财务2")
        );
        assert!(p_combo.should_run_content && p_combo.should_run_name);
        assert!(xs_query::Query::parse(&p_combo.effective_name_query).is_ok());

        // 5. 引号内类限定文本 `"ext:pdf"` 不得被误拆解或放宽
        let p_quoted = build(r#""ext:pdf" 通知"#);
        assert_eq!(p_quoted.clean_content_query, r#""ext:pdf" 通知"#);
        assert!(p_quoted.ext_filter.is_none());
        assert!(p_quoted.file_filter.is_none());

        // 6. 仅含扩展名分组而无正文关键词时，正文轨不空跑
        let p_only_ext = build("(ext:pdf | ext:docx)");
        assert!(p_only_ext.clean_content_query.is_empty());
        assert!(!p_only_ext.should_run_content);
        assert!(p_only_ext.should_run_name);

        // 7. `package:` 别名映射为 `archive:`，零泄漏且双通道严格生效
        let p_pkg = build("package:综合材料 纪要");
        assert_eq!(p_pkg.clean_content_query, "纪要");
        assert_eq!(p_pkg.file_filter.as_deref(), Some("archive:综合材料"));
        assert!(xs_query::Query::parse(&p_pkg.effective_name_query).is_ok());
    }
}
