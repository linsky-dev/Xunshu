use crate::local::{atomic_write, normalize_path, read_local_file};
use crate::{FileIdentity, PlatformError, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs::File;
use std::io::Read;
use std::path::Path;

pub const SETTINGS_VERSION: u32 = 1;
const MAX_SETTINGS_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SetupState {
    #[default]
    NotStarted,
    Deferred,
    Completed,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SpeedMode {
    #[default]
    Standard,
    FastService,
    OnDemandElevated,
}

/// 正文检索范围管理模式（三态显式持久化）。
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ContentScopeMode {
    /// 跟随文件名范围（自动同步路径、扩展名白名单与智能排除策略）。
    FollowName,
    /// 独立管理正文范围（不自动并入文件名根）。
    Independent,
    /// 关闭正文检索。
    #[default]
    Disabled,
}
impl fmt::Display for SpeedMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Standard => "standard",
            Self::FastService => "fast_service",
            Self::OnDemandElevated => "on_demand_elevated",
        })
    }
}
fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Scope {
    pub path: String,
    /// null = all file types; [] = directories only; otherwise a strict whitelist.
    #[serde(default)]
    pub extensions: Option<Vec<String>>,
    #[serde(default = "default_true")]
    pub smart_excludes: bool,
}
impl Scope {
    pub fn new(path: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            extensions: None,
            smart_excludes: true,
        }
    }
    pub(crate) fn normalized(&self) -> Result<Self> {
        let path = normalize_path(Path::new(&self.path))?;
        let extensions = match &self.extensions {
            None => None,
            Some(v) => {
                if v.len() > 256 {
                    return Err(PlatformError::InvalidSettings(
                        "At most 256 extensions are allowed per scope".into(),
                    ));
                }
                let mut normalized = BTreeSet::new();
                for ext in v {
                    let value = ext.strip_prefix('.').unwrap_or(ext).to_ascii_lowercase();
                    if value.is_empty()
                        || value.len() > 32
                        || !value.as_bytes()[0].is_ascii_alphanumeric()
                        || !value
                            .bytes()
                            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'+' | b'-'))
                    {
                        return Err(PlatformError::InvalidSettings(format!(
                            "Invalid extension {ext:?}; use an extension such as txt, without wildcards or separators"
                        )));
                    }
                    normalized.insert(value);
                }
                Some(normalized.into_iter().collect())
            }
        };
        Ok(Self {
            path: path
                .to_str()
                .ok_or_else(|| PlatformError::InvalidPath("Path is not UTF-8".into()))?
                .to_owned(),
            extensions,
            smart_excludes: self.smart_excludes,
        })
    }
    pub(crate) fn accepts(&self, path: &Path, is_dir: bool) -> bool {
        if is_dir {
            return true;
        }
        match &self.extensions {
            None => true,
            Some(exts) => path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|ext| exts.iter().any(|s| s.eq_ignore_ascii_case(ext))),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(from = "SettingsInput")]
pub struct Settings {
    pub version: u32,
    #[serde(default)]
    pub setup_state: SetupState,
    #[serde(default)]
    pub reminder_count: u8,
    #[serde(default)]
    pub mode: SpeedMode,
    #[serde(default)]
    pub roots: Vec<Scope>,
    #[serde(default)]
    pub content_roots: Vec<Scope>,
    #[serde(default)]
    pub content_enabled: bool,
    /// 正文范围三态持久化字段；旧版 `settings.json` 缺少该字段时按 `content_enabled` 保守推导。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_mode: Option<ContentScopeMode>,
    #[serde(default)]
    pub ocr_enabled: bool,
    #[serde(default)]
    pub semantic_enabled: bool,
    /// 已确认的收录根目录身份基线（键为规范化后的本地根路径，值为目录/卷 `FileIdentity`）。
    /// 旧版 `settings.json` 缺少该字段时默认为空映射，不影响既有配置加载或 `scope_token`。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub root_identities: BTreeMap<String, FileIdentity>,
}
/// 只在读入时兼容早期 v1 的布尔开关。直接解析原始字节，保留重复键和未知键检查。
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SettingsInput {
    version: u32,
    #[serde(default)]
    setup_state: SetupState,
    #[serde(default)]
    reminder_count: u8,
    #[serde(default)]
    mode: SpeedMode,
    #[serde(default)]
    roots: Vec<Scope>,
    #[serde(default)]
    content_roots: Vec<Scope>,
    #[serde(default)]
    content_enabled: bool,
    content_mode: Option<ContentScopeMode>,
    #[serde(default, deserialize_with = "legacy_follow_flag")]
    content_follows_roots: Option<bool>,
    #[serde(default)]
    ocr_enabled: bool,
    #[serde(default)]
    semantic_enabled: bool,
    #[serde(default)]
    root_identities: BTreeMap<String, FileIdentity>,
}

