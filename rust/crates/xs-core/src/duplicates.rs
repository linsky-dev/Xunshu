//! 已授权本地文件的同名与相同内容筛选。

use crate::{operations, FileRecord, Index, SearchHit, SearchOptions, SearchResponse};
use anyhow::{ensure, Result};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    io::Read,
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};
use xs_platform::{FileRevision, Settings};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Name,
    Hash,
}

impl Mode {
    pub fn from_query(input: &str) -> Result<Option<Self>> {
        let Some((key, value)) = input.trim().split_once(':') else {
            return Ok(None);
        };
        if !key.eq_ignore_ascii_case("dupe") {
            return Ok(None);
        }
        match value.trim().to_ascii_lowercase().as_str() {
            "" | "name" => Ok(Some(Self::Name)),
            "hash" => Ok(Some(Self::Hash)),
            _ => anyhow::bail!("查重条件应为 dupe:、dupe:name 或 dupe:hash"),
        }
    }
}

#[derive(PartialEq, Eq, Hash)]
enum Key {
    Name(String),
    Digest([u8; 32]),
}

/// 筛选全索引，再分页输出。超时明确报错，避免把未检查样本当成不存在。
pub fn search(
    dir: &Path,
    index: &Index,
    mode: Mode,
    options: &SearchOptions,
    cancel: Option<&AtomicBool>,
) -> Result<SearchResponse> {
    ensure!(
        (1..=1000).contains(&options.limit),
        "查重分页应为 1–1000 项"
    );
    let start = Instant::now();
    let budget = Duration::from_millis(options.time_budget_ms);
    let check = || -> Result<()> {
        ensure!(
            !cancel.is_some_and(|flag| flag.load(Ordering::Acquire)),
            "查重已取消"
        );
        ensure!(
            start.elapsed() < budget,
            "查重超时，可增大查询时间预算后重试"
        );
        Ok(())
    };
    let settings_path = operations::settings_path(dir);
    let revision = FileRevision::at_path(&settings_path)?;
    let settings = Settings::load(&settings_path)?;
    operations::validate_index_scope(index, &settings)?;
    let eligible = |record: &FileRecord| !record.is_dir && record.source == "local";
    let sizes = match mode {
        Mode::Name => HashMap::new(),
        Mode::Hash => {
            let mut sizes = HashMap::<u64, u32>::new();
            for record in index.records() {
                check()?;
                if eligible(&record) {
                    let count = sizes.entry(record.size).or_default();
                    *count = (*count + 1).min(2);
                }
            }
            sizes
        }
    };
    let mut groups = HashMap::<Key, Vec<SearchHit>>::new();
    let mut examined = 0;
    let mut skipped = false;
    for (id, record) in (0_u32..).zip(index.records()) {
        check()?;
        if !eligible(&record) || (mode == Mode::Hash && sizes.get(&record.size) != Some(&2)) {
            continue;
        }
        let Some(name) = Path::new(&record.path)
            .file_name()
            .and_then(|name| name.to_str())
        else {
            skipped = true;
            continue;
        };
        if !settings.allows_filename(Path::new(&record.path), false)? {
            continue;
        }
        examined += 1;
        let key = match mode {
            Mode::Name => Key::Name(xs_query::fold(name)),
            Mode::Hash => {
                let Some(revision) = index.record_revision(id)? else {
                    skipped = true;
                    continue;
                };
                let Some(digest) = hash_current(Path::new(&record.path), revision, &check)? else {
                    skipped = true;
                    continue;
                };
                Key::Digest(digest)
            }
        };
        groups.entry(key).or_default().push(SearchHit {
            id,
            name: name.to_owned(),
            path: record.path,
            size: record.size,
            modified: record.modified,
            is_dir: false,
            source: record.source,
            score: 0,
        });
    }
    let mut hits = groups
        .into_values()
        .filter(|group| group.len() > 1)
        .flatten()
        .collect::<Vec<_>>();
    hits.sort_unstable_by(|a, b| {
        b.modified
            .cmp(&a.modified)
            .then(a.path.cmp(&b.path))
            .then(a.id.cmp(&b.id))
    });
    ensure!(
        FileRevision::at_path(&settings_path)? == revision,
        "查重期间收录设置已改变"
    );
    check()?;
    let total = hits.len();
    let coverage_complete = index.coverage_complete() && !skipped;
    Ok(SearchResponse {
        generation: index.generation(),
        results: hits
            .into_iter()
            .skip(options.offset)
            .take(options.limit)
            .collect(),
        total,
        complete: coverage_complete,
        total_relation: if coverage_complete {
            "exact"
        } else {
            "lower_bound"
        }
        .into(),
        candidate_count: examined,
        candidate_count_exact: !skipped,
        examined,
        elapsed_ms: start.elapsed().as_secs_f64() * 1000.0,
        index_entries: index.len(),
        coverage_complete,
        version_page: None,
    })
}

fn hash_current(
    path: &Path,
    expected: FileRevision,
    check: &impl Fn() -> Result<()>,
) -> Result<Option<[u8; 32]>> {
    let Ok(file) = xs_platform::open_local_read_preserve_atime(path) else {
        return Ok(None);
    };
    if FileRevision::from_file(&file).ok() != Some(expected) {
        return Ok(None);
    }
    let mut input = (&file).take(expected.size.saturating_add(1));
    let mut hash = Sha256::new();
    let mut count = 0;
    let mut buffer = [0; 64 * 1024];
    loop {
        check()?;
        match input.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => {
                count += n as u64;
                hash.update(&buffer[..n]);
            }
            Err(_) => return Ok(None),
        }
    }
    Ok((count == expected.size
        && FileRevision::from_file(&file).ok() == Some(expected)
        && FileRevision::at_path(path).ok() == Some(expected))
    .then(|| hash.finalize().into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_and_hash_duplicates_are_distinct_and_exclude_stale_objects() -> Result<()> {
        let fixture = tempfile::tempdir()?;
        let data = fixture.path().join("data");
        let docs = fixture.path().join("docs");
        std::fs::create_dir_all(docs.join("a"))?;
        std::fs::create_dir_all(docs.join("b"))?;
        std::fs::write(docs.join("a/报告.txt"), b"matching-one")?;
        std::fs::write(docs.join("b/报告.txt"), b"matching-two")?;
        let copy = docs.join("b/另一份.txt");
        std::fs::write(&copy, b"matching-one")?;
        let settings = Settings {
            roots: vec![xs_platform::Scope::new(docs.to_str().unwrap())],
            ..Settings::default()
        };
        operations::save_settings(&data, &settings)?;
        let cancel = AtomicBool::new(false);
        operations::rebuild(&data, &cancel, |_| {})?;
        let index = operations::load_index(&data)?;
        let criteria = SearchOptions {
            limit: 1,
            ..Default::default()
        };
        let same_name = search(&data, &index, Mode::Name, &criteria, None)?;
        assert_eq!(same_name.total, 2);
        assert_eq!(same_name.results[0].name, "报告.txt");
        let same_content = search(&data, &index, Mode::Hash, &SearchOptions::default(), None)?;
        assert_eq!(same_content.total, 2);
        assert!(same_content
            .results
            .iter()
            .any(|hit| hit.name == "另一份.txt"));
        std::fs::write(copy, b"changed after indexing")?;
        let changed = search(&data, &index, Mode::Hash, &criteria, None)?;
        assert_eq!(changed.total, 0);
        assert!(!changed.coverage_complete);
        cancel.store(true, Ordering::Release);
        assert!(search(&data, &index, Mode::Hash, &criteria, Some(&cancel)).is_err());
        Ok(())
    }
}
