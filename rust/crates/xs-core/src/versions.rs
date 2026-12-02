//! 将同目录、同格式、相同核心名称的搜索结果归入可展开的版本组。

use crate::SearchHit;
use std::{collections::HashMap, path::Path};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionGroup {
    pub representative: usize,
    pub older: Vec<usize>,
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
    let parent = hit.path.rsplit_once(['/', '\\'])?.0;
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
}