fn legacy_follow_flag<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<bool>, D::Error> {
    // 缺失走默认值，显式 null、数字和字符串均不是有效开关。
    bool::deserialize(deserializer).map(Some)
}

impl From<SettingsInput> for Settings {
    fn from(input: SettingsInput) -> Self {
        // 新字段优先。加载时不联动重写正文根或磁盘文件，以免扩大范围或使原索引失效。
        let content_mode = input.content_mode.or_else(|| {
            input.content_follows_roots.map(|follow| {
                if !input.content_enabled {
                    ContentScopeMode::Disabled
                } else if follow {
                    ContentScopeMode::FollowName
                } else {
                    ContentScopeMode::Independent
                }
            })
        });
        Self {
            version: input.version,
            setup_state: input.setup_state,
            reminder_count: input.reminder_count,
            mode: input.mode,
            roots: input.roots,
            content_roots: input.content_roots,
            content_enabled: input.content_enabled,
            content_mode,
            ocr_enabled: input.ocr_enabled,
            semantic_enabled: input.semantic_enabled,
            root_identities: input.root_identities,
        }
    }
}
impl Default for Settings {
    fn default() -> Self {
        Self {
            version: SETTINGS_VERSION,
            setup_state: SetupState::NotStarted,
            reminder_count: 0,
            mode: SpeedMode::Standard,
            roots: Vec::new(),
            content_roots: Vec::new(),
            content_enabled: false,
            content_mode: None,
            ocr_enabled: false,
            semantic_enabled: false,
            root_identities: BTreeMap::new(),
        }
    }
}
impl Settings {
    pub fn load(path: impl AsRef<Path>) -> Result<Self> {
        let bytes = read_local_file(path.as_ref(), MAX_SETTINGS_BYTES)?;
        Self::decode(&bytes)
    }

    /// 读取已经过本地边界验证的文件句柄，保证解析与版本检查针对同一对象。
    pub fn load_open_file(file: &mut File) -> Result<Self> {
        let mut bytes = Vec::new();
        file.take(MAX_SETTINGS_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|source| crate::local::io_error(Path::new("<设置文件句柄>"), source))?;
        if bytes.len() > MAX_SETTINGS_BYTES {
            return Err(PlatformError::InvalidSettings(
                "设置文件超出大小限制".into(),
            ));
        }
        Self::decode(&bytes)
    }

