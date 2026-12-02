//! 在抽取工作进程内读取压缩包目录与有界正文，不落盘。

use super::{Location, Segments, MAX_ARCHIVE_ENTRIES, MAX_EXPANDED};
use anyhow::{ensure, Context, Result};
use std::{
    collections::BTreeSet,
    io::{Cursor, Read},
    path::Path,
};

const DEFAULT_CONTENT_MIB: usize = 20;
const MAX_NESTING: usize = 2;

pub(crate) fn content_limit() -> Result<usize> {
    let Some(value) = std::env::var_os("XUNSHU_ARCHIVE_CONTENT_MIB") else {
        return Ok(DEFAULT_CONTENT_MIB * 1024 * 1024);
    };
    let value = value
        .to_str()
        .and_then(|text| text.parse::<usize>().ok())
        .filter(|size| *size <= super::MAX_INPUT / (1024 * 1024))
        .context("XUNSHU_ARCHIVE_CONTENT_MIB 应为 0–32 的整数")?;
    Ok(value * 1024 * 1024)
}

pub(super) fn archive_extension(extension: &str) -> bool {
    matches!(extension, "zip" | "tar" | "7z")
}

struct Visitor<'a> {
    result: &'a mut Segments,
    prefix: &'a str,
    depth: usize,
    take_body: bool,
    body_limit: usize,
    seen: BTreeSet<String>,
    expanded: u64,
}

impl Visitor<'_> {
    fn entry(&mut self, name: &str, size: u64, reader: &mut dyn Read) -> Result<()> {
        let name = name.strip_prefix("./").unwrap_or(name);
        ensure!(
            !name.is_empty()
                && name.len() <= 1024
                && !name.contains(['\\', ':', '\0', '!'])
                && name.split('/').all(|part| !matches!(part, "" | "." | ".."))
                && name.chars().all(|ch| !ch.is_control()),
            "压缩包成员路径无效"
        );
        ensure!(
            self.seen.len() < MAX_ARCHIVE_ENTRIES && self.seen.insert(name.to_owned()),
            "压缩包成员数量或名称无效"
        );
        let member = if self.prefix.is_empty() {
            name.to_owned()
        } else {
            format!("{}!/{name}", self.prefix)
        };
        let location = |inner| Location::ArchiveMember {
            member: member.clone(),
            inner,
        };
        self.result.add(&member, location(None))?;
        let extension = Path::new(name)
            .extension()
            .and_then(|value| value.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        if !self.take_body || size > self.body_limit as u64 || !super::supports(&extension, false) {
            return Ok(());
        }
        let nesting = archive_extension(&extension);
        if nesting && self.depth >= MAX_NESTING {
            return Ok(());
        }
        self.expanded = self
            .expanded
            .checked_add(size)
            .context("压缩包展开字节数溢出")?;
        ensure!(self.expanded <= MAX_EXPANDED, "压缩包正文展开预算已用完");
        let mut bytes = Vec::new();
        reader.take(size + 1).read_to_end(&mut bytes)?;
        ensure!(bytes.len() as u64 == size, "压缩包成员的展开长度不匹配");
        if nesting {
            walk(
                &extension,
                &bytes,
                self.result,
                &member,
                self.depth + 1,
                self.body_limit,
            )?;
        } else {
            for segment in super::extract(
                &extension,
                &bytes,
                false,
                &mut xs_inference::DocumentOcr::default(),
            )? {
                self.result
                    .add(&segment.text, location(Some(Box::new(segment.location))))?;
            }
        }
        Ok(())
    }
}

pub(super) fn extract(ext: &str, bytes: &[u8], result: &mut Segments) -> Result<()> {
    walk(ext, bytes, result, "", 0, content_limit()?)
}

fn walk(
    ext: &str,
    bytes: &[u8],
    result: &mut Segments,
    prefix: &str,
    depth: usize,
    body_limit: usize,
) -> Result<()> {
    let mut visitor = Visitor {
        result,
        prefix,
        depth,
        take_body: body_limit > 0 && bytes.len() <= body_limit,
        body_limit,
        seen: BTreeSet::new(),
        expanded: 0,
    };
    match ext {
        "zip" => {
            let mut zip = zip::ZipArchive::new(Cursor::new(bytes))?;
            ensure!(zip.len() <= MAX_ARCHIVE_ENTRIES, "ZIP 成员数量超出预算");
            visitor.take_body &= zip
                .decompressed_size()
                .is_some_and(|size| size <= u128::from(MAX_EXPANDED));
            for index in 0..zip.len() {
                let mut entry = if visitor.take_body {
                    zip.by_index(index)?
                } else {
                    zip.by_index_raw(index)?
                };
                if !entry.is_file()
                    || entry
                        .unix_mode()
                        .is_some_and(|mode| !matches!(mode & 0o170000, 0 | 0o100000))
                {
                    continue;
                }
                let name = entry.name()?.into_owned();
                visitor.entry(&name, entry.size(), &mut entry)?;
            }
        }
        "tar" => {
            let mut tar = tar::Archive::new(bytes);
            for (index, entry) in tar.entries()?.raw(true).enumerate() {
                ensure!(index < MAX_ARCHIVE_ENTRIES, "TAR 成员数量超出预算");
                let mut entry = entry?;
                let kind = entry.header().entry_type();
                ensure!(
                    !kind.is_gnu_longname()
                        && !kind.is_gnu_longlink()
                        && !kind.is_pax_local_extensions()
                        && !kind.is_pax_global_extensions(),
                    "TAR 扩展元数据暂无法核验"
                );
                if kind.is_file() {
                    let name = std::str::from_utf8(&entry.path_bytes())
                        .context("TAR 成员名称不是有效 UTF-8")?
                        .to_owned();
                    visitor.entry(&name, entry.size(), &mut entry)?;
                }
            }
        }
        "7z" => {
            use sevenz_rust2::{ArchiveReader, Error, Password};
            let mut archive = ArchiveReader::new(Cursor::new(bytes), Password::empty())?;
            let files = &archive.archive().files;
            ensure!(files.len() <= MAX_ARCHIVE_ENTRIES, "7z 成员数量超出预算");
            let regular = |entry: &sevenz_rust2::ArchiveEntry| {
                !entry.is_directory
                    && !entry.is_anti_item
                    && entry.windows_attributes & 0x400 == 0
                    && !matches!((entry.windows_attributes >> 16) & 0o170000, 0o120000)
            };
            let size = files
                .iter()
                .try_fold(0_u64, |size, entry| size.checked_add(entry.size))
                .context("7z 展开大小溢出")?;
            if visitor.take_body && size <= MAX_EXPANDED {
                archive.for_each_entries(|entry, reader| {
                    if regular(entry) {
                        visitor
                            .entry(&entry.name, entry.size, reader)
                            .map_err(|error| Error::Other(error.to_string().into()))?;
                    }
                    Ok(true)
                })?;
            } else {
                visitor.take_body = false;
                for entry in files.iter().filter(|entry| regular(entry)) {
                    visitor.entry(&entry.name, entry.size, &mut std::io::empty())?;
                }
            }
        }
        _ => unreachable!(),
    }
    Ok(())
}
