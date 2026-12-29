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
        let base = file_name.to_string_lossy();

        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let mut backup_path =
            parent.join(format!("{base}.corrupt-{}-{seq}.bak", std::process::id()));
        let mut attempt = 0u64;
        while backup_path.exists() {
            attempt = attempt.saturating_add(1);
            backup_path = parent.join(format!(
                "{base}.corrupt-{}-{seq}-{attempt}.bak",
                std::process::id()
            ));
        }

        let mut file = open_new_0600(&backup_path)?;
        file.write_all(raw)
            .map_err(|e| LoopError::StoreFailed(format!("write corrupt backup failed: {e}")))?;
        file.sync_all()
            .map_err(|e| LoopError::StoreFailed(format!("sync corrupt backup failed: {e}")))?;
        set_mode_0600(&file, &backup_path)?;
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
        if !self.path.exists() {
            return Ok(SnapshotLoadResult {
                snapshot: LoopSnapshot {
                    version: 2,
                    ..LoopSnapshot::default()
                },
                corrupt_backup: None,
                warning: None,
            });
        }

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

        match parsed {
            Ok(snapshot) => {
                let validation = validate_loaded_records(&snapshot.records)
                    .and_then(|()| validate_loaded_holds(&snapshot.tab_holds))
                    .and_then(|()| validate_loaded_barriers(&snapshot.tab_barriers));
                if let Err(reason) = validation {
                    let backup_path = self.backup_corrupt_bytes(&raw)?;
                    self.write_atomic_0600(b"[]")?;
                    return Ok(SnapshotLoadResult {
                        snapshot: LoopSnapshot {
                            version: 2,
                            ..LoopSnapshot::default()
                        },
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
                self.write_atomic_0600(b"[]")?;
                Ok(SnapshotLoadResult {
                    snapshot: LoopSnapshot {
                        version: 2,
                        ..LoopSnapshot::default()
                    },
                    corrupt_backup: Some(backup_path),
                    warning: Some(format!("loop store file was corrupt and backed up: {err}")),
                })
            }
        }
    }
}
