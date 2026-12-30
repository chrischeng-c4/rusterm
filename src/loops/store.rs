//! Atomic user-only (`0600`) JSON persistence for same-conversation loops.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

use super::{
    validate_loaded_barriers, validate_loaded_holds, validate_loaded_records, LoopError,
    LoopRecord, LoopSnapshot, LoopStore, SnapshotLoadResult,
};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Atomic user-only (`0600`) JSON file store.
#[derive(Clone, Debug)]
pub struct FileLoopStore {
    pub path: PathBuf,
}

impl FileLoopStore {
    pub fn new(path: impl AsRef<Path>) -> Self {
        Self {
            path: path.as_ref().to_path_buf(),
        }
    }

    fn write_atomic_0600(&self, bytes: &[u8]) -> Result<(), LoopError> {
        let parent = self
            .path
            .parent()
            .ok_or_else(|| LoopError::StoreFailed("invalid store path".into()))?;
        let file_name = self
            .path
            .file_name()
            .ok_or_else(|| LoopError::StoreFailed("store path missing file name".into()))?;

        if !parent.as_os_str().is_empty() && !parent.exists() {
            fs::create_dir_all(parent)
                .map_err(|e| LoopError::StoreFailed(format!("create store dir failed: {e}")))?;
        }

        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let temp_path = parent.join(format!(
            ".{}.tmp-{}-{seq}",
            file_name.to_string_lossy(),
            std::process::id()
        ));

        let write_result = (|| -> Result<(), LoopError> {
            let mut file = open_new_0600(&temp_path)?;
            file.write_all(bytes)
                .map_err(|e| LoopError::StoreFailed(format!("write temp file failed: {e}")))?;
            file.sync_all()
                .map_err(|e| LoopError::StoreFailed(format!("sync temp file failed: {e}")))?;
            set_mode_0600(&file, &temp_path)?;
            drop(file);
            fs::rename(&temp_path, &self.path)
                .map_err(|e| LoopError::StoreFailed(format!("atomic rename failed: {e}")))?;
            sync_parent_dir(parent)?;
            Ok(())
        })();

        if write_result.is_err() {
            let _ = fs::remove_file(&temp_path);
        }

        write_result
    }

    fn backup_corrupt_bytes(&self, raw: &[u8]) -> Result<PathBuf, LoopError> {
        let parent = self
            .path
            .parent()
            .ok_or_else(|| LoopError::StoreFailed("invalid store path".into()))?;
        let file_name = self
            .path
            .file_name()
            .ok_or_else(|| LoopError::StoreFailed("store path missing file name".into()))?;
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let mut backup_name = std::ffi::OsString::from(file_name);
        backup_name.push(format!(".corrupt-{}-{seq}.bak", std::process::id()));
        let mut backup_path = parent.join(&backup_name);
        let mut attempt = 0u64;
        while backup_path.exists() {
            attempt = attempt.saturating_add(1);
            let mut retry_name = std::ffi::OsString::from(file_name);
            retry_name.push(format!(
                ".corrupt-{}-{seq}-{attempt}.bak",
                std::process::id()
            ));
            backup_path = parent.join(&retry_name);
        }

        let mut file = open_new_0600(&backup_path)?;
        file.write_all(raw)
            .map_err(|e| LoopError::StoreFailed(format!("write corrupt backup failed: {e}")))?;
        file.sync_all()
            .map_err(|e| LoopError::StoreFailed(format!("sync corrupt backup failed: {e}")))?;
        set_mode_0600(&file, &backup_path)?;
        drop(file);
        sync_parent_dir(parent)?;
        Ok(backup_path)
    }
}

fn open_new_0600(path: &Path) -> Result<File, LoopError> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    opts.mode(0o600);
    opts.open(path)
        .map_err(|e| LoopError::StoreFailed(format!("open file failed: {e}")))
}

#[cfg(unix)]
fn set_mode_0600(file: &File, _path: &Path) -> Result<(), LoopError> {
    file.set_permissions(fs::Permissions::from_mode(0o600))
        .map_err(|e| LoopError::StoreFailed(format!("set 0600 permissions failed: {e}")))
}

#[cfg(not(unix))]
fn set_mode_0600(_file: &File, _path: &Path) -> Result<(), LoopError> {
    Ok(())
}

