//! Versioned private UI preferences for the `ui` protocol.
//!
//! Chat owns labels, theme, and field order. The store lives outside
//! workspace and worker session stores, in `<config>/ui-prefs.json`,
//! and is published atomically: lock, compare the revision, sync a
//! new sibling, rename, then sync the directory. Symlinks are
//! refused; directories and files are owner-only. An unreadable
//! existing file is preserved, never overwritten.

use fs2::FileExt;
use serde::{Deserialize, Serialize};
use std::io::{Read as _, Write};
use std::path::{Path, PathBuf};

pub const PREFS_VERSION: u32 = 1;
pub const PREFS_CAP: usize = 65_536;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrefsData {
    #[serde(default)]
    pub labels: std::collections::BTreeMap<String, String>,
    #[serde(default = "default_theme")]
    pub theme: String,
    #[serde(default)]
    pub field_order: Vec<String>,
}

fn default_theme() -> String {
    "greenscreen".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Envelope {
    version: u32,
    revision: u64,
    data: PrefsData,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrefsError {
    StaleRevision { current: u64 },
    Symlink,
    Unreadable(String),
    Invalid(String),
    Io(String),
}

impl std::fmt::Display for PrefsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PrefsError::StaleRevision { current } => {
                write!(f, "stale revision; current revision is {current}")
            }
            PrefsError::Symlink => write!(f, "preferences path is a symlink"),
            PrefsError::Unreadable(m) => write!(f, "preferences unreadable: {m}"),
            PrefsError::Invalid(m) => write!(f, "invalid preferences: {m}"),
            PrefsError::Io(m) => write!(f, "preferences io: {m}"),
        }
    }
}

impl std::error::Error for PrefsError {}

fn prefs_path(config_root: &Path) -> PathBuf {
    config_root.join("ui-prefs.json")
}

fn ensure_private_dir(path: &Path) -> Result<(), PrefsError> {
    std::fs::create_dir_all(path).map_err(|e| PrefsError::Io(e.to_string()))?;
    use std::os::unix::fs::PermissionsExt;
    let meta = std::fs::metadata(path).map_err(|e| PrefsError::Io(e.to_string()))?;
    if meta.file_type().is_symlink() {
        return Err(PrefsError::Symlink);
    }
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
        .map_err(|e| PrefsError::Io(e.to_string()))?;
    Ok(())
}

fn open_no_follow(path: &Path, flags: i32) -> Result<std::fs::File, PrefsError> {
    use std::os::fd::FromRawFd;
    let c = std::ffi::CString::new(path.as_os_str().as_encoded_bytes())
        .map_err(|_| PrefsError::Invalid("path contains NUL".into()))?;
    let fd = unsafe {
        libc::open(
            c.as_ptr(),
            flags | libc::O_CLOEXEC | libc::O_NOFOLLOW,
            0o600,
        )
    };
    if fd < 0 {
        let err = std::io::Error::last_os_error();
        return if err.raw_os_error() == Some(libc::ELOOP) {
            Err(PrefsError::Symlink)
        } else {
            Err(PrefsError::Io(err.to_string()))
        };
    }
    Ok(unsafe { std::fs::File::from_raw_fd(fd) })
}

fn fchmod_600(file: &std::fs::File) -> Result<(), PrefsError> {
    use std::os::fd::AsRawFd;
    if unsafe { libc::fchmod(file.as_raw_fd(), 0o600) } != 0 {
        return Err(PrefsError::Io("chmod preferences failed".into()));
    }
    Ok(())
}

fn sync_dir(path: &Path) -> Result<(), PrefsError> {
    let file = std::fs::File::open(path).map_err(|e| PrefsError::Io(e.to_string()))?;
    use std::os::fd::AsRawFd;
    if unsafe { libc::fsync(file.as_raw_fd()) } != 0 {
        return Err(PrefsError::Io("sync preferences directory failed".into()));
    }
    Ok(())
}

fn read_envelope(config_root: &Path) -> Result<(PrefsData, u64), PrefsError> {
    let path = prefs_path(config_root);
    let file = match open_no_follow(&path, libc::O_RDONLY) {
        Ok(f) => f,
        Err(PrefsError::Io(ref m)) if m.contains("No such file") => {
            return Ok((PrefsData::default(), 0));
        }
        Err(e) => return Err(e),
    };
    let mut bytes = Vec::new();
    file.take(PREFS_CAP as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| PrefsError::Unreadable(e.to_string()))?;
    if bytes.len() > PREFS_CAP {
        return Err(PrefsError::Unreadable("preferences exceed byte cap".into()));
    }
    let envelope: Envelope =
        serde_json::from_slice(&bytes).map_err(|e| PrefsError::Unreadable(e.to_string()))?;
    if envelope.version != PREFS_VERSION {
        return Err(PrefsError::Invalid(format!(
            "preferences version {} is not supported",
            envelope.version
        )));
    }
    Ok((envelope.data, envelope.revision))
}

/// Read the stored preferences. A missing store reads as defaults
/// with revision 0; a corrupt or oversized store is an error, not a
/// silent reset.
pub fn read_prefs(config_root: &Path) -> Result<(PrefsData, u64), PrefsError> {
    ensure_private_dir(config_root)?;
    read_envelope(config_root)
}

/// Replace preferences only when `expected_revision` matches the
/// stored revision. Publishes via sibling, sync, rename, dir sync.
pub fn write_prefs(
    config_root: &Path,
    data: PrefsData,
    expected_revision: u64,
) -> Result<u64, PrefsError> {
    ensure_private_dir(config_root)?;
    let lock_path = config_root.join("ui-prefs.lock");
    let lock = open_no_follow(&lock_path, libc::O_RDWR | libc::O_CREAT)?;
    fchmod_600(&lock)?;
    lock.lock_exclusive()
        .map_err(|e| PrefsError::Io(format!("lock preferences: {e}")))?;
    let (_current, revision) = read_envelope(config_root)?;
    if revision != expected_revision {
        return Err(PrefsError::StaleRevision { current: revision });
    }
    let next = revision + 1;
    let envelope = Envelope {
        version: PREFS_VERSION,
        revision: next,
        data,
    };
    let bytes = serde_json::to_vec(&envelope)
        .map_err(|e| PrefsError::Invalid(format!("serialize preferences: {e}")))?;
    if bytes.len() > PREFS_CAP {
        return Err(PrefsError::Invalid("preferences exceed byte cap".into()));
    }
    let sibling = config_root.join(format!(".ui-prefs.{}.tmp", std::process::id()));
    let mut file = open_no_follow(&sibling, libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC)?;
    fchmod_600(&file)?;
    file.write_all(&bytes)
        .map_err(|e| PrefsError::Io(format!("write preferences: {e}")))?;
    file.sync_all()
        .map_err(|e| PrefsError::Io(format!("sync preferences: {e}")))?;
    drop(file);
    std::fs::rename(&sibling, prefs_path(config_root))
        .map_err(|e| PrefsError::Io(format!("publish preferences: {e}")))?;
    sync_dir(config_root)?;
    let _ = FileExt::unlock(&lock);
    Ok(next)
}
