//! 对当前已授权正文快照做只读巡检，台账只记录规则标识和文件元数据。

use crate::{content_revision_readable, load_db, snapshot::OpenSnapshot, Policy, CONTENT_DB};
use anyhow::{ensure, Context, Result};
use regex::{RegexSet, RegexSetBuilder};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    io::{self, Read, Write},
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};
use xs_platform::{FileRevision, FileTimestamp, PlatformError};
pub use xs_query::ComplianceScope as Scope;

const MAX_RULES_BYTES: u64 = 64 * 1024;
const MAX_RULES: usize = 64;
const MAX_PAGE: usize = 200;

#[derive(Clone, Copy, Debug)]
pub struct Criteria {
    pub scope: Scope,
    pub offset: usize,
    pub limit: usize,
}

impl Criteria {
    pub fn new(scope: Scope) -> Self {
        Self {
            scope,
            offset: 0,
            limit: 40,
        }
    }
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Hit {
    pub path: String,
    pub rules: Vec<String>,
    pub modified: FileTimestamp,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Report {
    pub generation: u64,
    pub coverage_complete: bool,
    pub matched: usize,
    pub omitted_stale: usize,
    pub exported: usize,
    pub omitted_unhashed: usize,
    pub hits: Vec<Hit>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Group {
    Secret,
    Sensitive,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rule {
    id: String,
    group: Group,
    literal: Option<String>,
    regex: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    rules: Vec<Rule>,
}

struct Rules {
    ids: Vec<String>,
    patterns: RegexSet,
}

const SECRET: &[(&str, &str)] = &[
    ("top-secret", "绝密"),
    ("confidential", "机密"),
    ("secret", "秘密"),
    ("internal", "内部资料"),
    ("retain", "注意保存"),
    ("non-public", "不予公开"),
];
const SENSITIVE: &[(&str, &str)] = &[
    (
        "national-id",
        r"(?:^|[^0-9])[0-9]{17}[0-9Xx](?:$|[^0-9A-Za-z])",
    ),
    ("mobile", r"(?:^|[^0-9])1[3-9][0-9]{9}(?:$|[^0-9])"),
];

fn rules(dir: &Path, scope: Scope) -> Result<Rules> {
    let configured = match xs_platform::open_local_read(&dir.join("compliance-rules.json")) {
        Ok(file) => {
            let mut bytes = Vec::new();
            file.take(MAX_RULES_BYTES + 1).read_to_end(&mut bytes)?;
            ensure!(
                bytes.len() as u64 <= MAX_RULES_BYTES,
                "巡检规则文件超过 64 KiB"
            );
            let config: Config = serde_json::from_slice(&bytes).context("巡检规则 JSON 无效")?;
            ensure!(config.rules.len() <= MAX_RULES, "巡检自定义规则最多 64 条");
            config.rules
        }
        Err(PlatformError::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
            Vec::new()
        }
        Err(error) => return Err(error.into()),
    };
    let defaults = match scope {
        Scope::Secret => SECRET,
        Scope::Sensitive => SENSITIVE,
    };
    let mut ids: Vec<_> = defaults.iter().map(|(id, _)| (*id).to_owned()).collect();
    let mut patterns: Vec<_> = defaults
        .iter()
        .map(|(_, pattern)| (*pattern).to_owned())
        .collect();
    let mut unique: BTreeSet<_> = SECRET
        .iter()
        .chain(SENSITIVE)
        .map(|(id, _)| (*id).to_owned())
        .collect();
    for rule in configured {
        ensure!(
            rule.id.len() <= 48
                && rule
                    .id
                    .as_bytes()
                    .first()
                    .is_some_and(u8::is_ascii_lowercase)
                && rule
                    .id
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
                && unique.insert(rule.id.clone()),
            "巡检规则标识无效、重复或与内置规则冲突"
        );
        let (value, is_literal) = match (rule.literal, rule.regex) {
            (Some(value), None) => (value, true),
            (None, Some(value)) => (value, false),
            _ => anyhow::bail!("每条巡检规则须指定 literal 或 regex 之一"),
        };
        ensure!(
            !value.trim().is_empty() && value.len() <= 512,
            "巡检规则长度无效"
        );
        if matches!(
            (scope, rule.group),
            (Scope::Secret, Group::Secret) | (Scope::Sensitive, Group::Sensitive)
        ) {
            patterns.push(if is_literal {
                regex::escape(&value)
            } else {
                value
            });
            ids.push(rule.id);
        } else if !is_literal {
            // 未选择的规则组也必须能编译，配置错误不能静默保留。
            compile([value])?;
        }
    }
    let patterns = compile(patterns)?;
    Ok(Rules { ids, patterns })
}

fn compile(patterns: impl IntoIterator<Item = String>) -> Result<RegexSet> {
    let set = RegexSetBuilder::new(patterns)
        .size_limit(2 * 1024 * 1024)
        .dfa_size_limit(512 * 1024)
        .build()
        .map_err(|_| anyhow::anyhow!("巡检规则正则无效或超过复杂度上限"))?;
    ensure!(!set.is_match(""), "巡检规则不能匹配空字符串");
    Ok(set)
}

/// 从同一代次生成分页预览或完整的本地台账，导出使用只创建新文件的原子写入。
pub fn scan(
    dir: &Path,
    criteria: Criteria,
    export: Option<&Path>,
    stop: &AtomicBool,
) -> Result<Report> {
    ensure!(
        (1..=MAX_PAGE).contains(&criteria.limit),
        "巡检分页大小应为 1–200"
    );
    ensure!(!stop.load(Ordering::Acquire), "巡检已取消");
    let rules = rules(dir, criteria.scope)?;
    let policy = Policy::load(dir)?;
    let catalog_path = dir.join(CONTENT_DB);
    let catalog = load_db(OpenSnapshot::open(&catalog_path)?, stop, false)?;
    ensure!(
        catalog.scope == policy.token,
        "正文范围已变更，请重新收录正文"
    );
    let mut report = Report {
        generation: catalog.generation,
        coverage_complete: crate::coverage(dir).is_some_and(|coverage| coverage.complete),
        matched: 0,
        omitted_stale: 0,
        exported: 0,
        omitted_unhashed: 0,
        hits: Vec::new(),
    };
    let mut run = |mut export: Option<Ledger<'_>>| -> Result<()> {
        let mut inspect = |doc: Document, matched: &[bool]| -> Result<()> {
            let path = Path::new(&doc.path);
            if !policy.allows(dir, path)? || !content_revision_readable(path, doc.revision) {
                report.omitted_stale += 1;
                return Ok(());
            }
            let in_page = report.matched >= criteria.offset && report.hits.len() < criteria.limit;
            report.matched += 1;
            if in_page || export.is_some() {
                let hit = Hit {
                    path: doc.path,
                    rules: rules
                        .ids
                        .iter()
                        .zip(matched)
                        .filter(|(_, found)| **found)
                        .map(|(id, _)| id.clone())
                        .collect(),
                    modified: doc.revision.modified,
                };
                if let Some(ledger) = &mut export {
                    if let Some(digest) = hash_current(Path::new(&hit.path), doc.revision, stop)? {
                        ledger.write(&hit, &digest)?;
                        report.exported += 1;
                    } else {
                        report.omitted_unhashed += 1;
                    }
                }
                if in_page {
                    report.hits.push(hit);
                }
            }
            Ok(())
        };
        scan_documents(&catalog.connection, &rules, stop, &mut inspect)?;
        if let Some(ledger) = export {
            ledger.finish()?;
        }
        policy.verify(dir)?;
        catalog.stamp.verify(&catalog_path)?;
        ensure!(!stop.load(Ordering::Acquire), "巡检已取消");
        Ok(())
    };
    if let Some(path) = export {
        let format = path
            .extension()
            .and_then(|ext| ext.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        ensure!(
            matches!(format.as_str(), "csv" | "md"),
            "巡检台账文件名须以 .csv 或 .md 结尾"
        );
        let result = xs_platform::write_local_new(path, |file| {
            let ledger = Ledger::new(file, &format)?;
            run(Some(ledger)).map_err(io::Error::other)
        })?;
        if let Some(warning) = result.warning() {
            anyhow::bail!("台账已生成，目录持久化未确认：{warning}");
        }
    } else {
        run(None)?;
    }
    Ok(report)
}

struct Document {
    path: String,
    revision: FileRevision,
}

fn scan_documents(
    db: &rusqlite::Connection,
    rules: &Rules,
    stop: &AtomicBool,
    mut inspect: impl FnMut(Document, &[bool]) -> Result<()>,
) -> Result<()> {
    let mut query = db.prepare(
        "SELECT d.id, d.path, d.revision, s.body
         FROM documents d CROSS JOIN segments s ON s.doc=d.id ORDER BY d.id",
    )?;
    let mut rows = query.query([])?;
    let mut previous = None;
    let mut document = None;
    let mut found = vec![false; rules.ids.len()];
    while let Some(row) = rows.next()? {
        ensure!(!stop.load(Ordering::Acquire), "巡检已取消");
        let id: i64 = row.get(0)?;
        if previous != Some(id) {
            if let Some(document) = document.take() {
                inspect(document, &found)?;
            }
            previous = Some(id);
            found.fill(false);
        }
        let value = row.get_ref(3)?;
        let matches = rules.patterns.matches(value.as_str()?);
        if matches.matched_any() {
            if document.is_none() {
                let revision: String = row.get(2)?;
                document = Some(Document {
                    path: row.get(1)?,
                    revision: serde_json::from_str(&revision)?,
                });
            }
            for rule in matches {
                found[rule] = true;
            }
        }
    }
    if let Some(document) = document {
        inspect(document, &found)?;
    }
    Ok(())
}

fn hash_current(path: &Path, expected: FileRevision, stop: &AtomicBool) -> Result<Option<String>> {
    let Ok(file) = xs_platform::open_local_read_preserve_atime(path) else {
        return Ok(None);
    };
    if FileRevision::from_file(&file).ok() != Some(expected) {
        return Ok(None);
    }
    let mut hash = Sha256::new();
    let mut length = 0;
    let mut reader = (&file).take(expected.size.saturating_add(1));
    let mut buffer = [0; 64 * 1024];
    loop {
        ensure!(!stop.load(Ordering::Acquire), "巡检已取消");
        match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => {
                length += count as u64;
                hash.update(&buffer[..count]);
            }
            Err(_) => return Ok(None),
        }
    }
    Ok((length == expected.size
        && FileRevision::from_file(&file).ok() == Some(expected)
        && FileRevision::at_path(path).ok() == Some(expected))
    .then(|| format!("{:x}", hash.finalize())))
}

enum Ledger<'a> {
    Csv(Box<csv::Writer<&'a mut std::fs::File>>),
    Markdown(io::BufWriter<&'a mut std::fs::File>),
}

impl<'a> Ledger<'a> {
    fn new(file: &'a mut std::fs::File, format: &str) -> io::Result<Self> {
        if format == "csv" {
            let mut writer = csv::Writer::from_writer(file);
            writer.write_record(["本地路径", "命中规则", "修改时间（Unix 秒）", "SHA-256"])?;
            Ok(Self::Csv(Box::new(writer)))
        } else {
            let mut writer = io::BufWriter::new(file);
            writeln!(writer, "# 本地保密自查台账\n\n| 本地路径 | 命中规则 | 修改时间（Unix 秒） | SHA-256 |\n| --- | --- | --- | --- |")?;
            Ok(Self::Markdown(writer))
        }
    }

    fn write(&mut self, hit: &Hit, digest: &str) -> io::Result<()> {
        let rules = hit.rules.join("、");
        let timestamp =
            i128::from(hit.modified.seconds) * 1_000_000_000 + i128::from(hit.modified.nanoseconds);
        let time = format!(
            "{}{}.{:09}",
            if timestamp < 0 { "-" } else { "" },
            timestamp.abs() / 1_000_000_000,
            timestamp.abs() % 1_000_000_000
        );
        match self {
            Self::Csv(writer) => Ok(writer.write_record([&hit.path, &rules, &time, digest])?),
            Self::Markdown(writer) => {
                let path = hit
                    .path
                    .replace('&', "&amp;")
                    .replace('<', "&lt;")
                    .replace('>', "&gt;")
                    .replace('|', "&#124;")
                    .replace('\n', "&#10;")
                    .replace('\r', "&#13;");
                writeln!(
                    writer,
                    "| <code>{path}</code> | {rules} | {time} | {digest} |"
                )
            }
        }
    }

    fn finish(mut self) -> io::Result<()> {
        match &mut self {
            Self::Csv(writer) => writer.flush(),
            Self::Markdown(writer) => writer.flush(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compliance_scan_100k() -> Result<()> {
        let fixture = tempfile::tempdir()?;
        let db = rusqlite::Connection::open_in_memory()?;
        let revision = FileRevision::at_path(fixture.path())?;
        db.execute_batch(
            "CREATE TABLE documents(id INTEGER PRIMARY KEY,path TEXT,revision TEXT);
             CREATE TABLE segments(doc INTEGER,body TEXT);
             CREATE INDEX segments_doc ON segments(doc);",
        )?;
        db.execute(
            "WITH RECURSIVE n(id) AS (SELECT 1 UNION ALL SELECT id+1 FROM n WHERE id<100000)
             INSERT INTO documents SELECT id, printf('synthetic/%d.txt', id), ?1 FROM n",
            [serde_json::to_string(&revision)?],
        )?;
        db.execute(
            "INSERT INTO segments SELECT id,
             CASE WHEN id % 1000 = 0 THEN '会议整理，内部资料。'
                  ELSE '虚构项目的正常工作材料与测试行。' END FROM documents",
            [],
        )?;
        let rules = rules(fixture.path(), Scope::Secret)?;
        let mut count = 0;
        let start = std::time::Instant::now();
        scan_documents(&db, &rules, &AtomicBool::new(false), |_, matched| {
            assert_eq!(matched.iter().filter(|found| **found).count(), 1);
            count += 1;
            Ok(())
        })?;
        println!(
            "compliance_documents=100000 hits={count} engine_ms={}",
            start.elapsed().as_millis()
        );
        assert_eq!(count, 100);
        Ok(())
    }
}
