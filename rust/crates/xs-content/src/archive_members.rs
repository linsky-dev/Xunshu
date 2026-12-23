//! 归档成员元数据与旧库回填。物理文件的授权、修订仍由 documents 统一管理。

use crate::{gov, ContentMeta, GovMeta, Location, Policy, CONTENT_DB_V2, CONTENT_LOCK};
use anyhow::{ensure, Context, Result};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

const BACKFILL_BATCH: i64 = 64;
const HEAD_BYTES: usize = 256 * 1024;
const TAIL_BYTES: usize = 32 * 1024;

pub(crate) fn ensure_table(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS archive_member_meta (
            member_id INTEGER PRIMARY KEY CHECK (member_id < 0),
            doc INTEGER NOT NULL REFERENCES documents(id) ON DELETE CASCADE,
            location TEXT NOT NULL,
            simhash INTEGER NOT NULL,
            doc_no TEXT,
            issuer TEXT,
            recipients TEXT,
            doc_date TEXT,
            urgency TEXT,
            title TEXT,
            sensitivity TEXT,
            sensitivity_evidence TEXT
         );
         CREATE INDEX IF NOT EXISTS idx_archive_member_doc ON archive_member_meta(doc);",
    )?;
    Ok(())
}

pub(crate) fn table_available(db: &Connection) -> Result<bool> {
    let found: i64 = db.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'archive_member_meta')",
    )?.query_row([], |row| row.get(0))?;
    Ok(found != 0)
}

pub(crate) const LEFT_JOIN: &str =
    "LEFT JOIN archive_member_meta m ON m.member_id = s.member_id AND m.doc = s.doc";

/// 包内未知值保留 NULL，不用邻接成员或外层文件的字段补齐。
pub(crate) fn gov_field(column: &str, member_table_available: bool) -> String {
    let member_value = if member_table_available {
        format!("m.{column}")
    } else {
        "NULL".to_owned()
    };
    format!("CASE WHEN s.member_id IS NULL THEN d.{column} ELSE {member_value} END")
}

/// 保留正文头尾，既可提取落款，也能控制大段落的额外内存。
#[derive(Default)]
pub(crate) struct MemberText {
    head: String,
    tail: String,
    omitted_text: bool,
}

impl MemberText {
    pub(crate) fn push(&mut self, text: &str) {
        if text.trim().is_empty() {
            return;
        }
        let separator = if self.head.is_empty() { "" } else { "\n" };
        let free = HEAD_BYTES.saturating_sub(self.head.len());
        if self.tail.is_empty() && separator.len() + text.len() <= free {
            self.head.push_str(separator);
            self.head.push_str(text);
            return;
        }
        if self.tail.is_empty() && free > separator.len() {
            let space = free - separator.len();
            let split = (0..=space.min(text.len()))
                .rev()
                .find(|&idx| text.is_char_boundary(idx))
                .unwrap_or(0);
            if split > 0 {
                self.head.push_str(separator);
                self.head.push_str(&text[..split]);
                self.push_tail("", &text[split..]);
                return;
            }
        }
        self.push_tail(separator, text);
    }

    fn push_tail(&mut self, separator: &str, text: &str) {
        if text.len() >= TAIL_BYTES {
            let start = next_boundary(text, text.len() - TAIL_BYTES);
            self.omitted_text |= start != 0 || !self.tail.is_empty() || !separator.is_empty();
            self.tail.clear();
            self.tail.push_str(&text[start..]);
        } else {
            let excess =
                (self.tail.len() + separator.len() + text.len()).saturating_sub(TAIL_BYTES);
            let drop_from_tail = next_boundary(&self.tail, excess.min(self.tail.len()));
            if drop_from_tail > 0 {
                self.omitted_text = true;
                self.tail.drain(..drop_from_tail);
            }
            if drop_from_tail >= excess {
                self.tail.push_str(separator);
            } else {
                self.omitted_text = true;
            }
            self.tail.push_str(text);
        }
    }

    fn metadata(&self) -> (GovMeta, i64, bool) {
        let mut evidence = String::with_capacity(self.head.len() + self.tail.len());
        evidence.push_str(&self.head);
        evidence.push_str(&self.tail);
        let meta = gov::extract_gov_meta(&evidence);
        let has_text = !evidence.trim().is_empty();
        let hash = if !has_text {
            0
        } else {
            gov::simhash64(&evidence) as i64
        };
        (meta, hash, has_text && !self.omitted_text)
    }
}

fn next_boundary(text: &str, mut index: usize) -> usize {
    while !text.is_char_boundary(index) {
        index += 1;
    }
    index
}

