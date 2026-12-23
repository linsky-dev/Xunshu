use anyhow::{ensure, Context, Result};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap},
    fs,
    io::Read,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
};
use xs_platform::FileRevision;

#[cfg(windows)]
const LIBRARY: &str = "onnxruntime.dll";
#[cfg(not(windows))]
const LIBRARY: &str = "libonnxruntime.so";

const OCR_FILES: [&str; 4] = [
    LIBRARY,
    "ppocr-det.onnx",
    "ppocr-rec.onnx",
    "ppocr-dictionary.txt",
];

const SEMANTIC_FILES: [&str; 3] = [LIBRARY, "bge.onnx", "bge-tokenizer.json"];

const ALL_FILES: [&str; 6] = [
    LIBRARY,
    "bge.onnx",
    "bge-tokenizer.json",
    "ppocr-det.onnx",
    "ppocr-rec.onnx",
    "ppocr-dictionary.txt",
];

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum VerifyScope {
    All,
    Ocr,
    Semantic,
}

#[derive(Clone)]
struct CachedVerification {
    revisions: Vec<(PathBuf, FileRevision)>,
    embedding_fingerprint: String,
}

fn verification_cache() -> &'static Mutex<HashMap<(PathBuf, VerifyScope), CachedVerification>> {
    static CACHE: OnceLock<Mutex<HashMap<(PathBuf, VerifyScope), CachedVerification>>> =
        OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn cache_root_key(root: &Path) -> PathBuf {
    fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf())
}

