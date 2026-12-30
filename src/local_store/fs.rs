//! Private filesystem, side-file, atomic marker/bell, and fingerprinting primitives.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::engine::EngineKind;
use super::error::StoreError;

#[cfg(target_os = "macos")]
const BACKUP_EXCLUDE_ATTR: &str = "com.apple.metadata:com_apple_backup_excludeItem";
#[cfg(target_os = "macos")]
const BACKUP_EXCLUDE_BPLIST: &[u8] = b"bplist00_\x10\x11com.apple.backupd\x08\x00\x00\x00\x00\x00\x00\x01\x01\x00\x00\x00\x00\x00\x00\x00\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x1c";

/// Stage stored in a pre-open compatibility marker file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FormatStage {
    Initializing,
    Ready,
    Upgrading,
    Quarantined,
}

/// Compatibility marker checked under lock BEFORE opening SQLite.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FormatMarker {
    pub channel: String,
    pub engine: EngineKind,
    pub db_id: String,
    pub schema_version: u32,
    pub min_writer_version: u32,
    pub stage: FormatStage,
}

impl FormatMarker {
    pub fn read(dir: &Path, marker_file: &str) -> Result<Self, StoreError> {
        let path = dir.join(marker_file);
        ensure_private_file(&path)?;
        let bytes =
            fs::read(&path).map_err(|e| StoreError::Io(format!("read format marker: {e}")))?;
        serde_json::from_slice(&bytes)
            .map_err(|e| StoreError::Corrupt(format!("parse format marker: {e}")))
    }

    pub fn write_atomic(&self, dir: &Path, marker_file: &str) -> Result<(), StoreError> {
        ensure_private_dir(dir)?;
        let bytes = serde_json::to_vec_pretty(self)
            .map_err(|e| StoreError::Io(format!("serialize format marker: {e}")))?;
        write_private_atomic(dir, marker_file, &bytes, "format marker")
    }
}

fn current_uid() -> u32 {
    // SAFETY: `geteuid` takes no arguments and cannot fail.
    unsafe { libc::geteuid() }
}

fn metadata_if_exists(path: &Path, label: &str) -> Result<Option<fs::Metadata>, StoreError> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(StoreError::Io(format!("inspect {label}: {err}"))),
    }
}

fn write_private_atomic(
    dir: &Path,
    file_name: &str,
    bytes: &[u8],
    label: &str,
) -> Result<(), StoreError> {
    let tmp_name = format!("{file_name}.{}.tmp", random_id("t"));
    let tmp_path = dir.join(&tmp_name);
    let final_path = dir.join(file_name);
    if metadata_if_exists(&final_path, label)?.is_some() {
        ensure_private_file(&final_path)?;
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&tmp_path)
        .map_err(|e| StoreError::Io(format!("create temp {label}: {e}")))?;
    if let Err(e) = file.write_all(bytes).and_then(|_| file.sync_all()) {
        let _ = fs::remove_file(&tmp_path);
        return Err(StoreError::Io(format!("write temp {label}: {e}")));
    }
    drop(file);
    ensure_private_file(&tmp_path)?;
    fs::rename(&tmp_path, &final_path).map_err(|e| {
        let _ = fs::remove_file(&tmp_path);
        StoreError::Io(format!("replace {label}: {e}"))
    })?;
    sync_dir(dir)?;
    Ok(())
}

