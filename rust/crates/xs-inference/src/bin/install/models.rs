//! 从只读本地介质导入与发布清单一致的模型资产。

use super::{checked_bytes, Manifest};
use anyhow::{ensure, Context, Result};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    fs::File,
    io::{self, Read, Seek, Write},
    path::Path,
};
use xs_inference::Assets;

const MAX_ARCHIVE_BYTES: u64 = 1024 * 1024 * 1024;

pub(super) fn is_resource(release_path: &str) -> bool {
    release_path
        .strip_prefix("resources/")
        .is_some_and(|name| Assets::bundle_files().any(|resource| resource == name))
}

pub(super) fn parse_digest(text: &str) -> Result<String, String> {
    if text.len() != 64 || !text.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err("模型包 SHA-256 必须为 64 位十六进制".into());
    }
    Ok(text.to_ascii_lowercase())
}

pub(super) struct Bundle {
    archive: File,
    zip: bool,
}

impl Bundle {
    pub(super) fn open(root: &Path, source: &Path, digest: &str) -> Result<Self> {
        let extension = source
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        let zip = extension.ends_with(".zip");
        ensure!(
            zip || extension.ends_with(".tar.zst"),
            "模型包必须为 ZIP 或 TAR.ZST"
        );
        let source = xs_platform::open_local_read(source)?;
        ensure!(
            source.metadata()?.len() <= MAX_ARCHIVE_BYTES,
            "模型包超过 1 GiB 限制"
        );
        // 先校验应用私有快照的摘要，再解压同一份字节。
        let mut archive = tempfile::tempfile_in(root)?;
        let mut sha = Sha256::new();
        let mut buffer = [0_u8; 64 * 1024];
        let mut source = source.take(MAX_ARCHIVE_BYTES + 1);
        let mut size = 0;
        loop {
            let n = source.read(&mut buffer)?;
            if n == 0 {
                break;
            }
            size += n as u64;
            ensure!(size <= MAX_ARCHIVE_BYTES, "模型包超过 1 GiB 限制");
            sha.update(&buffer[..n]);
            archive.write_all(&buffer[..n])?;
        }
        ensure!(
            format!("{:x}", sha.finalize()).eq_ignore_ascii_case(digest),
            "模型压缩包 SHA-256 不匹配"
        );
        archive.rewind()?;
        Ok(Self { archive, zip })
    }

