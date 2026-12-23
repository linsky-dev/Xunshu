use std::{
    fs,
    io::{Cursor, Write},
    path::{Path, PathBuf},
    sync::atomic::AtomicBool,
};
use xs_content::{rebuild, serve, validate_response, ContentReader, Location, SearchOptions};
use xs_platform::{Scope, Settings};

fn sandbox() -> tempfile::TempDir {
    let root = std::env::var_os("XS_CONTENT_TEST_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_dir().unwrap());
    tempfile::Builder::new()
        .prefix("xunshu-content-test-")
        .tempdir_in(root)
        .unwrap()
}

fn settings(dir: &Path, docs: &Path) -> Settings {
    let settings = Settings {
        content_enabled: true,
        content_roots: vec![Scope::new(docs.to_str().unwrap())],
        ..Settings::default()
    };
    settings.save(dir.join("settings.json")).unwrap();
    settings
}

fn worker() -> &'static Path {
    Path::new(env!("CARGO_BIN_EXE_xs-content-worker"))
}

fn zip(files: &[(&str, &str)]) -> Vec<u8> {
    let files: Vec<_> = files
        .iter()
        .map(|(name, body)| (*name, body.as_bytes()))
        .collect();
    zip_bytes(&files)
}

fn zip_bytes(files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut archive = zip::ZipWriter::new(Cursor::new(Vec::new()));
    for (name, text) in files {
        archive
            .start_file(*name, zip::write::SimpleFileOptions::default())
            .unwrap();
        archive.write_all(text).unwrap();
    }
    archive.finish().unwrap().into_inner()
}

#[test]
fn source_filter_applies_before_paging_and_exposes_partial_source() {
    use xs_content::ContainerScope;
    let tmp = sandbox();
    let data = tmp.path().join("app");
    let docs = tmp.path().join("docs");
    fs::create_dir_all(&docs).unwrap();
    settings(&data, &docs);
    fs::write(docs.join("独立材料.txt"), "名单核对词").unwrap();
    fs::write(
        docs.join("合订本.zip"),
        zip_bytes(&[
            ("甲/第一份.txt", "名单核对词".as_bytes()),
            ("乙/第二份.txt", "名单核对词".as_bytes()),
            ("缺页.docx", b"invalid"),
        ]),
    )
    .unwrap();
    let cancel = AtomicBool::new(false);
    rebuild(&data, worker(), &cancel).unwrap();
    let mut reader = ContentReader::new(&data);
    let mut page = |container_scope, offset| {
        reader
            .search(
                "名单核对词",
                &SearchOptions {
                    container_scope,
                    offset,
                    limit: 1,
                    ..Default::default()
                },
                &cancel,
            )
            .unwrap()
    };
    let plain = page(ContainerScope::FilesOnly, 0);
    assert_eq!(plain.indexed_total, 1);
    assert!(plain.hits[0].path.ends_with("独立材料.txt"));
    assert!(plain.hits[0].partial_warning.is_none());
    let a = page(ContainerScope::ArchivesOnly, 0);
    let b = page(ContainerScope::ArchivesOnly, 1);
    assert_eq!(a.indexed_total, 2);
    assert_eq!(b.indexed_total, 2);
    assert!(a.hits[0].partial_warning.is_some());
    assert_ne!(
        serde_json::to_value(&a.hits[0].location).unwrap(),
        serde_json::to_value(&b.hits[0].location).unwrap()
    );
}

#[test]
fn archive_gov_metadata_is_member_scoped_and_backfills_without_reading_sources() {
    use xs_content::{
        archive_member_metadata_needs_backfill, backfill_archive_member_metadata,
        diff_indexed_documents_at, find_similar_versions_at, list_gov_facets,
        list_sensitive_documents, MatchScope, SensitivityLevel,
    };
    let tmp = sandbox();
    let data = tmp.path().join("app");
    let docs = tmp.path().join("docs");
    fs::create_dir_all(&docs).unwrap();
    settings(&data, &docs);
    let old = "甲市人民政府文件\n甲政发〔2025〕9号\n关于甲市有关事项的通知\n联合调任核验词\n原档核验甲\n甲市人民政府\n2025年12月23日";
    let new = "机密 ★ 10年\n特急\n乙市人民政府文件\n乙政发〔2026〕3号\n关于乙市有关事项的通知\n联合调任核验词\n原档核验乙\n乙市人民政府\n2026年1月6日";
    let nested = zip(&[
        ("乙/关于某某等同志的通知.txt", new),
        (
            "丙/关于某某等同志的通知.txt",
            "联合调任核验词\n仅正文姓名沈沄",
        ),
    ]);
    let source = docs.join("混合年度.zip");
    fs::write(
        &source,
        zip_bytes(&[
            ("甲/关于某某等同志的通知.txt", old.as_bytes()),
            ("发文合订本.zip", &nested),
            ("损坏公文.docx", b"not an office document"),
        ]),
    )
    .unwrap();
    let cancel = AtomicBool::new(false);
    let initial = rebuild(&data, worker(), &cancel).unwrap();
    let mut reader = ContentReader::new(&data);
    let mut search =
        |text: &str, options: &SearchOptions| reader.search(text, options, &cancel).unwrap();
    let options = SearchOptions::default();
    let a = search("联合调任核验词 docdate:2025 docno:甲政发", &options);
    let b = search(
        "联合调任核验词 原档核验乙 docdate:2026 issuer:乙市 urgency:特急",
        &SearchOptions {
            match_scope: MatchScope::Document,
            ..options.clone()
        },
    );
    assert_eq!(a.indexed_total, 1);
    assert_eq!(b.indexed_total, 1);
    assert_eq!(
        b.hits[0].gov.as_ref().unwrap().doc_date.as_deref(),
        Some("2026-01-06")
    );
    assert_eq!(
        b.hits[0].gov.as_ref().unwrap().sensitivity,
        SensitivityLevel::Confidential
    );
    assert_eq!(search("原档核验甲 docdate:2026", &options).indexed_total, 0);
    assert_eq!(search("沈沄", &options).indexed_total, 1);
    assert!(search("沈沄", &options).hits[0].gov.is_none());
    assert_eq!(search("沈沄 docdate:2025", &options).indexed_total, 0);
    assert_eq!(search("secret:any", &options).indexed_total, 1);
    assert_eq!(search("secret:none", &options).indexed_total, 2);
    assert_eq!(
        search(
            "损坏公文",
            &SearchOptions {
                exclude_sensitive: true,
                ..options.clone()
            }
        )
        .indexed_total,
        0
    );
    let facets = list_gov_facets(&data).unwrap();
    assert_eq!(facets.total_documents, 4);
    assert_eq!(
        facets
            .years
            .iter()
            .map(|x| (x.value.as_str(), x.count))
            .collect::<Vec<_>>(),
        vec![("2026", 1), ("2025", 1)]
    );
    let restricted = list_sensitive_documents(&data).unwrap();
    assert_eq!(restricted.len(), 1);
    assert!(matches!(
        restricted[0].location.as_ref().unwrap(),
        Location::ArchiveEntry { entry, inner }
            if entry == "发文合订本.zip"
                && matches!(&**inner, Location::ArchiveEntry { entry, .. } if entry.starts_with("乙/"))
    ));
    let path = source.to_str().unwrap();
    let versions = find_similar_versions_at(&data, path, Some(&a.hits[0].location), 64).unwrap();
    assert_eq!(versions.len(), 2);
    assert!(versions
        .iter()
        .any(|item| item.location.is_some() && item.doc_date.as_deref() == Some("2026-01-06")));
    let diff = diff_indexed_documents_at(
        &data,
        path,
        Some(&a.hits[0].location),
        path,
        Some(&b.hits[0].location),
    )
    .unwrap();
    let diff_json = serde_json::to_string(&diff).unwrap();
    assert!(diff_json.contains("原档核验甲") && diff_json.contains("原档核验乙"));
    assert!(!diff_json.contains("沈沄"));
    drop(search);
    reader.release();

    // 模拟 R7 留存的同一份库，仍有正文和成员号但尚无成员元数据。
    let db = rusqlite::Connection::open(data.join("content_v2.db")).unwrap();
    db.execute_batch(
        "DROP TABLE archive_member_meta;
         UPDATE documents SET doc_date = '2025-12-23', issuer = '甲市人民政府'",
    )
    .unwrap();
    let count = |table: &str| {
        db.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap()
    };
    let before = (count("documents"), count("segments"), count("terms"));
    assert!(archive_member_metadata_needs_backfill(&data).unwrap());
    assert_eq!(
        reader
            .search("沈沄", &options, &cancel)
            .unwrap()
            .indexed_total,
        1
    );
    assert_eq!(
        reader
            .search("docdate:2025", &options, &cancel)
            .unwrap()
            .indexed_total,
        0
    );
    assert!(backfill_archive_member_metadata(&data, &AtomicBool::new(true)).is_err());

    // 禁止重新读取压缩包。改名会改变文件修订，搜索层必须拒绝过期命中。
    #[cfg(windows)]
    let held = {
        use std::os::windows::fs::OpenOptionsExt;
        fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&source)
            .unwrap()
    };
    #[cfg(windows)]
    assert!(fs::File::open(&source).is_err());
    let generation = backfill_archive_member_metadata(&data, &cancel)
        .unwrap()
        .unwrap();
    #[cfg(windows)]
    drop(held);
    assert!(generation > initial.generation.unwrap());
    assert_eq!(
        (count("documents"), count("segments"), count("terms")),
        before
    );
    assert_eq!(count("archive_member_meta"), 4);
    assert!(!archive_member_metadata_needs_backfill(&data).unwrap());
    assert_eq!(
        backfill_archive_member_metadata(&data, &cancel).unwrap(),
        None
    );
    assert_eq!(list_gov_facets(&data).unwrap(), facets);
    let recovered = reader
        .search("原档核验乙 docdate:2026", &options, &cancel)
        .unwrap();
    assert_eq!(recovered.generation, generation);
    assert_eq!(recovered.hits.len(), 1);
    assert_eq!(recovered.hits[0].gov.as_ref(), b.hits[0].gov.as_ref());
    fs::write(&source, b"replaced after migration").unwrap();
    let stale = reader
        .search("原档核验乙 docdate:2026", &options, &cancel)
        .unwrap();
    assert!(stale.hits.is_empty() && stale.omitted_stale > 0);
}

#[test]
fn publishing_unrelated_content_keeps_verified_hits_but_removal_invalidates_them() {
    let tmp = sandbox();
    let data = tmp.path().join("app");
    let docs = tmp.path().join("docs");
    fs::create_dir_all(&docs).unwrap();
    settings(&data, &docs);
    let file = docs.join("物料.txt");
    fs::write(&file, "稳定的核验标志").unwrap();
    let cancel = AtomicBool::new(false);
    rebuild(&data, worker(), &cancel).unwrap();
    let original = ContentReader::new(&data)
        .search("核验标志", &SearchOptions::default(), &cancel)
        .unwrap();
    assert_eq!(original.hits.len(), 1);
    fs::write(docs.join("流水.txt"), "独立变化").unwrap();
    let report = rebuild(&data, worker(), &cancel).unwrap();
    assert!(report.generation.unwrap() > original.generation);
    validate_response(&data, &original).unwrap();
    xs_content::remove_file(&data, &file).unwrap();
    assert!(file.exists());
    assert!(validate_response(&data, &original).is_err());
}