pub fn ensure_private_dir(path: &Path) -> Result<(), StoreError> {
    let existing = metadata_if_exists(path, "directory")?;
    let meta = match existing {
        Some(meta) => meta,
        None => {
            fs::DirBuilder::new()
                .mode(0o700)
                .recursive(true)
                .create(path)
                .map_err(|e| StoreError::Io(format!("create directory: {e}")))?;
            fs::symlink_metadata(path)
                .map_err(|e| StoreError::Io(format!("inspect directory: {e}")))?
        }
    };
    if meta.file_type().is_symlink() {
        return Err(StoreError::Forbidden(
            "store directory must not be a symlink".into(),
        ));
    }
    if !meta.file_type().is_dir() {
        return Err(StoreError::Forbidden(
            "store path must be a directory".into(),
        ));
    }
    if meta.uid() != current_uid() {
        return Err(StoreError::Forbidden(
            "store directory owned by another user".into(),
        ));
    }
    if meta.permissions().mode() & 0o777 != 0o700 {
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))
            .map_err(|e| StoreError::Io(format!("chmod directory: {e}")))?;
        let verify = fs::symlink_metadata(path)
            .map_err(|e| StoreError::Io(format!("verify directory mode: {e}")))?;
        if verify.permissions().mode() & 0o777 != 0o700 {
            return Err(StoreError::Forbidden(
                "failed to enforce 0700 on store directory".into(),
            ));
        }
    }
    Ok(())
}

pub fn ensure_private_file(path: &Path) -> Result<(), StoreError> {
    let meta =
        fs::symlink_metadata(path).map_err(|e| StoreError::Io(format!("inspect file: {e}")))?;
    if meta.file_type().is_symlink() {
        return Err(StoreError::Forbidden(
            "store file must not be a symlink".into(),
        ));
    }
    if !meta.file_type().is_file() {
        return Err(StoreError::Forbidden(
            "store entry must be a regular file".into(),
        ));
    }
    if meta.uid() != current_uid() {
        return Err(StoreError::Forbidden(
            "store file owned by another user".into(),
        ));
    }
    if meta.permissions().mode() & 0o777 != 0o600 {
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))
            .map_err(|e| StoreError::Io(format!("chmod file: {e}")))?;
        let verify = fs::symlink_metadata(path)
            .map_err(|e| StoreError::Io(format!("verify file mode: {e}")))?;
        if verify.permissions().mode() & 0o777 != 0o600 {
            return Err(StoreError::Forbidden(
                "failed to enforce 0600 on store file".into(),
            ));
        }
    }
    Ok(())
}

/// Validates and tightens SQLite side files (`-journal`, `-wal`, `-shm`) when present.
pub fn ensure_private_side_files(dir: &Path, db_file: &str) -> Result<(), StoreError> {
    for suffix in ["-journal", "-wal", "-shm"] {
        let name = format!("{db_file}{suffix}");
        let side = dir.join(&name);
        if metadata_if_exists(&side, &name)?.is_some() {
            ensure_private_file(&side)?;
        }
    }
    Ok(())
}

/// Refuses initialization whenever a marker, database, or SQLite side file already exists.
pub fn refuse_existing_store_files(
    dir: &Path,
    marker_file: &str,
    db_file: &str,
) -> Result<(), StoreError> {
    let candidates = [
        marker_file.to_owned(),
        db_file.to_owned(),
        format!("{db_file}-journal"),
        format!("{db_file}-wal"),
        format!("{db_file}-shm"),
    ];
    for name in &candidates {
        if metadata_if_exists(&dir.join(name), name)?.is_some() {
            return Err(StoreError::Conflict(format!(
                "refusing to initialize over existing '{name}'"
            )));
        }
    }
    Ok(())
}

pub fn sync_dir(dir: &Path) -> Result<(), StoreError> {
    let meta = fs::symlink_metadata(dir)
        .map_err(|e| StoreError::Io(format!("inspect directory to sync: {e}")))?;
    if meta.file_type().is_symlink() {
        return Err(StoreError::Forbidden(
            "sync_dir path must not be a symlink".into(),
        ));
    }
    if !meta.file_type().is_dir() {
        return Err(StoreError::Forbidden(
            "sync_dir path must be a directory".into(),
        ));
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(dir)
        .map_err(|e| StoreError::Io(format!("open directory to sync: {e}")))?;
    file.sync_all()
        .map_err(|e| StoreError::Io(format!("sync directory: {e}")))
}

#[cfg(target_os = "macos")]
fn path_cstr(path: &Path) -> Result<std::ffi::CString, StoreError> {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| StoreError::InvalidInput("path contains NUL byte".into()))
}

