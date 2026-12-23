//! Immutable snapshots and atomic CURRENT publication.
//! Errors before CURRENT commits preserve the previous pointer. A directory
//! sync failure after commit is a successful publication with a durability
//! warning, because readers may already observe the new generation.
use crate::catalog::{Catalog, CatalogFile, GenerationFile, MAX_DELETED, MAX_PARTS};
use crate::index::{Index, IndexBuilder, Manifest, Storage, MAX_SNAPSHOT};
use crate::records::{PackedRecords, RECORD_BYTES};
use anyhow::{bail, ensure, Context, Result};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use std::{
    cell::Cell,
    collections::HashSet,
    fs::File,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};
use xs_platform::LocalWriteOutcome;

const MAGIC: &[u8; 8] = b"XUNSHU18";
const HEADER: usize = 32;
const MAX_MANIFEST: usize = 64 * 1024 * 1024;
const MAX_POINTER: u64 = 4096;
const MAX_CATALOG: u64 = 4 * 1024 * 1024;
const CATALOG_MAGIC: &[u8; 8] = b"XSCAT001";
const HISTORY: usize = 3;
const MAX_PRUNE_QUEUE: usize = 256;

/// 不可变名称索引段与分段目录加载的轻量原子统计快照（用于诊断与零重复加载验证）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct SegmentLoadMetrics {
    /// 实际从磁盘打开、mmap 并执行 CRC32 校验的 `.xsi` 段次数。
    pub snapshot_disk_opens: u64,
    /// 命中进程内 `READERS` 弱引用段缓存（跳过重复打开、mmap 与 CRC）的次数。
    pub cache_hits: u64,
    /// 实际从磁盘读取并执行 CRC32 校验的 `.xsc` 分段目录次数。
    pub catalog_reads: u64,
}

static SNAPSHOT_DISK_OPENS: AtomicU64 = AtomicU64::new(0);
static SEGMENT_CACHE_HITS: AtomicU64 = AtomicU64::new(0);
static CATALOG_DISK_READS: AtomicU64 = AtomicU64::new(0);

thread_local! {
    static THREAD_SNAPSHOT_DISK_OPENS: Cell<u64> = const { Cell::new(0) };
    static THREAD_SEGMENT_CACHE_HITS: Cell<u64> = const { Cell::new(0) };
    static THREAD_CATALOG_DISK_READS: Cell<u64> = const { Cell::new(0) };
}

fn record_snapshot_disk_open() {
    SNAPSHOT_DISK_OPENS.fetch_add(1, Ordering::Relaxed);
    THREAD_SNAPSHOT_DISK_OPENS.with(|cell| cell.set(cell.get().wrapping_add(1)));
}

fn record_segment_cache_hit() {
    SEGMENT_CACHE_HITS.fetch_add(1, Ordering::Relaxed);
    THREAD_SEGMENT_CACHE_HITS.with(|cell| cell.set(cell.get().wrapping_add(1)));
}

fn record_catalog_disk_read() {
    CATALOG_DISK_READS.fetch_add(1, Ordering::Relaxed);
    THREAD_CATALOG_DISK_READS.with(|cell| cell.set(cell.get().wrapping_add(1)));
}

/// 返回进程内名称索引段与分段目录加载的累计原子统计快照。
pub fn segment_load_metrics() -> SegmentLoadMetrics {
    SegmentLoadMetrics {
        snapshot_disk_opens: SNAPSHOT_DISK_OPENS.load(Ordering::Relaxed),
        cache_hits: SEGMENT_CACHE_HITS.load(Ordering::Relaxed),
        catalog_reads: CATALOG_DISK_READS.load(Ordering::Relaxed),
    }
}