pub(crate) fn save(
    db: &Connection,
    doc: i64,
    member: i64,
    location: &str,
    text: &MemberText,
) -> Result<()> {
    let (meta, hash, complete_text) = text.metadata();
    // 仅清单与截断文本缺少充分证据，不能用“公开”筛选返回未确认的内容。
    let sensitivity =
        (complete_text || meta.sensitivity.is_sensitive()).then(|| meta.sensitivity.as_str());
    db.prepare_cached(
        "INSERT INTO archive_member_meta(
            member_id, doc, location, simhash, doc_no, issuer, recipients, doc_date,
            urgency, title, sensitivity, sensitivity_evidence
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
    )?
    .execute(params![
        member,
        doc,
        location,
        hash,
        meta.doc_no,
        meta.issuer,
        meta.recipients,
        meta.doc_date,
        meta.urgency,
        meta.title,
        sensitivity,
        meta.sensitivity_evidence,
    ])?;
    Ok(())
}

/// 返回普通文档及已回填成员的公文元数据关系，外层归档本身不参与公文统计。
pub(crate) fn logical_documents(db: &Connection) -> Result<String> {
    let mut sql = String::from(
        "SELECT d.id AS logical_id, d.path, d.revision, NULL AS location, d.simhash,
                d.title, d.doc_no, d.issuer, d.doc_date, d.urgency, d.sensitivity, d.sensitivity_evidence
         FROM documents d
         WHERE EXISTS (SELECT 1 FROM segments s WHERE s.doc = d.id AND s.member_id IS NULL)",
    );
    if table_available(db)? {
        sql.push_str(
            " UNION ALL
              SELECT m.member_id, d.path, d.revision, m.location, m.simhash,
                     m.title, m.doc_no, m.issuer, m.doc_date, m.urgency, m.sensitivity, m.sensitivity_evidence
              FROM archive_member_meta m JOIN documents d ON d.id = m.doc",
        );
    }
    Ok(sql)
}

pub(crate) fn optional_location(value: Option<String>) -> Result<Option<Location>> {
    value
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .map_err(Into::into)
}

/// 只读探测供后台启动使用。数据范围版本不符时交由正常收录流程处理。
pub fn archive_member_metadata_needs_backfill(dir: &Path) -> Result<bool> {
    let db_path = dir.join(CONTENT_DB_V2);
    if !db_path.exists() {
        return Ok(false);
    }
    let policy = Policy::load(dir)?;
    xs_platform::validate_local_path(&db_path, false)?;
    let db = crate::open_wal_ro(&db_path)?;
    if !matches_policy(&db, &policy)? || !crate::table_has_column(&db, "segments", "member_id")? {
        return Ok(false);
    }
    let suffix = if table_available(&db)? {
        "AND NOT EXISTS (SELECT 1 FROM archive_member_meta m WHERE m.member_id = s.member_id)"
    } else {
        ""
    };
    let sql = format!(
        "SELECT EXISTS(SELECT 1 FROM segments s
         WHERE s.member_id < 0 AND s.id = -s.member_id {suffix})"
    );
    let pending: i64 = db.query_row(&sql, [], |row| row.get(0))?;
    Ok(pending != 0)
}

fn matches_policy(db: &Connection, policy: &Policy) -> Result<bool> {
    Ok(crate::existing_metadata(db)?.is_some_and(|meta| {
        policy.accepts_read_snapshot(&meta) && meta.extractor_version == crate::EXTRACTOR_VERSION
    }))
}

