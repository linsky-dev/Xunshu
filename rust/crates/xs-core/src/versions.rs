//! 将同目录、同格式、相同核心名称的搜索结果归入可展开的版本组。

use crate::{index::ColumnSort, Index, SearchHit, SearchOptions, SearchResponse};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
    time::Instant,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionGroup {
    pub representative: usize,
    pub older: Vec<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VersionPage {
    pub matched_items: usize,
    pub groups: Vec<VersionGroup>,
}

/// 复用文件名查询的单次结果上限。宽泛查询仍可按原文件分页。
pub const MAX_GROUPED_MATCHES: usize = 1000;

/// 只对已完整求值且落在预算内的命中集合执行跨页归组。
pub fn search(
    index: &Index,
    query: &str,
    options: &SearchOptions,
    cancel: Option<&AtomicBool>,
    sort: Option<ColumnSort>,
    boosts: &HashMap<String, i64>,
) -> Result<SearchResponse> {
    let start = Instant::now();
    let run = |options: &SearchOptions| match sort {
        Some(sort) => index.search_sorted(query, options, cancel, sort),
        None if !boosts.is_empty() => index.search_personalized(query, options, cancel, boosts),
        None => index.search(query, options, cancel),
    };
    let mut page = run(options)?;
    if !page.candidate_count_exact || !(1..=MAX_GROUPED_MATCHES).contains(&page.total) {
        return Ok(page);
    }
    let cancelled = || cancel.is_some_and(|flag| flag.load(Ordering::Relaxed));
    if cancelled() {
        return Ok(page);
    }
    let collected;
    let ordered = if options.offset == 0 && page.results.len() == page.total {
        &page.results
    } else {
        let remaining = options
            .time_budget_ms
            .saturating_sub(start.elapsed().as_millis() as u64);
        if remaining == 0 {
            return Ok(page);
        }
        let all = run(&SearchOptions {
            limit: page.total,
            offset: 0,
            time_budget_ms: remaining,
        })?;
        if !all.candidate_count_exact || all.results.len() != page.total || cancelled() {
            page.elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
            return Ok(page);
        }
        collected = all.results;
        &collected
    };
    let mut groups = group_page(ordered);
    if sort.is_some() {
        // 列排序按实际显示的最新版排序。相关度则使用簇内最佳命中的位置。
        groups.sort_unstable_by_key(|group| group.representative);
    }
    let group_total = groups.len();
    if group_total == page.total || cancelled() {
        page.elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
        return Ok(page);
    }
    let mut paged_groups = Vec::new();
    let mut results = Vec::new();
    for group in groups.into_iter().skip(options.offset).take(options.limit) {
        let representative = results.len();
        results.push(ordered[group.representative].clone());
        let older = group
            .older
            .into_iter()
            .map(|row| {
                let relative_row = results.len();
                results.push(ordered[row].clone());
                relative_row
            })
            .collect();
        paged_groups.push(VersionGroup {
            representative,
            older,
        });
    }
    page.version_page = Some(VersionPage {
        matched_items: page.total,
        groups: paged_groups,
    });
    page.total = group_total;
    page.results = results;
    page.elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
    Ok(page)
}

pub fn group_page(hits: &[SearchHit]) -> Vec<VersionGroup> {
    let mut groups = Vec::<VersionGroup>::new();
    let mut matching = HashMap::new();
    for (row, hit) in hits.iter().enumerate() {
        let key = version_key(hit);
        let group = key.and_then(|key| {
            use std::collections::hash_map::Entry;
            match matching.entry(key) {
                Entry::Occupied(entry) => Some(*entry.get()),
                Entry::Vacant(entry) => {
                    entry.insert(groups.len());
                    None
                }
            }
        });
        if let Some(index) = group {
            let group: &mut VersionGroup = &mut groups[index];
            let current = group.representative;
            if hit.modified > hits[current].modified {
                group
                    .older
                    .push(std::mem::replace(&mut group.representative, row));
            } else {
                group.older.push(row);
            }
        } else {
            groups.push(VersionGroup {
                representative: row,
                older: Vec::new(),
            });
        }
    }
    for group in &mut groups {
        group
            .older
            .sort_by_key(|row| std::cmp::Reverse(hits[*row].modified));
    }
    groups
}

fn version_key(hit: &SearchHit) -> Option<(&str, String, String)> {
    if hit.is_dir || hit.source != "local" {
        return None;
    }
    let parent = crate::index::split_path(&hit.path).ok()?.0;
    let name = Path::new(&hit.name);
    let extension = xs_query::fold(name.extension()?.to_str()?);
    if !xs_query::category_extensions("document")?.contains(&extension.as_str()) {
        return None;
    }
    let folded = xs_query::fold(name.file_stem()?.to_str()?);
    let mut stem = folded.as_str();
    let trim = |ch: char| matches!(ch, ' ' | '_' | '-' | '.' | '·');
    const MARKERS: &[&str] = &[
        "领导审定版",
        "征求意见稿",
        "正式发布版",
        "真终版",
        "最终版",
        "审定版",
        "定稿版",
        "修改版",
        "修订版",
        "送审版",
        "终版",
        "定稿",
        "终稿",
        "初稿",
        "草稿",
        "修改稿",
        "修订稿",
        "备份",
        "副本",
        "修改",
        "修订",
        " final",
        "_final",
        "-final",
        " draft",
        "_draft",
        "-draft",
        " copy",
        "_copy",
        "-copy",
    ];
    loop {
        let copy = stem
            .strip_suffix(')')
            .and_then(|value| value.rsplit_once('('))
            .filter(|(_, n)| {
                (1..=3).contains(&n.trim().len()) && n.trim().bytes().all(|b| b.is_ascii_digit())
            })
            .map(|(left, _)| left);
        let marker = MARKERS.iter().find_map(|marker| stem.strip_suffix(marker));
        let Some(next) = copy.or(marker).map(|next| next.trim_end_matches(trim)) else {
            break;
        };
        if next.chars().count() < 2 {
            break;
        }
        stem = next;
    }
    Some((parent, stem.to_owned(), extension))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_group_draws_its_representative_from_beyond_the_original_page() {
        use crate::{index::SortColumn, FileRecord, IndexBuilder};
        let mut builder = IndexBuilder::default();
        for (path, modified) in [
            ("/case/材料01.docx", 1),
            ("/case/材料02.docx", 2),
            ("/case/材料03.docx", 3),
            ("/case/材料01_终版.docx", 4),
            ("/other/材料01_修改.docx", 5),
            ("/case/材料01_终版.pdf", 6),
        ] {
            builder
                .add(FileRecord {
                    path: path.into(),
                    size: 10,
                    modified,
                    is_dir: false,
                    source: "local".into(),
                })
                .unwrap();
        }
        let index = builder.finish(7).unwrap();
        let sort = ColumnSort {
            column: SortColumn::Modified,
            descending: false,
        };
        let options = SearchOptions {
            limit: 2,
            ..Default::default()
        };
        let ordinary = index.search_sorted("材料", &options, None, sort).unwrap();
        assert_eq!(ordinary.results[0].name, "材料01.docx");
        let grouped = search(&index, "材料", &options, None, Some(sort), &HashMap::new()).unwrap();
        let versions = grouped.version_page.as_ref().unwrap();
        assert_eq!(
            (grouped.total, versions.matched_items, versions.groups.len()),
            (5, 6, 2)
        );
        assert_eq!(grouped.results[0].name, "材料02.docx");
        assert_eq!(grouped.results[1].name, "材料03.docx");

        let next = search(
            &index,
            "材料",
            &SearchOptions {
                offset: 2,
                ..options
            },
            None,
            Some(sort),
            &HashMap::new(),
        )
        .unwrap();
        let next_groups = &next.version_page.as_ref().unwrap().groups;
        assert_eq!(next_groups.len(), 2);
        assert_eq!(next.results[0].name, "材料01_终版.docx");
        assert_eq!(next.results[next_groups[0].older[0]].name, "材料01.docx");
        assert_eq!(
            next.results[next_groups[1].representative].path,
            "/other/材料01_修改.docx"
        );
    }

    fn hit(directory: &str, name: &str, modified: i64) -> SearchHit {
        SearchHit {
            id: modified as u32,
            path: format!("{directory}/{name}"),
            name: name.into(),
            size: 12,
            modified,
            is_dir: false,
            source: "local".into(),
            score: 0,
        }
    }

    #[test]
    fn versions_fold_only_same_directory_and_type_and_keep_latest() {
        let files = [
            hit("/a", "汇报.docx", 1),
            hit("/b", "汇报.docx", 9),
            hit("/a", "汇报_修改.docx", 2),
            hit("/a", "汇报_领导审定版（1）.docx", 3),
            hit("/a", "汇报_终版_真终版.docx", 4),
            hit("/a", "汇报_终版.pdf", 5),
            hit("/a", "汇报（2026）.docx", 6),
        ];
        let groups = group_page(&files);
        assert_eq!(groups.len(), 4);
        assert_eq!(
            groups[0],
            VersionGroup {
                representative: 4,
                older: vec![3, 2, 0]
            }
        );
        assert_eq!(groups[1].representative, 1);
    }

    #[test]
    fn grouping_1000_versions_preserves_every_row() {
        let input = (0..250)
            .flat_map(|record| {
                (0..4).map(move |variant| {
                    hit(
                        "/corpus",
                        &format!("报送材料{record}_审定版({variant}).pdf"),
                        record * 4 + variant,
                    )
                })
            })
            .collect::<Vec<_>>();
        let start = std::time::Instant::now();
        let result = group_page(&input);
        println!(
            "xunshu_version_group_count={} elapsed_us={}",
            result.len(),
            start.elapsed().as_micros()
        );
        assert_eq!(result.len(), 250);
        assert!(result.iter().all(|group| group.older.len() == 3));
    }

    #[test]
    fn large_and_cancelled_queries_keep_the_regular_file_page() {
        use crate::{FileRecord, IndexBuilder};
        let mut builder = IndexBuilder::default();
        for variant in 0..=MAX_GROUPED_MATCHES {
            let path = match variant {
                0 => "/report/材料.pdf".to_owned(),
                1 => "/report/材料_终稿.pdf".to_owned(),
                _ => format!("/report/材料_{variant}.pdf"),
            };
            builder
                .add(FileRecord {
                    path,
                    size: 10,
                    modified: 0,
                    is_dir: false,
                    source: "local".into(),
                })
                .unwrap();
        }
        let index = builder.finish(1).unwrap();
        let options = SearchOptions {
            limit: 10,
            offset: 100,
            ..Default::default()
        };
        let ordinary = index.search("材料", &options, None).unwrap();
        let filtered = search(&index, "材料", &options, None, None, &HashMap::new()).unwrap();
        assert_eq!(filtered.total, MAX_GROUPED_MATCHES + 1);
        assert!(filtered.version_page.is_none());
        assert!(filtered
            .results
            .iter()
            .map(|hit| hit.id)
            .eq(ordinary.results.iter().map(|hit| hit.id)));

        let cancelled = AtomicBool::new(true);
        let stopped = search(
            &index,
            "材料",
            &options,
            Some(&cancelled),
            None,
            &HashMap::new(),
        )
        .unwrap();
        assert!(!stopped.complete && stopped.version_page.is_none() && stopped.results.is_empty());
    }
}
