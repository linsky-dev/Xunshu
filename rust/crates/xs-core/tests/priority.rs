#![cfg(windows)]

use std::path::Path;
use std::sync::atomic::AtomicBool;
use xs_core::{operations, persistence::Store, IndexBuilder};
use xs_platform::{Scope, Settings};

#[test]
fn short_session_flushes_sub_batch_and_failed_delivery_does_not_advance() {
    use std::sync::atomic::Ordering;
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    let root = tmp.path().join("files");
    std::fs::create_dir(&root).unwrap();
    for i in 0..300 {
        std::fs::write(root.join(format!("file-{i:04}.txt")), b"ok").unwrap();
    }
    let settings = Settings {
        roots: vec![Scope::new(root.to_str().unwrap())],
        ..Default::default()
    };
    operations::save_settings(&data, &settings).unwrap();
    let token = settings.scope_token().unwrap();
    let cancel = AtomicBool::new(false);
    operations::refresh_priority(&data, &token, &cancel).unwrap();
    let first = operations::rebuild_resilient_with_batches(
        &data,
        Some(&token),
        &cancel,
        |p| {
            if p.visited >= 128 {
                cancel.store(true, Ordering::Release);
            }
        },
        |_| Ok(()),
    )
    .unwrap();
    assert!(first.outcome.report.cancelled);
    let file = data.join("index/name-resume-v1.json");
    let saved = std::fs::read(&file).unwrap();
    cancel.store(false, Ordering::Release);
    let failed = operations::rebuild_resilient_with_batches(
        &data,
        Some(&token),
        &cancel,
        |_| {},
        |_| {
            Err(xs_platform::PlatformError::InvalidSettings(
                "模拟队列写入失败".into(),
            ))
        },
    );
    assert!(failed.is_err());
    assert_eq!(saved, std::fs::read(&file).unwrap());
    let mut n = 0;
    operations::rebuild_resilient_with_batches(
        &data,
        Some(&token),
        &cancel,
        |_| {},
        |entries| {
            n += entries.len();
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(n, 173);
    assert_eq!(operations::load_index(&data).unwrap().len(), 301);
}

#[test]
fn history_recovers_office_file_behind_cursor_without_reopening_unselected_roots() {
    use std::sync::atomic::Ordering;
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path().join("index-data");
    let first = temp.path().join("a");
    let last = temp.path().join("b");
    let nested = first.join("长期材料");
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::create_dir_all(&last).unwrap();
    let missed = nested.join("历史遗漏.PDF");
    std::fs::write(&missed, b"pdf").unwrap();
    std::fs::write(temp.path().join("外部.pdf"), b"private").unwrap();
    let settings = Settings {
        roots: vec![
            Scope::new(first.to_str().unwrap()),
            Scope::new(last.to_str().unwrap()),
        ],
        ..Default::default()
    };
    operations::save_settings(&data, &settings).unwrap();
    let token = settings.scope_token().unwrap();
    let stop = AtomicBool::new(false);
    operations::refresh_priority(&data, &token, &stop).unwrap();
    operations::rebuild_resilient_with_batches(
        &data,
        Some(&token),
        &stop,
        |_| {},
        |entries| {
            if entries.iter().any(|p| Path::new(&p.path) == missed) {
                stop.store(true, Ordering::Release);
            }
            Ok(())
        },
    )
    .unwrap();
    assert!(stop.load(Ordering::Acquire));
    stop.store(false, Ordering::Release);
    let mut found = Vec::new();
    operations::rebuild_with_history(
        &data,
        &token,
        &stop,
        |_| {},
        |_| Ok(()),
        |h| found = h,
        Vec::new,
    )
    .unwrap();
    assert_eq!(found, [missed]);
}

#[test]
fn committed_history_is_searchable_even_if_followup_stops_before_finishing() {
    use std::sync::atomic::Ordering;
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path().join("data");
    let first = temp.path().join("a");
    let last = temp.path().join("b");
    let folder = first.join("历史目录");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::create_dir(&last).unwrap();
    let missed = folder.join("正文队列外的名称.xyz");
    std::fs::write(&missed, "历史").unwrap();
    for i in 0..4300 {
        std::fs::write(last.join(format!("后续{i}.txt")), b"x").unwrap();
    }
    let settings = Settings {
        roots: vec![
            Scope::new(first.to_str().unwrap()),
            Scope::new(last.to_str().unwrap()),
        ],
        ..Default::default()
    };
    operations::save_settings(&data, &settings).unwrap();
    let token = settings.scope_token().unwrap();
    let stop = AtomicBool::new(false);
    operations::refresh_priority(&data, &token, &stop).unwrap();
    operations::rebuild_resilient_with_batches(
        &data,
        Some(&token),
        &stop,
        |_| {},
        |entries| {
            if entries.iter().any(|row| Path::new(&row.path) == missed) {
                stop.store(true, Ordering::Release);
            }
            Ok(())
        },
    )
    .unwrap();
    assert!(stop.load(Ordering::Acquire));
    let count = |q: &str| {
        operations::load_index(&data)
            .unwrap()
            .search(q, &Default::default(), None)
            .unwrap()
            .total
    };
    assert_eq!(count("正文队列外的名称"), 0);
    stop.store(false, Ordering::Release);
    let mut batches = 0;
    operations::rebuild_with_history(
        &data,
        &token,
        &stop,
        |_| {},
        |_| {
            batches += 1;
            if batches >= 2 {
                stop.store(true, Ordering::Release);
            }
            Ok(())
        },
        |_| {},
        Vec::new,
    )
    .unwrap();
    assert!(stop.load(Ordering::Acquire));
    assert_eq!(count("正文队列外的名称"), 1);
    assert_eq!(count("历史目录"), 1);
    assert!(!operations::load_index(&data).unwrap().coverage_complete());
    stop.store(false, Ordering::Release);
    operations::rebuild_with_history(&data, &token, &stop, |_| {}, |_| Ok(()), |_| {}, Vec::new)
        .unwrap();
    assert_eq!(count("正文队列外的名称"), 1);
}

#[test]
fn last_hint_is_checked_and_replaying_a_batch_does_not_duplicate_names() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    let root = tmp.path().join("files");
    let child = root.join("材料");
    std::fs::create_dir_all(&child).unwrap();
    let settings = Settings {
        roots: vec![Scope::new(root.to_str().unwrap())],
        ..Default::default()
    };
    operations::save_settings(&data, &settings).unwrap();
    let stop = AtomicBool::new(false);
    operations::refresh_priority(&data, &settings.scope_token().unwrap(), &stop).unwrap();
    let store = Store::open(data.join("index")).unwrap();
    let base = store.load().unwrap().generation();
    let mut paths: Vec<_> = (0..511)
        .map(|i| child.join(format!("旧位置{i}")).join("a"))
        .collect();
    let last = child.join("末尾新增文稿.md");
    std::fs::write(&last, "正文").unwrap();
    paths.push(last.clone());
    assert!(operations::publish_missing(&data, &settings, &store, base, &paths, &stop).unwrap());
    let mut recent = Vec::new();
    operations::refresh_priority_with_recent(
        &data,
        &settings.scope_token().unwrap(),
        &stop,
        Some(&mut recent),
    )
    .unwrap();
    assert!(recent.contains(&last));
    assert!(
        !operations::publish_missing(&data, &settings, &store, base + 1, &paths, &stop).unwrap()
    );
    assert_eq!(
        store
            .load()
            .unwrap()
            .search("末尾新增文稿", &Default::default(), None)
            .unwrap()
            .total,
        1
    );
}

#[test]
fn live_names_publish_during_a_sweep_without_accepting_scope_escape_or_duplicates() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    let root = tmp.path().join("files");
    let child = root.join("深层目录");
    std::fs::create_dir_all(&child).unwrap();
    let target = child.join("新收任免材料.txt");
    let outside = tmp.path().join("未授权.txt");
    std::fs::write(&target, b"abc").unwrap();
    std::fs::write(&outside, b"abc").unwrap();
    let settings = Settings {
        roots: vec![Scope::new(root.to_str().unwrap())],
        ..Default::default()
    };
    operations::save_settings(&data, &settings).unwrap();
    let token = settings.scope_token().unwrap();
    let stop = AtomicBool::new(false);
    operations::refresh_priority(&data, &token, &stop).unwrap();
    let store = Store::open(data.join("index")).unwrap();
    let old = store.load().unwrap().generation();
    let result = operations::rebuild_with_history(
        &data,
        &token,
        &stop,
        |_| {},
        |_| Ok(()),
        |_| {},
        || vec![target.clone(), target.clone(), outside.clone()],
    )
    .unwrap();
    assert!(result.outcome.published);
    let index = store.load().unwrap();
    assert!(index.generation() >= old + 2);
    assert_eq!(
        index
            .search("新收任免材料", &Default::default(), None)
            .unwrap()
            .total,
        1
    );
    assert_eq!(
        index
            .search("未授权", &Default::default(), None)
            .unwrap()
            .total,
        0
    );
}