#[cfg(unix)]
fn sync_parent_dir(parent: &Path) -> Result<(), LoopError> {
    let dir_path = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    let dir = File::open(dir_path)
        .map_err(|e| LoopError::StoreFailed(format!("open store dir failed: {e}")))?;
    dir.sync_all()
        .map_err(|e| LoopError::StoreFailed(format!("sync store dir failed: {e}")))
}

#[cfg(not(unix))]
fn sync_parent_dir(_parent: &Path) -> Result<(), LoopError> {
    Ok(())
}

impl LoopStore for FileLoopStore {
    fn save(&self, snapshot: &LoopSnapshot) -> Result<(), LoopError> {
        let json = serde_json::to_vec_pretty(snapshot)
            .map_err(|e| LoopError::StoreFailed(format!("serialize loop snapshot failed: {e}")))?;
        self.write_atomic_0600(&json)
    }

    fn load(&self) -> Result<SnapshotLoadResult, LoopError> {
        match fs::symlink_metadata(&self.path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(SnapshotLoadResult {
                    snapshot: LoopSnapshot {
                        version: 2,
                        ..LoopSnapshot::default()
                    },
                    corrupt_backup: None,
                    warning: None,
                });
            }
            Err(e) => {
                return Err(LoopError::StoreFailed(format!(
                    "stat store file failed: {e}"
                )));
            }
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(LoopError::StoreFailed(
                    "store path must not be a symlink".into(),
                ));
            }
            Ok(meta) if !meta.file_type().is_file() => {
                return Err(LoopError::StoreFailed(
                    "store path must be a regular file".into(),
                ));
            }
            Ok(_) => {}
        }

        #[cfg(unix)]
        let raw = {
            use std::io::Read;
            use std::os::unix::fs::MetadataExt;

            let mut file = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&self.path)
                .map_err(|e| LoopError::StoreFailed(format!("open store file failed: {e}")))?;
            let meta = file
                .metadata()
                .map_err(|e| LoopError::StoreFailed(format!("fstat store file failed: {e}")))?;
            // SAFETY: `geteuid` is always safe.
            let uid = unsafe { libc::geteuid() };
            if !meta.file_type().is_file()
                || meta.uid() != uid
                || meta.nlink() != 1
                || (meta.mode() & 0o7777) != 0o600
            {
                return Err(LoopError::StoreFailed(
                    "store file failed ownership/type/hardlink/mode safety check".into(),
                ));
            }
            let mut buf = Vec::new();
            file.read_to_end(&mut buf)
                .map_err(|e| LoopError::StoreFailed(format!("read store file failed: {e}")))?;
            buf
        };
        #[cfg(not(unix))]
        let raw = fs::read(&self.path)
            .map_err(|e| LoopError::StoreFailed(format!("read store file failed: {e}")))?;

        let parsed: Result<LoopSnapshot, String> =
            if let Ok(snapshot) = serde_json::from_slice::<LoopSnapshot>(&raw) {
                Ok(snapshot)
            } else {
                serde_json::from_slice::<Vec<LoopRecord>>(&raw)
                    .map(|records| LoopSnapshot {
                        version: 1,
                        records,
                        tab_holds: Vec::new(),
                        tab_barriers: Vec::new(),
                    })
                    .map_err(|e| e.to_string())
            };

        let empty_v2 = LoopSnapshot {
            version: 2,
            ..LoopSnapshot::default()
        };
        match parsed {
            Ok(snapshot) => {
                let validation = validate_loaded_records(&snapshot.records)
                    .and_then(|()| validate_loaded_holds(&snapshot.tab_holds))
                    .and_then(|()| validate_loaded_barriers(&snapshot.tab_barriers));
                if let Err(reason) = validation {
                    let backup_path = self.backup_corrupt_bytes(&raw)?;
                    self.save(&empty_v2)?;
                    return Ok(SnapshotLoadResult {
                        snapshot: empty_v2,
                        corrupt_backup: Some(backup_path),
                        warning: Some(format!(
                            "loop store file failed validation and was backed up: {reason}"
                        )),
                    });
                }
                Ok(SnapshotLoadResult {
                    snapshot,
                    corrupt_backup: None,
                    warning: None,
                })
            }
            Err(err) => {
                let backup_path = self.backup_corrupt_bytes(&raw)?;
                self.save(&empty_v2)?;
                Ok(SnapshotLoadResult {
                    snapshot: empty_v2,
                    corrupt_backup: Some(backup_path),
                    warning: Some(format!("loop store file was corrupt and backed up: {err}")),
                })
            }
        }
    }
}
