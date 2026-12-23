//! 从已固定的文件对象读取身份与修改版本。

use crate::Result;
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::path::Path;

/// 同一卷内硬链接共享对象标识；路径和索引来源仍由调用方区分。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileIdentity {
    pub volume: u64,
    pub object: [u8; 16],
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileTimestamp {
    pub seconds: i64,
    pub nanoseconds: u32,
}

/// 通过对象身份、大小、修改时间和元数据变更时间判断缓存是否仍可用。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileRevision {
    pub identity: FileIdentity,
    pub size: u64,
    pub modified: FileTimestamp,
    pub changed: FileTimestamp,
}

impl FileRevision {
    /// 对经过本地边界校验的已打开文件取证。此调用不会重新解析路径。
    pub fn from_file(file: &File) -> Result<Self> {
        imp::from_file(file, Path::new("<文件句柄>"))
    }

    /// 从受路径边界保护的对象句柄读取元数据，无须读取正文。
    pub fn at_path(path: &Path) -> Result<Self> {
        imp::at_path(path)
    }
}

/// 返回文件的 NTFS ChangeTime（Windows，经 `GetFileInformationByHandleEx(FileBasicInfo)` 转为 Unix 100ns ticks）
/// 或 Unix ctime（100ns ticks）；即使文件同长度原地覆写且恢复 mtime，该值仍会推进。
///
/// 实现说明：
/// - Windows 仅申请 `FILE_READ_ATTRIBUTES` (`0x80`)、全共享 `FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE`
///   并携带 `FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT`，兼容文件与目录且避免锁冲突、不跟随链接；
/// - Windows `FILETIME` 起点为 1601-01-01，减去 `116_444_736_000_000_000_i64` 转为 Unix 100ns ticks（为负则返回 `None`）；
/// - 不修改 [`FileRevision`] 的任何序列化字段，保持与历史索引库 100% 兼容。
pub fn file_change_time_ticks(path: &Path) -> Option<i64> {
    change_time_imp::file_change_time_ticks(path)
}

#[cfg(windows)]
mod change_time_imp {
    use std::fs::OpenOptions;
    use std::mem::{size_of, MaybeUninit};
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
    use std::path::Path;
    use windows_sys::Win32::Storage::FileSystem::{
        FileBasicInfo, GetFileInformationByHandleEx, FILE_BASIC_INFO, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE,
    };

    /// Windows FILETIME（1601-01-01）与 Unix 纪元（1970-01-01）之间相差的 100ns ticks 数。
    const WINDOWS_TO_UNIX_EPOCH_TICKS: i64 = 116_444_736_000_000_000;

    pub(super) fn file_change_time_ticks(path: &Path) -> Option<i64> {
        let file = OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
            .ok()?;
        let mut basic = MaybeUninit::<FILE_BASIC_INFO>::uninit();
        if unsafe {
            GetFileInformationByHandleEx(
                file.as_raw_handle(),
                FileBasicInfo,
                basic.as_mut_ptr().cast(),
                size_of::<FILE_BASIC_INFO>() as u32,
            )
        } == 0
        {
            return None;
        }
        let basic = unsafe { basic.assume_init() };
        let unix_ticks = basic.ChangeTime.checked_sub(WINDOWS_TO_UNIX_EPOCH_TICKS)?;
        (unix_ticks >= 0).then_some(unix_ticks)
    }
}

#[cfg(unix)]
mod change_time_imp {
    use std::os::unix::fs::MetadataExt;
    use std::path::Path;

    pub(super) fn file_change_time_ticks(path: &Path) -> Option<i64> {
        let meta = std::fs::symlink_metadata(path).ok()?;
        let ticks = meta
            .ctime()
            .checked_mul(10_000_000)?
            .checked_add(meta.ctime_nsec() / 100)?;
        (ticks >= 0).then_some(ticks)
    }
}

#[cfg(not(any(windows, unix)))]
mod change_time_imp {
    use std::path::Path;

    pub(super) fn file_change_time_ticks(_path: &Path) -> Option<i64> {
        None
    }
}

#[cfg(target_os = "linux")]
pub(crate) mod imp {
    use super::*;
    use crate::local::imp::resolve;
    use crate::local::io_error;
    use crate::PlatformError;
    use std::os::unix::fs::MetadataExt;