    fn decode(bytes: &[u8]) -> Result<Self> {
        // The preliminary value only selects the schema. Typed reparse below
        // still rejects duplicate fields, wrong types and unknown keys.
        let value: serde_json::Value = serde_json::from_slice(bytes)?;
        validate_structure(&value, 0)?;
        let result = if value.get("setup_wizard_completed").is_some() {
            let old: LegacySettings = serde_json::from_slice(bytes)?;
            Self {
                setup_state: if old.setup_wizard_completed {
                    SetupState::Completed
                } else {
                    SetupState::NotStarted
                },
                ..Self::default()
            }
        } else {
            serde_json::from_slice::<Self>(bytes)?
        };
        result.normalized()
    }
    pub fn save(&self, path: impl AsRef<Path>) -> Result<crate::LocalWriteOutcome> {
        let value = self.normalized()?;
        let mut bytes = serde_json::to_vec_pretty(&value)?;
        bytes.push(b'\n');
        let path = normalize_path(path.as_ref())?;
        crate::create_local_dir_all(
            path.parent()
                .ok_or_else(|| PlatformError::InvalidPath("File parent required".into()))?,
        )?;
        atomic_write(&path, &bytes, true)
    }
    /// Migrates JSON to a new destination. Existing destination and source alias
    /// are refused. Roots remain empty because legacy root policy lives in SQLite;
    /// importing that policy requires a separate, explicitly validated operation.
    pub fn migrate_legacy(
        old_path: impl AsRef<Path>,
        new_path: impl AsRef<Path>,
    ) -> Result<(Self, crate::LocalWriteOutcome)> {
        let old = normalize_path(old_path.as_ref())?;
        let new = normalize_path(new_path.as_ref())?;
        if same_path(&old, &new) {
            return Err(PlatformError::InvalidSettings(
                "Migration destination must differ from the original settings file".into(),
            ));
        }
        let migrated = Self::load(&old)?;
        let mut bytes = serde_json::to_vec_pretty(&migrated)?;
        bytes.push(b'\n');
        crate::create_local_dir_all(
            new.parent()
                .ok_or_else(|| PlatformError::InvalidPath("File parent required".into()))?,
        )?;
        let outcome = atomic_write(&new, &bytes, false)?;
        Ok((migrated, outcome))
    }
    pub fn validate(&self) -> Result<()> {
        self.normalized().map(|_| ())
    }
    pub(crate) fn normalized(&self) -> Result<Self> {
        if self.version != SETTINGS_VERSION {
            return Err(PlatformError::InvalidSettings(format!(
                "Unsupported settings version {}",
                self.version
            )));
        }
        if self.reminder_count > 3 {
            return Err(PlatformError::InvalidSettings(
                "Reminder count must be between 0 and 3".into(),
            ));
        }
        if let Some(mode) = self.content_mode {
            let expected_enabled = mode != ContentScopeMode::Disabled;
            if expected_enabled != self.content_enabled {
                return Err(PlatformError::InvalidSettings(format!(
                    "content_mode ({mode:?}) 与 content_enabled ({}) 不一致",
                    self.content_enabled
                )));
            }
        }
        Ok(Self {
            roots: normalize_scopes(&self.roots)?,
            content_roots: normalize_scopes(&self.content_roots)?,
            root_identities: normalize_root_identities(&self.root_identities)?,
            ..self.clone()
        })
    }

    /// 查询指定收录根已持久化的目录/卷身份基线（按规范化路径与平台等价语义匹配）。
    pub fn root_identity(&self, path: &Path) -> Option<FileIdentity> {
        let target = normalize_path(path).ok()?;
        if let Some(key) = target.to_str() {
            if let Some(identity) = self.root_identities.get(key) {
                return Some(*identity);
            }
        }
        self.root_identities.iter().find_map(|(raw_key, identity)| {
            normalize_path(Path::new(raw_key))
                .ok()
                .filter(|existing| same_path(existing, &target))
                .map(|_| *identity)
        })
    }

    /// 记录或更新指定收录根的已确认身份基线，自动使用规范化路径键并去重平台等价键。
    pub fn set_root_identity(&mut self, path: &Path, identity: FileIdentity) -> Result<()> {
        let normalized = normalize_path(path)?;
        let key = normalized
            .to_str()
            .ok_or_else(|| PlatformError::InvalidPath("Path is not UTF-8".into()))?
            .to_owned();
        let stale_keys: Vec<String> = self
            .root_identities
            .keys()
            .filter(|existing| {
                normalize_path(Path::new(existing.as_str()))
                    .ok()
                    .is_some_and(|candidate| same_path(&candidate, &normalized))
            })
            .cloned()
            .collect();
        for stale in stale_keys {
            self.root_identities.remove(&stale);
        }
        self.root_identities.insert(key, identity);
        Ok(())
    }

    /// 清除指定收录根已记录的身份基线；若实际移除了条目则返回 `true`。
    pub fn clear_root_identity(&mut self, path: &Path) -> bool {
        let mut removed = false;
        if let Ok(normalized) = normalize_path(path) {
            let matching_keys: Vec<String> = self
                .root_identities
                .keys()
                .filter(|existing| {
                    normalize_path(Path::new(existing.as_str()))
                        .ok()
                        .is_some_and(|candidate| same_path(&candidate, &normalized))
                })
                .cloned()
                .collect();
            for key in matching_keys {
                removed |= self.root_identities.remove(&key).is_some();
            }
        } else if let Some(raw) = path.to_str() {
            removed |= self.root_identities.remove(raw).is_some();
        }
        removed
    }