#[test]
fn resume_publishes_committed_prefix_and_verifies_offline_changes_in_next_pass() {
    use std::sync::atomic::Ordering;
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    let first = tmp.path().join("A");
    let second = tmp.path().join("B");
    for root in [&first, &second] {
        std::fs::create_dir(root).unwrap();
        std::fs::write(root.join("同名材料.txt"), b"x").unwrap();
    }
    let settings = Settings {
        roots: [&first, &second]
            .into_iter()
            .map(|p| Scope::new(p.to_str().unwrap()))
            .collect(),
        ..Default::default()
    };
    operations::save_settings(&data, &settings).unwrap();
    let token = settings.scope_token().unwrap();
    let stop = AtomicBool::new(false);
    operations::refresh_priority(&data, &token, &stop).unwrap();
    let interrupted = operations::rebuild_resilient_with_batches(
        &data,
        Some(&token),
        &stop,
        |_| {},
        |_| {
            stop.store(true, Ordering::Release);
            Ok(())
        },
    )
    .unwrap();
    assert!(interrupted.outcome.report.cancelled);
    let checkpoint = data.join("index/name-resume-v1.json");
    assert!(checkpoint.is_file());
    std::fs::write(first.join("关机期间新增.txt"), b"later").unwrap();
    stop.store(false, Ordering::Release);
    let mut delivered = Vec::new();
    let restarted = operations::rebuild_resilient_with_batches(
        &data,
        Some(&token),
        &stop,
        |_| {},
        |entries| {
            delivered.extend(entries.iter().map(|item| item.path.clone()));
            Ok(())
        },
    )
    .unwrap();
    assert!(restarted.outcome.published && !restarted.outcome.report.complete);
    assert!(!checkpoint.exists());
    assert!(delivered
        .iter()
        .all(|path| std::path::Path::new(path).starts_with(&second)));
    assert_eq!(
        operations::load_index(&data)
            .unwrap()
            .search("同名材料", &Default::default(), None)
            .unwrap()
            .total,
        2
    );
    let verified =
        operations::rebuild_resilient_if_scope(&data, Some(&token), &stop, |_| {}).unwrap();
    assert!(verified.outcome.report.complete);
    let idx = operations::load_index(&data).unwrap();
    assert_eq!(
        idx.search("关机期间新增", &Default::default(), None)
            .unwrap()
            .total,
        1
    );
    assert_eq!(idx.len(), 5);
}