    fn identity(volume: u64, inode: u64) -> FileIdentity {
        FileIdentity {
            volume,
            object: u128::from(inode).to_le_bytes(),
        }
    }

    pub(crate) fn from_stat(stat: &libc::stat) -> FileRevision {
        FileRevision {
            identity: identity(stat.st_dev, stat.st_ino),
            size: if stat.st_mode & libc::S_IFMT == libc::S_IFDIR {
                0
            } else {
                stat.st_size.max(0) as u64
            },
            modified: FileTimestamp {
                seconds: stat.st_mtime,
                nanoseconds: stat.st_mtime_nsec as u32,
            },
            changed: FileTimestamp {
                seconds: stat.st_ctime,
                nanoseconds: stat.st_ctime_nsec as u32,
            },
        }
    }

    pub(super) fn from_file(file: &File, path: &Path) -> Result<FileRevision> {
        let meta = file.metadata().map_err(|e| io_error(path, e))?;
        if !meta.is_file() && !meta.is_dir() {
            return Err(PlatformError::InvalidPath("需要普通文件或目录".into()));
        }
        Ok(FileRevision {
            identity: identity(meta.dev(), meta.ino()),
            size: if meta.is_dir() { 0 } else { meta.size() },
            modified: FileTimestamp {
                seconds: meta.mtime(),
                nanoseconds: meta.mtime_nsec() as u32,
            },
            changed: FileTimestamp {
                seconds: meta.ctime(),
                nanoseconds: meta.ctime_nsec() as u32,
            },
        })
    }

    pub(super) fn at_path(path: &Path) -> Result<FileRevision> {
        let node = resolve(path, false)?.expect("缺失路径必须返回错误");
        if !node.is_file() && !node.is_dir() {
            return Err(PlatformError::InvalidPath("需要普通文件或目录".into()));
        }
        Ok(from_stat(&node.stat))
    }
}

