//! 本地只读外部数据连接器（严格离线，仅读取用户明确授权的本地文件）。
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{io::Read, path::Path};

const MAX_BOOKMARK_BYTES: u64 = 16 * 1024 * 1024;
const MAX_BOOKMARK_DEPTH: usize = 32;
const MAX_BOOKMARK_ITEMS: usize = 20_000;
const MAX_FIELD_BYTES: usize = 8 * 1024;
const MAX_GIT_METADATA_BYTES: u64 = 256 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConnectorItem {
    pub source: String,
    pub title: String,
    pub uri: String,
    pub snippet: String,
}

/// 有界读取本地书签文件，拒绝网络路径/超大文件并限制读取量。
/// UI 和其他消费者均应经此入口，不得直接 fs::read 到内存。
pub fn load_chrome_bookmarks(path: &Path) -> Result<Vec<ConnectorItem>> {
    let file = xs_platform::open_local_read(path)?;
    ensure!(
        file.metadata()?.len() <= MAX_BOOKMARK_BYTES,
        "书签文件超出 16 MiB 限制"
    );
    let mut bytes = Vec::new();
    file.take(MAX_BOOKMARK_BYTES + 1).read_to_end(&mut bytes)?;
    parse_chrome_bookmarks_json(&bytes)
}

/// 解析 Chromium / Chrome / Edge 本地 `Bookmarks` JSON，提取可搜索的书签条目。
pub fn parse_chrome_bookmarks_json(bytes: &[u8]) -> Result<Vec<ConnectorItem>> {
    ensure!(
        bytes.len() as u64 <= MAX_BOOKMARK_BYTES,
        "书签文件超出 16 MiB 限制"
    );
    let root: Value = serde_json::from_slice(bytes).context("无法解析浏览器书签 JSON")?;
    let mut out = Vec::new();
    if let Some(roots) = root.get("roots").and_then(Value::as_object) {
        let mut visited = 0;
        for (folder_name, node) in roots {
            collect_bookmark_node(node, folder_name, 0, &mut visited, &mut out)?;
        }
    }
    Ok(out)
}

fn collect_bookmark_node(
    node: &Value,
    folder_path: &str,
    depth: usize,
    visited: &mut usize,
    out: &mut Vec<ConnectorItem>,
) -> Result<()> {
    *visited += 1;
    ensure!(
        *visited <= MAX_BOOKMARK_ITEMS * 2,
        "书签 JSON 节点超出 40000 项限制"
    );
    ensure!(depth <= MAX_BOOKMARK_DEPTH, "书签目录嵌套层级过深");
    ensure!(out.len() <= MAX_BOOKMARK_ITEMS, "书签项目超出 20000 条限制");
    let Some(obj) = node.as_object() else {
        return Ok(());
    };
    let name = obj.get("name").and_then(Value::as_str).unwrap_or("").trim();
    ensure!(name.len() <= MAX_FIELD_BYTES, "书签名称过长");
    match obj.get("type").and_then(Value::as_str) {
        Some("url") => {
            if let Some(url) = obj.get("url").and_then(Value::as_str) {
                ensure!(url.len() <= MAX_FIELD_BYTES, "书签 URL 过长");
                // 无 UI 自动执行协议：仅允许普通浏览器页面；拒绝 javascript:/data:/file:。
                if url.starts_with("https://") || url.starts_with("http://") {
                    ensure!(out.len() < MAX_BOOKMARK_ITEMS, "书签项目超出 20000 条限制");
                    out.push(ConnectorItem {
                        source: "connector:chrome_bookmarks".into(),
                        title: if name.is_empty() {
                            url.to_owned()
                        } else {
                            name.to_owned()
                        },
                        uri: url.to_owned(),
                        snippet: format!("{folder_path} · {url}"),
                    });
                }
            }
        }
        _ => {
            let next_folder = if name.is_empty() {
                folder_path.to_owned()
            } else {
                format!("{folder_path}/{name}")
            };
            ensure!(next_folder.len() <= MAX_FIELD_BYTES * 2, "书签目录路径过长");
            if let Some(children) = obj.get("children").and_then(Value::as_array) {
                for child in children {
                    collect_bookmark_node(child, &next_folder, depth + 1, visited, out)?;
                }
            }
        }
    }
    Ok(())
}