    /// 返回当前生效的正文范围三态模式。
    ///
    /// - 若 `content_mode` 显式存在且与 `content_enabled` 一致，直接返回显式值；
    /// - 若旧版 `settings.json` 缺少 `content_mode`：`content_enabled == false` 返回 `Disabled`，
    ///   `content_enabled == true` 保守返回 `Independent`（严格保留老用户既有独立权限，不私自扩大范围）；
    /// - 若内存态尚未校验且两字段冲突，按 `content_enabled` 保守收窄权限，绝不越权读取正文。
    pub fn effective_content_mode(&self) -> ContentScopeMode {
        match self.content_mode {
            Some(mode) if (mode != ContentScopeMode::Disabled) == self.content_enabled => mode,
            _ if self.content_enabled => ContentScopeMode::Independent,
            _ => ContentScopeMode::Disabled,
        }
    }

    /// 显式切换正文范围模式并保持 `content_enabled` 与 `content_mode` 一致。
    /// 切换到 `FollowName` 时立即同步当前文件名范围到 `content_roots`。
    pub fn set_content_mode(&mut self, mode: ContentScopeMode) {
        self.content_mode = Some(mode);
        self.content_enabled = mode != ContentScopeMode::Disabled;
        if mode == ContentScopeMode::FollowName {
            self.sync_content_from_roots();
        }
    }