/// 执行单批归档成员元数据回填并在本批提交后立即释放 `CONTENT_LOCK`。
/// 返回 `(本批提交的新代次, 是否还有下一批待处理)`，供监听调度器在批间释放写门让实时任务插队。
pub fn backfill_archive_member_metadata_step(
    dir: &Path,
    last_id: &mut i64,
    cancel: &AtomicBool,
) -> Result<(Option<u64>, bool)> {
    ensure!(!cancel.load(Ordering::Acquire), "归档成员回填已取消");
    let policy = Policy::load(dir)?;
    let db_path = dir.join(CONTENT_DB_V2);
    if !db_path.is_file() || !policy.settings.content_enabled {
        return Ok((None, false));
    }
    let lock = xs_platform::open_or_create_local_lock(&dir.join(CONTENT_LOCK))?;
    fs2::FileExt::try_lock_exclusive(&lock).context("另一个正文索引写入任务正在运行")?;
    policy.verify(dir)?;
    xs_platform::validate_local_path(&db_path, false)?;
    // 只补充结构化字段，绝不创建、隔离或删除现有正文库。
    let mut db = Connection::open_with_flags(
        &db_path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    crate::apply_wal_rw_pragmas(&db)?;
    if !matches_policy(&db, &policy)? {
        return Ok((None, false));
    }
    let tx = db.transaction()?;
    ensure_table(&tx)?;
    let batch: Vec<(i64, i64, String)> = {
        let mut stmt = tx.prepare(
            "SELECT s.id, s.doc, s.location
             FROM segments s
             WHERE s.id > ?1 AND s.member_id < 0 AND s.id = -s.member_id
               AND NOT EXISTS (SELECT 1 FROM archive_member_meta m WHERE m.member_id = s.member_id)
             ORDER BY s.id LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![*last_id, BACKFILL_BATCH], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    if batch.is_empty() {
        return Ok((None, false));
    }
    let has_more = batch.len() as i64 >= BACKFILL_BATCH;
    let mut source = tx.prepare_cached(
        "SELECT body FROM segments WHERE member_id = ?1 AND doc = ?2 ORDER BY id",
    )?;
    for (first_segment, doc, location) in &batch {
        let member = -first_segment;
        let mut text = MemberText::default();
        let mut rows = source.query(params![member, doc])?;
        while let Some(row) = rows.next()? {
            ensure!(!cancel.load(Ordering::Acquire), "归档成员回填已取消");
            text.push(row.get_ref(0)?.as_str()?);
        }
        save(&tx, *doc, member, location, &text)?;
        *last_id = *first_segment;
    }
    drop(source);
    let db_meta = crate::existing_metadata(&tx)?.context("正文库缺少元数据记录")?;
    let generation = crate::next_generation(dir, &tx)?;
    ensure!(i64::try_from(generation).is_ok(), "正文索引代次耗尽");
    let updated_at = crate::unix_now();
    crate::write_metadata_row(
        &tx,
        &db_meta.scope,
        generation,
        db_meta.model.as_deref(),
        db_meta.ocr_enabled,
        db_meta.extractor_version,
        updated_at,
    )?;
    ensure!(!cancel.load(Ordering::Acquire), "归档成员回填已取消");
    policy.verify(dir)?;
    tx.commit()?;
    let meta = ContentMeta {
        generation,
        updated_at,
        ..crate::content_meta_from_stored(&db_meta)
    };
    // 提交与通知均在现有写锁下，避免被新的代次反超。
    crate::write_meta_atomic(dir, &policy, &meta, cancel)
        .context(crate::META_PUBLISH_PENDING_MARKER)?;
    Ok((Some(generation), has_more))
}

/// 后台复用 R7 段落自动恢复每个成员的结构化信息。分批提交并释放写锁。
/// 返回新的最终代次。旧库无待处理记录时返回 None，占用、取消或失败由调用方处理。
pub fn backfill_archive_member_metadata(dir: &Path, cancel: &AtomicBool) -> Result<Option<u64>> {
    ensure!(!cancel.load(Ordering::Acquire), "归档成员回填已取消");
    if !archive_member_metadata_needs_backfill(dir)? {
        return Ok(None);
    }
    let mut last_id = 0;
    let mut committed = None;
    loop {
        let (gen_opt, has_more) = backfill_archive_member_metadata_step(dir, &mut last_id, cancel)?;
        if let Some(gen) = gen_opt {
            committed = Some(gen);
        }
        if !has_more {
            return Ok(committed);
        }
    }
}

/// 将界面当前段落定位到同一逻辑文档，包内两个同名叶节点可用完整层级区分。
pub(crate) fn logical_id(db: &Connection, path: &str, location: Option<&Location>) -> Result<i64> {
    let ordinary = db
        .query_row(
            "SELECT id, ext FROM documents WHERE path = ?1",
            [path],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()?
        .context("正文库中没有该文件")?;
    let (doc, ext) = ordinary;
    if let Some(loc) = location.filter(|loc| crate::archive_member_key(&ext, loc).is_some()) {
        let serialized = serde_json::to_string(loc)?;
        return db
            .query_row(
                "SELECT member_id FROM segments WHERE doc = ?1 AND location = ?2 AND member_id IS NOT NULL LIMIT 1",
                params![doc, serialized],
                |row| row.get(0),
            )
            .optional()?
            .context("正文库中没有该归档成员");
    }
    let is_member_archive: i64 = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM segments WHERE doc = ?1 AND member_id IS NOT NULL)",
        [doc],
        |row| row.get(0),
    )?;
    ensure!(is_member_archive == 0, "请从查询结果选择具体归档成员");
    Ok(doc)
}