fn read_git_text(path: &Path) -> Result<String> {
    let file = xs_platform::open_local_read(path)?;
    ensure!(
        file.metadata()?.len() <= MAX_GIT_METADATA_BYTES,
        "Git 元数据超出大小限制"
    );
    let mut bytes = Vec::new();
    file.take(MAX_GIT_METADATA_BYTES + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= MAX_GIT_METADATA_BYTES,
        "Git 元数据超出大小限制"
    );
    String::from_utf8(bytes).context("Git 元数据不是 UTF-8")
}

/// 本地只读探测 Git 仓库元数据（读取 `.git/HEAD` 与 `.git/config`，不执行外部 git 命令）。
pub fn inspect_local_git_repo(repo_root: &Path) -> Result<Option<ConnectorItem>> {
    let git_dir = repo_root.join(".git");
    if !git_dir.is_dir() {
        return Ok(None);
    }
    let head = read_git_text(&git_dir.join("HEAD"))?.trim().to_owned();
    let branch = head
        .strip_prefix("ref: refs/heads/")
        .unwrap_or(if head.is_empty() { "detached" } else { &head });
    let repo_name = repo_root
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("git-repo")
        .to_owned();
    // 远程 URL 可能嵌入 userinfo、token、查询参数，绝不将原始地址传给 UI。
    let config_text = read_git_text(&git_dir.join("config"))?;
    let has_remote = config_text
        .lines()
        .any(|line| line.trim_start().starts_with("url ="));
    let remote = if has_remote {
        "已配置（地址隐藏）"
    } else {
        "未配置"
    };
    Ok(Some(ConnectorItem {
        source: "connector:git_repo".into(),
        title: repo_name,
        uri: repo_root.to_string_lossy().into_owned(),
        snippet: format!("分支: {branch} · 远端: {remote}"),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_chrome_bookmarks_tree_offline() {
        let sample = br#"{
            "roots": {
                "bookmark_bar": {
                    "type": "folder",
                    "name": "Bookmarks Bar",
                    "children": [
                        { "type": "url", "name": "Rust Docs", "url": "https://doc.rust-lang.org/" },
                        {
                            "type": "folder",
                            "name": "Search",
                            "children": [
                                { "type": "url", "name": "Xunshu", "url": "https://example.invalid/xunshu" }
                            ]
                        }
                    ]
                }
            }
        }"#;
        let items = parse_chrome_bookmarks_json(sample).unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].title, "Rust Docs");
        assert!(items[1].snippet.contains("Search"));
    }

    #[test]
    fn inspects_local_git_repository_without_spawning_git() {
        let dir = tempfile::tempdir().unwrap();
        let git = dir.path().join(".git");
        std::fs::create_dir_all(&git).unwrap();
        std::fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(
            git.join("config"),
            "[remote \"origin\"]\n\turl = https://github.com/example/xunshu.git\n",
        )
        .unwrap();
        let item = inspect_local_git_repo(dir.path()).unwrap().unwrap();
        assert!(item.snippet.contains("分支: main"));
        assert!(item.snippet.contains("地址隐藏"));
    }
    #[test]
    fn redacts_git_remote_with_embedded_credentials() {
        let dir = tempfile::tempdir().unwrap();
        let git = dir.path().join(".git");
        std::fs::create_dir_all(&git).unwrap();
        std::fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(git.join("config"),
            "[remote \"origin\"]\n url = https://alice:SECRET_TOKEN@example.com/project.git?token=ALSO_SECRET\n").unwrap();
        let item = inspect_local_git_repo(dir.path()).unwrap().unwrap();
        assert!(!item.snippet.contains("SECRET"));
        assert!(!item.snippet.contains("alice"));
        assert!(!item.snippet.contains("example.com"));
    }

    #[test]
    fn bounds_bookmark_bytes_depth_and_entry_count() {
        assert!(parse_chrome_bookmarks_json(&vec![b'x'; MAX_BOOKMARK_BYTES as usize + 1]).is_err());
        let mut nested = serde_json::json!({"type": "url", "url": "https://example.test"});
        for _ in 0..(MAX_BOOKMARK_DEPTH + 2) {
            nested = serde_json::json!({"type": "folder", "children": [nested]});
        }
        let input = serde_json::json!({"roots": {"bookmark_bar": nested}});
        assert!(parse_chrome_bookmarks_json(&serde_json::to_vec(&input).unwrap()).is_err());
    }
}