    /// 当且仅当生效模式为 `ContentScopeMode::FollowName` 时，将 `roots` 的路径、扩展名白名单
    /// 与智能排除策略完整镜像到 `content_roots`。
    ///
    /// 在 `Independent` 或 `Disabled` 模式下不会改动 `content_roots`，避免意外合并或覆盖独立策略。
    pub fn sync_content_from_roots(&mut self) {
        if self.effective_content_mode() == ContentScopeMode::FollowName {
            self.content_roots = self.roots.clone();
        }
    }
    /// A stable, collision-free serialized authorization token for filename
    /// indexing. Content scope and enhancement preferences deliberately do not
    /// change it. A token mismatch means the previous name snapshot is stale.
    pub fn scope_token(&self) -> Result<String> {
        let normal = self.normalized()?;
        #[derive(Serialize)]
        struct Token<'a> {
            version: u32,
            mode: SpeedMode,
            roots: &'a [Scope],
        }
        Ok(serde_json::to_string(&Token {
            version: normal.version,
            mode: normal.mode,
            roots: &normal.roots,
        })?)
    }
    /// 正文的范围与功能授权代次，独立于文件名索引。
    pub fn content_scope_token(&self) -> Result<String> {
        let normal = self.normalized()?;
        Ok(serde_json::to_string(&(
            normal.version,
            normal.content_enabled,
            normal.ocr_enabled,
            normal.semantic_enabled,
            normal.content_roots,
        ))?)
    }
    pub fn should_remind(&self) -> bool {
        self.setup_state != SetupState::Completed && self.reminder_count < 3
    }
    pub fn record_reminder(&mut self) -> bool {
        if !self.should_remind() {
            false
        } else {
            self.reminder_count += 1;
            true
        }
    }
    pub fn defer_setup(&mut self) {
        self.setup_state = SetupState::Deferred;
    }
    pub fn complete_setup(&mut self) {
        self.setup_state = SetupState::Completed;
    }
    pub fn reopen_setup(&mut self) {
        self.setup_state = SetupState::NotStarted;
    }
    pub fn allows_name(&self, path: &Path, is_dir: bool) -> Result<bool> {
        self.name_filter()?(path, is_dir)
    }
    /// 批量复核已扫描路径时，范围只规范化一次。每个候选仍检查路径、格式及智能排除。
    pub fn name_filter(&self) -> Result<impl Fn(&Path, bool) -> Result<bool>> {
        let s = self.normalized()?;
        Ok(move |path: &Path, is_dir: bool| {
            let p = normalize_path(path)?;
            Ok(scope_for(&s.roots, &p)
                .is_some_and(|root| root.accepts(&p, is_dir) && !is_smart_excluded(root, &p)))
        })
    }
    pub fn allows_filename(&self, path: &Path, is_dir: bool) -> Result<bool> {
        self.allows_name(path, is_dir)
    }
    pub fn allows_content(&self, path: &Path, is_dir: bool) -> Result<bool> {
        self.content_filter()?(path, is_dir)
    }
    /// 目录变动一次可涉及上千个文件。只在批次开始规范化配置，每个路径仍按最深范围单独授权。
    pub fn content_filter(&self) -> Result<impl Fn(&Path, bool) -> Result<bool>> {
        let s = self.normalized()?;
        Ok(move |path: &Path, is_dir: bool| {
            let p = normalize_path(path)?;
            Ok(s.content_enabled
                && scope_for(&s.content_roots, &p)
                    .is_some_and(|root| root.accepts(&p, is_dir) && !is_smart_excluded(root, &p)))
        })
    }
}
fn normalize_scopes(scopes: &[Scope]) -> Result<Vec<Scope>> {
    if scopes.len() > 256 {
        return Err(PlatformError::InvalidSettings(
            "At most 256 roots are allowed".into(),
        ));
    }
    let mut out = Vec::new();
    for scope in scopes {
        let scope = scope.normalized()?;
        if out
            .iter()
            .any(|s: &Scope| same_path(Path::new(&s.path), Path::new(&scope.path)))
        {
            return Err(PlatformError::InvalidSettings(format!(
                "Duplicate root: {}",
                scope.path
            )));
        }
        out.push(scope);
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(out)
}
fn normalize_root_identities(
    identities: &BTreeMap<String, FileIdentity>,
) -> Result<BTreeMap<String, FileIdentity>> {
    if identities.len() > 512 {
        return Err(PlatformError::InvalidSettings(
            "At most 512 root identities are allowed".into(),
        ));
    }
    let mut out = BTreeMap::new();
    for (raw_path, identity) in identities {
        let normalized = normalize_path(Path::new(raw_path))?;
        let key = normalized
            .to_str()
            .ok_or_else(|| PlatformError::InvalidPath("Path is not UTF-8".into()))?
            .to_owned();
        if out
            .keys()
            .any(|existing: &String| same_path(Path::new(existing), Path::new(&key)))
        {
            return Err(PlatformError::InvalidSettings(format!(
                "Duplicate root identity: {key}"
            )));
        }
        out.insert(key, *identity);
    }
    Ok(out)
}
fn validate_structure(value: &serde_json::Value, depth: usize) -> Result<()> {
    if depth > 64 {
        return Err(PlatformError::InvalidSettings(
            "Settings nesting exceeds 64 levels".into(),
        ));
    }
    match value {
        serde_json::Value::Array(v) => {
            if v.len() > 20000 {
                return Err(PlatformError::InvalidSettings(
                    "Settings collection is too large".into(),
                ));
            }
            for v in v {
                validate_structure(v, depth + 1)?;
            }
        }
        serde_json::Value::Object(v) => {
            if v.len() > 20000 {
                return Err(PlatformError::InvalidSettings(
                    "Settings object is too large".into(),
                ));
            }
            for v in v.values() {
                validate_structure(v, depth + 1)?;
            }
        }
        _ => {}
    }
    Ok(())
}
#[cfg(windows)]
fn windows_component_eq(a: &std::ffi::OsStr, b: &std::ffi::OsStr) -> bool {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Globalization::{CompareStringOrdinal, CSTR_EQUAL};
    if a == b {
        return true;
    }
    if let (Some(a), Some(b)) = (a.to_str(), b.to_str()) {
        if a.is_ascii() && b.is_ascii() {
            return a.eq_ignore_ascii_case(b);
        }
    }
    // Native ordinal comparison includes Windows Unicode case mappings; using
    // ASCII-only folding would let a differently cased data directory evade
    // hard exclusions. Invalid UTF-16 is never converted lossily here.
    let a: Vec<_> = a.encode_wide().collect();
    let b: Vec<_> = b.encode_wide().collect();
    let (Ok(a_len), Ok(b_len)) = (i32::try_from(a.len()), i32::try_from(b.len())) else {
        return false;
    };
    unsafe { CompareStringOrdinal(a.as_ptr(), a_len, b.as_ptr(), b_len, 1) == CSTR_EQUAL }
}
pub(crate) fn same_path(a: &Path, b: &Path) -> bool {
    #[cfg(windows)]
    {
        let mut a = a.components();
        let prefix_matches = b.components().all(|part| {
            a.next()
                .is_some_and(|x| windows_component_eq(x.as_os_str(), part.as_os_str()))
        });
        prefix_matches && a.next().is_none()
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}
pub(crate) fn is_within(path: &Path, root: &Path) -> bool {
    #[cfg(windows)]
    {
        let mut parts = path.components();
        root.components().all(|root_part| {
            parts
                .next()
                .is_some_and(|part| windows_component_eq(part.as_os_str(), root_part.as_os_str()))
        })
    }
    #[cfg(not(windows))]
    {
        path.starts_with(root)
    }
}
pub(crate) fn scope_for<'a>(scopes: &'a [Scope], path: &Path) -> Option<&'a Scope> {
    scopes
        .iter()
        .filter(|s| is_within(path, Path::new(&s.path)))
        .max_by_key(|s| Path::new(&s.path).components().count())
}
pub(crate) fn is_smart_excluded(scope: &Scope, path: &Path) -> bool {
    if !scope.smart_excludes {
        return false;
    }
    // Applied below the explicitly selected root only. A separately selected
    // deeper root has its own policy and is visited separately.
    let skip = Path::new(&scope.path).components().count();
    path.components()
        .skip(skip)
        .any(|part| smart_excluded_name(part.as_os_str()))
}

