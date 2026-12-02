//! 材料副本、清单和命中片段。篮内记录绑定文件对象修订号。

use crate::{FileRevision, Policy, SearchResponse};
use anyhow::{ensure, Context, Result};
use std::{
    fs::File,
    io::{self, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};
use xs_platform::{LocalWriteOutcome, Settings};
use zip::{write::SimpleFileOptions, CompressionMethod, ZipWriter};

pub const MAX_ITEMS: usize = 200;
const MANIFEST_MD: &str = "目录清单.md";
const MANIFEST_CSV: &str = "目录清单.csv";

#[derive(Clone)]
pub struct Item {
    path: PathBuf,
    revision: FileRevision,
    snippet: Option<String>,
}

impl Item {
    pub fn from_filename(profile: &Path, path: PathBuf, revision: FileRevision) -> Result<Self> {
        let item = Self {
            path,
            revision,
            snippet: None,
        };
        item.authorize(&Settings::load(profile.join("settings.json"))?)?;
        Ok(item)
    }

    pub fn from_content(profile: &Path, response: &SearchResponse, row: usize) -> Result<Self> {
        crate::validate_response(profile, response)?;
        let hit = response.hits.get(row).context("正文结果已更新")?;
        Ok(Self {
            path: PathBuf::from(&hit.path),
            revision: hit.revision,
            snippet: Some(hit.snippet.clone()),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn has_snippet(&self) -> bool {
        self.snippet.is_some()
    }

    fn authorize(&self, settings: &Settings) -> Result<()> {
        ensure!(
            settings.allows_filename(&self.path, false)?
                || (self.snippet.is_some()
                    && settings.content_enabled
                    && settings.allows_content(&self.path, false)?),
            "材料已退出收录范围"
        );
        ensure!(
            FileRevision::at_path(&self.path)? == self.revision,
            "材料已变更，请重新搜索并加入"
        );
        ensure!(
            self.path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some(),
            "材料缺少可用名称"
        );
        Ok(())
    }

    fn copy_to(&self, output: &mut impl Write) -> Result<()> {
        let mut input = xs_platform::open_local_read_preserve_atime(&self.path)?;
        ensure!(
            FileRevision::from_file(&input)? == self.revision,
            "材料已变更，请重新搜索并加入"
        );
        let copied = io::copy(&mut input, output)?;
        ensure!(
            copied == self.revision.size
                && FileRevision::from_file(&input)? == self.revision
                && FileRevision::at_path(&self.path)? == self.revision,
            "材料在复制时发生变更"
        );
        Ok(())
    }
}

pub fn merge_snippets(profile: &Path, items: &[Item]) -> Result<String> {
    let policy = Policy::load(profile)?;
    let mut fragments = Vec::new();
    for item in items {
        if let Some(snippet) = &item.snippet {
            ensure!(
                policy.allows(profile, &item.path)?,
                "材料正文已退出收录范围"
            );
            item.authorize(&policy.settings)?;
            let name = item
                .path
                .file_name()
                .context("材料缺少名称")?
                .to_string_lossy();
            fragments.push(format!("{name}\n{snippet}"));
        }
    }
    ensure!(!fragments.is_empty(), "请先从正文结果加入要汇总的命中片段");
    policy.verify(profile)?;
    Ok(fragments.join("\n\n"))
}

fn numbered_name(item: &Item, ordinal: usize) -> String {
    let name = item.path.file_name().unwrap_or_default().to_string_lossy();
    let mut safe = name
        .chars()
        .map(|ch| {
            if ch.is_control() || matches!(ch, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
            {
                '_'
            } else {
                ch
            }
        })
        .collect::<String>();
    if safe.len() > 190 {
        let mut end = 170;
        while !safe.is_char_boundary(end) {
            end -= 1;
        }
        let ext = Path::new(&safe)
            .extension()
            .and_then(|ext| ext.to_str())
            .filter(|ext| ext.len() <= 16)
            .map(str::to_owned);
        safe.truncate(end);
        if let Some(ext) = ext {
            safe.push('.');
            safe.push_str(&ext);
        }
    }
    format!("{ordinal:02}_{}", safe.trim_end_matches([' ', '.']))
}

fn manifests(items: &[Item], names: &[String]) -> Result<(Vec<u8>, Vec<u8>)> {
    let mut md = String::from(
        "# 目录清单\n\n| 文件名 | 大小（字节） | 最后修改时间（Unix 秒） |\n| --- | --- | --- |\n",
    );
    let mut csv = csv::Writer::from_writer(Vec::new());
    csv.write_record(["文件名", "大小（字节）", "最后修改时间（Unix 秒）"])?;
    for (item, name) in items.iter().zip(names) {
        let size = item.revision.size.to_string();
        let modified = item.revision.modified.seconds.to_string();
        let escaped = name.replace(['`', '[', ']', '&'], "_");
        md.push_str(&format!("| {escaped} | {size} | {modified} |\n"));
        csv.write_record([name, &size, &modified])?;
    }
    Ok((md.into_bytes(), csv.into_inner()?))
}

/// 输出是新建的 ZIP 或目录，篮中顺序决定副本序号。
pub fn export(
    profile: &Path,
    items: &[Item],
    destination: &Path,
    archive: bool,
) -> Result<LocalWriteOutcome> {
    ensure!(
        (1..=MAX_ITEMS).contains(&items.len()),
        "请先向汇编篮添加材料"
    );
    xs_platform::validate_local_path(destination, true)?;
    ensure!(!destination.try_exists()?, "目标已存在，请选择新名称");
    let settings_path = profile.join("settings.json");
    let settings_revision = FileRevision::at_path(&settings_path)?;
    let settings = Settings::load(&settings_path)?;
    let verify = || -> Result<()> {
        ensure!(
            FileRevision::at_path(&settings_path)? == settings_revision,
            "导出期间收录设置已变更"
        );
        for item in items {
            item.authorize(&settings)?;
        }
        ensure!(
            FileRevision::at_path(&settings_path)? == settings_revision,
            "导出期间收录设置已变更"
        );
        Ok(())
    };
    verify()?;
    let names = items
        .iter()
        .enumerate()
        .map(|(n, item)| numbered_name(item, n + 1))
        .collect::<Vec<_>>();
    let (md, csv) = manifests(items, &names)?;
    if archive {
        let write = |file: &mut File| -> Result<()> {
            let mut zip = ZipWriter::new(file);
            let options =
                SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
            for (item, name) in items.iter().zip(&names) {
                zip.start_file(
                    name,
                    options.large_file(item.revision.size >= u32::MAX.into()),
                )?;
                item.copy_to(&mut zip)?;
            }
            for (name, bytes) in [(MANIFEST_MD, &md), (MANIFEST_CSV, &csv)] {
                zip.start_file(name, options)?;
                zip.write_all(bytes)?;
            }
            zip.finish()?;
            verify()
        };
        return Ok(xs_platform::write_local_new(destination, |file| {
            write(file).map_err(io::Error::other)
        })?);
    }
    let parent = destination.parent().context("请选择本机目标目录")?;
    let nonce = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let staged = parent.join(format!(".xunshu-materials-{}-{nonce}", std::process::id()));
    xs_platform::create_local_dir_new(&staged)?;
    let result = (|| -> Result<LocalWriteOutcome> {
        for (item, name) in items.iter().zip(&names) {
            xs_platform::write_local_new(&staged.join(name), |file| {
                item.copy_to(file).map_err(io::Error::other)
            })?;
        }
        xs_platform::atomic_write_local(&staged.join(MANIFEST_MD), &md, false)?;
        xs_platform::atomic_write_local(&staged.join(MANIFEST_CSV), &csv, false)?;
        verify()?;
        Ok(xs_platform::publish_local_dir_new(&staged, destination)?)
    })();
    if result.is_err() {
        for name in names
            .iter()
            .map(String::as_str)
            .chain([MANIFEST_MD, MANIFEST_CSV])
        {
            let _ = xs_platform::remove_local_file(&staged.join(name));
        }
        let _ = std::fs::remove_dir(staged);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn exports_new_numbered_copies_with_both_manifests_and_rejects_stale_sources() -> Result<()> {
        let root = tempfile::tempdir()?;
        let docs = root.path().join("docs");
        std::fs::create_dir(&docs)?;
        let original = docs.join("合成报告.txt");
        std::fs::write(&original, b"sample")?;
        let settings = Settings {
            roots: vec![xs_platform::Scope::new(docs.to_str().unwrap())],
            ..Default::default()
        };
        settings.save(root.path().join("settings.json"))?;
        let revision = FileRevision::at_path(&original)?;
        let items = [Item::from_filename(
            root.path(),
            original.clone(),
            revision,
        )?];
        let zip_path = root.path().join("材料.zip");
        export(root.path(), &items, &zip_path, true)?;
        let mut zip = zip::ZipArchive::new(File::open(&zip_path)?)?;
        let mut text = String::new();
        zip.by_name("01_合成报告.txt")?.read_to_string(&mut text)?;
        assert_eq!(text, "sample");
        assert!(zip.by_name(MANIFEST_MD).is_ok());
        assert!(zip.by_name(MANIFEST_CSV).is_ok());
        assert!(export(root.path(), &items, &zip_path, true).is_err());
        let folder = root.path().join("材料");
        export(root.path(), &items, &folder, false)?;
        assert_eq!(std::fs::read(folder.join("01_合成报告.txt"))?, b"sample");
        assert!(folder.join(MANIFEST_MD).is_file() && folder.join(MANIFEST_CSV).is_file());
        assert_eq!(std::fs::read(&original)?, b"sample");
        std::fs::write(&original, b"changed sample")?;
        let failed = root.path().join("失败.zip");
        assert!(export(root.path(), &items, &failed, true).is_err());
        assert!(!failed.exists());
        Ok(())
    }
}
