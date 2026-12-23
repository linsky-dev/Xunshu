use std::{fs, path::Path, sync::atomic::AtomicBool};
use xs_content::{
    content_status_summary, list_dead_letters, prune_missing_content, prune_missing_content_step,
    rebuild_resilient, remove_missing_files, take_content_stale_hints, upsert_files, BuildOptions,
    ContentReader, SearchOptions,
};
use xs_platform::{FileRevision, Scope, Settings};

fn sandbox() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("xunshu-ingest-test-")
        .tempdir_in(std::env::current_dir().unwrap())
        .unwrap()
}

fn worker() -> &'static Path {
    Path::new(env!("CARGO_BIN_EXE_xs-content-worker"))
}

fn setup(data: &Path, roots: &[&Path]) -> Settings {
    let settings = Settings {
        content_enabled: true,
        content_roots: roots
            .iter()
            .map(|root| Scope::new(root.to_str().unwrap()))
            .collect(),
        ..Settings::default()
    };
    settings.save(data.join("settings.json")).unwrap();
    settings
}

#[test]
fn enabling_ocr_unlocks_its_backfill_before_any_new_publication() {
    let temp = sandbox();
    let data = temp.path().join("db");
    let root = temp.path().join("docs");
    fs::create_dir(&root).unwrap();
    let mut settings = setup(&data, &[&root]);
    let scan = root.join("扫描.png");
    let old_text = root.join("旧正文.txt");
    fs::write(&scan, "只验证调度状态").unwrap();
    fs::write(&old_text, "旧库正文必须仍可搜索").unwrap();
    let cancel = AtomicBool::new(false);
    upsert_files(
        &data,
        worker(),
        &[scan.clone(), old_text],
        &BuildOptions::default(),
        &cancel,
    )
    .unwrap();
    let mut reader = ContentReader::new(&data);
    let search_options = SearchOptions::default();
    let prior = reader.search("仍可搜索", &search_options, &cancel).unwrap();
    assert_eq!(prior.hits.len(), 1);
    assert!(xs_content::ocr_upgrade_paths(&data, 8).unwrap().is_empty());

    let db = rusqlite::Connection::open(data.join("content_v2.db")).unwrap();
    let previously_failed = root.join("大扫描.pdf");
    let healthy = root.join("邮件.mhtml");
    for (file, ext) in [(&previously_failed, "pdf"), (&healthy, "mhtml")] {
        db.execute(
            "INSERT INTO documents(path, revision, ext, text_revision) VALUES (?1, '{}', ?2, 1)",
            (file.to_str().unwrap(), ext),
        )
        .unwrap();
    }
    db.execute(
        "INSERT INTO dead_letters(path, reason_code, error, failed_at)
         VALUES (?1, 'timeout', '旧超时', 1)",
        [previously_failed.to_str().unwrap()],
    )
    .unwrap();

    settings.ocr_enabled = true;
    settings.save(data.join("settings.json")).unwrap();
    let status = content_status_summary(&data).unwrap().unwrap();
    assert_eq!(status.generation, prior.generation);
    assert!(xs_content::validate_response(&data, &prior).is_err());
    for _ in 0..2 {
        let live = reader.search("仍可搜索", &search_options, &cancel).unwrap();
        assert_eq!(live.hits.len(), 1);
        assert_eq!(live.generation, prior.generation);
        xs_content::validate_response(&data, &live).unwrap();
    }
    // 无须打开 OCR 工作进程或发布新正文代次，就可以发现应处理的第一批文件。
    let pending = xs_content::ocr_upgrade_paths(&data, 2).unwrap();
    assert_eq!(pending, vec![scan, healthy]);

    let other = temp.path().join("other");
    fs::create_dir(&other).unwrap();
    settings.content_roots = vec![Scope::new(other.to_str().unwrap())];
    settings.save(data.join("settings.json")).unwrap();
    assert!(xs_content::ocr_upgrade_paths(&data, 8).unwrap().is_empty());
    assert!(reader.search("仍可搜索", &search_options, &cancel).is_err());
}

