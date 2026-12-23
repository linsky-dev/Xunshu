//! 用户主动导出 ZIP 中的一份办公文件。只读取命中的成员，不在原目录展开归档树。

use crate::{
    archive,
    extract::{MAX_ARCHIVE_ENTRIES, MAX_INPUT, MAX_ZIP_NESTING},
    is_cloud_placeholder, Location, Policy,
};
use anyhow::{ensure, Context, Result};
use std::{
    io::{self, Cursor, Read, Seek, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};
use xs_platform::FileRevision;
use zip::ZipArchive;

const MAX_EXPORTED_BYTES: u64 = 32 * 1024 * 1024;
static EXPORT_SEQUENCE: AtomicU64 = AtomicU64::new(0);

fn office_extension(ext: &str) -> bool {
    matches!(
        ext,
        "doc"
            | "docx"
            | "wps"
            | "xls"
            | "xlsx"
            | "et"
            | "ppt"
            | "pptx"
            | "dps"
            | "pdf"
            | "ofd"
            | "odt"
            | "ods"
            | "odp"
            | "rtf"
            | "txt"
            | "csv"
            | "md"
    )
}

fn member_chain<'a>(path: &Path, location: &'a Location) -> Option<Vec<&'a str>> {
    if !path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("zip"))
    {
        return None;
    }
    let mut chain = Vec::new();
    let mut location = location;
    while let Location::ArchiveEntry { entry, inner } = location {
        if entry.len() > 4096
            || !archive::is_safe_archive_path(entry)
            || entry.contains([':', '\\'])
            || entry.split('/').any(|part| part.is_empty() || part == ".")
            || entry.chars().any(char::is_control)
        {
            return None;
        }
        chain.push(entry.as_str());
        if chain.len() > usize::from(MAX_ZIP_NESTING) {
            return None;
        }
        let ext = archive::entry_extension(entry);
        if office_extension(&ext) {
            // 页眉、页脚等定位属于文档片段。导出的是它们所属的办公文件。
            return Some(chain);
        }
        if ext != "zip" {
            return None;
        }
        location = inner;
    }
    None
}

/// 供界面决定是否显示导出按钮。真正执行时会重新检查路径、范围和修订。
pub fn can_export_archive_office_member(path: &str, location: &Location) -> bool {
    member_chain(Path::new(path), location).is_some()
}

fn read_entry<R: Read + Seek>(
    source: R,
    target: &str,
    budget: &mut u64,
    cancel: &AtomicBool,
) -> Result<Vec<u8>> {
    ensure!(!cancel.load(Ordering::Acquire), "已取消导出");
    let mut zip = ZipArchive::new(source).context("无法读取 ZIP 目录")?;
    ensure!(zip.len() <= MAX_ARCHIVE_ENTRIES, "ZIP 成员数量超出导出预算");
    let mut selected = None;
    for i in 0..zip.len() {
        ensure!(!cancel.load(Ordering::Acquire), "已取消导出");
        let metadata = zip.by_index_data(i)?;
        let Some(name) = metadata
            .name()
            .ok()
            .and_then(|name| archive::sanitize_archive_entry_name(&name))
        else {
            continue;
        };
        if name == target {
            ensure!(selected.is_none(), "ZIP 含有同名成员，无法确定目标文件");
            ensure!(metadata.is_file(), "目标成员不是普通文件");
            ensure!(!metadata.encrypted(), "目标成员已加密");
            selected = Some(i);
        }
    }
    let mut entry = zip.by_index(selected.context("ZIP 中已找不到该成员，请重新搜索")?)?;
    let size = entry.size();
    ensure!(size <= *budget, "成员展开大小超出导出预算");
    let mut bytes = Vec::with_capacity(size as usize);
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        ensure!(!cancel.load(Ordering::Acquire), "已取消导出");
        let count = entry.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        ensure!(
            bytes.len() as u64 + count as u64 <= size,
            "成员实际尺寸与 ZIP 目录不符"
        );
        bytes.extend_from_slice(&buffer[..count]);
    }
    ensure!(bytes.len() as u64 == size, "成员实际尺寸与 ZIP 目录不符");
    *budget -= size;
    Ok(bytes)
}