/// 返回当前线程名称索引段与分段目录加载的累计统计快照（便于并行测试精确断言）。
pub fn thread_segment_load_metrics() -> SegmentLoadMetrics {
    SegmentLoadMetrics {
        snapshot_disk_opens: THREAD_SNAPSHOT_DISK_OPENS.with(Cell::get),
        cache_hits: THREAD_SEGMENT_CACHE_HITS.with(Cell::get),
        catalog_reads: THREAD_CATALOG_DISK_READS.with(Cell::get),
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Pointer {
    version: u32,
    file: String,
    generation: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    history: Vec<GenerationFile>,
}

impl Pointer {
    fn current(&self) -> GenerationFile {
        GenerationFile {
            file: self.file.clone(),
            generation: self.generation,
        }
    }

    fn retained(&self) -> impl Iterator<Item = GenerationFile> + '_ {
        std::iter::once(self.current()).chain(self.history.iter().cloned())
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RecoveryPointer {
    newest_generation: u64,
    retained: Vec<GenerationFile>,
}

/// Windows 原子发布指针的短暂共享冲突可以重读。权限失败、无效路径、缺失不能被吞掉。
fn open_manifest(path: &Path) -> xs_platform::Result<std::fs::File> {
    #[cfg(windows)]
    for delay in [1, 2, 4, 8, 16] {
        match xs_platform::open_local_read(path) {
            Err(xs_platform::PlatformError::Io { source, .. })
                if matches!(source.raw_os_error(), Some(32 | 33)) =>
            {
                std::thread::sleep(std::time::Duration::from_millis(delay));
            }
            result => return result,
        }
    }
    xs_platform::open_local_read(path)
}

fn read_bounded(path: &Path, budget: u64) -> Result<Option<Vec<u8>>> {
    let file = match open_manifest(path) {
        Ok(file) => file,
        Err(xs_platform::PlatformError::Io { source, .. })
            if source.kind() == std::io::ErrorKind::NotFound =>
        {
            return Ok(None)
        }
        Err(error) => return Err(error.into()),
    };
    ensure!(
        file.metadata()?.len() <= budget,
        "index manifest exceeds budget"
    );
    let mut bytes = Vec::new();
    file.take(budget + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= budget,
        "index manifest exceeds budget"
    );
    Ok(Some(bytes))
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path, budget: u64) -> Result<Option<T>> {
    read_bounded(path, budget)?
        .map(|bytes| serde_json::from_slice(&bytes).map_err(Into::into))
        .transpose()
}

fn validate_file(file: &GenerationFile, snapshot_only: bool) -> Result<()> {
    // 所有路径均为生成文件的单个名称，不能引入外部路径或 Windows ADS。
    let body = file
        .file
        .strip_prefix("generation-")
        .context("invalid generation filename")?;
    let stem = if snapshot_only {
        body.strip_suffix(".xsi")
    } else {
        body.strip_suffix(".xsi")
            .or_else(|| body.strip_suffix(".xsc"))
    }
    .context("invalid generation extension")?;
    let mut fields = stem.split('-');
    ensure!(
        file.file.len() < 128
            && fields.next().and_then(|value| value.parse::<u64>().ok()) == Some(file.generation)
            && fields
                .next()
                .is_some_and(|value| !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()))
            && fields
                .next()
                .is_some_and(|value| !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()))
            && fields.next().is_none(),
        "invalid generation filename"
    );
    Ok(())
}

fn validate_history(newest: u64, retained: &[GenerationFile]) -> Result<()> {
    ensure!(
        retained.len() <= HISTORY + 1,
        "too many retained generations"
    );
    let mut previous = newest;
    for file in retained {
        validate_file(file, false)?;
        ensure!(
            file.generation < previous,
            "invalid generation history order"
        );
        previous = file.generation;
    }
    Ok(())
}

/// Every successful outcome means CURRENT committed. Durability additionally
/// confirms synchronization of file data and directory entries.
#[derive(Debug, Clone, Serialize)]
pub struct PublicationOutcome {
    pub path: PathBuf,
    pub generation: u64,
    pub durable: bool,
    pub warning: Option<String>,
}

pub struct Store {
    dir: PathBuf,
}
impl Store {
    pub fn open(dir: impl AsRef<Path>) -> Result<Self> {
        let dir = dir.as_ref().to_path_buf();
        xs_platform::create_local_dir_all(&dir)?;
        // New private directories are created through pinned parents. Do not
        // chmod an existing directory by a mutable path after checking it.
        Ok(Self { dir })
    }
    /// 为诊断读取现有代次；数据目录不存在时也不会创建任何文件。
    pub fn open_read_only(dir: impl AsRef<Path>) -> Result<Self> {
        let dir = dir.as_ref().to_path_buf();
        xs_platform::validate_local_path(&dir, true)?;
        Ok(Self { dir })
    }
    pub fn directory(&self) -> &Path {
        &self.dir
    }
    pub(crate) fn read_m1(dir: &Path) -> Result<(Self, Index)> {
        let store = Self {
            dir: dir.to_path_buf(),
        };
        let pointer = store.read_pointer()?.context("M1 源目录中没有已发布索引")?;
        ensure!(pointer.version == 1, "迁移源必须为 M1 索引目录");
        let index = store.load_snapshot(&pointer.current())?;
        Ok((store, index))
    }
    pub(crate) fn reject_m1_directory(dir: &Path) -> Result<()> {
        Self {
            dir: dir.to_path_buf(),
        }
        .reject_m1_write()
    }
    fn reject_m1_write(&self) -> Result<()> {
        // 损坏的新版指针仍可用 PREVIOUS 恢复。能确认是 M1 时在建立锁文件前拒绝。
        ensure!(
            !matches!(self.read_pointer(), Ok(Some(pointer)) if pointer.version == 1),
            "M1 索引目录仅供读取，请迁移到全新目录"
        );
        Ok(())
    }
    fn lock(&self) -> Result<File> {
        let file = xs_platform::open_or_create_local_lock(&self.dir.join("writer.lock"))?;
        file.try_lock_exclusive()
            .context("another indexing writer owns the store; retry after it finishes")?;
        Ok(file)
    }
    pub fn has_snapshot(&self) -> Result<bool> {
        // Path::exists follows links and hides permission / invalid-path errors.
        // A checked read pins the current inode and distinguishes only absence.
        match open_manifest(&self.dir.join("CURRENT.json")) {
            Ok(_) => Ok(true),
            Err(xs_platform::PlatformError::Io { source, .. })
                if source.kind() == std::io::ErrorKind::NotFound =>
            {
                Ok(false)
            }
            Err(error) => Err(error.into()),
        }
    }
    fn read_pointer(&self) -> Result<Option<Pointer>> {
        let Some(pointer) = read_json::<Pointer>(&self.dir.join("CURRENT.json"), MAX_POINTER)?
        else {
            return Ok(None);
        };
        ensure!(
            pointer.version == 2 || (pointer.version == 1 && pointer.history.is_empty()),
            "invalid CURRENT pointer"
        );
        validate_file(&pointer.current(), pointer.version == 1)?;
        validate_history(pointer.generation, &pointer.history)?;
        Ok(Some(pointer))
    }
    fn read_recovery(&self) -> Result<Option<RecoveryPointer>> {
        let recovery = read_json::<RecoveryPointer>(&self.dir.join("PREVIOUS.json"), MAX_POINTER)?;
        if let Some(recovery) = &recovery {
            validate_history(recovery.newest_generation, &recovery.retained)?;
        }
        Ok(recovery)
    }
    /// Read only the bounded, validated publication cursor. This deliberately
    /// does not map, checksum, or inspect the referenced snapshot. Readers must
    /// still call load to validate its contents before serving any records.
    pub fn current_generation(&self) -> Result<Option<u64>> {
        Ok(self.read_pointer()?.map(|pointer| pointer.generation))
    }
    pub fn load(&self) -> Result<Index> {
        let mut pointer = self
            .read_pointer()?
            .context("no snapshot has been published")?;
        for _ in 0..2 {
            match self.load_generation(&pointer.current()) {
                Ok(index) => return Ok(index),
                Err(error) => match self.read_pointer()? {
                    Some(newer) if pointer.generation < newer.generation => pointer = newer,
                    _ => return Err(error),
                },
            }
        }
        self.load_generation(&pointer.current())
    }

    pub(crate) fn load_snapshot(&self, file: &GenerationFile) -> Result<Index> {
        validate_file(file, true)?;
        let index = Index::open_snapshot(self.dir.join(&file.file))?;
        ensure!(
            index.generation() == file.generation,
            "CURRENT generation mismatch"
        );
        Ok(index)
    }

    fn read_catalog(&self, file: &GenerationFile) -> Result<CatalogFile> {
        validate_file(file, false)?;
        ensure!(file.file.ends_with(".xsc"), "invalid catalog filename");
        let bytes = read_bounded(&self.dir.join(&file.file), MAX_CATALOG)?
            .context("missing catalog generation")?;
        record_catalog_disk_read();
        ensure!(
            bytes.len() >= 12 && &bytes[..8] == CATALOG_MAGIC,
            "invalid catalog header"
        );
        ensure!(
            u32::from_le_bytes(bytes[8..12].try_into().unwrap()) == crc32fast::hash(&bytes[12..]),
            "catalog checksum mismatch"
        );
        let manifest: CatalogFile = serde_json::from_slice(&bytes[12..])?;
        ensure!(
            manifest.version == 1 && (2..=MAX_PARTS).contains(&manifest.parts.len()),
            "invalid catalog manifest"
        );
        ensure!(
            manifest
                .parts
                .last()
                .is_some_and(|part| part.generation == file.generation),
            "catalog generation mismatch"
        );
        for part in &manifest.parts {
            validate_file(part, true)?;
        }
        Ok(manifest)
    }

    fn load_generation(&self, file: &GenerationFile) -> Result<Index> {
        Ok(self.load_generation_with_parts(file)?.0)
    }

    /// 统一加载单 `.xsi` 快照或 `.xsc` 分段目录，复用 `shared_segment` 弱引用缓存，
    /// 并在加载 `.xsc` 时一并返回已校验的分段清单，避免同一发布事务内二次读盘和 CRC。
    fn load_generation_with_parts(
        &self,
        file: &GenerationFile,
    ) -> Result<(Index, Option<Vec<GenerationFile>>)> {
        if file.file.ends_with(".xsi") {
            let part = self.shared_segment(file)?;
            return Ok((Catalog::single(part)?, None));
        }
        let manifest = self.read_catalog(file)?;
        let parts = manifest
            .parts
            .iter()
            .map(|part| self.shared_segment(part))
            .collect::<Result<_>>()?;
        let index = Catalog::assemble(
            file.generation,
            manifest.scope_token,
            manifest.partial_coverage,
            manifest.journal,
            parts,
            manifest.deleted,
        )?;
        Ok((index, Some(manifest.parts)))
    }

    // 仅复用仍由本进程的读者持有、文件身份和修订均未变化的不可变段。
    // 弱引用不延长映射生命周期，首次加载及换版仍运行原有完整校验。
    pub(crate) fn shared_segment(&self, file: &GenerationFile) -> Result<std::sync::Arc<Index>> {
        use std::collections::HashMap;
        use std::sync::{Arc, LazyLock, Mutex, Weak};
        use xs_platform::FileRevision;
        type Segments = HashMap<PathBuf, (FileRevision, Weak<Index>)>;
        static READERS: LazyLock<Mutex<Segments>> = LazyLock::new(Default::default);
        validate_file(file, true)?;
        let path = self.dir.join(&file.file);
        let revision = FileRevision::at_path(&path)?;
        let shared = READERS
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&path)
            .and_then(|(old, reader)| (*old == revision).then(|| reader.upgrade()).flatten());
        if let Some(index) = shared {
            ensure!(index.generation() == file.generation, "复用段代次错误");
            record_segment_cache_hit();
            return Ok(index);
        }
        let index = Arc::new(self.load_snapshot(file)?);
        ensure!(
            FileRevision::at_path(&path)? == revision,
            "加载期间索引段发生变化"
        );
        let mut readers = READERS.lock().unwrap_or_else(|p| p.into_inner());
        if readers.len() >= MAX_PARTS * 2 {
            readers.retain(|_, (_, reader)| reader.strong_count() > 0);
        }
        if readers.len() < MAX_PARTS * 2 {
            readers.insert(path, (revision, Arc::downgrade(&index)));
        }
        Ok(index)
    }

    pub fn publish(&self, index: &Index) -> Result<PublicationOutcome> {
        self.reject_m1_write()?;
        let _lock = self.lock()?;
        let previous = self.read_pointer()?;
        if let Some(previous) = &previous {
            ensure!(
                previous.version != 1,
                "M1 索引目录仅供读取，请迁移到全新目录"
            );
            ensure!(
                index.generation() > previous.generation,
                "stale generation; another scan has already published"
            );
        }
        let history = previous
            .iter()
            .flat_map(Pointer::retained)
            .take(HISTORY)
            .collect();
        self.publish_full(index, history)
    }

    fn allocate_file(&self, generation: u64, extension: &str) -> Result<GenerationFile> {
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let file = format!(
            "generation-{generation}-{}-{nonce}.{extension}",
            std::process::id()
        );
        Ok(GenerationFile { file, generation })
    }

    /// 未发布段只出现在续扫清单中。最终一次切换 CURRENT，避免把半轮结果当作完整覆盖。
    pub(crate) fn stage_scan(&self, index: &Index) -> Result<GenerationFile> {
        let file = self.allocate_file(index.generation(), "xsi")?;
        index.write_snapshot(self.dir.join(&file.file))?;
        Ok(file)
    }

    pub(crate) fn retire_scan(&self, parts: Vec<GenerationFile>) -> Result<()> {
        let _lock = self.lock()?;
        for part in &parts {
            validate_file(part, true)?;
        }
        if let Some(pointer) = self.read_pointer()? {
            let mut protected = HashSet::new();
            for file in pointer.retained() {
                self.retain_physical(&file, &mut protected)?;
            }
            for part in parts {
                if !protected.contains(&part.file) {
                    let _ = xs_platform::remove_local_file(&self.dir.join(part.file));
                }
            }
        }
        Ok(())
    }

    pub(crate) fn publish_scan(
        &self,
        base: u64,
        mut parts: Vec<GenerationFile>,
        tail: &Index,
        deleted: Vec<u32>,
    ) -> Result<PublicationOutcome> {
        self.reject_m1_write()?;
        let _lock = self.lock()?;
        let previous = self.read_pointer()?.context("原名称快照已移除")?;
        ensure!(
            previous.version != 1 && previous.generation == base && tail.generation() > base,
            "校准期间名称快照已改变，保留原有快照"
        );
        let history = previous.retained().take(HISTORY).collect();
        if parts.is_empty() {
            ensure!(deleted.is_empty(), "仅尾段的校准不可包含物理删除项");
            return self.publish_full(tail, history);
        }
        ensure!(
            parts.len() < MAX_PARTS
                && parts.windows(2).all(|p| p[0].generation < p[1].generation)
                && parts
                    .last()
                    .is_some_and(|p| p.generation < tail.generation()),
            "续扫分段顺序异常"
        );
        let mut count = tail.len();
        for part in &parts {
            // 复用本进程已校验的暂存段缓存，减少续扫终态发布的重复 mmap 与 CRC。
            let segment = self.shared_segment(part)?;
            ensure!(
                segment.scope_token() == tail.scope_token(),
                "续扫范围不一致"
            );
            count = count
                .checked_add(segment.len())
                .context("名称索引条数溢出")?;
        }
        ensure!(count <= u32::MAX as usize, "名称条数超限");
        ensure!(
            deleted.len() <= MAX_DELETED
                && deleted.windows(2).all(|pair| pair[0] < pair[1])
                && deleted
                    .last()
                    .is_none_or(|id| (*id as usize) < count - tail.len()),
            "校准删除遮罩异常"
        );
        parts.push(self.stage_scan(tail)?);
        let manifest = CatalogFile {
            version: 1,
            scope_token: tail.scope_token().to_owned(),
            partial_coverage: !tail.coverage_complete(),
            journal: None,
            parts,
            deleted,
        };
        let file = self.allocate_file(tail.generation(), "xsc")?;
        let bytes = serde_json::to_vec(&manifest)?;
        ensure!(bytes.len() as u64 + 12 <= MAX_CATALOG, "续扫清单过大");
        let write = xs_platform::write_local_new(&self.dir.join(&file.file), |out| {
            out.write_all(CATALOG_MAGIC)?;
            out.write_all(&crc32fast::hash(&bytes).to_le_bytes())?;
            out.write_all(&bytes)
        })?;
        self.commit(file, history, write)
    }

    fn publish_full(
        &self,
        index: &Index,
        history: Vec<GenerationFile>,
    ) -> Result<PublicationOutcome> {
        let file = self.allocate_file(index.generation(), "xsi")?;
        let snapshot_write = index.write_snapshot(self.dir.join(&file.file))?;
        self.commit(file, history, snapshot_write)
    }

    fn commit(
        &self,
        file: GenerationFile,
        history: Vec<GenerationFile>,
        snapshot_write: LocalWriteOutcome,
    ) -> Result<PublicationOutcome> {
        let path = self.dir.join(&file.file);
        validate_history(file.generation, &history)?;
        let stale = self
            .read_pointer()
            .ok()
            .flatten()
            .into_iter()
            .flat_map(|pointer| pointer.retained().collect::<Vec<_>>())
            .chain(
                self.read_recovery()
                    .ok()
                    .flatten()
                    .into_iter()
                    .flat_map(|backup| backup.retained),
            )
            .collect::<Vec<_>>();
        // 备份只列曾发布过的代次。即使 CURRENT 断裂也不会激活未提交的载荷。
        atomic_write(
            &self.dir.join("PREVIOUS.json"),
            &serde_json::to_vec(&RecoveryPointer {
                newest_generation: file.generation,
                retained: history.clone(),
            })?,
        )?;
        let pointer = Pointer {
            version: 2,
            file: file.file,
            generation: file.generation,
            history,
        };
        let pointer_write = atomic_write(
            &self.dir.join("CURRENT.json"),
            &serde_json::to_vec_pretty(&pointer)?,
        )?;
        // A later successful fsync of this same directory also persists the
        // earlier generation-file entry. Warn only when the final directory
        // synchronization after CURRENT's commit is unconfirmed.
        let durable = pointer_write.is_durable();
        let warning = if durable {
            None
        } else {
            Some(match (snapshot_write.warning(), pointer_write.warning()) {
                (Some(snapshot), Some(pointer)) if snapshot != pointer => {
                    format!("snapshot: {snapshot}; CURRENT: {pointer}")
                }
                (_, Some(pointer)) => pointer.to_owned(),
                (Some(snapshot), None) => snapshot.to_owned(),
                (None, None) => "CURRENT 已提交，但目录持久化未确认。".to_owned(),
            })
        };
        if durable {
            // 只有 CURRENT 的目录持久化确认后才回收，以免掉电后旧指针引用已删除文件。
            self.prune_after_commit(&pointer, stale);
        }
        Ok(PublicationOutcome {
            path,
            generation: pointer.generation,
            durable,
            warning,
        })
    }

    fn retain_physical(&self, entry: &GenerationFile, files: &mut HashSet<String>) -> Result<()> {
        files.insert(entry.file.clone());
        if entry.file.ends_with(".xsc") {
            for part in self.read_catalog(entry)?.parts {
                files.insert(part.file);
            }
        }
        Ok(())
    }

    fn prune_after_commit(&self, pointer: &Pointer, stale: Vec<GenerationFile>) {
        let mut protected = HashSet::new();
        for entry in pointer.retained() {
            if self.retain_physical(&entry, &mut protected).is_err() {
                return;
            }
        }
        let queue_path = self.dir.join("PRUNE.json");
        let mut candidates = read_json::<Vec<GenerationFile>>(&queue_path, 64 * 1024)
            .ok()
            .flatten()
            .unwrap_or_default();
        candidates.truncate(MAX_PRUNE_QUEUE);
        for entry in stale {
            if !protected.contains(&entry.file) {
                if entry.file.ends_with(".xsc") {
                    if let Ok(catalog) = self.read_catalog(&entry) {
                        candidates.extend(catalog.parts);
                    }
                }
                candidates.push(entry);
            }
        }
        let had_candidates = !candidates.is_empty();
        let mut visited = HashSet::new();
        let mut retry = Vec::new();
        for entry in candidates {
            if validate_file(&entry, false).is_err()
                || entry.generation >= pointer.generation
                || protected.contains(&entry.file)
                || !visited.insert(entry.file.clone())
            {
                continue;
            }
            match xs_platform::remove_local_file(&self.dir.join(&entry.file)) {
                Ok(()) => {}
                Err(xs_platform::PlatformError::Io { source, .. })
                    if source.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) if retry.len() < MAX_PRUNE_QUEUE => retry.push(entry),
                Err(_) => {}
            }
        }
        if had_candidates {
            if let Ok(bytes) = serde_json::to_vec(&retry) {
                let _ = atomic_write(&queue_path, &bytes);
            }
        }
    }

    /// 增量 ID 只属于 expected_generation。调用方以删除加新增表达原路径的替换。
    /// 达到段数或删除数量上限时按现有物理顺序合并，保留同分排序与分页。
    pub fn publish_delta(
        &self,
        expected_generation: u64,
        deleted_ids: &[u32],
        additions: &Index,
    ) -> Result<PublicationOutcome> {
        self.publish_delta_impl(expected_generation, deleted_ids, additions, false)
    }

    pub(crate) fn finish_initial_scan(
        &self,
        expected_generation: u64,
        completion: &Index,
    ) -> Result<PublicationOutcome> {
        self.publish_delta_impl(expected_generation, &[], completion, true)
    }

    fn publish_delta_impl(
        &self,
        expected_generation: u64,
        deleted_ids: &[u32],
        additions: &Index,
        initial_scan_finished: bool,
    ) -> Result<PublicationOutcome> {
        self.reject_m1_write()?;
        let _lock = self.lock()?;
        let pointer = self
            .read_pointer()?
            .context("增量发布需要完整基段或首扫批次")?;
        ensure!(
            pointer.version != 1,
            "M1 索引目录仅供读取，请迁移到全新目录"
        );
        ensure!(
            pointer.generation == expected_generation
                && additions.generation() > expected_generation,
            "增量基代次已过期"
        );
        let (current, loaded_parts) = self.load_generation_with_parts(&pointer.current())?;
        ensure!(
            current.scope_token() == additions.scope_token() && additions.catalog.is_none(),
            "增量范围或来源不一致"
        );
        ensure!(
            deleted_ids.windows(2).all(|pair| pair[0] < pair[1])
                && deleted_ids
                    .last()
                    .is_none_or(|id| (*id as usize) < current.len()),
            "增量删除 ID 必须有效并严格递增"
        );
        if let Some(previous) = current.journal_checkpoint() {
            let checkpoint = additions
                .journal_checkpoint()
                .context("日志增量缺少新游标")?;
            ensure!(
                checkpoint.volume_id == previous.volume_id
                    && checkpoint.journal_id == previous.journal_id
                    && checkpoint.cursor >= previous.cursor,
                "日志更换或游标退回，需要重新扫描"
            );
        }
        let history = pointer.retained().take(HISTORY).collect();
        let complete =
            (initial_scan_finished || current.coverage_complete()) && additions.coverage_complete();
        let mut deleted = Vec::new();
        // 复用写锁内刚通过 CRC 校验的分段清单，避免对同一 .xsc 执行第二次读盘和校验。
        let mut parts = if let Some(catalog_parts) = loaded_parts {
            let catalog = current.catalog.as_ref().context("缺少分段目录")?;
            deleted.extend_from_slice(catalog.deleted());
            catalog_parts
        } else {
            vec![pointer.current()]
        };
        // 长时间增量发布时优先合并相邻小段，保持物理顺序和删除位图不变。
        // 达到段数限制也无需在单次后台事务里重建整盘名称。
        if parts.len() == MAX_PARTS
            && deleted.len().saturating_add(deleted_ids.len()) <= MAX_DELETED
        {
            let cat = current.catalog.as_ref().context("缺少分段目录")?;
            let at = (0..parts.len() - 1)
                .min_by_key(|&i| cat.part(i).1.len() + cat.part(i + 1).1.len())
                .context("缺少可合并的相邻段")?;
            let mut merged = IndexBuilder::new(additions.scope_token().to_owned());
            merged.set_coverage_complete(false);
            for i in at..=at + 1 {
                let part = cat.part(i).1;
                for id in 0..part.len() as u32 {
                    merged.add_from_index(part, id)?;
                }
            }
            let combined = self.stage_scan(&merged.finish(parts[at + 1].generation)?)?;
            parts.splice(at..=at + 1, [combined]);
        }
        let compact = parts.len() == MAX_PARTS
            || deleted.len().saturating_add(deleted_ids.len()) > MAX_DELETED;
        if compact {
            let mut builder = IndexBuilder::new(additions.scope_token().to_owned());
            builder.set_coverage_complete(complete);
            builder.set_journal_checkpoint(additions.journal_checkpoint().cloned());
            let mut deletes = deleted_ids.iter().copied().peekable();
            for id in 0..current.len() as u32 {
                if deletes.peek() == Some(&id) {
                    deletes.next();
                } else {
                    builder.add_from_index(&current, id)?;
                }
            }
            for id in 0..additions.len() as u32 {
                builder.add_from_index(additions, id)?;
            }
            return self.publish_full(&builder.finish(additions.generation())?, history);
        }
        let physical_count = current.len() + deleted.len();
        ensure!(
            physical_count.saturating_add(additions.len()) <= u32::MAX as usize,
            "增量 ID 空间耗尽，需要重新扫描"
        );
        deleted.extend(deleted_ids.iter().map(|&id| {
            current
                .catalog
                .as_ref()
                .map_or(id, |catalog| catalog.physical_id(id))
        }));
        deleted.sort_unstable();
        let segment = self.allocate_file(additions.generation(), "xsi")?;
        additions.write_snapshot(self.dir.join(&segment.file))?;
        parts.push(segment);
        let catalog = CatalogFile {
            version: 1,
            scope_token: additions.scope_token().to_owned(),
            partial_coverage: !complete,
            journal: additions.journal_checkpoint().cloned(),
            parts,
            deleted,
        };
        let file = self.allocate_file(additions.generation(), "xsc")?;
        let bytes = serde_json::to_vec(&catalog)?;
        ensure!(
            bytes.len() as u64 + 12 <= MAX_CATALOG,
            "incremental manifest exceeds budget"
        );
        let write = xs_platform::write_local_new(&self.dir.join(&file.file), |out| {
            out.write_all(CATALOG_MAGIC)?;
            out.write_all(&crc32fast::hash(&bytes).to_le_bytes())?;
            out.write_all(&bytes)
        })?;
        self.commit(file, history, write)
    }

    /// 从已提交、完整且仍符合当前范围的代次恢复。损坏或半扫代次不参与。
    pub fn recover(&self, scope_token: &str) -> Result<PublicationOutcome> {
        self.reject_m1_write()?;
        let _lock = self.lock()?;
        self.reject_m1_write()?;
        let pointer = self.read_pointer().ok().flatten();
        let recovery = self.read_recovery().ok().flatten();
        let newest = pointer
            .as_ref()
            .map(|p| p.generation)
            .into_iter()
            .chain(recovery.as_ref().map(|r| r.newest_generation))
            .max()
            .context("没有可验证的索引发布记录")?;
        let next = newest.checked_add(1).context("generation exhausted")?;
        let mut candidates: Vec<_> = pointer
            .iter()
            .flat_map(Pointer::retained)
            .chain(recovery.into_iter().flat_map(|r| r.retained))
            .collect();
        candidates.sort_by_key(|file| std::cmp::Reverse(file.generation));
        candidates.dedup();
        for candidate in &candidates {
            let Ok(index) = self.load_generation(candidate) else {
                continue;
            };
            if index.scope_token() != scope_token
                || !index.coverage_complete()
                || (scope_token.is_empty() && index.has_local_records())
            {
                continue;
            }
            let mut builder = IndexBuilder::new(scope_token.to_owned());
            builder.set_journal_checkpoint(index.journal_checkpoint().cloned());
            for id in 0..index.len() as u32 {
                builder.add_from_index(&index, id)?;
            }
            return self.publish_full(&builder.finish(next)?, vec![candidate.clone()]);
        }
        bail!("没有完整且符合当前范围的历史索引，请重新扫描")
    }
}

