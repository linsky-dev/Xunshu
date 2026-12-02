//! 在已知的保存位置发现接收目录。只查看目录元数据，收录范围由用户确认。

use std::path::{Path, PathBuf};
use xs_platform::Scope;

const MAX_ACCOUNTS: usize = 32;
const TYPES: &[&str] = &[
    "pdf", "ofd", "doc", "docx", "wps", "xls", "xlsx", "et", "ppt", "pptx", "dps", "odt", "ods",
    "odp", "rtf", "csv", "txt", "md", "png", "jpg", "jpeg", "webp", "tiff", "bmp",
];

pub struct Candidate {
    pub application: &'static str,
    pub scope: Scope,
}

pub fn discover() -> Vec<Candidate> {
    let user = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" });
    user.map_or_else(Vec::new, |user| discover_at(Path::new(&user)))
}

fn discover_at(home: &Path) -> Vec<Candidate> {
    let mut found = Vec::<Candidate>::new();
    let mut add = |application, path: PathBuf| {
        if !local_dir(&path) {
            return;
        }
        let Some(path) = path.to_str() else { return };
        let mut scope = Scope::new(path);
        scope.extensions = Some(TYPES.iter().map(|ext| (*ext).into()).collect());
        found.push(Candidate { application, scope });
    };
    let docs = home.join("Documents");
    let downloads = home.join("Downloads");
    for (application, paths) in [
        ("浏览器下载", [downloads.clone(), home.join("下载")]),
        ("钉钉", [downloads.join("DingTalk"), docs.join("DingTalk")]),
        ("飞书", [downloads.join("Feishu"), docs.join("Feishu")]),
        ("OA", [downloads.join("OA"), docs.join("OA")]),
    ] {
        for path in paths {
            add(application, path);
        }
    }
    for (application, root, suffix) in [
        ("微信", docs.join("WeChat Files"), "FileStorage/File"),
        ("微信", docs.join("WeChat Files"), "FileStorage/Image"),
        ("微信", docs.join("xwechat_files"), "msg/file"),
        ("QQ", docs.join("Tencent Files"), "FileRecv"),
        ("企业微信", docs.join("WXWork"), "Cache/File"),
    ] {
        if !local_dir(&root) {
            continue;
        }
        let Ok(accounts) = std::fs::read_dir(&root) else {
            continue;
        };
        for account in accounts.take(MAX_ACCOUNTS).flatten() {
            if account.file_type().is_ok_and(|kind| kind.is_dir()) {
                add(application, account.path().join(suffix));
            }
        }
    }
    found.sort_by(|left, right| {
        left.application
            .cmp(right.application)
            .then(left.scope.path.cmp(&right.scope.path))
    });
    found
}

fn local_dir(path: &Path) -> bool {
    xs_platform::validate_local_path(path, false).is_ok()
        && std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_narrow_receive_folders_and_leaves_private_caches_out() -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let directories = [
            "Documents/WeChat Files/demo/FileStorage/File",
            "Documents/WeChat Files/demo/FileStorage/Cache",
            "Documents/WXWork/demo/Cache/File",
            "Documents/Tencent Files/demo/FileRecv",
            "Downloads/Feishu",
            "Downloads/DingTalk",
        ];
        for dir in directories {
            std::fs::create_dir_all(home.path().join(dir))?;
        }
        let discovered = discover_at(home.path());
        assert_eq!(discovered.len(), 6);
        assert!(!discovered
            .iter()
            .any(|candidate| Path::new(&candidate.scope.path).ends_with("Cache")));
        let settings = xs_platform::Settings {
            roots: discovered
                .into_iter()
                .map(|candidate| candidate.scope)
                .collect(),
            ..Default::default()
        };
        let received = home.path().join(directories[0]);
        assert!(settings.allows_filename(&received.join("附件.ofd"), false)?);
        assert!(!settings.allows_filename(&received.join("trace.log"), false)?);
        assert!(!settings
            .allows_filename(&home.path().join(directories[1]).join("cache.pdf"), false)?);
        Ok(())
    }
}
