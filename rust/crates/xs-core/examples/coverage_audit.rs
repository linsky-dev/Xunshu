//! 本机只读对账。输入为抽样路径的 SHA-256，输出仅含计数和样本编号，不输出真实路径。
use anyhow::{ensure, Result};
use sha2::{Digest, Sha256};
use std::{collections::HashMap, path::PathBuf};
use xs_core::{operations, Index};

fn collect(
    index: &Index,
    probes: &HashMap<[u8; 32], usize>,
    found: &mut Vec<usize>,
    mut hits: Option<&mut Vec<usize>>,
) -> Result<()> {
    for row in index.records().filter(|r| !r.is_dir && r.source == "local") {
        let key: [u8; 32] = Sha256::digest(row.path.as_bytes()).into();
        if let Some(&id) = probes.get(&key) {
            found.push(id);
            if let Some(hits) = hits.as_deref_mut() {
                let path = std::path::Path::new(&row.path);
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                let options = xs_core::SearchOptions {
                    limit: 200,
                    ..Default::default()
                };
                let result = index.search(&format!("\"{name}\""), &options, None)?;
                if result.results.iter().any(|r| r.path == row.path) {
                    hits.push(id);
                }
            }
        }
    }
    Ok(())
}
fn main() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let dir = PathBuf::from(args.next().expect("需指定试用目录"));
    let bytes = std::fs::read(args.next().expect("需指定摘要文件"))?;
    let probes: Vec<[u8; 32]> = serde_json::from_slice(&bytes)?;
    let probes: HashMap<_, _> = probes
        .into_iter()
        .enumerate()
        .map(|(i, k)| (k, i))
        .collect();
    let index = operations::load_index(&dir)?;
    let token = index.scope_token().to_owned();
    let mut published = vec![];
    let mut hits = vec![];
    collect(&index, &probes, &mut published, Some(&mut hits))?;
    let generation = index.generation();
    let count = index.len();
    drop(index);
    let folder = dir.join("index");
    let mut staged = vec![];
    let mut total = 0;
    if let Ok(bytes) = std::fs::read(folder.join("name-resume-v1.json")) {
        let manifest: serde_json::Value = serde_json::from_slice(&bytes)?;
        ensure!(manifest["scope"] == token, "断点范围过期");
        for item in manifest["parts"].as_array().expect("缺少分段") {
            let name = item["file"].as_str().expect("缺少文件");
            ensure!(
                name.starts_with("generation-")
                    && name.ends_with(".xsi")
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.'),
                "非法段名"
            );
            let part = Index::open_snapshot(folder.join(name))?;
            ensure!(
                part.scope_token() == token && item["generation"] == part.generation(),
                "断点无效"
            );
            total += part.len();
            collect(&part, &probes, &mut staged, None)?;
        }
    }
    ensure!(
        operations::load_settings(&dir)?.scope_token()? == token,
        "收录范围已变化"
    );
    published.sort_unstable();
    hits.sort_unstable();
    staged.sort_unstable();
    println!(
        "{}",
        serde_json::json!({"generation":generation,"entries":count,"stagedCount":total,
        "published":published,"staged":staged,"nameHits":hits,"samples":probes.len()})
    );
    Ok(())
}