fn installed_resources_dir() -> Result<PathBuf> {
    let exe = xs_runtime::application_exe()?;
    Ok(exe.parent().context("无法定位程序目录")?.join("resources"))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    schema: u32,
    files: BTreeMap<String, DigestEntry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DigestEntry {
    bytes: u64,
    sha256: String,
    source: String,
    license: String,
}

pub struct Assets {
    root: PathBuf,
    embedding_fingerprint: String,
}

impl Assets {
    /// 普通运行只接受当前安装程序旁的固定资源目录（全量校验 OCR + 语义资源）。
    pub fn installed() -> Result<Self> {
        Self::verify(&installed_resources_dir()?)
    }

    /// 仅校验当前安装程序旁的 OCR 推理资源，缺失语义模型不影响 OCR 工作。
    pub fn installed_ocr() -> Result<Self> {
        Self::verify_ocr(&installed_resources_dir()?)
    }

    /// 仅校验当前安装程序旁的语义向量推理资源，缺失 OCR 模型不影响语义检索。
    pub fn installed_semantic() -> Result<Self> {
        Self::verify_semantic(&installed_resources_dir()?)
    }

    /// 安装器暂存校验和全量自检共用同一清单（校验全部 6 个内置资源）。
    pub fn verify(root: &Path) -> Result<Self> {
        Self::verify_scope(root, VerifyScope::All)
    }

    /// 仅校验 OCR 所需内置资源（`onnxruntime`、`ppocr-det.onnx`、`ppocr-rec.onnx`、`ppocr-dictionary.txt`）。
    pub fn verify_ocr(root: &Path) -> Result<Self> {
        Self::verify_scope(root, VerifyScope::Ocr)
    }

    /// 仅校验语义检索所需内置资源（`onnxruntime`、`bge.onnx`、`bge-tokenizer.json`）。
    pub fn verify_semantic(root: &Path) -> Result<Self> {
        Self::verify_scope(root, VerifyScope::Semantic)
    }

    fn verify_scope(root: &Path, scope: VerifyScope) -> Result<Self> {
        let key = (cache_root_key(root), scope);
        // 进程内校验缓存：仅核对清单与目标模型文件的物理身份、大小和修改时间，零重复哈希读盘。
        if let Ok(guard) = verification_cache().lock() {
            if let Some(entry) = guard.get(&key) {
                let all_unchanged = entry.revisions.iter().all(|(path, expected)| {
                    FileRevision::at_path(path).ok().as_ref() == Some(expected)
                });
                if all_unchanged {
                    return Ok(Self {
                        root: root.to_owned(),
                        embedding_fingerprint: entry.embedding_fingerprint.clone(),
                    });
                }
            }
        }

        let manifest_path = root.join("inference.json");
        let manifest_file =
            xs_platform::open_local_read(&manifest_path).context("缺少内置模型清单，请修复安装")?;
        let manifest_rev = FileRevision::from_file(&manifest_file)?;
        let mut bytes = Vec::new();
        manifest_file.take(65537).read_to_end(&mut bytes)?;
        ensure!(bytes.len() <= 65536, "内置模型清单过大，请修复安装");
        let manifest: Manifest =
            serde_json::from_slice(&bytes).context("内置模型清单损坏，请修复安装")?;

        let required: &[&str] = match scope {
            VerifyScope::All => &ALL_FILES,
            VerifyScope::Ocr => &OCR_FILES,
            VerifyScope::Semantic => &SEMANTIC_FILES,
        };
        ensure!(
            manifest.schema == 1
                && manifest
                    .files
                    .keys()
                    .all(|name| ALL_FILES.contains(&name.as_str()))
                && (scope != VerifyScope::All || manifest.files.len() == ALL_FILES.len()),
            "内置模型清单版本或资源集合无效"
        );

        let mut revisions = Vec::with_capacity(required.len() + 1);
        revisions.push((manifest_path, manifest_rev));

        for &name in required {
            let record = manifest
                .files
                .get(name)
                .with_context(|| format!("缺少内置资源 {name}，请修复安装"))?;
            ensure!(
                !record.source.is_empty()
                    && !record.license.is_empty()
                    && record.bytes <= 512 * 1024 * 1024,
                "资源清单记录无效：{name}"
            );
            let file_path = root.join(name);
            let mut file = xs_platform::open_local_read(&file_path)
                .with_context(|| format!("缺少内置资源 {name}，请修复安装"))?;
            let rev = FileRevision::from_file(&file)?;
            ensure!(
                rev.size == record.bytes,
                "内置资源长度异常：{name}，请修复安装"
            );
            let mut hash = Sha256::new();
            std::io::copy(&mut file, &mut hash)?;
            ensure!(
                format!("{:x}", hash.finalize()) == record.sha256,
                "内置资源摘要异常：{name}，请修复安装"
            );
            ensure!(
                FileRevision::from_file(&file)? == rev,
                "校验期间内置资源发生变更：{name}"
            );
            revisions.push((file_path, rev));
        }

        let embedding_fingerprint = match (
            manifest.files.get("bge.onnx"),
            manifest.files.get("bge-tokenizer.json"),
        ) {
            (Some(model), Some(tokenizer)) => format!("{}:{}", model.sha256, tokenizer.sha256),
            _ => String::new(),
        };

        if let Ok(mut guard) = verification_cache().lock() {
            guard.insert(
                key,
                CachedVerification {
                    revisions,
                    embedding_fingerprint: embedding_fingerprint.clone(),
                },
            );
        }

        Ok(Self {
            root: root.to_owned(),
            embedding_fingerprint,
        })
    }

    pub fn embedding_fingerprint(&self) -> &str {
        &self.embedding_fingerprint
    }

    pub(crate) fn path(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    pub(crate) fn initialize(&self) -> Result<()> {
        static ORT: OnceLock<std::result::Result<PathBuf, String>> = OnceLock::new();
        let library = self.path(LIBRARY);
        let loaded = ORT.get_or_init(|| {
            let env = ort::init_from(&library).map_err(|error| error.to_string())?;
            env.with_name("寻枢离线推理").with_telemetry(false).commit();
            Ok(library.clone())
        });
        match loaded {
            Ok(path) if *path == library => Ok(()),
            Ok(_) => anyhow::bail!("当前进程已经加载另一版本的内置推理库"),
            Err(error) => anyhow::bail!("内置推理库无法加载，请修复安装：{error}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(label: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            let base = std::env::current_dir().unwrap_or_else(|_| std::env::temp_dir());
            let dir = base.join(format!(
                ".tmp-xs-inference-assets-{label}-{}-{id}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write_asset_set(dir: &Path, files: &[(&str, &[u8])]) {
        let mut entries = serde_json::Map::new();
        for &(name, content) in files {
            fs::write(dir.join(name), content).unwrap();
            let sha = format!("{:x}", Sha256::digest(content));
            entries.insert(
                name.to_owned(),
                serde_json::json!({
                    "bytes": content.len() as u64,
                    "sha256": sha,
                    "source": "local-test",
                    "license": "Apache-2.0"
                }),
            );
        }
        let manifest = serde_json::json!({
            "schema": 1,
            "files": entries
        });
        fs::write(
            dir.join("inference.json"),
            serde_json::to_vec_pretty(&manifest).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn verify_ocr_and_semantic_are_decoupled_and_cached() {
        // 1. 仅部署 OCR 资源、缺失 bge.onnx 时，verify_ocr 必须通过而 verify_semantic / verify 失败
        let ocr_dir = TempDirGuard::new("ocr-only");
        write_asset_set(
            &ocr_dir.0,
            &[
                (LIBRARY, b"ort-lib"),
                ("ppocr-det.onnx", b"det-model"),
                ("ppocr-rec.onnx", b"rec-model"),
                ("ppocr-dictionary.txt", b"a\nb\n"),
            ],
        );
        Assets::verify_ocr(&ocr_dir.0).unwrap();
        // 二次命中进程内缓存
        Assets::verify_ocr(&ocr_dir.0).unwrap();
        assert!(Assets::verify_semantic(&ocr_dir.0).is_err());
        assert!(Assets::verify(&ocr_dir.0).is_err());

        // 篡改文件长度后缓存立即失效并拒绝加载
        fs::write(ocr_dir.0.join("ppocr-det.onnx"), b"det-model-tampered").unwrap();
        assert!(Assets::verify_ocr(&ocr_dir.0).is_err());

        // 2. 仅部署语义资源、缺失 OCR 模型时，verify_semantic 必须通过且返回有效指纹
        let sem_dir = TempDirGuard::new("sem-only");
        write_asset_set(
            &sem_dir.0,
            &[
                (LIBRARY, b"ort-lib"),
                ("bge.onnx", b"bge-model"),
                ("bge-tokenizer.json", b"{}"),
            ],
        );
        let sem_assets = Assets::verify_semantic(&sem_dir.0).unwrap();
        assert!(sem_assets.embedding_fingerprint().contains(':'));
        assert!(Assets::verify_ocr(&sem_dir.0).is_err());
        assert!(Assets::verify(&sem_dir.0).is_err());

        // 3. 完整清单但磁盘缺失 bge.onnx 时，verify_ocr 依然不受影响
        let full_manifest_dir = TempDirGuard::new("full-manifest-missing-bge");
        write_asset_set(
            &full_manifest_dir.0,
            &[
                (LIBRARY, b"ort-lib"),
                ("bge.onnx", b"bge-model"),
                ("bge-tokenizer.json", b"{}"),
                ("ppocr-det.onnx", b"det-model"),
                ("ppocr-rec.onnx", b"rec-model"),
                ("ppocr-dictionary.txt", b"a\nb\n"),
            ],
        );
        fs::remove_file(full_manifest_dir.0.join("bge.onnx")).unwrap();
        Assets::verify_ocr(&full_manifest_dir.0).unwrap();
        assert!(Assets::verify_semantic(&full_manifest_dir.0).is_err());
    }
}