/// Write through a pinned sibling temporary file. A successful result always
/// means the name was committed, even when durability remains unconfirmed.
pub fn atomic_write(path: &Path, bytes: &[u8]) -> Result<LocalWriteOutcome> {
    let parent = path.parent().context("path must have a parent")?;
    xs_platform::create_local_dir_all(parent)?;
    Ok(xs_platform::atomic_write_local(path, bytes, true)?)
}

impl Index {
    pub fn write_snapshot(&self, path: impl AsRef<Path>) -> Result<LocalWriteOutcome> {
        if let Some(single) = self.catalog.as_ref().and_then(Catalog::single_part) {
            return single.write_snapshot(path);
        }
        ensure!(
            self.catalog.is_none(),
            "分段目录必须由 Store 写入或合并后导出"
        );
        let path = path.as_ref();
        xs_platform::validate_local_path(path, true)?;
        let manifest = if self.manifest.parents.len() >= 64 {
            let mut compact = self.manifest.clone();
            compact.parent_nodes = crate::index::encode_parent_trie(&compact.parents);
            compact.parents.clear();
            serde_json::to_vec(&compact)?
        } else {
            serde_json::to_vec(&self.manifest)?
        };
        ensure!(manifest.len() <= MAX_MANIFEST, "manifest budget exceeded");
        ensure!(
            self.payload().len() as u64 <= MAX_SNAPSHOT
                && HEADER as u64 + manifest.len() as u64 + self.payload().len() as u64
                    <= MAX_SNAPSHOT,
            "snapshot size outside budget"
        );
        let mut hasher = crc32fast::Hasher::new();
        hasher.update(&manifest);
        hasher.update(self.payload());
        let checksum = hasher.finalize();
        let mut header = Vec::with_capacity(HEADER);
        header.extend_from_slice(MAGIC);
        header.extend_from_slice(&2u32.to_le_bytes());
        header.extend_from_slice(&(manifest.len() as u32).to_le_bytes());
        header.extend_from_slice(&(self.payload().len() as u64).to_le_bytes());
        header.extend_from_slice(&checksum.to_le_bytes());
        header.extend_from_slice(&0u32.to_le_bytes());
        // Creation, commit and failure cleanup retain the verified parent.
        // Stream the payload without duplicating the complete snapshot in RAM.
        Ok(xs_platform::write_local_new(path, |file| {
            file.write_all(&header)?;
            file.write_all(&manifest)?;
            file.write_all(self.payload())
        })?)
    }
    pub fn open_snapshot(path: impl AsRef<Path>) -> Result<Self> {
        let file = xs_platform::open_local_read(path.as_ref())?;
        record_snapshot_disk_open();
        let len = file.metadata()?.len();
        ensure!(
            (HEADER as u64..=MAX_SNAPSHOT).contains(&len),
            "snapshot size outside budget"
        );
        // SAFETY: generations are immutable, private, create-only files. Writers
        // publish new files rather than modifying a mapped generation. External
        // processes must not modify/truncate .xsi files while readers are active.
        let map = unsafe { memmap2::MmapOptions::new().map(&file) }?;
        ensure!(&map[..8] == MAGIC, "not a Xunshu Rust snapshot");
        let u32at = |i| u32::from_le_bytes(map[i..i + 4].try_into().unwrap());
        ensure!(
            matches!(u32at(8), 1 | 2) && u32at(28) == 0,
            "unsupported snapshot version"
        );
        let manifest_len = u32at(12) as usize;
        let payload_len = u64::from_le_bytes(map[16..24].try_into().unwrap());
        ensure!(
            manifest_len <= MAX_MANIFEST
                && payload_len <= MAX_SNAPSHOT
                && HEADER as u64 + manifest_len as u64 + payload_len == len,
            "snapshot length mismatch"
        );
        ensure!(
            crc32fast::hash(&map[HEADER..]) == u32at(24),
            "snapshot checksum mismatch; original data retained"
        );
        let mut manifest: Manifest = serde_json::from_slice(&map[HEADER..HEADER + manifest_len])?;
        if manifest.parents.is_empty() && !manifest.parent_nodes.is_empty() {
            manifest.parents = crate::index::decode_parent_trie(&manifest.parent_nodes)?;
            manifest.parent_nodes.clear();
        }
        ensure!(
            u32at(8) != 1
                || (!manifest.rle_postings
                    && !manifest.partial_coverage
                    && manifest.journal.is_none()
                    && manifest.revisions.is_none()
                    && manifest.properties.is_none()
                    && manifest.packed_records.is_none()
                    && manifest.name_prefixes.is_empty()),
            "unsupported M1 manifest fields"
        );
        let parent_depths = crate::index::parent_depths(&manifest.parents);
        let record_width = manifest
            .packed_records
            .as_ref()
            .map_or(RECORD_BYTES, PackedRecords::width);
        let index = Self {
            storage: Storage::Mapped(map),
            payload_start: HEADER + manifest_len,
            manifest,
            parent_depths,
            catalog: None,
            record_width,
        };
        index.validate()?;
        Ok(index)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FileRecord, IndexBuilder, SearchOptions};
    use std::fs;

