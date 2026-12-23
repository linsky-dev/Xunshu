//! 查询按已核验的排名分页，并将确认缺失的路径提交到有界持久队列。

use super::*;
use crate::{SearchOptions, SearchResponse};
use fs2::FileExt;
use serde::Deserialize;
use std::{
    io::{ErrorKind, Read},
    time::Duration,
};

const PROBE_BUDGET: Duration = Duration::from_millis(120);
const DENSE_REPAIR_BUDGET: Duration = Duration::from_millis(450);
const MAX_HINTS: usize = 1024;
const MAX_HINT_BYTES: usize = 1024 * 1024;
const LOCK_RETRY_BUDGET: Duration = Duration::from_millis(30);
const LOCK_RETRY_INTERVAL: Duration = Duration::from_millis(2);
const HINT_FILE: &str = "name-search-repair.json";

#[derive(Default, Serialize, Deserialize)]
struct Hints {
    scope: String,
    paths: Vec<PathBuf>,
}

/// 读取名称检索校准线索；遇到损坏、超字节上限或超条数上限时自动重置自愈，
/// 避免单次文件异常永久阻断后续缺失路径的校准修复。
fn read_hints(dir: &Path, scope: &str) -> Result<Hints> {
    let hint_path = dir.join(HINT_FILE);
    let file = match xs_platform::open_local_read(&hint_path) {
        Ok(file) => file,
        Err(xs_platform::PlatformError::Io { source, .. })
            if source.kind() == ErrorKind::NotFound =>
        {
            return Ok(Hints {
                scope: scope.to_owned(),
                paths: Vec::new(),
            });
        }
        Err(e) => return Err(e.into()),
    };
    let mut bytes = Vec::new();
    file.take((MAX_HINT_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_HINT_BYTES {
        let _ = xs_platform::remove_local_file(&hint_path);
        return Ok(Hints {
            scope: scope.to_owned(),
            paths: Vec::new(),
        });
    }
    let Ok(hints) = serde_json::from_slice::<Hints>(&bytes) else {
        let _ = xs_platform::remove_local_file(&hint_path);
        return Ok(Hints {
            scope: scope.to_owned(),
            paths: Vec::new(),
        });
    };
    if hints.paths.len() > MAX_HINTS {
        let _ = xs_platform::remove_local_file(&hint_path);
        return Ok(Hints {
            scope: scope.to_owned(),
            paths: Vec::new(),
        });
    }
    if hints.scope != scope {
        return Ok(Hints {
            scope: scope.to_owned(),
            paths: Vec::new(),
        });
    }
    Ok(hints)
}

/// 带 30ms 短重试窗口的跨进程排他锁，降低查询写线索与后台 ACK 并发碰撞导致的静默丢 ACK。
fn lock_hints(dir: &Path) -> Result<std::fs::File> {
    let file = xs_platform::open_or_create_local_lock(&dir.join("name-search-repair.lock"))?;
    let deadline = Instant::now() + LOCK_RETRY_BUDGET;
    loop {
        match file.try_lock_exclusive() {
            Ok(()) => return Ok(file),
            Err(_) if Instant::now() < deadline => {
                std::thread::sleep(LOCK_RETRY_INTERVAL);
            }
            Err(err) => return Err(err.into()),
        }
    }
}

fn write_hints(dir: &Path, hints: &Hints) -> Result<()> {
    let bytes = serde_json::to_vec(hints)?;
    ensure!(bytes.len() <= MAX_HINT_BYTES, "名称校准线索超过大小限制");
    xs_platform::atomic_write_local(&dir.join(HINT_FILE), &bytes, true)?;
    Ok(())
}

/// 返回仍属当前收录范围的绝对本地路径。后台必须再以既有通知流程复核磁盘和根身份。
pub fn load_missing_search_hints(dir: &Path) -> Result<Vec<PathBuf>> {
    let settings = load_settings(dir)?;
    let hints = read_hints(dir, &settings.scope_token()?)?;
    let allows = settings.name_filter()?;
    Ok(hints
        .paths
        .into_iter()
        .filter(|path| {
            path.is_absolute()
                && allows(path, true).unwrap_or(false)
                && !xs_platform::local_path_within(path, dir).unwrap_or(true)
        })
        .collect())
}

/// 校准完成后移除已处理线索。读改写持有跨进程锁，避免覆盖并发追加的其他路径。
pub fn ack_missing_search_hints(dir: &Path, paths: &[PathBuf]) -> Result<()> {
    if paths.is_empty() {
        return Ok(());
    }
    let scope = load_settings(dir)?.scope_token()?;
    ack_in_scope(dir, &scope, paths)
}

/// 长时间校准期间也要回收已处理的线索，避免有限队列在全盘遍历结束前一直占满。
pub(super) fn ack_in_scope(dir: &Path, scope: &str, paths: &[PathBuf]) -> Result<()> {
    if paths.is_empty() || !dir.join(HINT_FILE).is_file() {
        return Ok(());
    }
    let _lock = lock_hints(dir)?;
    let mut hints = read_hints(dir, scope)?;
    if hints.paths.is_empty() {
        return Ok(());
    }
    let count = hints.paths.len();
    let keys: HashSet<_> = paths
        .iter()
        .map(|p| dedup_path_key(&p.to_string_lossy()))
        .collect();
    hints
        .paths
        .retain(|p| !keys.contains(&dedup_path_key(&p.to_string_lossy())));
    if hints.paths.len() != count {
        ensure_current_scope(dir, scope)?;
        write_hints(dir, &hints)?;
    }
    Ok(())
}

fn remember_missing(dir: &Path, scope: &str, paths: &[PathBuf]) -> Result<()> {
    if paths.is_empty() {
        return Ok(());
    }
    let _lock = lock_hints(dir)?;
    let mut hints = read_hints(dir, scope)?;
    let mut changed = false;
    let mut keys: HashSet<_> = hints
        .paths
        .iter()
        .map(|p| dedup_path_key(&p.to_string_lossy()))
        .collect();
    for path in paths {
        let key = dedup_path_key(&path.to_string_lossy());
        if keys.insert(key) {
            // 有界 FIFO 轮转：队列满 1024 条时淘汰最老线索，确保新发现的失效文件永不被永久阻断。
            while hints.paths.len() >= MAX_HINTS {
                let evicted = hints.paths.remove(0);
                keys.remove(&dedup_path_key(&evicted.to_string_lossy()));
            }
            hints.paths.push(path.clone());
            changed = true;
        }
    }
    while hints.paths.len() > 1 && serde_json::to_vec(&hints)?.len() > MAX_HINT_BYTES {
        let evicted = hints.paths.remove(0);
        keys.remove(&dedup_path_key(&evicted.to_string_lossy()));
        changed = true;
    }
    if changed {
        ensure_current_scope(dir, scope)?;
        write_hints(dir, &hints)?;
    }
    Ok(())
}

/// 从稳定索引代次的排序前缀中剔除可靠确认已消失的记录，再按有效排名分页。
/// 同一页可分批取候选。若预算用完，返回已核验的前缀与总量下界。
pub fn search_verified_page(
    dir: &Path,
    settings: &Settings,
    options: &SearchOptions,
    cancel: Option<&AtomicBool>,
    mut search: impl FnMut(&SearchOptions) -> Result<SearchResponse>,
) -> Result<SearchResponse> {
    ensure!(
        (1..=1000).contains(&options.limit) && options.offset <= 10000,
        "limit must be 1..1000, offset <=10000"
    );
    ensure!(
        (1..=60000).contains(&options.time_budget_ms),
        "time budget must be 1..60000 ms"
    );
    if settings.root_identities.is_empty() {
        return search(options);
    }

    let start = Instant::now();
    let deadline = start + Duration::from_millis(options.time_budget_ms);
    let cancelled = || cancel.is_some_and(|c| c.load(Ordering::Relaxed));
    let allows = settings.name_filter()?;
    let mut probe = xs_platform::LocalPageProbe::default();
    let mut roots: Vec<_> = settings
        .roots
        .iter()
        .map(|scope| {
            let root = Path::new(&scope.path);
            (root, settings.root_identity(root))
        })
        .collect();
    // 同名的嵌套授权只使用最具体的根。缺失或变更身份的子根不能回退到父根删除。
    roots.sort_unstable_by_key(|(root, _)| std::cmp::Reverse(root.as_os_str().len()));

    // 多核验一条，发现死项时仍能以准确下界决定是否可翻下一页。
    let page_end = options.offset + options.limit;
    let wanted = page_end + 1;
    let mut chunk = SearchOptions {
        limit: wanted.min(1000),
        offset: 0,
        time_budget_ms: options.time_budget_ms,
    };
    let mut response = search(&chunk)?;
    let probe_start = Instant::now();
    // 首屏短时核验，用户翻页时还需复核此前排名。后续分块共享调用方的
    // 总时限和取消信号，不能用首屏的 120ms 截断每一次翻页和继续查询。
    let mut probe_deadline = if options.offset == 0 {
        deadline.min(probe_start + PROBE_BUDGET)
    } else {
        deadline
    };
    let raw_total = response.total;
    let mut hits = std::mem::take(&mut response.results);
    let mut raw_cursor = 0;
    let mut visible = 0;
    let mut missing = Vec::new();
    let mut page = Vec::new();

    loop {
        let mut probes = Vec::new();
        let mut online = HashMap::new();
        let mut prospective_visible = visible;
        for hit in hits.drain(..) {
            if prospective_visible >= wanted || Instant::now() >= probe_deadline || cancelled() {
                break;
            }
            let missing_root = (|| {
                if hit.source != "local" && !hit.source.starts_with(OFFLINE_ROOT_SOURCE_PREFIX) {
                    return None;
                }
                let path = Path::new(&hit.path);
                if !allows(path, hit.is_dir).unwrap_or(false)
                    || xs_platform::local_path_within(path, dir).unwrap_or(true)
                {
                    return None;
                }
                let (root, identity) = roots.iter().copied().find(|(root, _)| {
                    xs_platform::local_path_within(path, root).unwrap_or(false)
                })?;
                // 离线根恢复在线后，旧索引可能尚未完成来源转换。
                // 仅当旧来源与当前所有者一致且物理身份相同时才核查。
                if let Some(source_root) = hit.source.strip_prefix(OFFLINE_ROOT_SOURCE_PREFIX) {
                    if !same_path_as_scope(Path::new(source_root), root) {
                        return None;
                    }
                }
                let identity = identity?;
                if same_path_as_scope(path, root)
                    || !*online
                        .entry(root)
                        .or_insert_with(|| root_still_online(root, identity))
                {
                    return None;
                }
                let gone = matches!(
                    probe.check(path),
                    Err(xs_platform::PlatformError::Io { source, .. })
                        if matches!(source.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory)
                );
                // 此处只产生待复核线索。授权及排除目录已核实，后台删除前还会检查同名重建。
                if gone {
                    Some((root, identity))
                } else {
                    None
                }
            })();
            if missing_root.is_some() {
                // 死项密集时允许有界地继续补页。总预算也包含后续名称查询。
                probe_deadline =
                    probe_deadline.max(deadline.min(probe_start + DENSE_REPAIR_BUDGET));
            } else {
                prospective_visible += 1;
            }
            probes.push((hit, missing_root));
        }

        // 删除前再核对涉及的根。介质离线、身份不明、拒绝访问的旧记录保留。
        let mut confirmed = HashMap::new();
        raw_cursor += probes.len();
        for (hit, missing_root) in probes {
            if missing_root.is_some_and(|(root, identity)| {
                *confirmed
                    .entry(root)
                    .or_insert_with(|| root_still_online(root, identity))
            }) {
                missing.push(PathBuf::from(hit.path));
            } else {
                if (options.offset..page_end).contains(&visible) {
                    page.push(hit);
                }
                visible += 1;
            }
        }
        if visible >= wanted
            || raw_cursor >= raw_total
            || !response.candidate_count_exact
            || Instant::now() >= probe_deadline
            || cancelled()
            || raw_cursor >= 11000
        {
            break;
        }

        // 若原始索引已到最大 offset，重叠最多一批并跳过已核验前缀。
        let offset = raw_cursor.min(10000);
        let overlap = raw_cursor - offset;
        let needed = wanted - visible;
        let extra = if missing.is_empty() { 0 } else { 128 };
        let limit = (overlap + needed + extra).min(1000);
        let left = probe_deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        chunk = SearchOptions {
            limit,
            offset,
            time_budget_ms: left.as_millis().max(1) as u64,
        };
        let next = search(&chunk)?;
        response.examined = response.examined.saturating_add(next.examined);
        // 限时中断可能改变排名，不能把该批当作上一批的后续。
        if !next.candidate_count_exact
            || next.generation != response.generation
            || next.total != raw_total
            || next.relaxed != response.relaxed
            || next.results.len() <= overlap
        {
            break;
        }
        hits = next.results;
        hits.drain(..overlap);
    }

    let exhausted = raw_cursor == raw_total && response.candidate_count_exact;
    let has_page = visible >= page_end || exhausted;
    if !missing.is_empty() {
        let scope = settings.scope_token()?;
        ensure_current_scope(dir, &scope)?;
        // 查询结果可立即过滤。跨进程锁争用时后台仍可用一贯的监听和校准流程。
        if !cancelled() {
            let _ = remember_missing(dir, &scope, &missing);
        }
        response.coverage_complete = false;
    }
    if !has_page || (!missing.is_empty() && !exhausted) {
        response.complete = false;
        response.total_relation = "at_least".into();
    }
    if !missing.is_empty() {
        response.total = visible;
    }
    response.results = page;
    response.elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
    Ok(response)
}

fn root_still_online(root: &Path, identity: xs_platform::FileIdentity) -> bool {
    xs_platform::LocalPageProbe::root_identity(root).is_ok_and(|actual| actual == identity)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SearchHit;

    fn response(paths: &[(&Path, &str)]) -> SearchResponse {
        SearchResponse {
            relaxed: false,
            generation: 1,
            total: paths.len(),
            complete: true,
            total_relation: "exact".into(),
            candidate_count: paths.len(),
            candidate_count_exact: true,
            examined: paths.len(),
            elapsed_ms: 0.0,
            index_entries: paths.len(),
            coverage_complete: true,
            results: paths
                .iter()
                .enumerate()
                .map(|(id, (path, source))| SearchHit {
                    id: id as u32,
                    path: path.to_string_lossy().into_owned(),
                    name: path.file_name().unwrap().to_string_lossy().into_owned(),
                    size: 0,
                    modified: 0,
                    is_dir: false,
                    source: source.to_string(),
                    score: 1,
                })
                .collect(),
        }
    }

    fn ranked_response(paths: &[(&Path, &str)], options: &SearchOptions) -> SearchResponse {
        let start = options.offset.min(paths.len());
        let end = (start + options.limit).min(paths.len());
        let mut batch = response(&paths[start..end]);
        batch.total = paths.len();
        batch
    }

    #[test]
    fn deleted_result_is_hidden_and_persisted_but_offline_result_is_retained() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("docs");
        let offline = tmp.path().join("离线");
        let data = tmp.path().join("data");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&offline).unwrap();
        let gone = root.join("旧.txt");
        let present = root.join("新.txt");
        let other = root.join("另一份.txt");
        std::fs::write(&present, b"present").unwrap();
        let mut settings = Settings {
            roots: vec![
                xs_platform::Scope::new(root.to_string_lossy().to_string()),
                xs_platform::Scope::new(offline.to_string_lossy().to_string()),
            ],
            ..Default::default()
        };
        settings
            .set_root_identity(&root, FileRevision::at_path(&root).unwrap().identity)
            .unwrap();
        settings
            .set_root_identity(&offline, FileRevision::at_path(&offline).unwrap().identity)
            .unwrap();
        std::fs::rename(&offline, tmp.path().join("离线卷已移走")).unwrap();
        save_settings(&data, &settings).unwrap();
        let offline_doc = offline.join("仍需保留.txt");
        let paths = [
            (&gone, "local"),
            (&present, "local"),
            (&offline_doc, "local"),
            (&gone, "offline:archive"),
        ];
        let paths: Vec<_> = paths.iter().map(|(p, s)| (p.as_path(), *s)).collect();
        let result =
            search_verified_page(&data, &settings, &SearchOptions::default(), None, |opt| {
                Ok(ranked_response(&paths, opt))
            })
            .unwrap();
        assert_eq!(result.results.len(), 3);
        assert!(result
            .results
            .iter()
            .all(|hit| hit.source != "local" || Path::new(&hit.path) != gone));
        assert_eq!(
            load_missing_search_hints(&data).unwrap(),
            vec![gone.clone()]
        );
        assert_eq!(result.total, 3);
        assert!(!result.coverage_complete);
        search_verified_page(&data, &settings, &SearchOptions::default(), None, |opt| {
            Ok(ranked_response(&[(&other, "local")], opt))
        })
        .unwrap();
        ack_in_scope(&data, "previous-scope", std::slice::from_ref(&gone)).unwrap();
        assert_eq!(load_missing_search_hints(&data).unwrap().len(), 2);
        ack_missing_search_hints(&data, &[gone]).unwrap();
        assert_eq!(
            load_missing_search_hints(&data).unwrap(),
            vec![other.clone()]
        );
        ack_missing_search_hints(&data, &[other]).unwrap();
        assert!(load_missing_search_hints(&data).unwrap().is_empty());
    }

    #[test]
    fn removed_parent_chain_and_reconnected_root_snapshot_are_verified() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("docs");
        let other_root = tmp.path().join("other");
        let data = tmp.path().join("data");
        let moved = root.join("旧年度").join("材料");
        std::fs::create_dir_all(&moved).unwrap();
        std::fs::create_dir_all(&other_root).unwrap();
        let gone_local = moved.join("任免.txt");
        let gone_offline = moved.join("通知.txt");
        std::fs::write(&gone_local, b"old local file").unwrap();
        std::fs::write(&gone_offline, b"old snapshot file").unwrap();
        let gone_parent = root.join("旧年度");
        std::fs::rename(&gone_parent, root.join("新年度")).unwrap();
        // 原有目录改名后被同名普通文件取代，子路径仍须确认消失。
        std::fs::write(&gone_parent, b"replaced by a file").unwrap();
        let live = root.join("仍在.txt");
        let live_dir = root.join("新年度");
        std::fs::write(&live, b"ok").unwrap();
        let mut settings = Settings {
            roots: vec![
                xs_platform::Scope::new(root.to_string_lossy().into_owned()),
                xs_platform::Scope::new(other_root.to_string_lossy().into_owned()),
            ],
            ..Default::default()
        };
        for root_path in [&root, &other_root] {
            settings
                .set_root_identity(
                    root_path,
                    FileRevision::at_path(root_path).unwrap().identity,
                )
                .unwrap();
        }
        // 第二个卷/目录换了物理对象。既有快照须保留。
        std::fs::rename(&other_root, tmp.path().join("other-old")).unwrap();
        std::fs::create_dir_all(&other_root).unwrap();
        let replaced_root_file = other_root.join("原介质.txt");
        save_settings(&data, &settings).unwrap();
        let online_source = format!("{OFFLINE_ROOT_SOURCE_PREFIX}{}", root.display());
        let offline_source = format!("{OFFLINE_ROOT_SOURCE_PREFIX}{}", other_root.display());
        let absent_chain = root.join("已移走").join("部门").join("档案.txt");
        let paths: [(&Path, &str); 8] = [
            (&gone_local, "local"),
            (&gone_offline, &online_source),
            (&absent_chain, "local"),
            (&gone_local, "offline:manual_efu"),
            (&live, &online_source),
            (&replaced_root_file, &offline_source),
            (&live_dir, "local"),
            (&live, "local"),
        ];
        // 同页补足只显示仍然存在、离线待确认或手工载入的条目。
        let query = |paths: &[(&Path, &str)], offset| {
            search_verified_page(
                &data,
                &settings,
                &SearchOptions {
                    offset,
                    limit: 2,
                    ..Default::default()
                },
                None,
                |opts| Ok(ranked_response(paths, opts)),
            )
            .unwrap()
        };
        let first = query(&paths, 0);
        let second = query(&paths, 2);
        let third = query(&paths, 4);
        assert_eq!(first.results.len(), 2);
        assert_eq!(first.results[0].source, "offline:manual_efu");
        assert_eq!(first.results[1].path, live.to_string_lossy());
        assert_eq!(second.results.len(), 2);
        assert_eq!(second.results[0].path, replaced_root_file.to_string_lossy());
        assert_eq!(second.results[1].path, live_dir.to_string_lossy());
        assert_eq!(third.results.len(), 1);
        assert_eq!(third.results[0].path, live.to_string_lossy());
        assert!(third.complete);
        assert_eq!(third.total, 5);
        let missing: HashSet<_> = load_missing_search_hints(&data)
            .unwrap()
            .into_iter()
            .collect();
        assert_eq!(
            missing,
            [gone_local, gone_offline, absent_chain]
                .into_iter()
                .collect()
        );
    }

    #[test]
    fn hints_rotate_fifo_at_1024_and_self_heal_corrupt_file() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("docs");
        let data = tmp.path().join("data");
        std::fs::create_dir_all(&root).unwrap();
        let mut settings = Settings {
            roots: vec![xs_platform::Scope::new(root.to_string_lossy().to_string())],
            ..Default::default()
        };
        settings
            .set_root_identity(&root, FileRevision::at_path(&root).unwrap().identity)
            .unwrap();
        save_settings(&data, &settings).unwrap();
        let scope = settings.scope_token().unwrap();

        // 1. 写入 1100 条缺失路径，FIFO 轮转保留最新 1024 条而非卡死在旧 256 上限
        let batch: Vec<PathBuf> = (0..1100)
            .map(|i| root.join(format!("gone_{i:04}.txt")))
            .collect();
        remember_missing(&data, &scope, &batch).unwrap();
        let loaded = load_missing_search_hints(&data).unwrap();
        assert_eq!(loaded.len(), MAX_HINTS);
        assert_eq!(loaded.first().unwrap(), &root.join("gone_0076.txt"));
        assert_eq!(loaded.last().unwrap(), &root.join("gone_1099.txt"));

        // 2. 再追加 5 条时继续淘汰最老记录，新记录必然落盘
        let extra: Vec<PathBuf> = (1100..1105)
            .map(|i| root.join(format!("gone_{i:04}.txt")))
            .collect();
        remember_missing(&data, &scope, &extra).unwrap();
        let loaded2 = load_missing_search_hints(&data).unwrap();
        assert_eq!(loaded2.len(), MAX_HINTS);
        assert_eq!(loaded2.first().unwrap(), &root.join("gone_0081.txt"));
        assert_eq!(loaded2.last().unwrap(), &root.join("gone_1104.txt"));

        // 3. 损坏/超限线索文件自动重置自愈
        std::fs::write(data.join(HINT_FILE), b"{not-valid-json").unwrap();
        assert!(load_missing_search_hints(&data).unwrap().is_empty());
        let healed_path = root.join("healed.txt");
        remember_missing(&data, &scope, std::slice::from_ref(&healed_path)).unwrap();
        assert_eq!(load_missing_search_hints(&data).unwrap(), vec![healed_path]);
    }

    #[test]
    fn later_page_retains_rank_when_second_chunk_exceeds_preview_budget() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("docs");
        std::fs::create_dir_all(&root).unwrap();
        let mut settings = Settings {
            roots: vec![xs_platform::Scope::new(root.to_string_lossy().into_owned())],
            ..Default::default()
        };
        settings
            .set_root_identity(&root, FileRevision::at_path(&root).unwrap().identity)
            .unwrap();
        let files: Vec<_> = (0..1220).map(|i| root.join(format!("{i}.txt"))).collect();
        let paths: Vec<_> = files
            .iter()
            .map(|p| (p.as_path(), "offline:archive"))
            .collect();
        let opts = SearchOptions {
            offset: 1000,
            limit: 200,
            time_budget_ms: 2500,
        };
        let result = search_verified_page(&tmp.path().join("data"), &settings, &opts, None, |o| {
            if o.offset > 0 {
                std::thread::sleep(PROBE_BUDGET + Duration::from_millis(10));
            }
            Ok(ranked_response(&paths, o))
        })
        .unwrap();
        assert_eq!(result.total, 1220);
        assert_eq!(result.results.len(), 200);
        assert_eq!(result.results[0].name, "1000.txt");
        assert_eq!(result.results[199].name, "1199.txt");
    }

    #[test]
    fn pages_skip_300_missing_paths_without_skipping_or_repeating_survivors() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("docs");
        let data = tmp.path().join("data");
        std::fs::create_dir_all(&root).unwrap();
        let mut settings = Settings {
            roots: vec![xs_platform::Scope::new(root.to_string_lossy().to_string())],
            ..Default::default()
        };
        settings
            .set_root_identity(&root, FileRevision::at_path(&root).unwrap().identity)
            .unwrap();
        save_settings(&data, &settings).unwrap();

        // 存活结果在失效段中有交错，同时跨过三个窗口和两个分页边界。
        let mut ranked = Vec::new();
        let mut survivors = Vec::new();
        for n in 0..50 {
            if n < 15 {
                ranked.extend((0..20).map(|i| root.join(format!("dead_{n:03}_{i:03}.txt"))));
            }
            let path = root.join(format!("live_{n:03}.txt"));
            std::fs::write(&path, b"ok").unwrap();
            survivors.push(path.clone());
            ranked.push(path);
        }
        let candidates: Vec<_> = ranked.iter().map(|p| (p.as_path(), "local")).collect();
        let page = |offset| {
            search_verified_page(
                &data,
                &settings,
                &SearchOptions {
                    limit: 20,
                    offset,
                    ..Default::default()
                },
                None,
                |opt| Ok(ranked_response(&candidates, opt)),
            )
            .unwrap()
        };
        for offset in [0, 20, 40] {
            let result = page(offset);
            let returned: Vec<_> = result
                .results
                .iter()
                .map(|h| PathBuf::from(&h.path))
                .collect();
            assert_eq!(returned, survivors[offset..(offset + 20).min(50)]);
            assert!(!result.coverage_complete);
            if offset == 40 {
                assert_eq!(result.total, 50);
                assert!(result.complete);
            } else {
                assert!(result.total > offset + 20, "首两页保留下一页下界");
                assert!(!result.complete);
            }
        }
        assert_eq!(load_missing_search_hints(&data).unwrap().len(), 300);

        // 线索不作为否定缓存。文件重新出现时立即回到正确位置。
        std::fs::write(&ranked[0], b"restored").unwrap();
        assert_eq!(Path::new(&page(0).results[0].path), ranked[0]);
    }

    #[test]
    fn lock_hints_retries_short_contention_instead_of_dropping_ack() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let holder =
            xs_platform::open_or_create_local_lock(&data.join("name-search-repair.lock")).unwrap();
        holder.try_lock_exclusive().unwrap();
        let dir_clone = data.clone();
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(8));
            drop(holder);
        });
        let acquired = lock_hints(&dir_clone);
        handle.join().unwrap();
        assert!(acquired.is_ok(), "短锁冲突应在 30ms 重试窗口内成功获取锁");
    }
}