    pub(super) fn extract(&mut self, destination: &Path, manifest: &Manifest) -> Result<()> {
        let mut pending = Assets::bundle_files().collect::<BTreeSet<_>>();
        let resources = destination.join("resources");
        xs_platform::create_local_dir_all(&resources)?;
        let mut write_entry = |name: &[u8], size: u64, reader: &mut dyn Read| -> Result<()> {
            let name = std::str::from_utf8(name).context("模型包文件名无效")?;
            let name = pending
                .take(name)
                .context("模型包含多余、重复或不受支持的条目")?;
            let expected = manifest
                .files
                .get(&format!("resources/{name}"))
                .context("发布清单缺少模型条目")?;
            ensure!(
                expected.bytes == size,
                "模型资源大小与发布清单不一致：{name}"
            );
            let outcome = xs_platform::write_local_new(&resources.join(name), |file| {
                checked_bytes(reader, expected, file).map_err(io::Error::other)
            })
            .with_context(|| format!("无法导入模型资源：{name}"))?;
            ensure!(outcome.is_durable(), "模型资源写入未确认持久化");
            Ok(())
        };
        if self.zip {
            let mut zip = zip::ZipArchive::new(&mut self.archive)?;
            ensure!(
                zip.len() == Assets::bundle_files().count(),
                "模型包文件数量无效"
            );
            for i in 0..zip.len() {
                let mut item = zip.by_index(i)?;
                ensure!(
                    item.is_file()
                        && item
                            .unix_mode()
                            .is_none_or(|mode| matches!(mode & 0o170000, 0 | 0o100000)),
                    "模型包只允许普通文件"
                );
                let name = item.name_raw().to_vec();
                write_entry(&name, item.size(), &mut item)?;
            }
        } else {
            let mut decoder = zstd::stream::read::Decoder::new(&mut self.archive)?;
            decoder.window_log_max(25)?;
            let mut tar = tar::Archive::new(decoder);
            // 只接受平铺的常规 tar 条目。禁用 PAX、GNU 长名及稀疏文件元数据解析。
            for item in tar.entries()?.raw(true) {
                let mut item = item?;
                ensure!(item.header().entry_type().is_file(), "模型包只允许普通文件");
                let name = item.path_bytes().into_owned();
                write_entry(&name, item.size(), &mut item)?;
            }
        }
        ensure!(pending.is_empty(), "模型包缺少发布要求的资源");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{digest, Entry};

    fn release() -> Manifest {
        Manifest {
            schema: 1,
            version: "test".into(),
            platform: std::env::consts::OS.into(),
            files: Assets::bundle_files()
                .map(|name| {
                    (
                        format!("resources/{name}"),
                        Entry {
                            bytes: name.len() as u64,
                            sha256: digest(name.as_bytes()),
                        },
                    )
                })
                .collect(),
        }
    }

    fn archive(path: &Path, zip: bool, substitute: Option<(&str, &[u8])>) -> Result<()> {
        let entries = Assets::bundle_files().enumerate().map(|(index, name)| {
            if index == 0 {
                if let Some(entry) = substitute {
                    return entry;
                }
            }
            (name, name.as_bytes())
        });
        let file = File::create(path)?;
        if zip {
            let mut writer = zip::ZipWriter::new(file);
            for (name, data) in entries {
                writer.start_file(name, zip::write::SimpleFileOptions::default())?;
                writer.write_all(data)?;
            }
            writer.finish()?;
        } else {
            let mut writer = tar::Builder::new(zstd::stream::write::Encoder::new(file, 1)?);
            for (name, data) in entries {
                let mut header = tar::Header::new_ustar();
                header.set_size(data.len() as u64);
                header.set_mode(0o644);
                header.set_cksum();
                writer.append_data(&mut header, name, data)?;
            }
            writer.into_inner()?.finish()?;
        }
        Ok(())
    }

    #[test]
    fn both_bundle_formats_require_matching_archive_and_pinned_release_digests() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let release = release();
        for (extension, zip) in [("zip", true), ("tar.zst", false)] {
            let source = tmp.path().join(format!("models.{extension}"));
            let dest = tmp.path().join(format!("release-{extension}"));
            xs_platform::create_local_dir_new(&dest)?;
            archive(&source, zip, None)?;
            assert!(Bundle::open(tmp.path(), &source, &"0".repeat(64)).is_err());
            let sha = digest(&std::fs::read(&source)?);
            let mut bundle = Bundle::open(tmp.path(), &source, &sha)?;
            std::fs::write(&source, b"source changed after verification")?;
            bundle.extract(&dest, &release)?;
            for name in Assets::bundle_files() {
                assert_eq!(
                    std::fs::read(dest.join("resources").join(name))?,
                    name.as_bytes()
                );
            }
            archive(&source, zip, Some(("inference.json", b"tampered entry")))?;
            let sha = digest(&std::fs::read(&source)?);
            let dest = tmp.path().join(format!("tampered-{extension}"));
            xs_platform::create_local_dir_new(&dest)?;
            assert!(Bundle::open(tmp.path(), &source, &sha)?
                .extract(&dest, &release)
                .is_err());
            assert!(!dest.join("resources/inference.json").exists());
        }
        Ok(())
    }

    #[test]
    fn zip_path_cannot_select_a_destination_outside_the_resource_allowlist() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let source = tmp.path().join("models.zip");
        archive(&source, true, Some(("../escaped.txt", b"unexpected")))?;
        let sha = digest(&std::fs::read(&source)?);
        let dest = tmp.path().join("release");
        xs_platform::create_local_dir_new(&dest)?;
        assert!(Bundle::open(tmp.path(), &source, &sha)?
            .extract(&dest, &release())
            .is_err());
        assert!(!dest.join("escaped.txt").exists());
        Ok(())
    }
}