#[test]
fn deleted_folder_lookup_includes_dead_letters_and_exact_descendants() {
    let temp = sandbox();
    let data = temp.path().join("db");
    let root = temp.path().join("docs");
    let folder = root.join("Meeting%_");
    let sibling_dir = root.join("MeetingAB");
    fs::create_dir_all(&folder).unwrap();
    fs::create_dir_all(&sibling_dir).unwrap();
    setup(&data, &[&root]);
    let paths = [
        folder.join("普通正文.txt"),
        folder.join("未识别.png"),
        sibling_dir.join("其他会议.txt"),
    ];
    for path in &paths {
        fs::write(path, "正文识别测试文本").unwrap();
    }
    upsert_files(
        &data,
        worker(),
        &paths,
        &BuildOptions::default(),
        &AtomicBool::new(false),
    )
    .unwrap();
    for path in &paths[..2] {
        fs::remove_file(path).unwrap();
    }
    fs::remove_dir(&folder).unwrap();
    #[cfg(windows)]
    let folder = root.join("meeting%_");
    let mut indexed = xs_content::indexed_content_children(&data, &folder, 16).unwrap();
    indexed.sort();
    let mut expected = paths[..2].to_vec();
    expected.sort();
    assert_eq!(indexed, expected);
    assert_eq!(
        xs_content::indexed_content_children(&data, &folder, 1)
            .unwrap()
            .len(),
        1
    );
    let old = content_status_summary(&data).unwrap().unwrap();
    let cancel = AtomicBool::new(false);
    let published = xs_content::remove_missing_files(&data, &paths, &cancel).unwrap();
    assert_eq!(published, Some(old.generation + 1));
    assert!(xs_content::indexed_content_children(&data, &folder, 16)
        .unwrap()
        .is_empty());
    let new = content_status_summary(&data).unwrap().unwrap();
    assert_eq!(new.documents, 1);
    assert_eq!(new.dead_letters_total, 0);
    assert_eq!(
        xs_content::remove_missing_files(&data, &paths, &cancel).unwrap(),
        None
    );
}

#[test]
fn recently_modified_document_survives_a_flood_of_old_imports() {
    let temp = sandbox();
    let data = temp.path().join("db");
    let docs = temp.path().join("docs");
    fs::create_dir(&docs).unwrap();
    setup(&data, &[&docs]);
    let live = docs.join("实时保存.txt");
    fs::write(&live, "实时正文").unwrap();
    upsert_files(
        &data,
        worker(),
        std::slice::from_ref(&live),
        &BuildOptions::default(),
        &AtomicBool::new(false),
    )
    .unwrap();
    let db = rusqlite::Connection::open(data.join("content_v2.db")).unwrap();
    db.execute_batch(
        "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<1000)
         INSERT INTO documents(path, revision, modified_secs) SELECT 'older-'||i, '{}', 1 FROM n;",
    )
    .unwrap();
    let hints = xs_content::recent_name_hints(&data).unwrap();
    assert_eq!(hints.first(), Some(&live));
    assert!(hints.len() <= 512);
}

#[test]
fn empty_body_is_accounted_for_until_text_appears() {
    let temp = sandbox();
    let data = temp.path().join("db");
    let root = temp.path().join("docs");
    fs::create_dir(&root).unwrap();
    setup(&data, &[&root]);
    let file = root.join("空白.txt");
    fs::write(&file, "").unwrap();
    let cancel = AtomicBool::new(false);
    let options = BuildOptions::default();
    let mut session = xs_content::DurableIngest::new(&data, worker(), &options, &cancel);
    let paths = std::slice::from_ref(&file);
    session.upsert(paths).unwrap();
    assert_eq!(list_dead_letters(&data).unwrap().len(), 1);
    fs::write(&file, "已补回可检索文字").unwrap();
    assert_eq!(session.upsert(paths).unwrap().documents, 1);
    assert!(list_dead_letters(&data).unwrap().is_empty());
}