    fn index(generation: u64) -> Index {
        let mut b = IndexBuilder::default();
        b.add(FileRecord {
            path: "/demo/报告.docx".into(),
            size: 10,
            modified: 123,
            is_dir: false,
            source: "offline:test".into(),
        })
        .unwrap();
        b.finish(generation).unwrap()
    }
    #[test]
    fn merging_adjacent_segments_keeps_physical_deletions() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let make = |i: u64| {
            let mut b = IndexBuilder::default();
            b.add(FileRecord {
                path: format!("/test/{i}.txt"),
                size: i,
                modified: 1,
                is_dir: false,
                source: "offline:test".into(),
            })
            .unwrap();
            b.finish(i).unwrap()
        };
        store.publish(&make(1)).unwrap();
        let end = MAX_PARTS as u64;
        let parts = (2..end)
            .map(|i| store.stage_scan(&make(i)).unwrap())
            .collect();
        store
            .publish_scan(1, parts, &make(end), Vec::new())
            .unwrap();
        store.publish_delta(end, &[0, 4], &make(end + 1)).unwrap();
        store.publish_delta(end + 1, &[1], &make(end + 2)).unwrap();
        let ids: Vec<_> = store.load().unwrap().records().map(|r| r.size).collect();
        assert_eq!(
            ids,
            (2..=end + 2)
                .filter(|i| ![2, 4, 6].contains(i))
                .collect::<Vec<_>>()
        );
    }
    #[test]
    fn repeated_publications_share_only_unchanged_live_segments() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store.publish(&index(1)).unwrap();
        store.publish_delta(1, &[], &index(2)).unwrap();
        let before = store.load().unwrap();
        let part = store
            .read_catalog(&store.read_pointer().unwrap().unwrap().current())
            .unwrap()
            .parts
            .remove(0);
        let held = store.shared_segment(&part).unwrap();
        let weak = std::sync::Arc::downgrade(&held);
        drop(held);
        store.publish_delta(2, &[], &index(3)).unwrap();
        let after = store.load().unwrap();
        assert!(std::ptr::eq(
            before.catalog.as_ref().unwrap().part(0).1,
            after.catalog.as_ref().unwrap().part(0).1
        ));
        let mut bad = part.clone();
        bad.generation = 2;
        assert!(store.shared_segment(&bad).is_err());
        drop(before);
        drop(after);
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn single_snapshot_and_delta_publication_reuse_cached_segments_without_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let first_pub = store.publish(&index(1)).unwrap();

        let global_before = segment_load_metrics();
        let m0 = thread_segment_load_metrics();
        let g1 = store.load().unwrap();
        let m1 = thread_segment_load_metrics();
        // 首次加载单 .xsi 必须实际开盘并执行完整 CRC 校验。
        assert_eq!(m1.snapshot_disk_opens - m0.snapshot_disk_opens, 1);
        assert_eq!(m1.cache_hits - m0.cache_hits, 0);
        assert_eq!(m1.catalog_reads - m0.catalog_reads, 0);

        let g1_file = store.read_pointer().unwrap().unwrap().current();
        let held_g1 = store.shared_segment(&g1_file).unwrap();
        let weak_g1 = std::sync::Arc::downgrade(&held_g1);
        drop(held_g1);

        // 持有单 .xsi 的 g1 时执行 publish_delta：写锁内应命中缓存，零重复开盘。
        let m2 = thread_segment_load_metrics();
        let pub2 = store.publish_delta(1, &[], &index(2)).unwrap();
        let m3 = thread_segment_load_metrics();
        assert_eq!(m3.snapshot_disk_opens - m2.snapshot_disk_opens, 0);
        assert_eq!(m3.cache_hits - m2.cache_hits, 1);
        // 加载阶段对单 .xsi 无需读 .xsc；若提交后持久化确认触发 prune_after_commit，则仅校验新 gen-2.xsc 一次。
        assert_eq!(m3.catalog_reads - m2.catalog_reads, u64::from(pub2.durable));

        // 加载第 2 代 .xsc：只打开新增的 gen-2 段，gen-1 段命中缓存且指针同一。
        let g2 = store.load().unwrap();
        let m4 = thread_segment_load_metrics();
        assert_eq!(m4.snapshot_disk_opens - m3.snapshot_disk_opens, 1);
        assert_eq!(m4.cache_hits - m3.cache_hits, 1);
        assert_eq!(m4.catalog_reads - m3.catalog_reads, 1);
        assert!(std::ptr::eq(
            g1.catalog.as_ref().unwrap().part(0).1,
            g2.catalog.as_ref().unwrap().part(0).1
        ));

        // 持有 g2 时继续 publish_delta：两个未变段均命中缓存，写锁内不再对旧 .xsc 执行二次读盘 CRC。
        let pub3 = store.publish_delta(2, &[], &index(3)).unwrap();
        let m5 = thread_segment_load_metrics();
        assert_eq!(m5.snapshot_disk_opens - m4.snapshot_disk_opens, 0);
        assert_eq!(m5.cache_hits - m4.cache_hits, 2);
        // 写锁内 load_generation_with_parts 读旧 .xsc 1 次（不再二次 read_catalog）；
        // 若触发 prune_after_commit，再读取 retained 中的 gen-3.xsc 与 gen-2.xsc 共 2 次。
        assert_eq!(
            m5.catalog_reads - m4.catalog_reads,
            1 + if pub3.durable { 2 } else { 0 }
        );

        let global_after = segment_load_metrics();
        assert!(global_after.cache_hits >= global_before.cache_hits + 4);
        assert!(global_after.snapshot_disk_opens >= global_before.snapshot_disk_opens + 2);

        // 释放所有读者后弱引用立即失效，旧代次不会常驻内存；文件损坏仍会被重新检出。
        drop(g1);
        drop(g2);
        assert!(weak_g1.upgrade().is_none());

        let mut bytes = fs::read(&first_pub.path).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 1;
        fs::write(&first_pub.path, bytes).unwrap();
        assert!(
            store.load().is_err(),
            "损坏的旧段在失效后必须重新检出 CRC 错误"
        );
    }

    #[test]
    fn published_snapshot_is_mapped_and_searchable() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        assert!(!store.has_snapshot().unwrap());
        assert_eq!(store.current_generation().unwrap(), None);
        let publication = store.publish(&index(1)).unwrap();
        assert!(publication.durable);
        assert!(publication.warning.is_none());
        assert!(store.has_snapshot().unwrap());
        assert_eq!(store.current_generation().unwrap(), Some(1));
        let i = store.load().unwrap();
        assert!(i.is_mapped());
        assert_eq!(
            i.search("报告", &SearchOptions::default(), None)
                .unwrap()
                .total,
            1
        );
    }
    #[test]
    fn stale_writer_cannot_replace_newer_generation() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(dir.path()).unwrap();
        s.publish(&index(2)).unwrap();
        let pointer = fs::read(dir.path().join("CURRENT.json")).unwrap();
        assert!(s.publish(&index(1)).is_err());
        assert_eq!(pointer, fs::read(dir.path().join("CURRENT.json")).unwrap());
        assert_eq!(s.load().unwrap().generation(), 2);
    }
    #[test]
    fn mapped_reader_retains_its_generation_after_publish() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(dir.path()).unwrap();
        let first = s.publish(&index(1)).unwrap();
        let reader = s.load().unwrap();
        s.publish(&index(2)).unwrap();
        assert_eq!(reader.generation(), 1);
        assert_eq!(reader.record(0).unwrap().path, "/demo/报告.docx");
        assert!(first.path.exists());
        assert_eq!(s.load().unwrap().generation(), 2);
    }
    #[test]
    fn bit_flip_detected_and_immutable_write_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("x.xsi");
        index(1).write_snapshot(&p).unwrap();
        assert!(index(2).write_snapshot(&p).is_err());
        let mut bytes = fs::read(&p).unwrap();
        let n = bytes.len();
        bytes[n - 1] ^= 1;
        fs::write(&p, bytes).unwrap();
        assert!(Index::open_snapshot(&p).is_err());
    }
    #[cfg(windows)]
    #[test]
    fn manifest_recovers_from_short_sharing_conflict_but_not_missing_file() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("CURRENT.json");
        assert!(read_bounded(&file, 16).unwrap().is_none());
        std::fs::write(&file, b"published").unwrap();
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&file)
            .unwrap();
        let release = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(5));
            drop(lock);
        });
        let got = read_bounded(&file, 16);
        release.join().unwrap();
        assert_eq!(got.unwrap().unwrap(), b"published");
    }

    #[test]
    fn bad_pointer_cannot_escape_store() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(dir.path()).unwrap();
        fs::write(
            dir.path().join("CURRENT.json"),
            br#"{"version":1,"file":"../secret","generation":1}"#,
        )
        .unwrap();
        assert!(s.load().is_err());
        assert!(s.current_generation().is_err());
    }
    #[test]
    fn publication_cursor_does_not_map_a_corrupt_previous_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let first = store.publish(&index(1)).unwrap();
        let mut bytes = fs::read(&first.path).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 1;
        fs::write(&first.path, bytes).unwrap();
        assert_eq!(store.current_generation().unwrap(), Some(1));
        assert!(
            store.load().is_err(),
            "queries must still verify the snapshot"
        );
        store.publish(&index(2)).unwrap();
        assert_eq!(store.current_generation().unwrap(), Some(2));
        assert_eq!(store.load().unwrap().generation(), 2);
        assert!(first.path.exists(), "old generation retained for diagnosis");
    }
    #[test]
    fn publication_cursor_rejects_oversize_or_invalid_pointers() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let pointer = dir.path().join("CURRENT.json");
        fs::write(&pointer, vec![b' '; MAX_POINTER as usize + 1]).unwrap();
        assert!(store.current_generation().is_err());
        for file in [
            "../escape.xsi",
            "generation-/escape.xsi",
            "generation-a\0.xsi",
            "generation-a:stream.xsi",
        ] {
            let bytes = serde_json::to_vec(&Pointer {
                version: 1,
                file: file.into(),
                generation: 9,
                history: Vec::new(),
            })
            .unwrap();
            fs::write(&pointer, bytes).unwrap();
            assert!(store.current_generation().is_err(), "{file:?}");
        }
    }
    #[cfg(unix)]
    #[test]
    fn pointer_and_lock_symlinks_are_errors_not_absence() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        fs::write(&target, b"synthetic").unwrap();
        let store = Store::open(dir.path().join("store")).unwrap();
        symlink(&target, store.directory().join("CURRENT.json")).unwrap();
        assert!(store.has_snapshot().is_err());
        assert!(store.current_generation().is_err());
        assert!(store.load().is_err());
        symlink(&target, store.directory().join("writer.lock")).unwrap();
        assert!(store.publish(&index(1)).is_err());
        assert_eq!(fs::read(target).unwrap(), b"synthetic");
    }
}