#[test]
fn zip_members_are_independent_results_and_unreadable_names_remain_searchable() {
    let tmp = sandbox();
    let data = tmp.path().join("app");
    let docs = tmp.path().join("docs");
    fs::create_dir_all(&docs).unwrap();
    settings(&data, &docs);
    fs::write(
        docs.join("年度合集.zip"),
        zip(&[
            ("甲/关于某某等同志的决定.txt", "合成选调核验 郁秋棠"),
            ("乙/关于某某等同志的决定.csv", "合成选调核验 乔初涵"),
            ("失效传真.docx", "not a docx"),
            ("代码文件示例.py", "不许提取源码密语"),
            ("../越界资料.txt", "越界资料"),
        ]),
    )
    .unwrap();
    let cancel = AtomicBool::new(false);
    rebuild(&data, worker(), &cancel).unwrap();
    let mut reader = ContentReader::new(&data);
    let mut search = |text: &str| {
        reader
            .search(text, &SearchOptions::default(), &cancel)
            .unwrap()
    };
    assert_eq!(search("代码文件示例").hits.len(), 1);
    assert_eq!(search("不许提取源码密语").indexed_total, 0);
    assert_eq!(search("合成选调核验").hits.len(), 2);
    assert_eq!(search("郁秋棠 乔初涵").indexed_total, 0);
    assert_eq!(search("合成选调核验 -郁秋棠").indexed_total, 1);
    assert_eq!(search("合成选调核验 ext:csv").hits.len(), 1);
    assert_eq!(search("合成选调核验 ext:zip").hits.len(), 2);
    assert_eq!(search("合成选调核验 ext:docx").hits.len(), 0);
    assert_eq!(search("某某等同志").hits.len(), 2);
    assert_eq!(search("越界资料").indexed_total, 0);
    assert!(search("失效传真").hits[0].snippet.contains("正文未收录"));
    let hits = search("郁秋棠").hits;
    assert!(
        matches!(&hits[0].location, Location::ArchiveEntry {entry,..} if entry.starts_with("甲/"))
    );
}