pub(crate) fn smart_excluded_name(name: &std::ffi::OsStr) -> bool {
    name.to_str().is_some_and(|name| {
        [
            ".git",
            ".svn",
            ".hg",
            "node_modules",
            "__pycache__",
            ".pytest_cache",
            ".mypy_cache",
            ".cache",
            "$recycle.bin",
            "system volume information",
        ]
        .iter()
        .any(|excluded| name.eq_ignore_ascii_case(excluded))
    })
}

// Every legacy top-level key is explicit. Ignored preferences remain preserved in
// the original file, and cannot silently widen the new indexing authorization.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(dead_code)]
struct LegacySettings {
    setup_wizard_completed: bool,
    #[serde(default)]
    history: Option<serde_json::Value>,
    #[serde(default)]
    bookmarks: Option<serde_json::Value>,
    #[serde(default)]
    geometry: Option<serde_json::Value>,
    #[serde(default)]
    preview: Option<serde_json::Value>,
    #[serde(default)]
    rescan_interval: Option<serde_json::Value>,
    #[serde(default)]
    search_options: Option<serde_json::Value>,
    #[serde(default)]
    last_query: Option<serde_json::Value>,
    #[serde(default)]
    tray_enabled: Option<serde_json::Value>,
    #[serde(default)]
    hide_to_tray: Option<serde_json::Value>,
    #[serde(default)]
    source_filter: Option<serde_json::Value>,
    #[serde(default)]
    result_columns: Option<serde_json::Value>,
    #[serde(default)]
    quick_pinned: Option<serde_json::Value>,
    #[serde(default)]
    quick_recent: Option<serde_json::Value>,
    #[serde(default)]
    quick_remember: Option<serde_json::Value>,
    #[serde(default)]
    global_double_ctrl: Option<serde_json::Value>,
    #[serde(default)]
    auto_index: Option<serde_json::Value>,
    #[serde(default)]
    enhancement_bundle: Option<serde_json::Value>,
    #[serde(default)]
    start_in_tray: Option<serde_json::Value>,
    #[serde(default)]
    window_mode_version: Option<serde_json::Value>,
    #[serde(default)]
    autostart: Option<serde_json::Value>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic_root(name: &str) -> String {
        let path = std::env::temp_dir().join(name);
        path.to_str().unwrap().to_owned()
    }