#[cfg(windows)]
pub(crate) mod imp {
    use super::*;
    use crate::local::imp::{file_info, guard};
    use crate::local::io_error;
    use crate::PlatformError;
    use std::mem::{size_of, MaybeUninit};
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FileBasicInfo, FileIdInfo, GetFileInformationByHandleEx, BY_HANDLE_FILE_INFORMATION,
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_BASIC_INFO, FILE_ID_INFO,
    };

    pub(crate) fn time(ticks: i64) -> FileTimestamp {
        FileTimestamp {
            seconds: ticks.div_euclid(10_000_000) - 11_644_473_600,
            nanoseconds: ticks.rem_euclid(10_000_000) as u32 * 100,
        }
    }

    pub(crate) fn from_info(
        file: &File,
        path: &Path,
        info: &BY_HANDLE_FILE_INFORMATION,
    ) -> Result<FileRevision> {
        if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(PlatformError::InvalidPath("不允许使用重解析点".into()));
        }
        let mut basic = MaybeUninit::<FILE_BASIC_INFO>::uninit();
        let mut id = MaybeUninit::<FILE_ID_INFO>::uninit();
        // ReFS 使用 128 位文件标识。查询失败时不得用可能截断的旧字段替代。
        if unsafe {
            GetFileInformationByHandleEx(
                file.as_raw_handle(),
                FileIdInfo,
                id.as_mut_ptr().cast(),
                size_of::<FILE_ID_INFO>() as u32,
            )
        } == 0
            || unsafe {
                GetFileInformationByHandleEx(
                    file.as_raw_handle(),
                    FileBasicInfo,
                    basic.as_mut_ptr().cast(),
                    size_of::<FILE_BASIC_INFO>() as u32,
                )
            } == 0
        {
            return Err(io_error(path, std::io::Error::last_os_error()));
        }
        let (id, basic) = unsafe { (id.assume_init(), basic.assume_init()) };
        Ok(FileRevision {
            identity: FileIdentity {
                volume: id.VolumeSerialNumber,
                object: id.FileId.Identifier,
            },
            size: if info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0 {
                0
            } else {
                (u64::from(info.nFileSizeHigh) << 32) | u64::from(info.nFileSizeLow)
            },
            modified: time(basic.LastWriteTime),
            changed: time(basic.ChangeTime),
        })
    }

    pub(super) fn from_file(file: &File, path: &Path) -> Result<FileRevision> {
        from_info(file, path, &file_info(file, path)?)
    }

    pub(super) fn at_path(path: &Path) -> Result<FileRevision> {
        let held = guard(path, false)?;
        let file = held
            .handles
            .last()
            .ok_or_else(|| PlatformError::InvalidPath("无法获取文件对象句柄".into()))?;
        from_file(file, path)
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
mod imp {
    use super::*;

    pub(super) fn from_file(_: &File, path: &Path) -> Result<FileRevision> {
        at_path(path)
    }

    pub(super) fn at_path(_: &Path) -> Result<FileRevision> {
        Err(crate::PlatformError::InvalidPath(
            "当前平台不提供本地文件对象身份".into(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Write;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let stamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "xs-revision-{tag}-{}-{}-{stamp}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn file_change_time_ticks_supports_file_dir_missing_and_preserves_revision_schema() {
        let dir = TempDir::new("change-time");
        let file = dir.0.join("sample.txt");
        fs::write(&file, b"initial-payload").unwrap();

        let dir_ticks = file_change_time_ticks(&dir.0).expect("目录应可读取 ChangeTime/ctime");
        assert!(dir_ticks > 0);
        assert_eq!(file_change_time_ticks(&dir.0.join("nonexistent.txt")), None);

        let rev = FileRevision::at_path(&file).unwrap();
        let file_ticks = file_change_time_ticks(&file).expect("文件应可读取 ChangeTime/ctime");
        let rev_ticks = rev
            .changed
            .seconds
            .saturating_mul(10_000_000)
            .saturating_add((rev.changed.nanoseconds / 100) as i64);
        assert_eq!(
            file_ticks, rev_ticks,
            "file_change_time_ticks 必须与 FileRevision.changed 精确一致"
        );

        // 严格回归 FileRevision 序列化字段，保证 R26 旧库零兼容破坏。
        let encoded = serde_json::to_value(rev).unwrap();
        let obj = encoded.as_object().unwrap();
        assert_eq!(obj.len(), 4);
        assert!(obj.contains_key("identity"));
        assert!(obj.contains_key("size"));
        assert!(obj.contains_key("modified"));
        assert!(obj.contains_key("changed"));
    }

    #[cfg(windows)]
    #[test]
    fn file_change_time_ticks_advances_on_same_length_fixed_mtime_overwrite_and_avoids_lock_conflict(
    ) {
        use std::os::windows::fs::OpenOptionsExt;

        let dir = TempDir::new("ntfs-overwrite");
        let file = dir.0.join("fixed_mtime.txt");
        fs::write(&file, vec![b'A'; 4096]).unwrap();

        let original_modified = fs::metadata(&file).unwrap().modified().unwrap();
        let before_ticks = file_change_time_ticks(&file).expect("初始 ChangeTime 应可读");

        // 模拟独占句柄锁住数据读取：FILE_READ_ATTRIBUTES + 全共享仍可无冲突查询 ChangeTime。
        let locked = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&file)
            .unwrap();
        assert_eq!(
            file_change_time_ticks(&file),
            Some(before_ticks),
            "独占数据锁下仅申请 FILE_READ_ATTRIBUTES 不得发生共享冲突"
        );
        drop(locked);

        // 停顿确保 NTFS 时钟推进，然后同长度原地覆写并恢复旧 mtime。
        std::thread::sleep(Duration::from_millis(30));
        {
            let mut handle = fs::OpenOptions::new().write(true).open(&file).unwrap();
            handle.write_all(&vec![b'B'; 4096]).unwrap();
            handle.set_modified(original_modified).unwrap();
        }
        assert_eq!(fs::metadata(&file).unwrap().len(), 4096);
        let after_ticks = file_change_time_ticks(&file).expect("覆写后 ChangeTime 应可读");
        assert!(
            after_ticks > before_ticks,
            "同长度原地覆写并恢复旧 mtime 后 NTFS ChangeTime 必须推进: before={before_ticks}, after={after_ticks}"
        );
    }
}