#[test]
fn durable_session_releases_lock_repairs_old_text_and_rechecks_scope() {
    let temp = sandbox();
    let data = temp.path().join("db");
    let root = temp.path().join("docs");
    fs::create_dir(&root).unwrap();
    setup(&data, &[&root]);
    let file = root.join("旧页.txt");
    let live = root.join("新文.txt");
    fs::write(&file, "<title>标题回填词</title>").unwrap();
    fs::write(&live, "前台新增独有词").unwrap();
    let cancel = AtomicBool::new(false);
    let options = BuildOptions::default();
    let mut session = xs_content::DurableIngest::new(&data, worker(), &options, &cancel);
    let files = std::slice::from_ref(&file);
    assert_eq!(session.upsert(files).unwrap().documents, 1);
    let db = rusqlite::Connection::open(data.join("content_v2.db")).unwrap();
    db.execute("UPDATE documents SET text_revision=0", [])
        .unwrap();
    let fast = upsert_files(&data, worker(), &[live], &options, &cancel).unwrap();
    let fixed = session.upsert(files).unwrap();
    assert!(fixed.published && fixed.generation > fast.generation);
    assert_eq!(fixed.reused_documents, 0);
    let again = session.upsert(files).unwrap();
    assert_eq!(again.reused_documents, 1);
    assert_eq!(again.generation, fixed.generation);
    let other = temp.path().join("other");
    fs::create_dir(&other).unwrap();
    setup(&data, &[&other]);
    assert!(session.upsert(files).is_err());
}

#[test]
fn path_batch_does_not_scan_other_files_and_noop_keeps_generation() {
    let tmp = sandbox();
    let data = tmp.path().join("app");
    let docs = tmp.path().join("docs");
    fs::create_dir(&docs).unwrap();
    setup(&data, &[&docs]);

    let first = docs.join("甲.txt");
    let second = docs.join("乙.txt");
    let unsupported = docs.join("原始格式.custom");
    let corrupt = docs.join("损坏.docx");
    fs::write(&first, "首个正常文档 MARKERA").unwrap();
    fs::write(&second, "未送入本批的旁路样本 MARKERB").unwrap();
    fs::write(&unsupported, b"sample").unwrap();
    fs::write(&corrupt, b"not a docx").unwrap();

    let opts = BuildOptions::default();
    let cancel = AtomicBool::new(false);
    let paths = [first.clone(), unsupported, corrupt.clone(), first];
    let first = upsert_files(&data, worker(), &paths, &opts, &cancel).unwrap();
    assert!(first.published);
    assert_eq!(first.enumerated_files, 3);
    assert_eq!(
        (first.documents, first.unsupported, first.failed),
        (1, 1, 1)
    );
    assert_eq!(first.all_failed_paths[0].0, corrupt.to_str().unwrap());

    let mut reader = ContentReader::new(&data);
    let query = SearchOptions::default();
    assert_eq!(
        reader
            .search("MARKERA", &query, &cancel)
            .unwrap()
            .hits
            .len(),
        1
    );
    assert!(reader
        .search("MARKERB", &query, &cancel)
        .unwrap()
        .hits
        .is_empty());

    let same = upsert_files(&data, worker(), &paths, &opts, &cancel).unwrap();
    assert!(!same.published);
    assert_eq!(same.generation, first.generation);
    assert_eq!(same.reused_documents, 1);
    assert_eq!(list_dead_letters(&data).unwrap().len(), 1);
}