#[test]
fn partial_catalog_publishes_direct_files_without_claiming_full_coverage() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    let root = tmp.path().join("常用资料");
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("数字2028春季简报.pdf"), b"fixture").unwrap();
    std::fs::write(tmp.path().join("数字2028范围外.pdf"), b"outside").unwrap();
    let settings = Settings {
        roots: vec![Scope::new(root.to_str().unwrap())],
        ..Default::default()
    };
    operations::save_settings(&data, &settings).unwrap();
    let token = settings.scope_token().unwrap();
    let mut builder = IndexBuilder::new(token.clone());
    builder.set_coverage_complete(false);
    Store::open(data.join("index"))
        .unwrap()
        .publish(&builder.finish(1).unwrap())
        .unwrap();
    let stop = AtomicBool::new(false);
    assert_eq!(
        operations::refresh_priority(&data, &token, &stop)
            .unwrap()
            .0,
        1
    );
    assert_eq!(
        operations::refresh_priority(&data, &token, &stop)
            .unwrap()
            .0,
        0
    );
    let current = operations::load_index(&data).unwrap();
    let result = current
        .search("2028春季", &Default::default(), None)
        .unwrap();
    assert_eq!(result.total, 1);
    assert_eq!(current.len(), 1);
    assert!(!current.coverage_complete());
    assert!(operations::refresh_priority(&data, "old-scope", &stop).is_err());
}
