//! 标准模式用不可变段和一个小型原子清单恢复。清单不具有授权能力。
use super::*;
use crate::catalog::{GenerationFile, MAX_DELETED, MAX_PARTS};
use fs2::FileExt;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, VecDeque};
use std::io::Read;
use xs_platform::FileIdentity;

const FILE: &str = "name-resume-v1.json";
const PREVIEW_HINT: &str = "name-preview-order-v1.bin";
const LIVE: &str = "name-live-v1.json";
const LIVE_LIMIT: u64 = 32 * 1024 * 1024;
const LIMIT: u64 = 1024 * 1024;
const SEGMENT: usize = 131_072;

// 提前发布只负责补入缺项，不删除、替换或确认覆盖。摘要碰撞最多推迟提前发布，
// 最终名称校准仍独立使用全部原始分段，绝不依据这张表过滤正式结果。
pub(super) struct Preview {
    known: Vec<u64>,
    added: HashSet<u64>,
    waiting: VecDeque<GenerationFile>,
    parts: Vec<GenerationFile>,
    last_ok: Option<u64>,
    checked: usize,
}

// 位置只决定本轮优先检查哪一段。损坏、过期或来自另一范围的提示都无法引入
// 断点清单之外的文件，也不能跳过任意一段。每轮从上次检查位置向更老的段轮转。
fn preview_order(parts: &[GenerationFile], last: Option<u64>) -> VecDeque<GenerationFile> {
    let mut queue: VecDeque<_> = parts.iter().rev().cloned().collect();
    if let Some(at) = last.and_then(|n| queue.iter().position(|p| p.generation < n)) {
        queue.rotate_left(at);
    }
    queue
}

fn reconcile_waiting(
    queue: &mut VecDeque<GenerationFile>,
    old: &[GenerationFile],
    new: &[GenerationFile],
) {
    // 合并后同代次也可能换文件。移除已经回收的引用，合并段和新段都要检查。
    queue.retain(|file| new.contains(file));
    queue.extend(new.iter().filter(|p| !old.contains(p)).cloned());
}

fn hint_key(path: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    dedup_path_key(path).hash(&mut h);
    h.finish()
}

impl Preview {
    pub(super) fn start(
        old: &Index,
        stage: &Stage,
        store: &Store,
        stop: &AtomicBool,
    ) -> Result<Self> {
        let mut known = Vec::with_capacity(old.len());
        let mut buf = String::new();
        old.visit_local_paths(
            stop,
            true,
            |_, _| true,
            |_, parent, name| {
                buf.clear();
                buf.push_str(parent);
                buf.push_str(name);
                known.push(hint_key(&buf));
                if known.len() % 16384 == 0 {
                    xs_platform::pace_background_scan(stop);
                }
            },
        )?;
        known.sort_unstable();
        let last = xs_platform::open_local_read(&store.directory().join(PREVIEW_HINT))
            .ok()
            .and_then(|file| {
                let mut bytes = Vec::new();
                file.take(9).read_to_end(&mut bytes).ok()?;
                Some(u64::from_le_bytes(bytes.try_into().ok()?))
            });
        let added = stage.live.keys().map(|p| hint_key(p)).collect();
        Ok(Self {
            known,
            added,
            waiting: preview_order(&stage.state.parts, last),
            parts: stage.state.parts.clone(),
            last_ok: None,
            checked: stage.count,
        })
    }

    pub(super) fn save_order(&self, store: &Store) {
        if let Some(n) = self.last_ok {
            let _ = xs_platform::atomic_write_local(
                &store.directory().join(PREVIEW_HINT),
                &n.to_le_bytes(),
                true,
            );
        }
    }

    pub(super) fn note(&mut self, path: &str) {
        self.added.insert(hint_key(path));
    }