fn destination_name(entry: &str, timestamp: u128, sequence: u64) -> String {
    let name = entry.rsplit('/').next().unwrap_or(entry);
    let (stem, ext) = name.rsplit_once('.').unwrap_or((name, "txt"));
    // 前缀来自程序。归档名只提供可读的短文件名，不能指定目录、设备名或数据流。
    let label: String = stem
        .chars()
        .filter(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_'))
        .take(48)
        .collect();
    format!(
        "{timestamp}-{sequence}-{}.{}",
        if label.trim().is_empty() {
            "文档"
        } else {
            label.trim()
        },
        ext.to_ascii_lowercase()
    )
}

/// 将所选 ZIP 办公成员保存到数据目录的 archive-exports 子目录，拒绝覆盖同名文件。
/// 调用者可展示导出位置。这个 API 不运行外部程序。
pub fn export_archive_office_member(
    dir: &Path,
    path: &Path,
    location: &Location,
    revision: FileRevision,
    cancel: &AtomicBool,
) -> Result<PathBuf> {
    let chain = member_chain(path, location).context("该成员不支持导出")?;
    let policy = Policy::load(dir)?;
    ensure!(policy.allows(dir, path)?, "归档包已超出授权正文范围");
    let file = xs_platform::open_local_document(path)?;
    ensure!(!is_cloud_placeholder(&file), "归档包尚未下载到本机");
    ensure!(
        FileRevision::from_file(&file)? == revision && revision.size <= MAX_INPUT as u64,
        "归档包超出导出预算或已改变，请重新搜索"
    );
    let mut budget = MAX_EXPORTED_BYTES;
    let mut content = read_entry(&file, chain[0], &mut budget, cancel)?;
    for target in &chain[1..] {
        content = read_entry(Cursor::new(content), target, &mut budget, cancel)?;
    }
    let verify = || {
        ensure!(!cancel.load(Ordering::Acquire), "已取消导出");
        policy.verify(dir)?;
        ensure!(
            FileRevision::from_file(&file)? == revision && FileRevision::at_path(path)? == revision,
            "归档包在导出过程中已变更"
        );
        Ok::<(), anyhow::Error>(())
    };
    verify()?;
    let exports = dir.join("archive-exports");
    xs_platform::create_local_dir_all(&exports)?;
    let timestamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis();
    let sequence = EXPORT_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let destination = exports.join(destination_name(
        chain[chain.len() - 1],
        timestamp,
        sequence,
    ));
    xs_platform::write_local_new(&destination, |output| {
        for chunk in content.chunks(64 * 1024) {
            if cancel.load(Ordering::Acquire) {
                return Err(io::Error::other("已取消导出"));
            }
            output.write_all(chunk)?;
        }
        verify().map_err(io::Error::other)
    })?;
    Ok(destination)
}

#[cfg(test)]
mod tests {
    use super::*;
    use xs_platform::{Scope, Settings};
    use zip::{write::SimpleFileOptions, ZipWriter};

    fn location(entry: &str) -> Location {
        Location::ArchiveEntry {
            entry: entry.into(),
            inner: Box::new(Location::Text { line: 1 }),
        }
    }

    #[test]
    fn export_checks_revision_and_scope_and_does_not_use_archive_directories() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("docs");
        let profile = temp.path().join("profile");
        std::fs::create_dir(&root)?;
        std::fs::create_dir(&profile)?;
        let archive = root.join("测试.zip");
        let mut zip = ZipWriter::new(std::fs::File::create(&archive)?);
        zip.start_file(
            "任免/关于甲某等同志的通知.txt",
            SimpleFileOptions::default(),
        )?;
        zip.write_all("此处为合成的办公资料。".as_bytes())?;
        let mut nested = ZipWriter::new(Cursor::new(Vec::new()));
        nested.start_file("附件/清单.csv", SimpleFileOptions::default())?;
        nested.write_all("编号,说明\n1,合成测试".as_bytes())?;
        let nested = nested.finish()?.into_inner();
        zip.start_file("二级资料.zip", SimpleFileOptions::default())?;
        zip.write_all(&nested)?;
        zip.finish()?;
        let scopes = vec![Scope::new(root.to_str().unwrap())];
        let mut settings = Settings {
            roots: scopes.clone(),
            content_enabled: true,
            content_roots: scopes,
            ..Settings::default()
        };
        settings.save(profile.join("settings.json"))?;
        let rev = FileRevision::at_path(&archive)?;
        let cancel = AtomicBool::new(false);
        let loc = location("任免/关于甲某等同志的通知.txt");
        let destination = export_archive_office_member(&profile, &archive, &loc, rev, &cancel)?;
        assert_eq!(
            destination.parent(),
            Some(profile.join("archive-exports").as_path())
        );
        assert_eq!(
            std::fs::read_to_string(destination)?,
            "此处为合成的办公资料。"
        );
        let nested = Location::ArchiveEntry {
            entry: "二级资料.zip".into(),
            inner: Box::new(location("附件/清单.csv")),
        };
        let nested_path = export_archive_office_member(&profile, &archive, &nested, rev, &cancel)?;
        assert_eq!(
            std::fs::read_to_string(nested_path)?,
            "编号,说明\n1,合成测试"
        );
        assert!(export_archive_office_member(
            &profile,
            &archive,
            &loc,
            rev,
            &AtomicBool::new(true)
        )
        .is_err());
        let mut stale = rev;
        stale.size += 1;
        assert!(export_archive_office_member(&profile, &archive, &loc, stale, &cancel).is_err());
        settings.content_enabled = false;
        settings.save(profile.join("settings.json"))?;
        assert!(export_archive_office_member(&profile, &archive, &loc, rev, &cancel).is_err());
        Ok(())
    }

    #[test]
    fn export_rejects_programs_and_ambiguous_member_paths() {
        assert!(can_export_archive_office_member(
            "公文.zip",
            &location("附件/清单.xlsx")
        ));
        for entry in [
            "../附件.txt",
            "/ABS.pdf",
            "附件:备用.docx",
            "附件//报告.docx",
            "报告.exe",
            "报告.docm",
        ] {
            assert!(
                !can_export_archive_office_member("公文.zip", &location(entry)),
                "{entry}"
            );
        }
        assert!(!can_export_archive_office_member(
            "公文.docx",
            &location("页眉(1)")
        ));
    }
}