pub fn exclude_from_backup(path: &Path) -> Result<(), StoreError> {
    #[cfg(target_os = "macos")]
    {
        let c_path = path_cstr(path)?;
        let c_attr = std::ffi::CString::new(BACKUP_EXCLUDE_ATTR).expect("static attr name");
        // SAFETY: both pointers are valid NUL-terminated strings; payload slice is valid.
        let rc = unsafe {
            libc::setxattr(
                c_path.as_ptr(),
                c_attr.as_ptr(),
                BACKUP_EXCLUDE_BPLIST.as_ptr().cast(),
                BACKUP_EXCLUDE_BPLIST.len(),
                0,
                libc::XATTR_NOFOLLOW,
            )
        };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            return Err(StoreError::Io(format!("set backup exclusion xattr: {err}")));
        }
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = path;
        Ok(())
    }
}

pub fn is_excluded_from_backup(path: &Path) -> Result<bool, StoreError> {
    #[cfg(target_os = "macos")]
    {
        let c_path = path_cstr(path)?;
        let c_attr = std::ffi::CString::new(BACKUP_EXCLUDE_ATTR).expect("static attr name");
        // SAFETY: querying xattr length with null buffer and size 0 is documented on macOS.
        let len = unsafe {
            libc::getxattr(
                c_path.as_ptr(),
                c_attr.as_ptr(),
                std::ptr::null_mut(),
                0,
                0,
                libc::XATTR_NOFOLLOW,
            )
        };
        if len > 0 {
            return Ok(true);
        }
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ENOATTR) {
            return Ok(false);
        }
        Err(StoreError::Io(format!(
            "read backup exclusion xattr: {err}"
        )))
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = path;
        Ok(false)
    }
}

/// Strictly reads the monotonic bell nonce. Missing file returns `Ok(0)`;
/// non-`NotFound` metadata errors return `Err(StoreError::Io)`, and an empty or
/// corrupt existing bell file returns `Err(StoreError::Corrupt)`.
pub fn read_bell_nonce(dir: &Path, bell_file: &str) -> Result<u64, StoreError> {
    let path = dir.join(bell_file);
    if metadata_if_exists(&path, "bell")?.is_none() {
        return Ok(0);
    }
    ensure_private_file(&path)?;
    let raw = fs::read_to_string(&path).map_err(|e| StoreError::Io(format!("read bell: {e}")))?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(StoreError::Corrupt("bell file is empty".into()));
    }
    trimmed
        .parse::<u64>()
        .map_err(|e| StoreError::Corrupt(format!("corrupt bell nonce: {e}")))
}

/// Atomically increments and persists the bell nonce without truncating in place.
pub fn touch_bell(dir: &Path, bell_file: &str) -> Result<u64, StoreError> {
    let next = read_bell_nonce(dir, bell_file)?.saturating_add(1);
    let payload = format!("{next}\n");
    write_private_atomic(dir, bell_file, payload.as_bytes(), "bell")?;
    Ok(next)
}

pub fn random_id(prefix: &str) -> String {
    let mut bytes = [0u8; 16];
    // SAFETY: pointer and length match the local buffer.
    unsafe { libc::arc4random_buf(bytes.as_mut_ptr().cast(), bytes.len()) };
    let mut hex = String::with_capacity(32);
    for byte in bytes {
        hex.push_str(&format!("{byte:02x}"));
    }
    format!("{prefix}-{hex}")
}

pub fn domain_fingerprint(domain: &str, fields: &[&str], payload: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(domain.as_bytes());
    hasher.update(b"\0");
    for field in fields {
        hasher.update((field.len() as u64).to_le_bytes());
        hasher.update(field.as_bytes());
    }
    hasher.update((payload.len() as u64).to_le_bytes());
    hasher.update(payload);
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for byte in digest {
        hex.push_str(&format!("{byte:02x}"));
    }
    hex
}