    /// 每次扫描回调只补办一个已封存的段。先前已发布的名称不会重复进入新段。
    /// 若检测到存在待发布的实时监听变更，跳过 3ms 礼让休眠并暂存变更，供调用方立刻排空发布。
    #[allow(clippy::too_many_arguments)]
    pub(super) fn advance(
        &mut self,
        store: &Store,
        stage: &Stage,
        dir: &Path,
        settings: &Settings,
        base: u64,
        stop: &AtomicBool,
        pending_live: &mut Vec<PathBuf>,
        mut poll_live: impl FnMut() -> Vec<PathBuf>,
    ) -> Result<bool> {
        if stage.count > self.checked {
            reconcile_waiting(&mut self.waiting, &self.parts, &stage.state.parts);
            self.parts.clone_from(&stage.state.parts);
            self.checked = stage.count;
        }
        let Some(file) = self.waiting.pop_front() else {
            return Ok(false);
        };
        let part = store.shared_segment(&file)?;
        ensure!(
            part.scope_token() == stage.state.scope && !part.coverage_complete(),
            "暂存范围已失效"
        );
        let mut todo = Vec::new();
        let mut checked = 0_u32;
        let mut buf = String::new();
        part.visit_local_paths(
            stop,
            true,
            |_, _| true,
            |id, parent, name| {
                buf.clear();
                buf.push_str(parent);
                buf.push_str(name);
                checked += 1;
                if checked % 16384 == 0 {
                    xs_platform::pace_background_scan(stop);
                }
                let key = hint_key(&buf);
                if self.known.binary_search(&key).is_err() && self.added.insert(key) {
                    todo.push(id);
                }
            },
        )?;
        if self.added.len() >= SEGMENT {
            self.known.extend(self.added.drain());
            self.known.sort_unstable();
        }
        let accepts = settings.name_filter()?;
        let mut delta = IndexBuilder::new(stage.state.scope.clone());
        for (n, id) in todo.into_iter().enumerate() {
            if n % 512 == 0 {
                if stop.load(Ordering::Acquire) {
                    return Ok(false);
                }
                if n > 0 {
                    if pending_live.is_empty() {
                        pending_live.extend(poll_live());
                    }
                    // 检测到待发布实时变更时跳过 3ms 礼让休眠，尽快结束本段并发布实时改名/删改。
                    if pending_live.is_empty() {
                        std::thread::sleep(std::time::Duration::from_millis(3));
                    }
                }
            }
            let row = part.record(id)?;
            let path = Path::new(&row.path);
            if stage.was_touched(&row.path) {
                // 已知通知由当前代次或最终覆盖层处理，暂存记录不能覆盖它。
                continue;
            }
            if row.source == "local"
                && accepts(path, row.is_dir).unwrap_or(false)
                && !xs_platform::local_path_within(path, dir).unwrap_or(true)
            {
                delta.add_from_index(&part, id)?;
            }
        }
        drop(part);
        if stop.load(Ordering::Acquire) {
            return Ok(false);
        }
        if delta.is_empty() {
            self.last_ok = Some(file.generation);
            return Ok(false);
        }
        delta.set_coverage_complete(false);
        let delta = delta.finish(base.checked_add(1).context("名称代次耗尽")?)?;
        let current = load_settings(dir)?;
        ensure!(
            current.scope_token()? == stage.state.scope
                && identities(&current)?.as_ref() == Some(&stage.state.identities),
            "暂存名称发布前范围或卷身份发生变化"
        );
        if stop.load(Ordering::Acquire) {
            return Ok(false);
        }
        store.publish_delta(base, &[], &delta)?;
        self.last_ok = Some(file.generation);
        Ok(true)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct State {
    version: u32,
    scope: String,
    identities: Vec<FileIdentity>,
    parts: Vec<GenerationFile>,
    cursor: PathBuf,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LiveState {
    version: u32,
    scope: String,
    identities: Vec<FileIdentity>,
    paths: Vec<PathBuf>,
}

fn read_live(store: &Store, scope: &str, identities: &[FileIdentity]) -> Result<Vec<PathBuf>> {
    let file = store.directory().join(LIVE);
    if !file.exists() {
        return Ok(Vec::new());
    }
    let mut bytes = Vec::new();
    xs_platform::open_local_read(&file)?
        .take(LIVE_LIMIT + 1)
        .read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 <= LIVE_LIMIT, "实时变更清单过大");
    let state: LiveState = serde_json::from_slice(&bytes)?;
    Ok(
        if state.version == 1 && state.scope == scope && state.identities == identities {
            state.paths
        } else {
            Vec::new()
        },
    )
}

fn write_live(
    store: &Store,
    scope: &str,
    identities: &[FileIdentity],
    paths: Vec<PathBuf>,
    durable: bool,
) -> Result<()> {
    let bytes = serde_json::to_vec(&LiveState {
        version: 1,
        scope: scope.to_owned(),
        identities: identities.to_vec(),
        paths,
    })?;
    ensure!(bytes.len() as u64 <= LIVE_LIMIT, "校准期间实时变更清单超限");
    xs_platform::atomic_write_local(&store.directory().join(LIVE), &bytes, durable)?;
    Ok(())
}

/// 在扫描暂停期间发布的变更同样交给旧断点重放。
pub(super) fn retain_changes(
    store: &Store,
    settings: &Settings,
    scope: &str,
    paths: &[PathBuf],
) -> Result<()> {
    if paths.is_empty() || !store.directory().join(FILE).exists() {
        return Ok(());
    }
    let lock = xs_platform::open_or_create_local_lock(&store.directory().join("name-resume.lock"))?;
    FileExt::try_lock_exclusive(&lock).context("已有任务正在校准名称")?;
    let Some(roots) = identities(settings)? else {
        return Ok(());
    };
    let mut unique = BTreeMap::new();
    for path in read_live(store, scope, &roots)?
        .into_iter()
        .chain(paths.iter().cloned())
    {
        if let Some(text) = path.to_str() {
            unique.insert(dedup_path_key(text), path);
        }
    }
    write_live(store, scope, &roots, unique.into_values().collect(), true)
}

pub(super) struct Stage {
    _lock: std::fs::File,
    state: State,
    pub(super) cursor: Option<PathBuf>,
    pub(super) next: u64,
    pub(super) count: usize,
    pub(super) followup: bool,
    live: BTreeMap<String, PathBuf>,
    replay: VecDeque<PathBuf>,
    /// 本轮实时增量复用一代映射。文件修订变化时 Store 仍重新加载并校验。
    pub(super) reader_lease: Option<Index>,
}

pub(super) fn path_digest(key: &str) -> [u8; 16] {
    Sha256::digest(key.as_bytes())[..16]
        .try_into()
        .expect("固定长度摘要")
}

fn identities(settings: &Settings) -> Result<Option<Vec<FileIdentity>>> {
    let mut roots = Vec::new();
    for root in &settings.roots {
        let path = Path::new(&root.path);
        let Ok(actual) = FileRevision::at_path(path) else {
            return Ok(None);
        };
        ensure!(
            settings
                .root_identity(path)
                .is_none_or(|id| id == actual.identity),
            "名称续扫根身份已变更"
        );
        roots.push(actual.identity);
    }
    Ok(Some(roots))
}

impl Stage {
    pub(super) fn open(
        store: &Store,
        settings: &Settings,
        scope: &str,
        base: u64,
        cancel: &AtomicBool,
        mut hints: Option<&mut BTreeSet<PathBuf>>,
    ) -> Result<Option<Self>> {
        let lock =
            xs_platform::open_or_create_local_lock(&store.directory().join("name-resume.lock"))?;
        FileExt::try_lock_exclusive(&lock).context("已有任务正在校准名称")?;
        let Some(roots) = identities(settings)? else {
            return Ok(None);
        };
        let file = store.directory().join(FILE);
        let mut stage = Self {
            _lock: lock,
            state: State {
                version: 1,
                scope: scope.into(),
                identities: roots,
                parts: Vec::new(),
                cursor: PathBuf::new(),
            },
            cursor: None,
            next: base.checked_add(1).context("名称代次耗尽")?,
            count: 0,
            followup: false,
            live: BTreeMap::new(),
            replay: VecDeque::new(),
            reader_lease: None,
        };
        // 此清单与名称游标独立持久化，避免已被发布的实时修改被旧扫描段复活。
        for path in read_live(store, scope, &stage.state.identities)? {
            if let Some(text) = path.to_str() {
                stage.live.insert(dedup_path_key(text), path.clone());
                stage.replay.push_back(path);
            }
        }
        if !file.exists() {
            return Ok(Some(stage));
        }
        let mut bytes = Vec::new();
        xs_platform::open_local_read(&file)?
            .take(LIMIT + 1)
            .read_to_end(&mut bytes)?;
        let saved = if bytes.len() as u64 <= LIMIT {
            serde_json::from_slice::<State>(&bytes).ok()
        } else {
            None
        };
        if let Some(saved) = saved {
            let mut validate = || -> Result<usize> {
                ensure!(
                    saved.version == 1
                        && saved.scope == scope
                        && saved.identities == stage.state.identities,
                    "续扫范围或卷身份已改变"
                );
                ensure!(
                    !saved.parts.is_empty()
                        && saved.parts.len() < MAX_PARTS
                        && saved
                            .parts
                            .windows(2)
                            .all(|p| p[0].generation < p[1].generation),
                    "续扫段清单异常"
                );
                let mut count = 0;
                for part in &saved.parts {
                    ensure!(!cancel.load(Ordering::Acquire), "已停止预读断点");
                    let idx = store.shared_segment(part)?;
                    ensure!(
                        idx.scope_token() == scope && !idx.is_empty() && !idx.coverage_complete(),
                        "续扫段范围错误"
                    );
                    count += idx.len();
                    if let Some(paths) = hints.as_deref_mut() {
                        super::collect_office(&idx, cancel, paths)?;
                    }
                    if Some(part) == saved.parts.last() {
                        let record = idx.record((idx.len() - 1) as u32)?;
                        ensure!(
                            Path::new(&record.path) == saved.cursor
                                && settings.allows_name(&saved.cursor, record.is_dir)?,
                            "断点路径与已提交的最后记录不符"
                        );
                    }
                }
                Ok(count)
            };
            if let Ok(count) = validate() {
                stage.count = count;
                stage.next = stage.next.max(
                    saved
                        .parts
                        .last()
                        .unwrap()
                        .generation
                        .checked_add(1)
                        .context("名称代次耗尽")?,
                );
                stage.cursor = Some(saved.cursor.clone());
                stage.state = saved;
                return Ok(Some(stage));
            }
            ensure!(!cancel.load(Ordering::Acquire), "已停止预读，保留断点");
            // 旧范围或损坏段不参与本轮。回收时仍须保护当前索引和可回退代次。
            let _ = store.retire_scan(saved.parts);
        }
        xs_platform::remove_local_file(&file)?;
        Ok(Some(stage))
    }

    pub(super) fn remember_live(&mut self, store: &Store, paths: &[PathBuf]) -> Result<()> {
        self.remember_live_with_durability(store, paths, true)
    }

    /// 扫描期间实时增量路径持久化接口：`durable = false` 用于长扫描高频热路径以消除逐次 fsync 抖动。
    pub(super) fn remember_live_with_durability(
        &mut self,
        store: &Store,
        paths: &[PathBuf],
        durable: bool,
    ) -> Result<()> {
        let mut changed = false;
        for path in paths {
            let Some(text) = path.to_str() else { continue };
            let key = dedup_path_key(text);
            if self.live.get(&key) != Some(path) {
                self.live.insert(key, path.clone());
                changed = true;
            }
        }
        if changed {
            write_live(
                store,
                &self.state.scope,
                &self.state.identities,
                self.live.values().cloned().collect(),
                durable,
            )?;
        }
        Ok(())
    }

    pub(super) fn replay_batch(&mut self) -> Vec<PathBuf> {
        self.replay.drain(..self.replay.len().min(64)).collect()
    }

    fn was_touched(&self, path: &str) -> bool {
        if self.live.is_empty() {
            return false;
        }
        let key = dedup_path_key(path);
        let separator = if cfg!(windows) {
            '/'
        } else {
            std::path::MAIN_SEPARATOR
        };
        self.live.contains_key(&key)
            || key
                .match_indices(separator)
                .any(|(at, _)| self.live.contains_key(&key[..at]))
    }

    pub(super) fn record_cursor(&mut self, entries: &[FileEntry]) {
        if let Some(last) = entries.last() {
            self.state.cursor = PathBuf::from(&last.path);
        }
    }

    pub(super) fn needs_checkpoint(&self, builder: &IndexBuilder) -> bool {
        builder.len() >= SEGMENT
    }

    pub(super) fn checkpoint(&mut self, store: &Store, builder: &mut IndexBuilder) -> Result<()> {
        if builder.is_empty() {
            return Ok(());
        }
        // 多次短会话会留下大量小段。先合并相邻且总条数最少的一对，
        // 新段与新清单均写成后才允许回收旧段。保留两段原有的遍历顺序。
        let mut superseded = Vec::new();
        if self.state.parts.len() + 1 >= MAX_PARTS {
            // 暂存本轮通过段缓存加载的句柄，直接复用待合并的两段，避免同一段连续加载两次。
            let loaded = self
                .state
                .parts
                .iter()
                .map(|part| store.shared_segment(part))
                .collect::<Result<Vec<_>>>()?;
            let at = loaded
                .windows(2)
                .enumerate()
                .min_by_key(|(_, pair)| pair[0].len() + pair[1].len())
                .context("续扫段数异常")?
                .0;
            let mut merged = IndexBuilder::new(self.state.scope.clone());
            merged.set_coverage_complete(false);
            for source in &loaded[at..=at + 1] {
                for id in 0..source.len() as u32 {
                    merged.add_from_index(source, id)?;
                }
            }
            drop(loaded);
            let combined =
                store.stage_scan(&merged.finish(self.state.parts[at + 1].generation)?)?;
            superseded.extend(self.state.parts.splice(at..=at + 1, [combined]));
        }
        let mut part = std::mem::replace(builder, IndexBuilder::new(self.state.scope.clone()));
        part.set_coverage_complete(false);
        let idx = part.finish(self.next)?;
        self.next = self.next.checked_add(1).context("名称代次耗尽")?;
        self.state.parts.push(store.stage_scan(&idx)?);
        let bytes = serde_json::to_vec(&self.state)?;
        ensure!(bytes.len() as u64 <= LIMIT, "断点清单超限");
        let outcome = xs_platform::atomic_write_local(&store.directory().join(FILE), &bytes, true)?;
        if outcome.is_durable() && !superseded.is_empty() {
            let _ = store.retire_scan(superseded);
        }
        self.count += idx.len();
        Ok(())
    }

    pub(super) fn collect_gaps(
        &self,
        store: &Store,
        incomplete: &IncompletePaths,
        fresh: &mut HashSet<[u8; 16]>,
        cancel: &AtomicBool,
    ) -> Result<()> {
        for part in &self.state.parts {
            if cancel.load(Ordering::Acquire) {
                break;
            }
            let segment = store.shared_segment(part)?;
            for id in 0..segment.len() as u32 {
                if id % 256 == 0 && cancel.load(Ordering::Acquire) {
                    break;
                }
                let key = dedup_path_key(&segment.record(id)?.path);
                if incomplete.coverage_gap_key(&key).is_some() {
                    fresh.insert(path_digest(&key));
                }
            }
        }
        Ok(())
    }

    pub(super) fn publish(
        self,
        store: &Store,
        dir: &Path,
        base: u64,
        tail: &Index,
        cancel: &AtomicBool,
    ) -> Result<(PublicationOutcome, usize, bool)> {
        let current = load_settings(dir)?;
        ensure!(
            current.scope_token()? == self.state.scope
                && identities(&current)?.as_ref() == Some(&self.state.identities),
            "发布前名称范围或卷身份发生变化，保留旧代次"
        );
        let mut parts = self.state.parts;
        let (publication, visible, complete) = if self.live.is_empty() {
            (
                store.publish_scan(base, parts, tail, Vec::new())?,
                self.count + tail.len(),
                tail.coverage_complete(),
            )
        } else {
            // 统一通过段缓存加载已封存段，并在终态发布返回前保持存活以复用 READERS。
            let loaded_parts = parts
                .iter()
                .map(|part| store.shared_segment(part))
                .collect::<Result<Vec<_>>>()?;
            let paths: Vec<_> = self.live.into_values().collect();
            let mut verified = super::verify_name_changes(dir, &current, &paths, cancel)?;
            // 终态合并滞留变更时同样展开停机/暂停期间新移入的目录子项，防止漏掉目录内文件。
            {
                let mut existing_refs: Vec<&Index> =
                    loaded_parts.iter().map(std::sync::Arc::as_ref).collect();
                existing_refs.push(tail);
                super::expand_new_directories_for_indexes(
                    &existing_refs,
                    dir,
                    &current,
                    &mut verified,
                    cancel,
                )?;
            }
            verified.incomplete |= !verified.pending_expansions.is_empty();
            ensure!(!cancel.load(Ordering::Acquire), "终态实时路径核对已取消");
            // 增量覆盖层与所有已封存段在同一次提交中生效。旧段数据通过删除 ID 屏蔽，
            // 避免复写整盘。极大目录删除才对涉及的旧段逐个压实。
            let mut masks = Vec::with_capacity(parts.len());
            let mut deleted_count = 0usize;
            let mut physical_count = 0usize;
            for segment in &loaded_parts {
                let (mut ids, missing_dirs) = super::changed_name_ids(segment, &verified, cancel)?;
                if !missing_dirs.is_empty()
                    && super::filter_live_missing_ids(
                        dir,
                        &current,
                        segment,
                        &mut ids,
                        &missing_dirs,
                        cancel,
                    )?
                {
                    verified.incomplete = true;
                }
                deleted_count = deleted_count.saturating_add(ids.len());
                physical_count = physical_count
                    .checked_add(segment.len())
                    .context("名称数溢出")?;
                masks.push((segment.len(), ids));
                ensure!(!cancel.load(Ordering::Acquire), "实时覆盖层核对已取消");
            }
            let mut replaced = Vec::new();
            let mut deleted = Vec::new();
            if deleted_count > MAX_DELETED {
                for ((part, segment), (_, ids)) in
                    parts.iter_mut().zip(loaded_parts.iter()).zip(masks)
                {
                    if ids.is_empty() {
                        continue;
                    }
                    let mut compact = IndexBuilder::new(self.state.scope.clone());
                    compact.set_coverage_complete(false);
                    for id in 0..segment.len() as u32 {
                        if id.is_multiple_of(1024) {
                            ensure!(!cancel.load(Ordering::Acquire), "分段压实已取消");
                        }
                        if ids.binary_search(&id).is_err() {
                            compact.add_from_index(segment, id)?;
                        }
                    }
                    replaced.push(std::mem::replace(
                        part,
                        store.stage_scan(&compact.finish(segment.generation())?)?,
                    ));
                }
            } else {
                let mut start = 0u32;
                for (len, ids) in masks {
                    deleted.extend(ids.into_iter().map(|id| start + id));
                    start = start
                        .checked_add(u32::try_from(len)?)
                        .context("名称数溢出")?;
                }
                ensure!(start as usize == physical_count, "分段偏移异常");
            }
            let (mut tail_ids, tail_missing_dirs) =
                super::changed_name_ids(tail, &verified, cancel)?;
            if !tail_missing_dirs.is_empty()
                && super::filter_live_missing_ids(
                    dir,
                    &current,
                    tail,
                    &mut tail_ids,
                    &tail_missing_dirs,
                    cancel,
                )?
            {
                verified.incomplete = true;
            }
            let mut updated = IndexBuilder::new(self.state.scope.clone());
            updated.set_coverage_complete(tail.coverage_complete() && !verified.incomplete);
            for id in 0..tail.len() as u32 {
                if id.is_multiple_of(1024) {
                    ensure!(!cancel.load(Ordering::Acquire), "尾段核对已取消");
                }
                if tail_ids.binary_search(&id).is_err() {
                    updated.add_from_index(tail, id)?;
                }
            }
            for entry in verified.entries.into_values().flatten() {
                super::add_entries(&mut updated, &[entry])?;
            }
            ensure!(!cancel.load(Ordering::Acquire), "实时覆盖层发布已取消");
            let latest = load_settings(dir)?;
            ensure!(
                latest.scope_token()? == self.state.scope
                    && identities(&latest)?.as_ref() == Some(&self.state.identities),
                "实时覆盖层发布前范围已改变"
            );
            let updated = updated.finish(tail.generation())?;
            let visible = physical_count.saturating_sub(deleted_count) + updated.len();
            let complete = updated.coverage_complete();
            let published = store.publish_scan(base, parts, &updated, deleted)?;
            // 回收被替换旧段前先释放暂存段映射，防止 Windows 持句柄导致无法删除。
            drop(loaded_parts);
            if published.durable {
                let _ = store.retire_scan(replaced);
            }
            (published, visible, complete)
        };
        if publication.durable {
            let _ = xs_platform::remove_local_file(&store.directory().join(FILE));
            let _ = xs_platform::remove_local_file(&store.directory().join(PREVIEW_HINT));
            let _ = xs_platform::remove_local_file(&store.directory().join(LIVE));
        }
        Ok((publication, visible, complete))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn segment(generation: u64) -> GenerationFile {
        GenerationFile {
            generation,
            file: format!("generation-{generation}.xsi"),
        }
    }

    #[test]
    fn short_restarts_reach_oldest_despite_new_tail() {
        let mut parts: Vec<_> = (1..=8).map(segment).collect();
        let mut last = None;
        for n in (1..=8).rev() {
            let queue = preview_order(&parts, last);
            assert_eq!(queue.len(), parts.len());
            assert_eq!(queue[0].generation, n);
            last = Some(n);
            parts.push(segment(parts.len() as u64 + 1));
        }
        assert_eq!(preview_order(&parts, last)[0].generation, 16);
    }

    #[test]
    fn preview_replaces_retired_segments_at_part_limit() {
        let old: Vec<_> = (1..MAX_PARTS as u64).map(segment).collect();
        let mut queue = preview_order(&old, None);
        let completed = queue.pop_front().unwrap();
        let mut new = old.clone();
        new.remove(0);
        new[0].file = "generation-2-merged.xsi".into();
        new.push(segment(MAX_PARTS as u64));
        reconcile_waiting(&mut queue, &old, &new);
        assert_eq!(queue.len(), new.len() - 1);
        assert!(!queue.contains(&completed));
        for file in new.iter().filter(|f| **f != completed) {
            assert_eq!(queue.iter().filter(|p| *p == file).count(), 1);
        }
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn staged_names_never_revive_deleted_and_renamed_items_after_restart() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("fixture");
        let data = temp.path().join("data");
        let original = root.join("before.txt");
        let renamed = root.join("after.txt");
        let removed_parent = root.join("old-folder");
        let removed_child = removed_parent.join("child.txt");
        std::fs::create_dir_all(&removed_parent).unwrap();
        std::fs::write(&original, "old").unwrap();
        std::fs::write(&removed_child, "deleted").unwrap();
        save_settings(
            &data,
            &Settings {
                roots: vec![xs_platform::Scope::new(root.to_str().unwrap())],
                ..Default::default()
            },
        )
        .unwrap();
        let settings = load_settings(&data).unwrap();
        let token = settings.scope_token().unwrap();
        let cancel = AtomicBool::new(false);
        assert!(rebuild(&data, &cancel, |_| {}).unwrap().report.complete);
        let store = Store::open(data.join("index")).unwrap();
        let initial = store.load().unwrap();
        let mut stage = Stage::open(
            &store,
            &settings,
            &token,
            initial.generation(),
            &cancel,
            None,
        )
        .unwrap()
        .unwrap();
        let mut builder = IndexBuilder::new(token.clone());
        for id in 0..initial.len() as u32 {
            let row = initial.record(id).unwrap();
            if row.source == "local" {
                builder.add_from_index(&initial, id).unwrap();
                stage.state.cursor = row.path.into();
            }
        }
        stage.checkpoint(&store, &mut builder).unwrap();
        drop(initial);
        drop(stage);

        std::fs::rename(&original, &renamed).unwrap();
        std::fs::remove_file(&removed_child).unwrap();
        std::fs::remove_dir(&removed_parent).unwrap();
        // 暂停扫描时的普通监听发布也必须给旧断点保留变更。
        let ReconcileOutcome::Published(change) = super::super::reconcile_changed_paths(
            &data,
            &token,
            &[original.clone(), renamed.clone(), removed_parent.clone()],
            &cancel,
        )
        .unwrap() else {
            panic!("普通监听未发布名称增量");
        };
        let assert_fresh = |index: &Index| {
            let paths: Vec<_> = index.records().map(|r| PathBuf::from(r.path)).collect();
            assert!(!paths.contains(&original));
            assert!(!paths.contains(&removed_parent));
            assert!(!paths.contains(&removed_child));
            assert_eq!(paths.iter().filter(|p| **p == renamed).count(), 1);
        };
        assert_fresh(&store.load().unwrap());

        // 模拟正常中断并重新打开旧游标。最终分段仍然包含改名前的物理记录。
        let mut stage = Stage::open(&store, &settings, &token, change.generation, &cancel, None)
            .unwrap()
            .unwrap();
        assert!(stage.cursor.is_some());
        assert!(stage.was_touched(removed_child.to_str().unwrap()));
        assert_eq!(stage.live.len(), 3);
        let during = root.join("during-resume.txt");
        std::fs::write(&during, "new").unwrap();
        let generation = super::super::reconcile_while_scanning(
            &data,
            &settings,
            &store,
            &mut stage,
            change.generation,
            std::slice::from_ref(&during),
            &cancel,
            None,
        )
        .unwrap()
        .unwrap();
        let tail = IndexBuilder::new(token)
            .finish(stage.next.max(generation + 1))
            .unwrap();
        stage
            .publish(&store, &data, generation, &tail, &cancel)
            .unwrap();
        let final_index = store.load().unwrap();
        assert_fresh(&final_index);
        assert!(final_index
            .records()
            .any(|row| Path::new(&row.path) == during));
        assert!(!store.directory().join(LIVE).exists());
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn stage_publish_expands_newly_moved_in_directory_children() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("fixture");
        let outside = temp.path().join("outside-source");
        let data = temp.path().join("data");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(outside.join("nested")).unwrap();
        std::fs::write(root.join("existing.txt"), "base").unwrap();
        std::fs::write(outside.join("nested/moved-child.txt"), "from outside").unwrap();

        save_settings(
            &data,
            &Settings {
                roots: vec![xs_platform::Scope::new(root.to_str().unwrap())],
                ..Default::default()
            },
        )
        .unwrap();
        let settings = load_settings(&data).unwrap();
        let token = settings.scope_token().unwrap();
        let cancel = AtomicBool::new(false);
        assert!(rebuild(&data, &cancel, |_| {}).unwrap().report.complete);
        let store = Store::open(data.join("index")).unwrap();
        let initial = store.load().unwrap();

        let mut stage = Stage::open(
            &store,
            &settings,
            &token,
            initial.generation(),
            &cancel,
            None,
        )
        .unwrap()
        .unwrap();
        let mut builder = IndexBuilder::new(token.clone());
        for id in 0..initial.len() as u32 {
            let row = initial.record(id).unwrap();
            if row.source == "local" {
                builder.add_from_index(&initial, id).unwrap();
                stage.state.cursor = row.path.into();
            }
        }
        stage.checkpoint(&store, &mut builder).unwrap();
        let base_gen = initial.generation();
        drop(initial);

        // 模拟停机/暂停期间将范围外目录整体移入，仅记录父目录路径到滞留实时清单。
        let moved_dir = root.join("moved-in-folder");
        std::fs::rename(&outside, &moved_dir).unwrap();
        stage
            .remember_live(&store, std::slice::from_ref(&moved_dir))
            .unwrap();
        drop(stage);

        let reopened = Stage::open(&store, &settings, &token, base_gen, &cancel, None)
            .unwrap()
            .unwrap();
        let tail = IndexBuilder::new(token)
            .finish(reopened.next.max(base_gen + 1))
            .unwrap();
        let (_, _, complete) = reopened
            .publish(&store, &data, base_gen, &tail, &cancel)
            .unwrap();
        assert!(complete);

        let published = store.load().unwrap();
        let paths: Vec<_> = published.records().map(|r| PathBuf::from(r.path)).collect();
        assert!(
            paths.contains(&moved_dir.join("nested").join("moved-child.txt")),
            "Stage::publish 必须展开停机期间移入目录的子文件，实际 paths={paths:?}"
        );
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn stage_checkpoint_merge_avoids_loading_segments_twice() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("fixture");
        let data = temp.path().join("data");
        std::fs::create_dir_all(&root).unwrap();
        let seed_file = root.join("seed.txt");
        std::fs::write(&seed_file, "seed").unwrap();
        save_settings(
            &data,
            &Settings {
                roots: vec![xs_platform::Scope::new(root.to_str().unwrap())],
                ..Default::default()
            },
        )
        .unwrap();
        let settings = load_settings(&data).unwrap();
        let token = settings.scope_token().unwrap();
        let cancel = AtomicBool::new(false);
        assert!(rebuild(&data, &cancel, |_| {}).unwrap().report.complete);
        let store = Store::open(data.join("index")).unwrap();
        let initial = store.load().unwrap();
        let mut stage = Stage::open(
            &store,
            &settings,
            &token,
            initial.generation(),
            &cancel,
            None,
        )
        .unwrap()
        .unwrap();
        drop(initial);

        let make_builder = |n: usize| {
            let mut b = IndexBuilder::new(token.clone());
            b.add(FileRecord {
                path: root
                    .join(format!("item-{n}.txt"))
                    .to_string_lossy()
                    .into_owned(),
                size: n as u64,
                modified: 1,
                is_dir: false,
                source: "local".into(),
            })
            .unwrap();
            b
        };
        // 先写入 MAX_PARTS - 1 个分段，使下一次 checkpoint 触发相邻两段合并。
        for n in 0..MAX_PARTS - 1 {
            let mut b = make_builder(n);
            stage.state.cursor = root.join(format!("item-{n}.txt"));
            stage.checkpoint(&store, &mut b).unwrap();
        }
        assert_eq!(stage.state.parts.len(), MAX_PARTS - 1);

        let before = crate::persistence::thread_segment_load_metrics();
        let mut extra = make_builder(MAX_PARTS);
        stage.state.cursor = root.join(format!("item-{MAX_PARTS}.txt"));
        stage.checkpoint(&store, &mut extra).unwrap();
        let after = crate::persistence::thread_segment_load_metrics();

        // 合并前共有 MAX_PARTS - 1 个旧段，每段最多从盘加载 1 次，不会对被合并的 2 段重复加载。
        assert_eq!(
            after.snapshot_disk_opens - before.snapshot_disk_opens,
            (MAX_PARTS - 1) as u64
        );
    }
}