#[test]
fn upgrades_previous_dense_spreadsheet_failure_and_finds_the_last_cell() {
    use std::fmt::Write as _;
    use xs_content::{list_dead_letters, upsert_file, workbook_upgrade_paths, BuildOptions};

    let tmp = sandbox();
    let data = tmp.path().join("data");
    let docs = tmp.path().join("docs");
    fs::create_dir_all(&docs).unwrap();
    settings(&data, &docs);
    fs::write(docs.join("说明.txt"), "人员名册附件").unwrap();
    let cancel = AtomicBool::new(false);
    assert!(rebuild(&data, worker(), &cancel).unwrap().published);

    let mut sheet = String::from(
        r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData>"#,
    );
    for row in 1..=304 {
        write!(sheet, r#"<row r="{row}">"#).unwrap();
        for col in 0..28 {
            let column = if col < 26 {
                char::from(b'A' + col).to_string()
            } else {
                format!("A{}", char::from(b'A' + col - 26))
            };
            if row == 304 && col == 27 {
                write!(
                    sheet,
                    r#"<c r="{column}{row}" t="inlineStr"><is><t>海棠复核标记</t></is></c>"#
                )
                .unwrap();
            } else {
                write!(
                    sheet,
                    r#"<c r="{column}{row}"><v>{}</v></c>"#,
                    usize::from(col) * row
                )
                .unwrap();
            }
        }
        sheet.push_str("</row>");
    }
    sheet.push_str("</sheetData></worksheet>");
    let workbook = docs.join("名册.xlsx");
    fs::write(
        &workbook,
        zip(&[
            ("[Content_Types].xml", r#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/><Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/></Types>"#),
            ("_rels/.rels", r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/></Relationships>"#),
            ("xl/workbook.xml", r#"<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="人员名册" sheetId="1" r:id="rId1"/></sheets></workbook>"#),
            ("xl/_rels/workbook.xml.rels", r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/></Relationships>"#),
            ("xl/worksheets/sheet1.xml", &sheet),
        ]),
    )
    .unwrap();
    let db = rusqlite::Connection::open(data.join("content_v2.db")).unwrap();
    db.execute(
        "INSERT INTO dead_letters(path, reason_code, error, failed_at) VALUES (?1,'oversized','工作表单元格数超出抽取预算',1)",
        [workbook.to_str().unwrap()],
    )
    .unwrap();
    drop(db);
    assert_eq!(
        workbook_upgrade_paths(&data, 32).unwrap(),
        vec![workbook.clone()]
    );
    let report = upsert_file(
        &data,
        worker(),
        &workbook,
        &BuildOptions::default(),
        &cancel,
    )
    .unwrap();
    assert!(report.published, "{report:?}");
    assert!(list_dead_letters(&data).unwrap().is_empty());
    assert!(workbook_upgrade_paths(&data, 32).unwrap().is_empty());

    let response = ContentReader::new(&data)
        .search("海棠复核标记", &SearchOptions::default(), &cancel)
        .unwrap();
    assert_eq!(response.indexed_total, 1);
    let hit = &response.hits[0];
    assert!(matches!(&hit.location, Location::Cell { sheet, address }
        if sheet == "人员名册" && address.ends_with("AB304")));
    assert!(hit.snippet.contains("AB304"));
    assert!(hit
        .highlights
        .iter()
        .any(|span| &hit.snippet[span.start..span.end] == "海棠复核标记"));
}

#[test]
fn real_worker_indexes_safe_formats_and_locations() {
    let tmp = sandbox();
    let data = tmp.path().join("app");
    let docs = tmp.path().join("docs");
    fs::create_dir_all(&docs).unwrap();
    settings(&data, tmp.path());
    fs::write(docs.join("plain.txt"), "预算和會議。\n预算和会议纪要。").unwrap();
    fs::write(
        docs.join("sample.html"),
        "<html><head><title>隐藏标题</title></head><body><script>恶意脚本</script><p>可见正文</p></body></html>",
    )
    .unwrap();
    fs::write(data.join("private.txt"), "数据目录秘密").unwrap();
    fs::write(
        docs.join("sample.docx"),
        zip(&[("word/document.xml",
            r#"<w:document xmlns:w="urn:word"><w:body><w:p><w:r><w:t>文档&amp;段落</w:t></w:r></w:p></w:body></w:document>"#,
        )]),
    )
    .unwrap();
    fs::write(
        docs.join("sample.odp"),
        zip(&[(
            "content.xml",
            r#"<office:document-content xmlns:office="urn:office" xmlns:draw="urn:draw" xmlns:text="urn:text"><office:body><office:presentation><draw:page/><draw:page><text:p>第二页演示</text:p></draw:page></office:presentation></office:body></office:document-content>"#,
        )]),
    )
    .unwrap();
    fs::write(
        docs.join("sample.xlsx"),
        zip(&[
            ("[Content_Types].xml", r#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/><Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/></Types>"#),
            ("_rels/.rels", r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/></Relationships>"#),
            ("xl/workbook.xml", r#"<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="表格" sheetId="1" r:id="rId1"/></sheets></workbook>"#),
            ("xl/_rels/workbook.xml.rels", r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/></Relationships>"#),
            ("xl/worksheets/sheet1.xml", r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData><row r="3"><c r="AB3" t="inlineStr"><is><t>单元格位置</t></is></c><c r="AC3"><f>SUM(1,2)</f><v>3</v></c></row></sheetData></worksheet>"#),
        ]),
    )
    .unwrap();

    let report = rebuild(&data, worker(), &AtomicBool::new(false)).unwrap();
    assert!(report.published && report.complete, "{report:?}");
    assert_eq!(report.documents, 4);
    let mut reader = ContentReader::new(&data);
    let mut query = |text| {
        reader
            .search(text, &SearchOptions::default(), &AtomicBool::new(false))
            .unwrap()
    };
    assert_eq!(query("数据目录秘密").indexed_total, 0);
    assert_eq!(query("恶意脚本").indexed_total, 0);
    assert_eq!(query("隐藏标题").indexed_total, 0);
    assert_eq!(query("可见正文").indexed_total, 0);
    let hit = &query("文档").hits[0];
    assert_eq!(hit.location, Location::Paragraph { number: 1 });
    assert_eq!(hit.snippet, "文档&段落");
    assert_eq!(
        query("第二页演示").hits[0].location,
        Location::Slide { number: 2 }
    );
    let result = query("单元格位置");
    validate_response(&data, &result).unwrap();
    assert_eq!(
        result.hits[0].location,
        Location::Cell {
            sheet: "表格".into(),
            address: "AB3".into(),
        }
    );
    assert_eq!(
        query("SUM").hits[0].location,
        Location::Cell {
            sheet: "表格".into(),
            address: "AC3".into(),
        }
    );
    let hit = &query("会议").hits[0];
    let span = &hit.highlights[0];
    assert_eq!(&hit.snippet[span.start..span.end], "会议");
}

#[test]
fn unchanged_files_reuse_verified_segments_and_changes_are_reindexed() {
    let tmp = sandbox();
    let data = tmp.path().join("app");
    let docs = tmp.path().join("docs");
    fs::create_dir_all(&docs).unwrap();
    settings(&data, &docs);
    fs::write(docs.join("alpha.txt"), "阿尔法文档内容").unwrap();
    fs::write(docs.join("beta.txt"), "贝塔文档内容").unwrap();
    let cancel = AtomicBool::new(false);
    let first = rebuild(&data, worker(), &cancel).unwrap();
    assert!(first.published && first.complete && first.reused_documents == 0);
    let again = rebuild(&data, worker(), &cancel).unwrap();
    assert!(again.published && again.complete);
    assert_eq!(again.reused_documents, 2);
    assert_eq!(again.reused_segments, first.segments);
    fs::write(docs.join("beta.txt"), "新版贝塔文档内容更长").unwrap();
    let updated = rebuild(&data, worker(), &cancel).unwrap();
    assert!(updated.published && updated.complete);
    assert_eq!(updated.reused_documents, 1);
    let mut reader = ContentReader::new(&data);
    assert_eq!(
        reader
            .search("新版贝塔", &SearchOptions::default(), &cancel)
            .unwrap()
            .indexed_total,
        1
    );
    assert_eq!(
        reader
            .search("阿尔法", &SearchOptions::default(), &cancel)
            .unwrap()
            .indexed_total,
        1
    );
}

#[test]
fn failed_extraction_never_replaces_complete_index() {
    let tmp = sandbox();
    let data = tmp.path().join("app");
    let docs = tmp.path().join("docs");
    fs::create_dir_all(&docs).unwrap();
    settings(&data, &docs);
    fs::write(docs.join("good.txt"), "确认可用的历史正文").unwrap();
    let cancel = AtomicBool::new(false);
    let first = rebuild(&data, worker(), &cancel).unwrap();
    assert!(first.published && first.complete);
    // 畸形 DOCX 不能使原来完整可用的快照被缺文档的新快照覆盖。
    fs::write(docs.join("bad.docx"), b"this is not a ZIP package").unwrap();
    let attempted = rebuild(&data, worker(), &cancel).unwrap();
    assert!(!attempted.published);
    assert!(attempted.failed > 0);
    let mut reader = ContentReader::new(&data);
    let existing = reader
        .search("历史正文", &SearchOptions::default(), &cancel)
        .unwrap();
    assert_eq!(existing.generation, first.generation.unwrap());
    assert_eq!(existing.indexed_total, 1);
}

#[test]
fn replacement_scope_change_and_corruption_fail_closed() {
    let tmp = sandbox();
    let data = tmp.path().join("app");
    let docs = tmp.path().join("docs");
    fs::create_dir_all(&docs).unwrap();
    let mut settings = settings(&data, &docs);
    let doc = docs.join("cache.txt");
    fs::write(&doc, "原始正文").unwrap();
    let cancel = AtomicBool::new(false);
    let first = rebuild(&data, worker(), &cancel)
        .unwrap()
        .generation
        .unwrap();
    let mut reader = ContentReader::new(&data);
    let options = SearchOptions::default();
    let original = reader.search("原始", &options, &cancel).unwrap();
    validate_response(&data, &original).unwrap();

    fs::write(&doc, "更新正文").unwrap();
    assert!(validate_response(&data, &original).is_err());
    let stale = reader.search("原始", &options, &cancel).unwrap();
    assert!(stale.hits.is_empty());
    assert_eq!(stale.omitted_stale, 1);
    let next = rebuild(&data, worker(), &cancel)
        .unwrap()
        .generation
        .unwrap();
    assert_eq!(next, first + 1);
    assert_eq!(
        reader.search("更新", &options, &cancel).unwrap().hits.len(),
        1
    );
    assert!(validate_response(&data, &original).is_err());

    let cancelled = rebuild(&data, worker(), &AtomicBool::new(true)).unwrap();
    assert!(cancelled.cancelled && !cancelled.published);
    assert_eq!(
        reader.search("更新", &options, &cancel).unwrap().generation,
        next
    );
    assert!(reader
        .search("更新", &options, &AtomicBool::new(true))
        .is_err());

    settings.content_enabled = false;
    settings.save(data.join("settings.json")).unwrap();
    assert!(reader.search("更新", &options, &cancel).is_err());
    settings.content_enabled = true;
    settings.save(data.join("settings.json")).unwrap();
    let meta_file = data.join("content.meta.json");
    let mut damaged = fs::read(&meta_file).unwrap();
    let last = damaged.last_mut().unwrap();
    *last ^= 0x80;
    fs::write(&meta_file, damaged).unwrap();
    assert!(reader.search("更新", &options, &cancel).is_err());
    assert!(rebuild(&data, worker(), &cancel).unwrap().published);
    assert_eq!(
        reader.search("更新", &options, &cancel).unwrap().hits.len(),
        1
    );

    // 同步验证底层 SQLite 头部损坏同样 fail-closed 且重建可恢复
    reader.release();
    let db_file = data.join("content_v2.db");
    let mut db_bytes = fs::read(&db_file).unwrap();
    db_bytes[0..16].fill(0xFF);
    fs::write(&db_file, db_bytes).unwrap();
    assert!(reader.search("更新", &options, &cancel).is_err());
    assert!(rebuild(&data, worker(), &cancel).unwrap().published);
    assert_eq!(
        reader.search("更新", &options, &cancel).unwrap().hits.len(),
        1
    );
}

#[test]
fn resilient_build_gov_queries_incremental_diff_and_shred() {
    use xs_content::{
        diff_indexed_documents, find_similar_versions, list_dead_letters, list_gov_facets,
        list_sensitive_documents, rebuild_resilient, remove_file, shred_index, upsert_file,
        BuildOptions, DiffOp, SensitivityLevel,
    };

    let tmp = sandbox();
    let data = tmp.path().join("app");
    let docs = tmp.path().join("docs");
    fs::create_dir_all(&docs).unwrap();
    settings(&data, &docs);

    let gov_v1 = docs.join("补贴通知_v1.txt");
    let gov_v2 = docs.join("补贴通知_v2.txt");
    let secret_doc = docs.join("机密请示.txt");
    let bad_docx = docs.join("broken.docx");
    let ofd_doc = docs.join("红头.ofd");

    fs::write(
        &gov_v1,
        "杭州市人民政府文件\n杭政发[2026]15号\n特急\n\n关于2026年春季农业补贴资金申领工作的通知\n\n各区县人民政府：\n第一条 农业补贴资金将在各区县财政部门审核后开展申领。\n第二条 补贴标准为每亩100元。\n\n杭州市人民政府\n二〇二六年五月八日\n",
    )
    .unwrap();
    fs::write(
        &gov_v2,
        "杭州市人民政府文件\n杭政发[2026]16号\n特急\n\n关于2026年春季农业补贴资金申领工作的通知\n\n各区县人民政府：\n第一条 农业补贴资金将在各区县财政部门审核后开展申领。\n第二条 补贴标准为每亩150元。\n\n杭州市人民政府\n二〇二六年五月十日\n",
    )
    .unwrap();
    fs::write(
        &secret_doc,
        "机密 ★ 10年\n浙江省财政厅文件\n浙财预(2025)8号\n关于专项经费安排的请示\n2025年11月2日\n涉密预算明细如下：保密经费300万元。\n",
    )
    .unwrap();
    fs::write(&bad_docx, b"not a valid zip file").unwrap();
    fs::write(
        &ofd_doc,
        zip(&[
            (
                "OFD.xml",
                r#"<ofd:OFD xmlns:ofd="http://www.ofdspec.org/2016"><ofd:DocBody><ofd:DocRoot>Doc_0/Document.xml</ofd:DocRoot></ofd:DocBody></ofd:OFD>"#,
            ),
            (
                "Doc_0/Document.xml",
                r#"<ofd:Document xmlns:ofd="http://www.ofdspec.org/2016"><ofd:Pages><ofd:Page ID="1" BaseLoc="Pages/Page_0/Content.xml"/></ofd:Pages></ofd:Document>"#,
            ),
            (
                "Doc_0/Pages/Page_0/Content.xml",
                r#"<ofd:Page xmlns:ofd="http://www.ofdspec.org/2016"><ofd:Content><ofd:Layer ID="1"><ofd:TextObject ID="2"><ofd:TextCode>OFD版式公文补贴公示</ofd:TextCode></ofd:TextObject></ofd:Layer></ofd:Content></ofd:Page>"#,
            ),
        ]),
    )
    .unwrap();

    let cancel = AtomicBool::new(false);
    let build_opts = BuildOptions::default();
    let report = rebuild_resilient(&data, worker(), &build_opts, &cancel).unwrap();
    assert!(report.published, "{report:?}");
    assert_eq!(report.documents, 4);
    assert_eq!(report.failed, 1);

    // 1. 死信表记录损坏文件
    let dead = list_dead_letters(&data).unwrap();
    assert_eq!(dead.len(), 1);
    assert!(dead[0].path.ends_with("broken.docx"));

    // 2. 政务分面与涉密自查清单
    let facets = list_gov_facets(&data).unwrap();
    assert_eq!(facets.total_documents, 4);
    assert!(facets
        .issuers
        .iter()
        .any(|f| f.value == "杭州市人民政府" && f.count == 2));
    assert!(facets
        .years
        .iter()
        .any(|f| f.value == "2026" && f.count == 2));

    let sens = list_sensitive_documents(&data).unwrap();
    assert_eq!(sens.len(), 1);
    assert_eq!(sens[0].sensitivity, SensitivityLevel::Confidential);
    assert_eq!(sens[0].evidence.as_deref(), Some("机密 ★ 10年"));

    // 3. 高级查询语法：NEAR/N、过滤前缀、正则与 MCP 涉密屏蔽
    let mut reader = ContentReader::new(&data);
    let near_res = reader
        .search(
            "补贴 NEAR/20 申领 ext:txt docno:杭政发[2026] issuer:杭州 docdate:2026..2026 urgency:特急",
            &SearchOptions::default(),
            &cancel,
        )
        .unwrap();
    assert_eq!(near_res.indexed_total, 2);
    assert!(near_res.hits[0]
        .gov
        .as_ref()
        .is_some_and(|g| g.urgency.as_deref() == Some("特急")));
    assert!(near_res.hits[0].hit_count >= 1);
    assert!(!near_res.hits[0].all_locations.is_empty());

    let ofd_res = reader
        .search("补贴 ext:ofd", &SearchOptions::default(), &cancel)
        .unwrap();
    assert_eq!(ofd_res.indexed_total, 1);

    let regex_res = reader
        .search(r"regex:每亩150元", &SearchOptions::default(), &cancel)
        .unwrap();
    assert_eq!(regex_res.indexed_total, 1);

    // MCP 通道一键屏蔽涉密文档
    let secret_visible = reader
        .search("保密经费", &SearchOptions::default(), &cancel)
        .unwrap();
    assert_eq!(secret_visible.indexed_total, 1);
    let secret_blocked = reader
        .search(
            "保密经费",
            &SearchOptions {
                exclude_sensitive: true,
                ..SearchOptions::default()
            },
            &cancel,
        )
        .unwrap();
    assert_eq!(secret_blocked.indexed_total, 0);

    // 4. SimHash 公文版本家族与段落 Diff
    let v1_path = gov_v1.to_str().unwrap();
    let v2_path = gov_v2.to_str().unwrap();
    let similar = find_similar_versions(&data, v1_path, 12).unwrap();
    assert!(similar.iter().any(|s| s.path == v2_path), "{similar:?}");
    let diff = diff_indexed_documents(&data, v1_path, v2_path).unwrap();
    assert!(diff.contains(&DiffOp::Delete("第二条 补贴标准为每亩100元。".into())));
    assert!(diff.contains(&DiffOp::Insert("第二条 补贴标准为每亩150元。".into())));

    // 5. 单文件增量 upsert_file 与 remove_file
    let inc_file = docs.join("新增纪要.txt");
    fs::write(&inc_file, "临时会议纪要：研究量子通信试点项目。").unwrap();
    let up = upsert_file(&data, worker(), &inc_file, &build_opts, &cancel).unwrap();
    assert!(up.published && up.documents == 1);
    assert_eq!(
        reader
            .search("量子通信", &SearchOptions::default(), &cancel)
            .unwrap()
            .indexed_total,
        1
    );
    assert!(remove_file(&data, &inc_file).unwrap());
    assert_eq!(
        reader
            .search("量子通信", &SearchOptions::default(), &cancel)
            .unwrap()
            .indexed_total,
        0
    );

    // 6. 离职安全擦除 shred_index
    reader.release();
    shred_index(&data).unwrap();
    assert!(!data.join("content_v2.db").exists());
    assert!(!data.join("content.meta.json").exists());
}

#[test]
fn ipc_bounds_requests_and_resynchronizes() {
    let mut request = vec![b'!'; 96 * 1024];
    request.extend_from_slice(
        br#"
{"method":"status","id":1}
{"method":"shutdown","id":2}
"#,
    );
    let mut output = Vec::new();
    serve(Path::new("unused"), Cursor::new(request), &mut output).unwrap();
    let frames: Vec<serde_json::Value> = String::from_utf8(output)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(frames.len(), 3);
    assert_eq!(frames[0]["ok"], false);
    assert_eq!(frames[1]["result"]["protocol"], 1);
    assert_eq!(frames[2]["result"]["shutdown"], true);
}

#[cfg(target_os = "linux")]
#[test]
fn process_timeout_terminates_group_without_replacing_good_catalog() {
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, Instant};
    use xs_content::{rebuild_with_worker_options, WorkerOptions};

    let tmp = sandbox();
    let data = tmp.path().join("app");
    let docs = tmp.path().join("docs");
    fs::create_dir_all(&docs).unwrap();
    settings(&data, &docs);
    fs::write(docs.join("known.txt"), "正文保留").unwrap();
    let cancel = AtomicBool::new(false);
    let generation = rebuild(&data, worker(), &cancel)
        .unwrap()
        .generation
        .unwrap();
    let bad_worker = tmp.path().join("hang-worker");
    fs::write(
        &bad_worker,
        "#!/bin/sh\nprintf '\\014\\000\\000\\000XS-CONTENT/1'\n/bin/sleep 20\n",
    )
    .unwrap();
    fs::set_permissions(&bad_worker, fs::Permissions::from_mode(0o700)).unwrap();
    let start = Instant::now();
    let report = rebuild_with_worker_options(
        &data,
        &bad_worker,
        &WorkerOptions {
            memory_mib: 384,
            timeout_ms: 250,
        },
        &cancel,
    )
    .unwrap();
    assert!(start.elapsed() < Duration::from_secs(3));
    assert!(!report.published && report.failed == 1);
    let result = ContentReader::new(&data)
        .search("正文保留", &SearchOptions::default(), &cancel)
        .unwrap();
    assert_eq!(result.generation, generation);
    assert_eq!(result.hits.len(), 1);
}

fn build_ustar(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    for (name, data) in entries {
        let mut hdr = [0_u8; 512];
        let nb = name.as_bytes();
        hdr[..nb.len()].copy_from_slice(nb);
        hdr[100..108].copy_from_slice(b"0000644\0");
        hdr[108..116].copy_from_slice(b"0000000\0");
        hdr[116..124].copy_from_slice(b"0000000\0");
        let sz = format!("{:011o}\0", data.len());
        hdr[124..136].copy_from_slice(sz.as_bytes());
        hdr[136..148].copy_from_slice(b"00000000000\0");
        hdr[148..156].fill(b' ');
        hdr[156] = b'0';
        hdr[257..263].copy_from_slice(b"ustar\0");
        hdr[263..265].copy_from_slice(b"00");
        let sum: u64 = hdr.iter().map(|&b| u64::from(b)).sum();
        let sum_oct = format!("{sum:06o}\0 ");
        hdr[148..156].copy_from_slice(sum_oct.as_bytes());
        out.extend_from_slice(&hdr);
        out.extend_from_slice(data);
        let rem = data.len() % 512;
        if rem != 0 {
            out.extend(std::iter::repeat_n(0_u8, 512 - rem));
        }
    }
    out.extend(std::iter::repeat_n(0_u8, 1024));
    out
}

fn gzip_bytes(raw: &[u8]) -> Vec<u8> {
    use flate2::{write::GzEncoder, Compression};
    let mut enc = GzEncoder::new(Vec::new(), Compression::default());
    enc.write_all(raw).unwrap();
    enc.finish().unwrap()
}

#[test]
fn all_formats_parallel_pool_archive_entry_search_and_preview() {
    use xs_content::{
        list_dead_letters, preview_file_text, rebuild_resilient, supports_extension, BuildOptions,
    };

    for ext in [
        "tar", "gz", "tgz", "7z", "rar", "xz", "bz2", "zst", "cab", "iso", "xlsm", "xlsb", "pptm",
        "docm", "ppsx", "ET", "dps", "wpt", "ett", "dpt", "tsv", "eml",
    ] {
        assert!(supports_extension(ext, false), "办公格式 {ext}");
    }
    for ext in [
        "epub", "mht", "mhtml", "md", "html", "css", "js", "xml", "svg", "json", "yaml", "toml",
        "rs", "py", "ts", "sql", "log",
    ] {
        assert!(!supports_extension(ext, true), "非办公格式不得提取 {ext}");
    }

    let tmp = sandbox();
    let data = tmp.path().join("app");
    let docs = tmp.path().join("docs");
    fs::create_dir_all(&docs).unwrap();
    settings(&data, &docs);

    // 1. .tar
    let tar_path = docs.join("archive.tar");
    fs::write(
        &tar_path,
        build_ustar(&[("inner/tar_note.txt", "TAR归档内专项督查正文".as_bytes())]),
    )
    .unwrap();

    // 2. .tgz (.tar.gz)
    let tgz_path = docs.join("bundle.tgz");
    let tgz_tar = build_ustar(&[("notes/tgz_doc.txt", "TGZ压缩包年度总结正文".as_bytes())]);
    fs::write(&tgz_path, gzip_bytes(&tgz_tar)).unwrap();

    // 3. .log.gz（单文件文本 gzip）
    let gz_path = docs.join("service.log.gz");
    fs::write(
        &gz_path,
        gzip_bytes("2026-07-01 ERROR 网关熔断触发阈值99.5%".as_bytes()),
    )
    .unwrap();

    // 4. .epub
    let epub_path = docs.join("manual.epub");
    fs::write(
        &epub_path,
        zip(&[
            (
                "META-INF/container.xml",
                r#"<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container"><rootfiles><rootfile full-path="OEBPS/book.opf"/></rootfiles></container>"#,
            ),
            (
                "OEBPS/book.opf",
                r#"<package xmlns="http://www.idpf.org/2007/opf"><metadata xmlns:dc="http://purl.org/dc/elements/1.1/"><dc:title>寻枢电子书测试</dc:title></metadata><manifest><item id="ch1" href="ch1.xhtml" media-type="application/xhtml+xml"/></manifest><spine><itemref idref="ch1"/></spine></package>"#,
            ),
            (
                "OEBPS/ch1.xhtml",
                "<html><body><p>电子书正文：全格式离线高速检索架构。</p></body></html>",
            ),
        ]),
    )
    .unwrap();

    // 5. .mht
    let mht_path = docs.join("snapshot.mht");
    fs::write(
        &mht_path,
        concat!(
            "MIME-Version: 1.0\r\n",
            "Content-Type: multipart/related; boundary=\"MHTB\"\r\n\r\n",
            "--MHTB\r\n",
            "Content-Type: text/html; charset=utf-8\r\n",
            "Content-Transfer-Encoding: quoted-printable\r\n\r\n",
            "<html><body><p>=E7=BD=91=E9=A1=B5=E5=BD=92=E6=A1=A3MHTML=E6=AD=A3=E6=96=87</p></body></html>\r\n",
            "--MHTB--\r\n"
        ),
    )
    .unwrap();

    // 6. .json / .xml / .rs（同时凑足 >= 6 个文档触发多工作进程并行抽取池）
    let json_path = docs.join("config.json");
    fs::write(
        &json_path,
        r#"{"engine":"xs_content","standard":"GB/T 9704","quota":12580.5}"#,
    )
    .unwrap();
    let xml_path = docs.join("policy.xml");
    fs::write(
        &xml_path,
        r#"<?xml version="1.0"?><policy><item>XML配置专项核查条款</item></policy>"#,
    )
    .unwrap();
    let rs_path = docs.join("engine.rs");
    fs::write(
        &rs_path,
        "/// 并行正文管线源码标识\npub fn xs_content_parallel_marker() -> u32 { 42 }\n",
    )
    .unwrap();

    // 7. Windows 上动态使用系统 bsdtar 构造真实 .7z 归档（内含带中文路径与方括号的 .docx）及 1 个损坏 .7z
    let mut expected_docs = 2_usize;
    let mut expected_failed = 0_usize;
    let seven_z_path = docs.join("报送包.7z");
    let has_windows_7z = cfg!(windows) && Path::new(r"C:\Windows\System32\tar.exe").is_file();
    if has_windows_7z {
        let stage = tmp.path().join("stage7z");
        let sub = stage.join("附件");
        fs::create_dir_all(&sub).unwrap();
        let docx_bytes = zip(&[(
            "word/document.xml",
            r#"<w:document xmlns:w="urn:word"><w:body><w:p><w:r><w:t>七层压缩报送细则核心内容</w:t></w:r></w:p></w:body></w:document>"#,
        )]);
        fs::write(sub.join("细则[2026].docx"), docx_bytes).unwrap();
        let status = std::process::Command::new(r"C:\Windows\System32\tar.exe")
            .args([
                "--format=7zip",
                "-cf",
                seven_z_path.to_str().unwrap(),
                "-C",
                stage.to_str().unwrap(),
                "附件/细则[2026].docx",
            ])
            .status()
            .unwrap();
        assert!(status.success(), "系统 tar.exe 构造 7z 失败");
        expected_docs += 1;

        // 损坏的 .7z 应被 resilient 模式隔离到 dead_letters 而不中断其余文件
        fs::write(docs.join("corrupt.7z"), b"not a real 7z archive").unwrap();
        expected_failed += 1;
    }

    let cancel = AtomicBool::new(false);
    let report = rebuild_resilient(&data, worker(), &BuildOptions::default(), &cancel).unwrap();
    assert!(report.published, "{report:?}");
    assert_eq!(report.documents, expected_docs, "{report:?}");
    assert_eq!(report.failed, expected_failed, "{report:?}");

    let mut reader = ContentReader::new(&data);
    let opts = SearchOptions::default();

    assert_eq!(
        reader
            .search("专项督查正文", &opts, &cancel)
            .unwrap()
            .indexed_total,
        1
    );
    assert_eq!(
        reader
            .search("TGZ压缩包年度总结", &opts, &cancel)
            .unwrap()
            .indexed_total,
        1
    );
    for term in [
        "网关熔断触发阈值",
        "离线高速检索架构",
        "MHTML正文",
        "GB/T 9704",
        "12580.5",
        "专项核查条款",
        "xs_content_parallel_marker",
    ] {
        assert_eq!(
            reader.search(term, &opts, &cancel).unwrap().indexed_total,
            0,
            "不应收录 {term}"
        );
    }

    if has_windows_7z {
        // 搜索 .7z 内部 .docx 正文
        let z_hit = reader.search("七层压缩报送细则", &opts, &cancel).unwrap();
        assert_eq!(z_hit.indexed_total, 1);
        assert_eq!(
            z_hit.hits[0].location,
            Location::ArchiveEntry {
                entry: "附件/细则[2026].docx".into(),
                inner: Box::new(Location::Paragraph { number: 1 }),
            }
        );

        // 搜索 .7z 内部条目文件名（正文不含“docx”字样）也能命中并定位到 ArchiveEntry
        let by_name = reader.search("细则[2026].docx", &opts, &cancel).unwrap();
        assert_eq!(by_name.indexed_total, 1);
        assert!(matches!(
            &by_name.hits[0].location,
            Location::ArchiveEntry { entry, .. } if entry == "附件/细则[2026].docx"
        ));

        // 损坏 7z 写入死信表
        let dead = list_dead_letters(&data).unwrap();
        assert!(
            dead.iter().any(|d| d.path.ends_with("corrupt.7z")),
            "{dead:?}"
        );

        // preview_file_text 预览真实 .7z
        let preview_7z = preview_file_text(&seven_z_path, 10).unwrap();
        assert_eq!(preview_7z.len(), 1);
        assert!(matches!(
            &preview_7z[0].0,
            Location::ArchiveEntry { entry, .. } if entry == "附件/细则[2026].docx"
        ));
        assert!(preview_7z[0].1.chars().count() <= 10);
        assert!(preview_7z[0].1.starts_with("七层压缩报送"));
    }

    // 代码与电子书也不能通过正文预览接口绕过类型范围。
    assert!(preview_file_text(&epub_path, 12).is_err());
    assert!(preview_file_text(&rs_path, 64).is_err());
}

#[test]
fn docx_auxiliary_parts_are_indexed_and_recalled_5_of_5_via_fts5() {
    let tmp = sandbox();
    let data = tmp.path().join("app");
    let docs = tmp.path().join("docs");
    fs::create_dir_all(&docs).unwrap();
    settings(&data, &docs);

    let docx_path = docs.join("full_parts.docx");
    fs::write(
        &docx_path,
        zip(&[
            (
                "word/document.xml",
                r#"<w:document xmlns:w="urn:word"><w:body><w:p><w:r><w:t>正文独有标记_ALPHA_BODY</w:t></w:r></w:p></w:body></w:document>"#,
            ),
            (
                "word/header1.xml",
                r#"<w:hdr xmlns:w="urn:word"><w:p><w:r><w:t>页眉独有标记_BETA_HEADER</w:t></w:r></w:p></w:hdr>"#,
            ),
            (
                "word/footer1.xml",
                r#"<w:ftr xmlns:w="urn:word"><w:p><w:r><w:t>页脚独有标记_GAMMA_FOOTER</w:t></w:r></w:p></w:ftr>"#,
            ),
            (
                "word/footnotes.xml",
                r#"<w:footnotes xmlns:w="urn:word"><w:footnote w:id="1"><w:p><w:r><w:t>脚注独有标记_DELTA_FOOTNOTE</w:t></w:r></w:p></w:footnote></w:footnotes>"#,
            ),
            (
                "word/endnotes.xml",
                r#"<w:endnotes xmlns:w="urn:word"><w:endnote w:id="1"><w:p><w:r><w:t>尾注独有标记_EPSILON_ENDNOTE</w:t></w:r></w:p></w:endnote></w:endnotes>"#,
            ),
            (
                "word/comments.xml",
                r#"<w:comments xmlns:w="urn:word"><w:comment w:id="0"><w:p><w:r><w:t>批注独有标记_ZETA_COMMENT</w:t></w:r></w:p></w:comment></w:comments>"#,
            ),
        ]),
    )
    .unwrap();

    let cancel = AtomicBool::new(false);
    let report = rebuild(&data, worker(), &cancel).unwrap();
    assert!(report.published && report.complete, "{report:?}");
    assert_eq!(report.documents, 1);

    let mut reader = ContentReader::new(&data);
    let opts = SearchOptions::default();

    let checks = [
        ("ALPHA_BODY", Location::Paragraph { number: 1 }),
        (
            "BETA_HEADER",
            Location::ArchiveEntry {
                entry: "页眉(header1.xml)".into(),
                inner: Box::new(Location::Paragraph { number: 1 }),
            },
        ),
        (
            "GAMMA_FOOTER",
            Location::ArchiveEntry {
                entry: "页脚(footer1.xml)".into(),
                inner: Box::new(Location::Paragraph { number: 1 }),
            },
        ),
        (
            "DELTA_FOOTNOTE",
            Location::ArchiveEntry {
                entry: "脚注".into(),
                inner: Box::new(Location::Paragraph { number: 1 }),
            },
        ),
        (
            "EPSILON_ENDNOTE",
            Location::ArchiveEntry {
                entry: "尾注".into(),
                inner: Box::new(Location::Paragraph { number: 1 }),
            },
        ),
        (
            "ZETA_COMMENT",
            Location::ArchiveEntry {
                entry: "批注".into(),
                inner: Box::new(Location::Paragraph { number: 1 }),
            },
        ),
    ];

    for (marker, expected_loc) in checks {
        let res = reader.search(marker, &opts, &cancel).unwrap();
        assert_eq!(res.indexed_total, 1, "标记 {marker} 应精准召回");
        assert_eq!(res.hits[0].location, expected_loc, "标记 {marker} 定位不符");
    }
}

#[test]
fn path_prefixes_filters_lexical_regex_pagination_and_ipc_strictly() {
    let tmp = sandbox();
    let data = tmp.path().join("app");
    let docs = tmp.path().join("docs");
    let dir_a = docs.join("dir_a");
    let dir_b = docs.join("dir_b");
    let dir_a2 = docs.join("dir_a2");
    let empty_dir = docs.join("财务");
    fs::create_dir_all(&dir_a).unwrap();
    fs::create_dir_all(&dir_b).unwrap();
    fs::create_dir_all(&dir_a2).unwrap();
    fs::create_dir_all(&empty_dir).unwrap();
    settings(&data, &docs);

    let parent_file = docs.join("科室纪要.txt");
    let a1 = dir_a.join("预算1.txt");
    let a2 = dir_a.join("预算2.txt");
    let b1 = dir_b.join("台账.txt");
    let a2_sib = dir_a2.join("干扰.txt");

    fs::write(&parent_file, "父目录科室纪要：云帆台账年度汇总。").unwrap();
    fs::write(&a1, "目录A第一份：云帆台账细则一。").unwrap();
    fs::write(&a2, "目录A第二份：云帆台账细则二。").unwrap();
    fs::write(&b1, "目录B文档：云帆台账对比。").unwrap();
    fs::write(&a2_sib, "目录A2文档：云帆台账边界干扰。").unwrap();

    let cancel = AtomicBool::new(false);
    let report = rebuild(&data, worker(), &cancel).unwrap();
    assert!(report.published && report.complete, "{report:?}");
    assert_eq!(report.documents, 5);

    let mut reader = ContentReader::new(&data);
    let all = reader
        .search("云帆台账", &SearchOptions::default(), &cancel)
        .unwrap();
    assert_eq!(all.indexed_total, 5);

    // 1. 限定 dir_a 时，仅返回 dir_a 内 2 个文件，dir_b / dir_a2 / 父目录严格为 0
    let dir_a_str = dir_a.to_str().unwrap().to_owned();
    let only_a = reader
        .search(
            "云帆台账",
            &SearchOptions {
                path_prefixes: Some(vec![dir_a_str.clone()]),
                ..SearchOptions::default()
            },
            &cancel,
        )
        .unwrap();
    assert_eq!(only_a.indexed_total, 2);
    assert_eq!(only_a.hits.len(), 2);
    for hit in &only_a.hits {
        assert!(
            xs_content::path_matches_any_prefix(&hit.path, std::slice::from_ref(&dir_a_str)),
            "不应出现 dir_a 以外的结果: {}",
            hit.path
        );
    }

    // 2. 分页统计与切片同样受 path_prefixes 约束
    let page2 = reader
        .search(
            "云帆台账",
            &SearchOptions {
                offset: 1,
                limit: 1,
                path_prefixes: Some(vec![dir_a_str.clone()]),
                ..SearchOptions::default()
            },
            &cancel,
        )
        .unwrap();
    assert_eq!(page2.indexed_total, 2);
    assert_eq!(page2.hits.len(), 1);
    assert!(xs_content::path_matches_any_prefix(
        &page2.hits[0].path,
        std::slice::from_ref(&dir_a_str)
    ));

    // 3. regex: 查询同样应用 path_prefixes 过滤
    let regex_a = reader
        .search(
            "regex:云帆台账",
            &SearchOptions {
                path_prefixes: Some(vec![dir_a_str.clone()]),
                ..SearchOptions::default()
            },
            &cancel,
        )
        .unwrap();
    assert_eq!(regex_a.indexed_total, 2);
    assert!(regex_a
        .hits
        .iter()
        .all(|h| xs_content::path_matches_any_prefix(&h.path, std::slice::from_ref(&dir_a_str))));

    // 4. 限定空子目录“财务”时，indexed_total == 0 且 hits 为空（绝不漏出父目录《科室纪要》）
    let empty_str = empty_dir.to_str().unwrap().to_owned();
    let empty_res = reader
        .search(
            "云帆台账",
            &SearchOptions {
                path_prefixes: Some(vec![empty_str.clone()]),
                ..SearchOptions::default()
            },
            &cancel,
        )
        .unwrap();
    assert_eq!(empty_res.indexed_total, 0);
    assert!(empty_res.hits.is_empty());

    // 5. content-serve IPC 协议反序列化并透传 options.path_prefixes（模拟真实客户端收完响应后再发下一帧）
    struct ChannelReader {
        rx: std::sync::mpsc::Receiver<Vec<u8>>,
        buf: Vec<u8>,
        pos: usize,
    }
    impl std::io::Read for ChannelReader {
        fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
            let avail = std::io::BufRead::fill_buf(self)?;
            let n = avail.len().min(out.len());
            out[..n].copy_from_slice(&avail[..n]);
            std::io::BufRead::consume(self, n);
            Ok(n)
        }
    }
    impl std::io::BufRead for ChannelReader {
        fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
            if self.pos >= self.buf.len() {
                match self.rx.recv() {
                    Ok(next) => {
                        self.buf = next;
                        self.pos = 0;
                    }
                    Err(_) => return Ok(&[]),
                }
            }
            Ok(&self.buf[self.pos..])
        }
        fn consume(&mut self, amt: usize) {
            self.pos = (self.pos + amt).min(self.buf.len());
        }
    }
    struct LineNotifyWriter {
        line_tx: std::sync::mpsc::Sender<String>,
        pending: Vec<u8>,
    }
    impl Write for LineNotifyWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.pending.extend_from_slice(buf);
            while let Some(nl) = self.pending.iter().position(|&b| b == b'\n') {
                let raw: Vec<u8> = self.pending.drain(..=nl).collect();
                let line = String::from_utf8(raw).unwrap();
                let _ = self.line_tx.send(line);
            }
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let (req_tx, req_rx) = std::sync::mpsc::channel::<Vec<u8>>();
    let (resp_tx, resp_rx) = std::sync::mpsc::channel::<String>();
    let serve_dir = data.clone();
    let server = std::thread::spawn(move || {
        serve(
            &serve_dir,
            ChannelReader {
                rx: req_rx,
                buf: Vec::new(),
                pos: 0,
            },
            LineNotifyWriter {
                line_tx: resp_tx,
                pending: Vec::new(),
            },
        )
        .unwrap();
    });

    let send_and_recv = |req: serde_json::Value| -> serde_json::Value {
        let mut bytes = serde_json::to_vec(&req).unwrap();
        bytes.push(b'\n');
        req_tx.send(bytes).unwrap();
        let line = resp_rx.recv().unwrap();
        serde_json::from_str(&line).unwrap()
    };

    let ipc_a = send_and_recv(serde_json::json!({
        "method": "search",
        "id": 1,
        "query": "云帆台账",
        "options": { "path_prefixes": [dir_a_str] }
    }));
    assert_eq!(ipc_a["ok"], true, "{ipc_a:?}");
    assert_eq!(ipc_a["result"]["indexed_total"], 2);
    assert_eq!(ipc_a["result"]["hits"].as_array().unwrap().len(), 2);

    let ipc_empty = send_and_recv(serde_json::json!({
        "method": "search",
        "id": 2,
        "query": "云帆台账",
        "options": { "path_prefixes": [empty_str] }
    }));
    assert_eq!(ipc_empty["ok"], true, "{ipc_empty:?}");
    assert_eq!(ipc_empty["result"]["indexed_total"], 0);
    assert_eq!(ipc_empty["result"]["hits"].as_array().unwrap().len(), 0);

    let ipc_bye = send_and_recv(serde_json::json!({
        "method": "shutdown",
        "id": 3
    }));
    assert_eq!(ipc_bye["result"]["shutdown"], true, "{ipc_bye:?}");
    drop(req_tx);
    server.join().unwrap();
}

#[test]
fn long_document_tail_sensitivity_is_detected_during_indexing() {
    use xs_content::{list_sensitive_documents, SensitivityLevel};

    let tmp = sandbox();
    let data = tmp.path().join("app");
    let docs = tmp.path().join("docs");
    fs::create_dir_all(&docs).unwrap();
    settings(&data, &docs);

    let filler = "这是用于检验超长公文尾部涉密红线识别覆盖能力的常规正文填充段落。".repeat(20);
    let mut long_text = String::new();
    while long_text.len() < 280 * 1024 {
        long_text.push_str(&filler);
        long_text.push('\n');
    }
    long_text.push_str("末段附注：本件属机密 ★ 10年，严禁外传。\n");
    fs::write(docs.join("ultra_long_secret.txt"), &long_text).unwrap();

    let cancel = AtomicBool::new(false);
    let report = rebuild(&data, worker(), &cancel).unwrap();
    assert!(report.published && report.complete, "{report:?}");

    let sens = list_sensitive_documents(&data).unwrap();
    assert_eq!(sens.len(), 1, "{sens:?}");
    assert_eq!(sens[0].sensitivity, SensitivityLevel::Confidential);
    assert_eq!(sens[0].evidence.as_deref(), Some("机密 ★ 10年"));
}

fn build_test_pdf(text: Option<&str>, with_icc_image: bool, encrypted: bool) -> Vec<u8> {
    use flate2::{write::ZlibEncoder, Compression};
    use lopdf::{Dictionary, Object, Stream};

    let mut doc = lopdf::Document::with_version("1.5");
    let pages_id = doc.new_object_id();
    let mut resources = Dictionary::new();

    if with_icc_image {
        let mut icc_dict = Dictionary::new();
        icc_dict.set("N", Object::Integer(3));
        icc_dict.set("Alternate", Object::Name(b"DeviceRGB".to_vec()));
        let icc_id = doc.add_object(Stream::new(icc_dict, vec![0_u8; 16]));
        let cs_id = doc.add_object(Object::Array(vec![
            Object::Name(b"ICCBased".to_vec()),
            Object::Reference(icc_id),
        ]));
        let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
        enc.write_all(&[200_u8; 4 * 4 * 3]).unwrap();
        let compressed = enc.finish().unwrap();
        let mut img_dict = Dictionary::new();
        img_dict.set("Type", Object::Name(b"XObject".to_vec()));
        img_dict.set("Subtype", Object::Name(b"Image".to_vec()));
        img_dict.set("Width", Object::Integer(4));
        img_dict.set("Height", Object::Integer(4));
        img_dict.set("BitsPerComponent", Object::Integer(8));
        img_dict.set("ColorSpace", Object::Reference(cs_id));
        img_dict.set("Filter", Object::Name(b"FlateDecode".to_vec()));
        let img_id = doc.add_object(Stream::new(img_dict, compressed));
        let mut xobjs = Dictionary::new();
        xobjs.set("Im0", Object::Reference(img_id));
        resources.set("XObject", Object::Dictionary(xobjs));
    }

    let mut page_dict = Dictionary::new();
    page_dict.set("Type", Object::Name(b"Page".to_vec()));
    page_dict.set("Parent", Object::Reference(pages_id));
    page_dict.set(
        "MediaBox",
        Object::Array(vec![
            Object::Integer(0),
            Object::Integer(0),
            Object::Integer(300),
            Object::Integer(200),
        ]),
    );
    if let Some(t) = text {
        let mut font = Dictionary::new();
        font.set("Type", Object::Name(b"Font".to_vec()));
        font.set("Subtype", Object::Name(b"Type1".to_vec()));
        font.set("BaseFont", Object::Name(b"Helvetica".to_vec()));
        let font_id = doc.add_object(font);
        let mut fonts = Dictionary::new();
        fonts.set("F1", Object::Reference(font_id));
        resources.set("Font", Object::Dictionary(fonts));
        let content = format!("BT /F1 12 Tf 10 100 Td ({t}) Tj ET");
        let content_id = doc.add_object(Stream::new(Dictionary::new(), content.into_bytes()));
        page_dict.set("Contents", Object::Reference(content_id));
    }
    page_dict.set("Resources", Object::Dictionary(resources));
    let page_id = doc.add_object(page_dict);

    let mut pages = Dictionary::new();
    pages.set("Type", Object::Name(b"Pages".to_vec()));
    pages.set("Kids", Object::Array(vec![Object::Reference(page_id)]));
    pages.set("Count", Object::Integer(1));
    doc.objects.insert(pages_id, Object::Dictionary(pages));

    let mut catalog = Dictionary::new();
    catalog.set("Type", Object::Name(b"Catalog".to_vec()));
    catalog.set("Pages", Object::Reference(pages_id));
    let catalog_id = doc.add_object(catalog);
    doc.trailer.set("Root", Object::Reference(catalog_id));

    if encrypted {
        let mut enc_dict = Dictionary::new();
        enc_dict.set("Filter", Object::Name(b"Standard".to_vec()));
        enc_dict.set("V", Object::Integer(2));
        enc_dict.set("R", Object::Integer(3));
        let enc_id = doc.add_object(enc_dict);
        doc.trailer.set("Encrypt", Object::Reference(enc_id));
    }

    let mut out = Vec::new();
    doc.save_to(&mut out).unwrap();
    out
}

#[test]
fn remediation_end_to_end_pdf_eml_cjk_scope_filters_offline_roots_and_status() {
    use xs_content::{
        content_status_summary, list_dead_letters, rebuild_resilient,
        rebuild_resilient_for_online_roots, BuildOptions, MatchScope, EXTRACTOR_VERSION,
    };

    let tmp = sandbox();
    let data = tmp.path().join("app");
    let root_a = tmp.path().join("root_a");
    let root_b = tmp.path().join("root_b");
    fs::create_dir_all(&root_a).unwrap();
    fs::create_dir_all(&root_b).unwrap();

    let mut cfg = Settings {
        content_enabled: true,
        ocr_enabled: false,
        content_roots: vec![
            Scope::new(root_a.to_str().unwrap()),
            Scope::new(root_b.to_str().unwrap()),
        ],
        ..Settings::default()
    };
    cfg.save(data.join("settings.json")).unwrap();

    // 1. 混合页 PDF（含文本层 MIXEDTEXT7799 与间接 ICCBased 图）、纯扫描 PDF、加密 PDF、纯 PNG
    fs::write(
        root_a.join("混合页.pdf"),
        build_test_pdf(Some("MIXEDTEXT7799"), true, false),
    )
    .unwrap();
    fs::write(root_a.join("扫描件.pdf"), build_test_pdf(None, true, false)).unwrap();
    fs::write(
        root_a.join("加密.pdf"),
        build_test_pdf(Some("SECRET_LOCKED"), false, true),
    )
    .unwrap();
    fs::write(root_a.join("相片.png"), b"\x89PNG\r\n\x1a\nfake").unwrap();

    // 2. 邮件 A / B（RFC 5987 filename*=utf-8''...）与含损坏附件的混合邮件
    let eml_a = concat!(
        "Subject: testA\r\n",
        "Content-Type: multipart/mixed; boundary=\"EA\"\r\n\r\n",
        "--EA\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nBodySameToken\r\n",
        "--EA\r\nContent-Type: application/octet-stream\r\nContent-Transfer-Encoding: base64\r\n",
        "Content-Disposition: attachment; filename=\"detail.txt\"\r\n\r\n6I6y5rmW57uT566X5piO57uG\r\n",
        "--EA--\r\n",
    );
    let eml_b = concat!(
        "Subject: testB\r\n",
        "Content-Type: multipart/mixed; boundary=\"EB\"\r\n\r\n",
        "--EB\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nBodySameToken\r\n",
        "--EB\r\nContent-Type: application/octet-stream\r\nContent-Transfer-Encoding: base64\r\n",
        "Content-Disposition: attachment; filename*=utf-8''%E8%AF%B4%E6%98%8E.txt\r\n\r\n6I6y5rmW57uT566X5piO57uG\r\n",
        "--EB\r\nContent-Type: application/octet-stream\r\nContent-Transfer-Encoding: base64\r\n",
        "Content-Disposition: attachment; filename=\"corrupt.docx\"\r\n\r\nbm90YXppcA==\r\n",
        "--EB--\r\n",
    );
    fs::write(root_a.join("A.eml"), eml_a).unwrap();
    fs::write(root_a.join("B.eml"), eml_b).unwrap();

    // 3. 跨段通知 DOCX（第 3 段陈知远、第 4 段沈澜、第 5 段陆  微）
    fs::write(
        root_a.join("通知.docx"),
        zip(&[(
            "word/document.xml",
            concat!(
                r#"<w:document xmlns:w="urn:word"><w:body>"#,
                r#"<w:p><w:r><w:t>关于林舟等同志职务任免的通知</w:t></w:r></w:p>"#,
                r#"<w:p><w:r><w:t>经研究决定：</w:t></w:r></w:p>"#,
                r#"<w:p><w:r><w:t>任命陈知远同志为资料科科长。</w:t></w:r></w:p>"#,
                r#"<w:p><w:r><w:t>任命沈澜同志为档案科副科长。</w:t></w:r></w:p>"#,
                r#"<w:p><w:r><w:t>审批人：陆  微</w:t></w:r></w:p>"#,
                r#"</w:body></w:document>"#,
            ),
        )]),
    )
    .unwrap();

    // 4. 根 B 放入独立文档用于离线根保护验证
    fs::write(
        root_b.join("离线根文档.txt"),
        "离线根专属标记_OFFLINE_ROOT_KEEP",
    )
    .unwrap();

    let cancel = AtomicBool::new(false);
    let report = rebuild_resilient(&data, worker(), &BuildOptions::default(), &cancel).unwrap();
    assert!(report.published, "{report:?}");
    assert_eq!(
        report.documents, 5,
        "混合页.pdf + A.eml + B.eml + 通知.docx + 离线根文档.txt"
    );
    assert_eq!(report.failed, 1, "仅加密 PDF 计入抽取失败");

    // 校验死信与 ContentStatusSummary
    let dead = list_dead_letters(&data).unwrap();
    assert!(dead
        .iter()
        .any(|d| d.path.ends_with("加密.pdf") && d.reason_code == "encrypted"));
    assert!(dead
        .iter()
        .any(|d| d.path.ends_with("扫描件.pdf") && d.reason_code == "needs_ocr"));
    assert!(!dead
        .iter()
        .any(|d| d.path.ends_with("相片.png") && d.reason_code == "needs_ocr"));

    let summary = content_status_summary(&data).unwrap().unwrap();
    assert_eq!(summary.generation, report.generation.unwrap());
    assert_eq!(summary.extractor_version, EXTRACTOR_VERSION);
    assert!(!summary.ocr_enabled);
    assert_eq!(summary.documents, 5);
    assert_eq!(
        summary.partial_documents, 1,
        "B.eml 含 1 个损坏附件，应标记 partial_warning"
    );
    assert_eq!(summary.encrypted_count, 1);
    assert_eq!(
        summary.needs_ocr_count, 1,
        "仅扫描件.pdf，图片在关闭 OCR 时不入队"
    );
    assert_eq!(summary.dead_letters_total, 2);

    // 校验检索：混合页文本、A/B 邮件双命中、中文排版空格、文档级 vs 段落级、空过滤集合
    let mut reader = ContentReader::new(&data);
    let default_opts = SearchOptions::default();

    assert_eq!(
        reader
            .search("MIXEDTEXT7799", &default_opts, &cancel)
            .unwrap()
            .indexed_total,
        1
    );
    let eml_hits = reader
        .search("莲湖结算明细", &default_opts, &cancel)
        .unwrap();
    assert_eq!(eml_hits.indexed_total, 2, "A.eml 与 B.eml 均须命中附件");
    assert!(eml_hits.hits.iter().any(|h| matches!(
        &h.location,
        Location::ArchiveEntry { entry, .. } if entry == "说明.txt"
    )));

    // 中文排版空格："陆微" 命中 "审批人：陆  微" 且高亮覆盖 "陆  微"
    let lu = reader.search("陆微", &default_opts, &cancel).unwrap();
    assert_eq!(lu.indexed_total, 1);
    assert!(lu.hits[0]
        .highlights
        .iter()
        .any(|hl| &lu.hits[0].snippet[hl.start..hl.end] == "陆  微"));

    // 文档级（默认）vs 段落级
    let both_doc = reader
        .search("陈知远 沈澜", &default_opts, &cancel)
        .unwrap();
    assert_eq!(both_doc.indexed_total, 1);
    assert_eq!(both_doc.hits[0].hit_count, 2);

    let excl_doc = reader
        .search("陈知远 -沈澜", &default_opts, &cancel)
        .unwrap();
    assert_eq!(excl_doc.indexed_total, 0);

    let seg_opts = SearchOptions {
        match_scope: MatchScope::Segment,
        ..SearchOptions::default()
    };
    assert_eq!(
        reader
            .search("陈知远 沈澜", &seg_opts, &cancel)
            .unwrap()
            .indexed_total,
        0
    );
    assert_eq!(
        reader
            .search("陈知远 -沈澜", &seg_opts, &cancel)
            .unwrap()
            .indexed_total,
        1
    );

    // 严格空集合路径/扩展名过滤必须返回 0
    assert_eq!(
        reader
            .search(
                "MIXEDTEXT7799",
                &SearchOptions {
                    path_prefixes: Some(vec![]),
                    ..SearchOptions::default()
                },
                &cancel,
            )
            .unwrap()
            .indexed_total,
        0
    );
    assert_eq!(
        reader
            .search(
                "MIXEDTEXT7799",
                &SearchOptions {
                    ext_filter: Some(vec![]),
                    ..SearchOptions::default()
                },
                &cancel,
            )
            .unwrap()
            .indexed_total,
        0
    );

    // 校验 IPC status 暴露 generation 与 updated_at（毫秒级零重开 DB）
    let mut ipc_out = Vec::new();
    serve(
        &data,
        Cursor::new(b"{\"method\":\"status\",\"id\":1}\n{\"method\":\"shutdown\",\"id\":2}\n"),
        &mut ipc_out,
    )
    .unwrap();
    let ipc_text = String::from_utf8(ipc_out).unwrap();
    let status_reply: serde_json::Value =
        serde_json::from_str(ipc_text.lines().next().unwrap()).unwrap();
    assert_eq!(status_reply["result"]["generation"], summary.generation);
    assert_eq!(status_reply["result"]["updated_at"], summary.updated_at);

    // 校验离线根保护：root_b 离线，在 root_a 新增文件并调用 rebuild_resilient_for_online_roots
    fs::write(root_a.join("新增在线文件.txt"), "在线根新增内容_ONLINE_NEW").unwrap();
    let online_rep = rebuild_resilient_for_online_roots(
        &data,
        worker(),
        &BuildOptions::default(),
        std::slice::from_ref(&root_a),
        std::slice::from_ref(&root_b),
        &cancel,
    )
    .unwrap();
    assert!(online_rep.published, "{online_rep:?}");
    let after_offline = content_status_summary(&data).unwrap().unwrap();
    assert_eq!(
        after_offline.documents, 6,
        "在线新增 1 篇 + 离线根 1 篇保留"
    );
    assert_eq!(
        reader
            .search("ONLINE_NEW", &default_opts, &cancel)
            .unwrap()
            .indexed_total,
        1
    );
    assert_eq!(
        reader
            .search("OFFLINE_ROOT_KEEP", &default_opts, &cancel)
            .unwrap()
            .indexed_total,
        1,
        "临时离线根已有索引记录绝不能被误删"
    );

    // 主动撤销 root_b 后重建，root_b 文档必须彻底清除
    cfg.content_roots = vec![Scope::new(root_a.to_str().unwrap())];
    cfg.save(data.join("settings.json")).unwrap();
    let revoked_rep =
        rebuild_resilient(&data, worker(), &BuildOptions::default(), &cancel).unwrap();
    assert!(revoked_rep.published);
    assert_eq!(
        reader
            .search("OFFLINE_ROOT_KEEP", &default_opts, &cancel)
            .unwrap()
            .indexed_total,
        0,
        "用户主动撤销的根必须清除其文档记录"
    );

    // 校验抽取器版本升级自动使旧缓存失效（降级 DB 中 metadata.extractor_version = 2 再重建）
    reader.release();
    {
        let db = rusqlite::Connection::open(data.join("content_v2.db")).unwrap();
        db.execute("UPDATE metadata SET extractor_version = 2", [])
            .unwrap();
    }
    let invalidated =
        rebuild_resilient(&data, worker(), &BuildOptions::default(), &cancel).unwrap();
    assert!(invalidated.published);
    assert_eq!(
        invalidated.reused_documents, 0,
        "旧 extractor_version 必须触发缓存失效重抽"
    );
}

#[test]
fn optional_real_repro_samples_verification_when_env_set() {
    use xs_content::{
        content_status_summary, list_dead_letters, rebuild_resilient, BuildOptions, MatchScope,
    };

    let Ok(repro_root) = std::env::var("XS_VERIFY_REPRO_DIR") else {
        return;
    };
    let repro_path = PathBuf::from(repro_root);
    assert!(repro_path.is_dir(), "XS_VERIFY_REPRO_DIR 不存在");

    let tmp = sandbox();
    let data = tmp.path().join("app");
    let cfg = Settings {
        content_enabled: true,
        ocr_enabled: false,
        content_roots: vec![
            Scope::new(repro_path.join("格式对照").to_str().unwrap()),
            Scope::new(repro_path.join("邮件对照").to_str().unwrap()),
            Scope::new(repro_path.join("首次向导").to_str().unwrap()),
        ],
        ..Settings::default()
    };
    cfg.save(data.join("settings.json")).unwrap();

    let cancel = AtomicBool::new(false);
    let report = rebuild_resilient(&data, worker(), &BuildOptions::default(), &cancel).unwrap();
    assert!(report.published, "{report:?}");

    let dead = list_dead_letters(&data).unwrap();
    assert!(
        dead.iter()
            .any(|d| d.path.ends_with("加密.pdf") && d.reason_code == "encrypted"),
        "真实样本 加密.pdf 应归因为 encrypted: {dead:?}"
    );
    assert!(
        dead.iter()
            .any(|d| d.path.ends_with("扫描件.pdf") && d.reason_code == "needs_ocr"),
        "真实样本 扫描件.pdf 关闭 OCR 应归因为 needs_ocr: {dead:?}"
    );

    let summary = content_status_summary(&data).unwrap().unwrap();
    assert!(summary.encrypted_count >= 1, "{summary:?}");
    assert!(summary.needs_ocr_count >= 2, "{summary:?}");

    let mut reader = ContentReader::new(&data);
    let opts = SearchOptions::default();

    assert_eq!(
        reader
            .search("MIXEDTEXT7799", &opts, &cancel)
            .unwrap()
            .indexed_total,
        1,
        "混合页.pdf 文字层应命中"
    );
    assert_eq!(
        reader
            .search("莲湖结算明细", &opts, &cancel)
            .unwrap()
            .indexed_total,
        3,
        "A.eml + B.eml + 附件.eml 均应命中莲湖结算明细"
    );
    assert_eq!(
        reader.search("陆微", &opts, &cancel).unwrap().indexed_total,
        1,
        "中文排版空格 陆  微 应被 陆微 命中"
    );
    assert_eq!(
        reader
            .search("陈知远 沈澜", &opts, &cancel)
            .unwrap()
            .indexed_total,
        1,
        "Document 模式下跨段通知应命中 陈知远 沈澜"
    );
    assert_eq!(
        reader
            .search("陈知远 -沈澜", &opts, &cancel)
            .unwrap()
            .indexed_total,
        0,
        "Document 模式下 陈知远 -沈澜 应排除整篇通知"
    );
    let seg_opts = SearchOptions {
        match_scope: MatchScope::Segment,
        ..SearchOptions::default()
    };
    assert_eq!(
        reader
            .search("陈知远 沈澜", &seg_opts, &cancel)
            .unwrap()
            .indexed_total,
        0
    );
    assert_eq!(
        reader
            .search("陈知远 -沈澜", &seg_opts, &cancel)
            .unwrap()
            .indexed_total,
        1
    );
}

#[test]
fn p0_1_meta_lag_zero_brick_read_upsert_recovery_and_reject_rollback_or_scope_change() {
    use xs_content::{
        content_meta_needs_sync, content_status_summary, ensure_meta_published,
        is_meta_publish_error, rebuild_resilient, upsert_file, BuildOptions,
    };

    let tmp = sandbox();
    let data = tmp.path().join("app");
    let docs = tmp.path().join("docs");
    fs::create_dir_all(&docs).unwrap();
    let mut cfg = settings(&data, &docs);

    let old_doc = docs.join("old.txt");
    let new_doc = docs.join("new.txt");
    fs::write(&old_doc, "第一代旧词：海棠归档规范").unwrap();

    let cancel = AtomicBool::new(false);
    let r1 = rebuild_resilient(&data, worker(), &BuildOptions::default(), &cancel).unwrap();
    assert!(r1.published);
    assert_eq!(r1.generation, Some(1));
    assert!(!content_meta_needs_sync(&data).unwrap());

    // 保存 gen 1 的 content.meta.json 快照
    let meta_path = data.join("content.meta.json");
    let meta_gen1_bytes = fs::read(&meta_path).unwrap();

    // 增量写入 new.txt，使 SQLite WAL 原子提交至 gen 2
    fs::write(&new_doc, "第二代新词：星河结算清单").unwrap();
    let r2 = upsert_file(&data, worker(), &new_doc, &BuildOptions::default(), &cancel).unwrap();
    assert!(r2.published);
    assert_eq!(r2.generation, Some(2));
    assert!(!content_meta_needs_sync(&data).unwrap());

    // 1. 模拟 SQLite WAL 已提交 gen 2，而外侧 content.meta.json 因短暂占用仍停在 gen 1
    fs::write(&meta_path, &meta_gen1_bytes).unwrap();
    assert!(
        content_meta_needs_sync(&data).unwrap(),
        "db=2, meta=1 时必须报告需要补发同步"
    );

    // 读者零砖化一致读取：旧词与新词均零报错可读，且服务权威 gen 2
    let mut reader = ContentReader::open(&data).unwrap();
    let opts = SearchOptions::default();
    let old_resp = reader.search("海棠归档规范", &opts, &cancel).unwrap();
    assert_eq!(old_resp.generation, 2);
    assert_eq!(old_resp.indexed_total, 1);
    validate_response(&data, &old_resp).unwrap();

    let new_resp = reader.search("星河结算清单", &opts, &cancel).unwrap();
    assert_eq!(new_resp.generation, 2);
    assert_eq!(new_resp.indexed_total, 1);
    validate_response(&data, &new_resp).unwrap();

    let summary_lag = content_status_summary(&data).unwrap().unwrap();
    assert_eq!(summary_lag.generation, 2);
    assert!(summary_lag.meta_publish_pending);
    assert_eq!(summary_lag.documents, 2);

    // Windows 独占锁占住 content.meta.json 时：读者依然零砖化可读，而 upsert_file 绝不能静默返回 Ok
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        let _lock_meta = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(&meta_path)
            .unwrap();

        assert_eq!(
            reader
                .search("星河结算清单", &opts, &cancel)
                .unwrap()
                .indexed_total,
            1,
            "content.meta.json 被独占占用时读者仍应零砖化服务权威 SQLite 快照"
        );
        let locked_err =
            upsert_file(&data, worker(), &new_doc, &BuildOptions::default(), &cancel).unwrap_err();
        assert!(
            is_meta_publish_error(&locked_err.to_string()),
            "meta 被占用时 upsert_file 必须返回 META_PUBLISH_PENDING 错误，不得静默跳过: {locked_err:#}"
        );
    }

    // 解除占用后，再次对同一未修改文件调用 upsert_file：不静默跳过，而是自动补发 content.meta.json
    let recovered_upsert =
        upsert_file(&data, worker(), &new_doc, &BuildOptions::default(), &cancel).unwrap();
    assert!(
        recovered_upsert.published,
        "meta 滞后时复用同一文件必须补发 meta 并标记 published=true: {recovered_upsert:?}"
    );
    assert_eq!(recovered_upsert.generation, Some(2));
    assert!(!content_meta_needs_sync(&data).unwrap());

    // 2. 再次模拟滞后并验证 ensure_meta_published 独立补发与真实只读核验
    fs::write(&meta_path, &meta_gen1_bytes).unwrap();
    assert!(content_meta_needs_sync(&data).unwrap());
    let ensured_gen = ensure_meta_published(&data, &cancel).unwrap();
    assert_eq!(ensured_gen, Some(2));
    assert!(!content_meta_needs_sync(&data).unwrap());
    let summary_synced = content_status_summary(&data).unwrap().unwrap();
    assert!(!summary_synced.meta_publish_pending);

    // 3. 模拟 content.meta.json 暂时缺失：读者零砖化读取，ensure_meta_published 一键补齐
    fs::remove_file(&meta_path).unwrap();
    assert!(content_meta_needs_sync(&data).unwrap());
    assert_eq!(
        reader
            .search("星河结算清单", &opts, &cancel)
            .unwrap()
            .indexed_total,
        1
    );
    assert_eq!(ensure_meta_published(&data, &cancel).unwrap(), Some(2));
    assert!(!content_meta_needs_sync(&data).unwrap());

    // 4. 模拟真正的数据库回退异常（meta.generation > db_meta.generation）：严格拒绝
    let mut future_meta: serde_json::Value =
        serde_json::from_slice(&fs::read(&meta_path).unwrap()).unwrap();
    future_meta["generation"] = serde_json::json!(99);
    fs::write(&meta_path, serde_json::to_vec_pretty(&future_meta).unwrap()).unwrap();
    assert!(
        reader.search("星河结算清单", &opts, &cancel).is_err(),
        "meta.generation > db_meta.generation 必须严格拒绝"
    );
    assert!(ContentReader::open(&data).is_err());

    // 恢复正常 meta 后再验证 scope_token 变更严格拒绝越权读取
    assert_eq!(ensure_meta_published(&data, &cancel).unwrap(), Some(2));
    let other_dir = tmp.path().join("other_docs");
    fs::create_dir_all(&other_dir).unwrap();
    cfg.content_roots = vec![Scope::new(other_dir.to_str().unwrap())];
    cfg.save(data.join("settings.json")).unwrap();
    assert!(
        reader.search("海棠归档规范", &opts, &cancel).is_err(),
        "scope_token 变更后严禁向读者泄露已撤销范围数据"
    );
    assert!(
        ensure_meta_published(&data, &cancel).is_err(),
        "scope_token 变更后严禁补发旧范围元数据"
    );
}

#[test]
fn p0_2_file_size_date_filters_deep_directories_and_hit_revision() {
    use xs_content::{list_indexed_directories, rebuild_resilient, BuildOptions};
    use xs_platform::FileRevision;

    let tmp = sandbox();
    let data = tmp.path().join("app");
    let docs = tmp.path().join("docs");
    let deep_dir = docs
        .join("l1")
        .join("l2")
        .join("l3")
        .join("l4")
        .join("l5")
        .join("l6")
        .join("l7")
        .join("l8");
    fs::create_dir_all(&deep_dir).unwrap();
    settings(&data, &docs);

    let tiny = docs.join("tiny.txt");
    let medium = docs.join("medium.txt");
    let deep_file = deep_dir.join("deep.txt");
    fs::write(&tiny, "云帆台账短文").unwrap(); // < 100 字节
    fs::write(
        &medium,
        format!("云帆台账中文正文：{}", "数据明细".repeat(120)),
    )
    .unwrap(); // > 1 KiB
    fs::write(
        &deep_file,
        format!("云帆台账深层目录：{}", "归档记录".repeat(80)),
    )
    .unwrap();

    let cancel = AtomicBool::new(false);
    let report = rebuild_resilient(&data, worker(), &BuildOptions::default(), &cancel).unwrap();
    assert!(report.published && report.complete);
    assert_eq!(report.documents, 3);

    let mut reader = ContentReader::new(&data);

    // 1. 内联 query 与 SearchOptions.file_filter 中的 size: / dm: / dc: 严格生效
    assert_eq!(
        reader
            .search("size:>1GB 云帆台账", &SearchOptions::default(), &cancel)
            .unwrap()
            .indexed_total,
        0
    );
    assert_eq!(
        reader
            .search(
                "云帆台账",
                &SearchOptions {
                    file_filter: Some("size:>1GB".to_owned()),
                    ..SearchOptions::default()
                },
                &cancel,
            )
            .unwrap()
            .indexed_total,
        0
    );

    let tiny_hits = reader
        .search("size:<=100B 云帆台账", &SearchOptions::default(), &cancel)
        .unwrap();
    assert_eq!(tiny_hits.indexed_total, 1);
    assert!(tiny_hits.hits[0].path.ends_with("tiny.txt"));
    // 验证 ContentHit::revision() 暴露真实修订号
    assert_eq!(
        *tiny_hits.hits[0].revision(),
        FileRevision::at_path(&tiny).unwrap()
    );

    assert_eq!(
        reader
            .search("dm:2099-12-01 云帆台账", &SearchOptions::default(), &cancel)
            .unwrap()
            .indexed_total,
        0
    );
    assert_eq!(
        reader
            .search(
                "dm:2020-01-01..2030-12-31 云帆台账",
                &SearchOptions::default(),
                &cancel,
            )
            .unwrap()
            .indexed_total,
        3
    );
    assert_eq!(
        reader
            .search(
                "dc:2020-01-01..2030-12-31 云帆台账",
                &SearchOptions::default(),
                &cancel,
            )
            .unwrap()
            .indexed_total,
        3
    );
    assert_eq!(
        reader
            .search("dc:2099-12-01 云帆台账", &SearchOptions::default(), &cancel)
            .unwrap()
            .indexed_total,
        0
    );

    // Regex 路径与分页前过滤计数
    let regex_small = reader
        .search(
            "regex:云帆台账 size:<=100B",
            &SearchOptions::default(),
            &cancel,
        )
        .unwrap();
    assert_eq!(regex_small.indexed_total, 1);
    assert!(regex_small.hits[0].path.ends_with("tiny.txt"));

    let page0 = reader
        .search(
            "云帆台账",
            &SearchOptions {
                limit: 1,
                offset: 0,
                file_filter: Some("size:>100B".to_owned()),
                ..SearchOptions::default()
            },
            &cancel,
        )
        .unwrap();
    let page1 = reader
        .search(
            "云帆台账",
            &SearchOptions {
                limit: 1,
                offset: 1,
                file_filter: Some("size:>100B".to_owned()),
                ..SearchOptions::default()
            },
            &cancel,
        )
        .unwrap();
    assert_eq!(page0.indexed_total, 2);
    assert_eq!(page1.indexed_total, 2);
    assert_eq!(page0.hits.len(), 1);
    assert_eq!(page1.hits.len(), 1);
    assert_ne!(page0.hits[0].path, page1.hits[0].path);

    // 2. 非法 size:abc 必须严格报错（绝不静默丢弃）
    assert!(reader
        .search("size:abc 云帆台账", &SearchOptions::default(), &cancel)
        .is_err());
    assert!(reader
        .search(
            "云帆台账",
            &SearchOptions {
                file_filter: Some("size:abc".to_owned()),
                ..SearchOptions::default()
            },
            &cancel,
        )
        .is_err());

    // 3. list_indexed_directories 返回全深度（8 层）父目录列表
    let dirs = list_indexed_directories(&data).unwrap();
    let deep_str = deep_dir.to_str().unwrap();
    assert!(
        dirs.iter()
            .any(|d| xs_content::path_matches_any_prefix(d, &[deep_str.to_owned()])),
        "应包含 8 层深层目录 {deep_str}，实际：{dirs:?}"
    );
    assert!(
        dirs.iter().any(|d| d.contains("l5")),
        "不应在 4 层处截断：{dirs:?}"
    );
}

#[test]
fn p1_120_failures_track_all_failed_paths_untruncated() {
    use xs_content::{rebuild_resilient, BuildOptions};

    let tmp = sandbox();
    let data = tmp.path().join("app");
    let docs = tmp.path().join("docs");
    fs::create_dir_all(&docs).unwrap();
    settings(&data, &docs);

    for i in 0..120 {
        fs::write(
            docs.join(format!("broken_{i:03}.docx")),
            b"invalid-zip-payload-for-failure-tracking",
        )
        .unwrap();
    }

    let cancel = AtomicBool::new(false);
    let report = rebuild_resilient(&data, worker(), &BuildOptions::default(), &cancel).unwrap();
    assert!(report.published);
    assert_eq!(report.enumerated_files, 120);
    assert_eq!(report.failed, 120);
    assert_eq!(
        report.failures.len(),
        100,
        "对外 JSON 展示列表应受 MAX_REPORTED_FAILURES=100 保护"
    );
    assert_eq!(
        report.all_failed_paths.len(),
        120,
        "内部全量失败列表必须无截断保留全部 120 份失败路径供 Watch 入队重试"
    );
}

#[test]
fn p1_unsupported_accounting_and_search_response_offline_root_states() {
    use xs_content::{
        content_status_summary, list_dead_letters, rebuild_resilient, upsert_file, BuildOptions,
    };

    let tmp = sandbox();
    let data = tmp.path().join("app");
    let root_a = tmp.path().join("root_a");
    let root_b = tmp.path().join("root_b");
    fs::create_dir_all(&root_a).unwrap();
    fs::create_dir_all(&root_b).unwrap();

    let cfg = Settings {
        content_enabled: true,
        ocr_enabled: false,
        content_roots: vec![
            Scope::new(root_a.to_str().unwrap()),
            Scope::new(root_b.to_str().unwrap()),
        ],
        ..Settings::default()
    };
    cfg.save(data.join("settings.json")).unwrap();

    fs::write(root_a.join("正常A.txt"), "双根在线检索正文标记").unwrap();
    fs::write(root_a.join("未知格式.abcxyz"), b"binary-unknown-format").unwrap();
    fs::write(root_a.join("损坏.docx"), b"not-a-zip").unwrap();
    fs::write(root_a.join("图片.png"), b"\x89PNG\r\n\x1a\nfake").unwrap();
    fs::write(root_b.join("正常B.txt"), "根B专属检索正文标记").unwrap();

    let cancel = AtomicBool::new(false);
    let report = rebuild_resilient(&data, worker(), &BuildOptions::default(), &cancel).unwrap();
    assert!(report.published);
    assert_eq!(report.enumerated_files, 3);
    assert_eq!(report.documents, 2);
    assert_eq!(report.unsupported, 0);
    let dead = list_dead_letters(&data).unwrap();
    assert_eq!(dead.len(), 1);
    assert!(dead[0].path.ends_with("损坏.docx"));
    let summary = content_status_summary(&data).unwrap().unwrap();
    assert_eq!(summary.documents, 2);
    assert_eq!(summary.unsupported_count, 0);
    assert_eq!(summary.needs_ocr_count, 0);
    assert_eq!(summary.corrupt_count, 1);
    assert_eq!(summary.documents + summary.dead_letters_total, 3);
    // 单文件手动更新也不能把范围外文件计入正文缺口。
    let extra_unknown = root_a.join("新增未知.abcxyz");
    fs::write(&extra_unknown, b"another-unknown").unwrap();
    let up = upsert_file(
        &data,
        worker(),
        &extra_unknown,
        &BuildOptions::default(),
        &cancel,
    )
    .unwrap();
    assert!(!up.published);
    assert_eq!(up.unsupported, 1);
    let summary2 = content_status_summary(&data).unwrap().unwrap();
    assert_eq!(summary2.unsupported_count, 0);
    assert_eq!(summary2.unsupported_files, 0);

    // 校验 SearchResponse 在线/部分离线/全离线状态上报
    let mut reader = ContentReader::new(&data);
    let opts = SearchOptions::default();

    let online_resp = reader
        .search("双根在线检索正文标记", &opts, &cancel)
        .unwrap();
    assert_eq!(online_resp.scope_state.as_deref(), Some("online"));
    assert_eq!(online_resp.online_roots.len(), 2);
    assert!(online_resp.offline_roots.is_empty());

    // 模拟 root_b 离线
    fs::remove_dir_all(&root_b).unwrap();
    let partial_resp = reader
        .search("双根在线检索正文标记", &opts, &cancel)
        .unwrap();
    assert_eq!(partial_resp.scope_state.as_deref(), Some("partial_offline"));
    assert_eq!(partial_resp.online_roots.len(), 1);
    assert_eq!(partial_resp.offline_roots.len(), 1);

    // 模拟全部根离线
    fs::remove_dir_all(&root_a).unwrap();
    let all_offline_resp = reader
        .search("双根在线检索正文标记", &opts, &cancel)
        .unwrap();
    assert_eq!(all_offline_resp.scope_state.as_deref(), Some("all_offline"));
    assert!(all_offline_resp.online_roots.is_empty());
    assert_eq!(all_offline_resp.offline_roots.len(), 2);
}

#[test]
fn r21_same_size_same_mtime_overwrite_stale_before_pagination_and_outer_archive_search() {
    let fixture = tempfile::tempdir().unwrap();
    let data = fixture.path().join("data");
    let docs = fixture.path().join("docs");
    fs::create_dir_all(&data).unwrap();
    fs::create_dir_all(&docs).unwrap();
    settings(&data, &docs);

    // 1. 等长覆盖且保持相同 mtime：DurableIngest::upsert_live(..., true) 必须通过 content_crc 检测变化并刷新正文
    let same_len_file = docs.join("equal_len.txt");
    fs::write(&same_len_file, "初始等长令牌AAAA").unwrap();
    let orig_mtime = fs::metadata(&same_len_file).unwrap().modified().unwrap();

    // 2. 供分页前失效过滤测试的 5 份文档
    let mut page_files = Vec::new();
    for i in 0..5 {
        let p = docs.join(format!("page_{i}.txt"));
        fs::write(&p, format!("分页失效校验共同词 文档序号{i}")).unwrap();
        page_files.push(p);
    }

    // 3. 外层归档名 + 内部正文联合检索测试
    let outer_zip = docs.join("年度财政归档包.zip");
    fs::write(
        &outer_zip,
        zip(&[("inner.txt", "压缩包内部专项资金核对正文")]),
    )
    .unwrap();

    let cancel = AtomicBool::new(false);
    let opts = xs_content::BuildOptions::default();
    let report = xs_content::rebuild_resilient(&data, worker(), &opts, &cancel).unwrap();
    assert!(report.published, "{report:?}");

    // 等长改写并恢复原 mtime（模拟 Windows 1 秒或粗粒度 mtime 内的等长覆盖）
    {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&same_len_file)
            .unwrap();
        std::io::Write::write_all(&mut f, "修改等长令牌BBBB".as_bytes()).unwrap();
        f.set_modified(orig_mtime).unwrap();
    }
    let mut ingest = xs_content::DurableIngest::new(&data, worker(), &opts, &cancel);
    let live_rep = ingest
        .upsert_live(std::slice::from_ref(&same_len_file), true)
        .unwrap();
    assert!(live_rep.published, "{live_rep:?}");
    let mut reader = ContentReader::new(&data);
    let hit_new = reader
        .search("修改等长令牌BBBB", &SearchOptions::default(), &cancel)
        .unwrap();
    assert_eq!(hit_new.hits.len(), 1);
    let hit_old = reader
        .search("初始等长令牌AAAA", &SearchOptions::default(), &cancel)
        .unwrap();
    assert!(hit_old.hits.is_empty());

    // 2. 分页前失效过滤：删除其中 2 份物理文件，请求 limit=2, offset=0 必须仍返回 2 条有效实时命中（不返回空页）
    let all_before = reader
        .search("分页失效校验共同词", &SearchOptions::default(), &cancel)
        .unwrap();
    assert_eq!(all_before.hits.len(), 5);
    fs::remove_file(&all_before.hits[0].path).unwrap();
    fs::remove_file(&all_before.hits[1].path).unwrap();
    let p0 = reader
        .search(
            "分页失效校验共同词",
            &SearchOptions {
                limit: 2,
                offset: 0,
                ..SearchOptions::default()
            },
            &cancel,
        )
        .unwrap();
    assert_eq!(p0.hits.len(), 2, "前两份失效文件不得挤占第一页配额");
    let p1 = reader
        .search(
            "分页失效校验共同词",
            &SearchOptions {
                limit: 2,
                offset: 2,
                ..SearchOptions::default()
            },
            &cancel,
        )
        .unwrap();
    assert_eq!(p1.hits.len(), 1);

    // 3. 外层压缩包文件名 + 内部正文联合检索命中
    let zip_resp = reader
        .search(
            "年度财政归档包 专项资金核对正文",
            &SearchOptions::default(),
            &cancel,
        )
        .unwrap();
    assert_eq!(zip_resp.hits.len(), 1);
    assert!(zip_resp.hits[0].path.ends_with("年度财政归档包.zip"));
}