#[test]
fn partial_enumeration_publishes_readable_files_and_keeps_unseen_documents() {
    let tmp = sandbox();
    let data = tmp.path().join("app");
    let root_a = tmp.path().join("root_a");
    let root_b = tmp.path().join("root_b");
    fs::create_dir(&root_a).unwrap();
    fs::create_dir(&root_b).unwrap();
    setup(&data, &[&root_a, &root_b]);

    let gone_a = root_a.join("旧甲.txt");
    fs::write(&gone_a, "合成旧索引甲 OLDROOTA").unwrap();
    fs::write(root_b.join("旧乙.txt"), "合成离线索引乙 OLDROOTB").unwrap();
    let cancel = AtomicBool::new(false);
    let options = BuildOptions::default();
    let initial = rebuild_resilient(&data, worker(), &options, &cancel).unwrap();
    assert!(initial.published && initial.complete);

    fs::remove_file(&gone_a).unwrap();
    let offline = tmp.path().join("root_b_offline");
    fs::rename(&root_b, &offline).unwrap();
    fs::write(root_a.join("新甲.txt"), "合成新索引甲 NEWROOTA").unwrap();
    let partial = rebuild_resilient(&data, worker(), &options, &cancel).unwrap();
    assert!(partial.published && !partial.complete, "{partial:?}");
    assert!(partial.failed > 0);
    assert_eq!(content_status_summary(&data).unwrap().unwrap().documents, 3);
    let mut reader = ContentReader::new(&data);
    assert_eq!(
        reader
            .search("NEWROOTA", &SearchOptions::default(), &cancel)
            .unwrap()
            .hits
            .len(),
        1
    );
    reader.release();

    let trimmed = prune_missing_content(
        &data,
        std::slice::from_ref(&root_a),
        std::slice::from_ref(&root_b),
        &cancel,
    )
    .unwrap();
    assert!(trimmed.published && trimmed.complete);
    assert_eq!(content_status_summary(&data).unwrap().unwrap().documents, 2);
    let nothing =
        prune_missing_content(&data, std::slice::from_ref(&root_a), &[root_b], &cancel).unwrap();
    assert!(!nothing.published);
    assert_eq!(nothing.generation, trimmed.generation);

    // 缺少该根的文件列表也能立即清理撤权数据。
    setup(&data, &[&root_a]);
    let revoked = prune_missing_content(&data, &[], &[], &cancel).unwrap();
    assert!(revoked.published && revoked.complete);
    assert_eq!(content_status_summary(&data).unwrap().unwrap().documents, 1);
}

#[test]
fn search_hints_only_confirm_missing_and_recheck_recreated_paths() {
    let temp = sandbox();
    let data = temp.path().join("db");
    let root = temp.path().join("docs");
    fs::create_dir(&root).unwrap();
    setup(&data, &[&root]);
    let stale = root.join("消失.txt");
    let changed = root.join("仍存在.txt");
    let cancel = AtomicBool::new(false);
    for path in [&stale, &changed] {
        fs::write(path, "ZXCVSTALEPHRASE").unwrap();
    }
    upsert_files(
        &data,
        worker(),
        &[stale.clone(), changed.clone()],
        &BuildOptions::default(),
        &cancel,
    )
    .unwrap();
    fs::remove_file(&stale).unwrap();
    fs::write(&changed, "合法改写的内容不能移出正文库").unwrap();

    let mut reader = ContentReader::new(&data);
    let result = reader
        .search("ZXCVSTALEPHRASE", &SearchOptions::default(), &cancel)
        .unwrap();
    assert!(result.hits.is_empty());
    assert_eq!(result.omitted_stale, 2);
    let hints = take_content_stale_hints(&data);
    assert_eq!(hints, vec![stale.clone()]);
    assert!(take_content_stale_hints(&data).is_empty());
    let before = content_status_summary(&data).unwrap().unwrap();

    fs::write(&stale, "同名文件已重新创建，等待正常增量收录").unwrap();
    assert_eq!(remove_missing_files(&data, &hints, &cancel).unwrap(), None);
    assert_eq!(
        content_status_summary(&data).unwrap().unwrap().documents,
        before.documents
    );
    fs::remove_file(&stale).unwrap();
    assert!(
        remove_missing_files(&data, &hints, &cancel)
            .unwrap()
            .unwrap()
            > before.generation
    );
    assert_eq!(
        content_status_summary(&data).unwrap().unwrap().documents,
        before.documents - 1
    );
}

