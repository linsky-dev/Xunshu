//! 检索进程只记录明确缺失的正文源，监听进程收到后重新核验再清理。

use crate::{content_db_identity, Policy};
use anyhow::Result;
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashSet, VecDeque},
    io::Read,
    path::{Path, PathBuf},
};
use xs_platform::FileIdentity;

pub(crate) const MAX_STALE_HINTS: usize = 1024;
const MAX_STALE_HINT_BYTES: usize = 1024 * 1024;
pub(crate) const HINTS_FILE: &str = "content-search-repair.json";
pub(crate) const HINTS_LOCK: &str = "content-search-repair.lock";

#[derive(Serialize, Deserialize)]
struct StaleHints {
    policy: String,
    db: FileIdentity,
    paths: VecDeque<PathBuf>,
}

fn read(dir: &Path) -> Option<StaleHints> {
    let file = xs_platform::open_local_read(&dir.join(HINTS_FILE)).ok()?;
    let mut bytes = Vec::new();
    file.take((MAX_STALE_HINT_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > MAX_STALE_HINT_BYTES {
        return None;
    }
    let hints: StaleHints = serde_json::from_slice(&bytes).ok()?;
    (hints.paths.len() <= MAX_STALE_HINTS).then_some(hints)
}

pub(crate) fn remember(dir: &Path, policy: &Policy, paths: Vec<PathBuf>) -> Result<()> {
    if paths.is_empty() {
        return Ok(());
    }
    let Some(db) = content_db_identity(dir) else {
        return Ok(());
    };
    let lock = xs_platform::open_or_create_local_lock(&dir.join(HINTS_LOCK))?;
    if FileExt::try_lock_exclusive(&lock).is_err() {
        // 不阻塞检索。独立的小步剪枝也会复核未成功写入的线索。
        return Ok(());
    }
    if content_db_identity(dir) != Some(db) {
        return Ok(());
    }
    let mut hints = read(dir)
        .filter(|hints| hints.policy == policy.token && hints.db == db)
        .unwrap_or_else(|| StaleHints {
            policy: policy.token.clone(),
            db,
            paths: VecDeque::new(),
        });
    let mut queued: HashSet<PathBuf> = hints.paths.iter().cloned().collect();
    let mut dirty = false;
    for path in paths {
        if queued.insert(path.clone()) {
            hints.paths.push_back(path);
            if hints.paths.len() > MAX_STALE_HINTS {
                if let Some(old) = hints.paths.pop_front() {
                    queued.remove(&old);
                }
            }
            dirty = true;
        }
    }
    if dirty {
        let mut bytes = serde_json::to_vec(&hints)?;
        while bytes.len() > MAX_STALE_HINT_BYTES && !hints.paths.is_empty() {
            // 路径极长时尽快收敛，避免逐条重新序列化近 1 MiB 的队列。
            hints.paths.drain(..hints.paths.len().div_ceil(2));
            bytes = serde_json::to_vec(&hints)?;
        }
        policy.verify(dir)?;
        // 提示不承担事务恢复职责，断电丢失仍可由周期复核重新发现。
        xs_platform::atomic_write_local_with_durability(
            &dir.join(HINTS_FILE),
            &bytes,
            true,
            false,
        )?;
    }
    Ok(())
}

/// 取得本策略、本数据库收集的待复核路径。提示可丢失，禁止直接作为删除依据。
pub fn take_content_stale_hints(dir: &Path) -> Vec<PathBuf> {
    let path = dir.join(HINTS_FILE);
    if xs_platform::open_local_read(&path).is_err() {
        return Vec::new();
    }
    let Ok(lock) = xs_platform::open_or_create_local_lock(&dir.join(HINTS_LOCK)) else {
        return Vec::new();
    };
    if FileExt::try_lock_exclusive(&lock).is_err() {
        return Vec::new();
    }
    let Some(hints) = read(dir) else {
        let _ = xs_platform::remove_local_file(&path);
        return Vec::new();
    };
    let Ok(policy) = Policy::load(dir) else {
        return Vec::new();
    };
    if xs_platform::remove_local_file(&path).is_err()
        || hints.policy != policy.token
        || Some(hints.db) != content_db_identity(dir)
    {
        return Vec::new();
    }
    hints.paths.into()
}
