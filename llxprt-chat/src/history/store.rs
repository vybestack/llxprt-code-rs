//! Private preference file store for chat.
//!
//! Lives in a caller-supplied directory outside workspace and
//! worker stores. Writes are lock-guarded, revision-checked,
//! synced to a sibling, renamed over the destination, and the
//! directory is synced. Symlinks are refused on read and write;
//! a missing store reads as defaults at revision 0. A corrupt
//! store is reported, never reset.

use super::prefs::Prefs;
use serde::{Deserialize, Serialize};
use std::io::{Read as _, Write};
use std::path::{Path, PathBuf};

const PREFS_CAP: usize = 65_536;
const VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreError {
    StaleRevision,
    Symlink,
    Unreadable(String),
    Invalid(String),
    Io(String),
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StoreError::StaleRevision => write!(f, "stale revision"),
            StoreError::Symlink => write!(f, "preferences path is a symlink"),
            StoreError::Unreadable(m) => write!(f, "preferences unreadable: {m}"),
            StoreError::Invalid(m) => write!(f, "invalid preferences: {m}"),
            StoreError::Io(m) => write!(f, "preferences io: {m}"),
        }
    }
}

impl std::error::Error for StoreError {}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Envelope<T> {
    version: u32,
    revision: u64,
    data: T,
}

pub type ChatStore = PrivateStore<Prefs>;
pub struct PrivateStore<T> {
    marker: std::marker::PhantomData<T>,
    dir: PathBuf,
}

impl<T: Default + Serialize + serde::de::DeserializeOwned> PrivateStore<T> {
    pub fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            marker: std::marker::PhantomData,
        }
    }

    fn prefs_path(&self) -> PathBuf {
        self.dir.join("prefs.json")
    }

    fn ensure_private_dir(&self) -> Result<(), StoreError> {
        std::fs::create_dir_all(&self.dir).map_err(|e| StoreError::Io(e.to_string()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let meta =
                std::fs::symlink_metadata(&self.dir).map_err(|e| StoreError::Io(e.to_string()))?;
            if meta.file_type().is_symlink() {
                return Err(StoreError::Symlink);
            }
            std::fs::set_permissions(&self.dir, std::fs::Permissions::from_mode(0o700))
                .map_err(|e| StoreError::Io(e.to_string()))?;
        }
        Ok(())
    }

    #[cfg(unix)]
    fn open_no_follow(path: &Path, flags: i32) -> Result<std::fs::File, StoreError> {
        use std::os::fd::FromRawFd;
        let c = std::ffi::CString::new(path.as_os_str().as_encoded_bytes())
            .map_err(|_| StoreError::Invalid("path contains NUL".into()))?;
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
                Err(StoreError::Symlink)
            } else {
                Err(StoreError::Io(err.to_string()))
            };
        }
        Ok(unsafe { std::fs::File::from_raw_fd(fd) })
    }

    #[cfg(not(unix))]
    fn open_no_follow(path: &Path, _flags: i32) -> Result<std::fs::File, StoreError> {
        std::fs::File::open(path).map_err(|e| StoreError::Io(e.to_string()))
    }

    fn read_envelope(&self) -> Result<(T, u64), StoreError> {
        let path = self.prefs_path();
        let file = match Self::open_no_follow(&path, libc::O_RDONLY) {
            Ok(f) => f,
            Err(StoreError::Io(ref m)) if m.contains("No such file") => {
                return Ok((T::default(), 0));
            }
            Err(e) => return Err(e),
        };
        let mut bytes = Vec::new();
        file.take(PREFS_CAP as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| StoreError::Unreadable(e.to_string()))?;
        if bytes.len() > PREFS_CAP {
            return Err(StoreError::Unreadable("preferences exceed byte cap".into()));
        }
        let envelope: Envelope<T> =
            serde_json::from_slice(&bytes).map_err(|e| StoreError::Unreadable(e.to_string()))?;
        if envelope.version != VERSION {
            return Err(StoreError::Invalid(format!(
                "preferences version {} is not supported",
                envelope.version
            )));
        }
        Ok((envelope.data, envelope.revision))
    }

    pub fn read(&self) -> Result<(T, u64), StoreError> {
        self.ensure_private_dir()?;
        self.read_envelope()
    }

    pub fn write(&self, data: T, expected_revision: u64) -> Result<u64, StoreError> {
        self.ensure_private_dir()?;
        let lock_path = self.dir.join("prefs.lock");
        let lock = Self::open_no_follow(&lock_path, libc::O_RDWR | libc::O_CREAT)?;
        #[cfg(unix)]
        {
            use fs2::FileExt;
            lock.lock_exclusive()
                .map_err(|e| StoreError::Io(format!("lock preferences: {e}")))?;
            let (_current, revision) = self.read_envelope()?;
            if revision != expected_revision {
                return Err(StoreError::StaleRevision);
            }
            let next = revision + 1;
            let bytes = serde_json::to_vec(&Envelope {
                version: VERSION,
                revision: next,
                data,
            })
            .map_err(|e| StoreError::Invalid(format!("serialize preferences: {e}")))?;
            if bytes.len() > PREFS_CAP {
                return Err(StoreError::Invalid("preferences exceed byte cap".into()));
            }
            let sibling = self.dir.join(format!(".prefs.{}.tmp", std::process::id()));
            let mut file =
                Self::open_no_follow(&sibling, libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC)?;
            file.write_all(&bytes)
                .map_err(|e| StoreError::Io(format!("write preferences: {e}")))?;
            file.sync_all()
                .map_err(|e| StoreError::Io(format!("sync preferences: {e}")))?;
            drop(file);
            std::fs::rename(&sibling, self.prefs_path())
                .map_err(|e| StoreError::Io(format!("publish preferences: {e}")))?;
            let dir_file =
                std::fs::File::open(&self.dir).map_err(|e| StoreError::Io(e.to_string()))?;
            use std::os::fd::AsRawFd;
            if unsafe { libc::fsync(dir_file.as_raw_fd()) } != 0 {
                return Err(StoreError::Io("sync preferences directory failed".into()));
            }
            let _ = FileExt::unlock(&lock);
            Ok(next)
        }
        #[cfg(not(unix))]
        {
            let _ = lock;
            let (_current, revision) = self.read_envelope()?;
            if revision != expected_revision {
                return Err(StoreError::StaleRevision);
            }
            let next = revision + 1;
            let bytes = serde_json::to_vec(&Envelope {
                version: VERSION,
                revision: next,
                data,
            })
            .map_err(|e| StoreError::Invalid(format!("serialize preferences: {e}")))?;
            if bytes.len() > PREFS_CAP {
                return Err(StoreError::Invalid("preferences exceed byte cap".into()));
            }
            let sibling = self.dir.join(format!(".prefs.{}.tmp", std::process::id()));
            std::fs::write(&sibling, &bytes)
                .map_err(|e| StoreError::Io(format!("write preferences: {e}")))?;
            std::fs::rename(&sibling, self.prefs_path())
                .map_err(|e| StoreError::Io(format!("publish preferences: {e}")))?;
            Ok(next)
        }
    }
}