#[test]
fn bounded_prune_covers_both_tables_and_preserves_replaced_nested_root() {
    let temp = sandbox();
    let data = temp.path().join("db");
    let root = temp.path().join("docs");
    let nested = root.join("99_nested");
    fs::create_dir_all(&nested).unwrap();
    let mut settings = setup(&data, &[&root, &nested]);
    for directory in [&root, &nested] {
        settings
            .set_root_identity(
                directory,
                FileRevision::at_path(directory).unwrap().identity,
            )
            .unwrap();
    }
    settings.save(data.join("settings.json")).unwrap();
    let stay = root.join("00_存在.txt");
    let gone = root.join("01_删除.txt");
    let failed = root.join("02_删除.png");
    let nested_doc = nested.join("旧卷保留.txt");
    for path in [&stay, &gone, &failed, &nested_doc] {
        fs::write(path, "仅用于合成缺失校准").unwrap();
    }
    let cancel = AtomicBool::new(false);
    upsert_files(
        &data,
        worker(),
        &[
            stay.clone(),
            gone.clone(),
            failed.clone(),
            nested_doc.clone(),
        ],
        &BuildOptions::default(),
        &cancel,
    )
    .unwrap();
    fs::remove_file(&gone).unwrap();
    fs::remove_file(&failed).unwrap();
    fs::rename(&nested, temp.path().join("offline")).unwrap();
    fs::create_dir(&nested).unwrap();
    let online = [root.clone(), nested.clone()];
    let first = prune_missing_content_step(&data, &online, &[], 1, &cancel).unwrap();
    assert!(!first.published, "第一步只能核对仍存在的首条路径");
    let second = prune_missing_content_step(&data, &online, &[], 1, &cancel).unwrap();
    assert!(second.published && second.generation > first.generation);

    let mut cycle = false;
    for _ in 0..10 {
        let step = prune_missing_content_step(&data, &online, &[], 1, &cancel).unwrap();
        if step.complete {
            cycle = true;
            break;
        }
    }
    assert!(cycle, "异常表检查也应推进至一轮完成");
    let db = rusqlite::Connection::open(data.join("content_v2.db")).unwrap();
    let mut docs = db
        .prepare("SELECT path FROM documents ORDER BY path")
        .unwrap();
    let paths = docs
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(
        paths,
        vec![stay.to_str().unwrap(), nested_doc.to_str().unwrap()]
    );
    assert!(list_dead_letters(&data).unwrap().is_empty());
}

#[test]
fn resilient_rebuild_checkpoints_multiple_batches_and_reuses_them() {
    let tmp = sandbox();
    let data = tmp.path().join("app");
    let docs = tmp.path().join("docs");
    fs::create_dir(&docs).unwrap();
    setup(&data, &[&docs]);
    for idx in 0..65 {
        fs::write(
            docs.join(format!("公文-{idx:02}.txt")),
            format!("合成连续收录样本 CHECKPOINT{idx:02}"),
        )
        .unwrap();
    }
    let cancel = AtomicBool::new(false);
    let options = BuildOptions::default();
    let first = rebuild_resilient(&data, worker(), &options, &cancel).unwrap();
    assert!(first.published && first.complete);
    assert_eq!(first.documents, 65);
    assert!(first.generation.unwrap() >= 3);

    let again = rebuild_resilient(&data, worker(), &options, &cancel).unwrap();
    assert!(!again.published && again.complete);
    assert_eq!(again.generation, first.generation);
    assert_eq!(again.reused_documents, 65);
}