    #[test]
    fn legacy_follow_flag_preserves_scope_and_only_writes_current_schema() {
        for (enabled, follow, explicit, expected) in [
            (true, true, None, ContentScopeMode::FollowName),
            (true, false, None, ContentScopeMode::Independent),
            (false, true, None, ContentScopeMode::Disabled),
            (false, false, None, ContentScopeMode::Disabled),
            (
                true,
                true,
                Some("independent"),
                ContentScopeMode::Independent,
            ),
            (
                true,
                false,
                Some("follow_name"),
                ContentScopeMode::FollowName,
            ),
        ] {
            let mut raw = serde_json::json!({
                "version": 1, "content_enabled": enabled, "content_follows_roots": follow,
                "roots": [{"path": synthetic_root("xs-legacy-name")}],
                "content_roots": [{"path": synthetic_root("xs-legacy-body"), "extensions":["pdf"]}],
                "ocr_enabled": true, "semantic_enabled": true
            });
            if let Some(mode) = explicit {
                raw["content_mode"] = mode.into();
            }
            let read = Settings::decode(&serde_json::to_vec(&raw).unwrap()).unwrap();
            assert_eq!(read.content_mode, Some(expected));
            raw.as_object_mut().unwrap().remove("content_follows_roots");
            raw["content_mode"] = serde_json::to_value(expected).unwrap();
            let current = Settings::decode(&serde_json::to_vec(&raw).unwrap()).unwrap();
            assert_eq!(read, current);
            let out = serde_json::to_vec(&read).unwrap();
            assert!(!String::from_utf8_lossy(&out).contains("content_follows_roots"));
            assert_eq!(Settings::decode(&out).unwrap(), current);
        }
    }

    #[test]
    fn legacy_follow_flag_keeps_strict_validation() {
        for raw in [
            r#"{"version":1,"content_follows_roots":true,"content_follows_roots":false}"#,
            r#"{"version":1,"content_follows_roots":false,"unknown":1}"#,
            r#"{"version":1,"content_follows_roots":null}"#,
            r#"{"version":1,"content_follows_roots":"true"}"#,
            r#"{"version":1,"content_follows_roots":1}"#,
            r#"{"version":2,"content_follows_roots":true}"#,
            r#"{"version":1,"content_follows_roots":true,"content_mode":"follow_name","content_enabled":false}"#,
        ] {
            assert!(Settings::decode(raw.as_bytes()).is_err(), "{raw}");
        }
    }

    #[test]
    fn content_scope_mode_roundtrips_and_preserves_legacy_independence() {
        let root_a = synthetic_root("xs-settings-a");
        let root_b = synthetic_root("xs-settings-b");

        // 1. 旧版 JSON 缺 content_mode 且 content_enabled=false -> Disabled。
        let legacy_off: Settings =
            Settings::decode(br#"{"version":1,"content_enabled":false}"#).unwrap();
        assert_eq!(legacy_off.content_mode, None);
        assert_eq!(
            legacy_off.effective_content_mode(),
            ContentScopeMode::Disabled
        );

        // 2. 旧版 JSON 缺 content_mode 且 content_enabled=true -> Independent（绝不自动切换 FollowName）。
        let legacy_on_json = serde_json::json!({
            "version": 1,
            "roots": [{"path": root_a, "extensions": null, "smart_excludes": true}],
            "content_roots": [{"path": root_b, "extensions": ["pdf"], "smart_excludes": false}],
            "content_enabled": true
        });
        let mut legacy_on = Settings::decode(legacy_on_json.to_string().as_bytes()).unwrap();
        assert_eq!(legacy_on.content_mode, None);
        assert_eq!(
            legacy_on.effective_content_mode(),
            ContentScopeMode::Independent
        );
        // 独立模式下调用 sync_content_from_roots 不得覆盖既有 content_roots。
        let before_content = legacy_on.content_roots.clone();
        legacy_on.sync_content_from_roots();
        assert_eq!(legacy_on.content_roots, before_content);

        // 3. 显式 FollowName 完整镜像路径、扩展名与 smart_excludes，并可往返序列化。
        let mut follow = Settings {
            roots: vec![
                Scope {
                    path: root_a.clone(),
                    extensions: Some(vec!["md".into(), "txt".into()]),
                    smart_excludes: false,
                },
                Scope {
                    path: root_b.clone(),
                    extensions: Some(vec![]), // 仅文件夹
                    smart_excludes: true,
                },
            ],
            ..Settings::default()
        };
        follow.set_content_mode(ContentScopeMode::FollowName);
        assert!(follow.content_enabled);
        assert_eq!(follow.content_mode, Some(ContentScopeMode::FollowName));
        assert_eq!(
            follow.effective_content_mode(),
            ContentScopeMode::FollowName
        );
        assert_eq!(follow.content_roots, follow.roots);

        let encoded = serde_json::to_vec(&follow).unwrap();
        let decoded = Settings::decode(&encoded).unwrap();
        assert_eq!(decoded.content_mode, Some(ContentScopeMode::FollowName));
        assert_eq!(
            decoded.effective_content_mode(),
            ContentScopeMode::FollowName
        );
        // 仅文件夹根同步到正文后，绝不越权允许读取其下的普通文件。
        assert!(!decoded
            .allows_content(&Path::new(&root_b).join("secret.txt"), false)
            .unwrap());
        // 有效白名单根同步后允许对应后缀。
        assert!(decoded
            .allows_content(&Path::new(&root_a).join("note.txt"), false)
            .unwrap());
        assert!(!decoded
            .allows_content(&Path::new(&root_a).join("skip.pdf"), false)
            .unwrap());

        // 4. 显式 Disabled 与 content_enabled=true 冲突时严格拒绝。
        let conflict = br#"{"version":1,"content_enabled":true,"content_mode":"disabled"}"#;
        assert!(Settings::decode(conflict).is_err());
        let conflict2 = br#"{"version":1,"content_enabled":false,"content_mode":"follow_name"}"#;
        assert!(Settings::decode(conflict2).is_err());
        let invalid_mode = br#"{"version":1,"content_enabled":true,"content_mode":"auto"}"#;
        assert!(Settings::decode(invalid_mode).is_err());
    }

    #[test]
    fn root_identities_roundtrip_without_affecting_legacy_settings_or_scope_tokens() {
        let root_a = synthetic_root("xs-identity-a");
        let root_b = synthetic_root("xs-identity-b");

        // 1. 旧版 settings.json 缺少 root_identities 时完全兼容
        let legacy_json = serde_json::json!({
            "version": 1,
            "roots": [{"path": root_a, "extensions": null, "smart_excludes": true}],
            "content_roots": [{"path": root_b, "extensions": ["txt"], "smart_excludes": true}],
            "content_enabled": true
        });
        let mut settings = Settings::decode(legacy_json.to_string().as_bytes()).unwrap();
        assert!(settings.root_identities.is_empty());
        assert_eq!(settings.root_identity(Path::new(&root_a)), None);

        let token_before = settings.scope_token().unwrap();
        let content_token_before = settings.content_scope_token().unwrap();

        // 2. 设置、查询与往返序列化 root_identities，且不影响既有 scope_token / content_scope_token
        let id_a = FileIdentity {
            volume: 0x1122_3344_5566_7788,
            object: [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16],
        };
        settings
            .set_root_identity(Path::new(&root_a), id_a)
            .unwrap();
        assert_eq!(settings.root_identity(Path::new(&root_a)), Some(id_a));
        assert_eq!(settings.scope_token().unwrap(), token_before);
        assert_eq!(
            settings.content_scope_token().unwrap(),
            content_token_before
        );

        let encoded = serde_json::to_vec(&settings).unwrap();
        let mut decoded = Settings::decode(&encoded).unwrap();
        assert_eq!(decoded.root_identity(Path::new(&root_a)), Some(id_a));

        // Windows 下大小写不同的同路径键必须匹配并去重覆盖
        #[cfg(windows)]
        {
            let upper = root_a.to_uppercase();
            assert_eq!(decoded.root_identity(Path::new(&upper)), Some(id_a));
            let id_a2 = FileIdentity {
                volume: 0x9999,
                object: [9u8; 16],
            };
            decoded.set_root_identity(Path::new(&upper), id_a2).unwrap();
            assert_eq!(decoded.root_identities.len(), 1);
            assert_eq!(decoded.root_identity(Path::new(&root_a)), Some(id_a2));
        }

        // 3. 清除后条目消失且不再输出空映射键
        assert!(decoded.clear_root_identity(Path::new(&root_a)));
        assert!(!decoded.clear_root_identity(Path::new(&root_a)));
        assert!(decoded.root_identities.is_empty());
        let encoded_empty = serde_json::to_string(&decoded).unwrap();
        assert!(!encoded_empty.contains("root_identities"));
    }
}
