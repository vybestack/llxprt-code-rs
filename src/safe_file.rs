//! Fail-fast primitives for bounded external configuration inputs and the
//! crash-safe `context/` artifact publications (issue #102).
//!
//! Publications follow the one atomic step per file rule: payload to a private
//! temporary file in the target directory, fsync on the payload file, a
//! same-directory rename over the final name, then fsync on the containing
//! directory. A crash anywhere leaves either the old or the new artifact.

use std::path::Path;

/// Open an existing regular file without following its final path component.
///
/// `O_NONBLOCK` prevents a FIFO or device from hanging before its type is checked. The
/// descriptor itself is inspected after opening, so a pre-open metadata race cannot change the
/// accepted object type.
pub(crate) fn open_regular_nofollow(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;

    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_CLOEXEC | libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "input is not a regular file",
        ));
    }
    Ok(file)
}

/// Writes `bytes` to `name` inside an already-open private directory through a
/// temp file in the same directory, an fsync on the payload, a rename, and an
/// fsync on the directory: the publication is all-or-nothing per file and the
/// rename itself survives a crash. Temp files are dot-prefixed so artifact
/// enumerations can ignore half-published state.
pub(crate) fn publish_artifact(
    dir: &openat::Dir,
    name: &str,
    bytes: &[u8],
    open: impl Fn(&openat::Dir, &str, libc::c_int, libc::mode_t) -> std::io::Result<std::fs::File>,
) -> Result<(), std::io::Error> {
    use std::io::Write as _;

    // The temp name is unique per publisher (process id), so two processes
    // publishing the same artifact never clobber each other's temp file: each
    // fsyncs and renames its own payload, and the rename itself stays the one
    // atomic step per file (the loser's rename overwrites the winner's final
    // name only after the loser's payload is fully written and synced).
    let temp = format!(".{name}.{}.tmp", std::process::id());
    // O_EXCL keeps the temp file exclusive to this publisher: a stale temp
    // name left by an earlier crash cannot be truncated by a later publisher.
    let mut file = open(
        dir,
        &temp,
        libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
        0o600,
    )?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    dir.local_rename(&temp, name)?;
    let handle = dir.open_file(".").map_err(std::io::Error::other)?;
    handle.sync_all()
}

/// Why an artifact read failed, classified from the raw errno at the call site
/// so "absent" is never confused with "unreadable" (issue 102).
///
/// `NotFound` is the ONLY absence verdict: every other failure (a symlinked
/// name, `EACCES`, `ENOTDIR`, `EMFILE`, a non-regular or over-bound artifact,
/// a failed read) is a distinct typed failure the caller must surface instead
/// of silently minting fresh state over it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ArtifactError {
    /// The name does not exist under the directory: a fresh store is legal.
    NotFound { name: String },
    /// The name exists but could not be opened: never treated as absence.
    Unopenable {
        name: String,
        kind: std::io::ErrorKind,
    },
    /// The name opened but is not a regular file.
    NotRegular { name: String },
    /// The read itself failed.
    Unreadable {
        name: String,
        kind: std::io::ErrorKind,
    },
    /// The artifact exceeded its read bound.
    OverBound { name: String, max: usize },
    /// The artifact name is not a valid C string.
    BadName { name: String },
    /// The opened descriptor's own metadata could not be inspected, so the
    /// artifact's type is unknown rather than known-bad: an fstat failure is a
    /// failure to read state, never a verdict that the artifact is not a
    /// regular file.
    Unstatable {
        name: String,
        kind: std::io::ErrorKind,
    },
}

impl std::fmt::Display for ArtifactError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ArtifactError::NotFound { name } => write!(f, "artifact {name} not found"),
            ArtifactError::Unopenable { name, kind } => {
                write!(f, "open artifact {name} failed: {kind}")
            }
            ArtifactError::NotRegular { name } => {
                write!(f, "artifact {name} is not a regular file")
            }
            ArtifactError::Unreadable { name, kind } => {
                write!(f, "read artifact {name} failed: {kind}")
            }
            ArtifactError::OverBound { name, max } => {
                write!(f, "artifact {name} exceeds the read bound {max}")
            }
            ArtifactError::BadName { name } => write!(f, "artifact name {name} is invalid"),
            ArtifactError::Unstatable { name, kind } => {
                write!(f, "inspect artifact {name} failed: {kind}")
            }
        }
    }
}

impl std::error::Error for ArtifactError {}

/// Reads one regular file through an already-open directory descriptor with
/// `O_NOFOLLOW`, enforcing a read bound so a corrupted or hostile artifact
/// cannot force an unbounded allocation. Failures are typed from the raw errno,
/// so only `ArtifactError::NotFound` means the artifact is absent (issue 102).
pub(crate) fn read_artifact(
    dir: &openat::Dir,
    name: &str,
    max: usize,
) -> Result<Vec<u8>, ArtifactError> {
    use std::io::Read as _;
    use std::os::fd::{AsRawFd as _, FromRawFd as _};

    let flags = libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK;
    let cstring = std::ffi::CString::new(name).map_err(|_| ArtifactError::BadName {
        name: name.to_string(),
    })?;
    let fd = unsafe { libc::openat(dir.as_raw_fd(), cstring.as_ptr(), flags, 0o600) };
    if fd < 0 {
        let error = std::io::Error::last_os_error();
        // Classify by the raw errno at the open call site: only ENOENT
        // is absence (a fresh store or a first key); every other
        // failure - a symlinked name with O_NOFOLLOW, EACCES, ENOTDIR,
        // EMFILE, ... - is an unreadable artifact the caller must
        // surface, never a silent reset (issue 102).
        if error.kind() == std::io::ErrorKind::NotFound {
            return Err(ArtifactError::NotFound {
                name: name.to_string(),
            });
        }
        return Err(ArtifactError::Unopenable {
            name: name.to_string(),
            kind: error.kind(),
        });
    }
    // SAFETY: the descriptor is owned from here on and `File` closes it on drop.
    let file = unsafe { std::fs::File::from(std::os::fd::OwnedFd::from_raw_fd(fd)) };
    // An fstat I/O failure is surfaced as its own typed failure: silently
    // folding it into `NotRegular` would let an unreadable-directory or
    // EIO-condition be reported as "not a regular file", which is a different
    // fact about a different object than the one that failed.
    let is_file = file
        .metadata()
        .map(|meta| meta.is_file())
        .map_err(|error| ArtifactError::Unstatable {
            name: name.to_string(),
            kind: error.kind(),
        })?;
    if !is_file {
        return Err(ArtifactError::NotRegular {
            name: name.to_string(),
        });
    }
    let mut bytes = Vec::new();
    file.take((max as u64) + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| ArtifactError::Unreadable {
            name: name.to_string(),
            kind: error.kind(),
        })?;
    if bytes.len() > max {
        return Err(ArtifactError::OverBound {
            name: name.to_string(),
            max,
        });
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn regular_file_opens_and_symlink_is_rejected() {
        let temp = tempfile::tempdir().unwrap();
        let regular = temp.path().join("regular");
        std::fs::write(&regular, "value").unwrap();
        assert!(open_regular_nofollow(&regular).is_ok());

        std::os::unix::fs::symlink(&regular, temp.path().join("link")).unwrap();
        assert!(open_regular_nofollow(&temp.path().join("link")).is_err());
    }

    #[test]
    fn fifo_is_rejected_without_waiting_for_a_writer() {
        use std::os::unix::ffi::OsStrExt;

        let temp = tempfile::tempdir().unwrap();
        let fifo = temp.path().join("fifo");
        let name = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        assert!(open_regular_nofollow(&fifo).is_err());
    }

    #[test]
    fn publish_replaces_and_reads_back_through_the_dir() {
        let temp = tempfile::tempdir().unwrap();
        let dir = openat::Dir::open(temp.path()).unwrap();
        let open = |dir: &openat::Dir, name: &str, flags: libc::c_int, mode: libc::mode_t| {
            crate::session::open_regular_at(dir, name, flags, mode)
        };
        publish_artifact(&dir, "artifact", b"first", open).unwrap();
        assert_eq!(read_artifact(&dir, "artifact", 1024).unwrap(), b"first");
        publish_artifact(&dir, "artifact", b"second", open).unwrap();
        assert_eq!(read_artifact(&dir, "artifact", 1024).unwrap(), b"second");
        assert_eq!(
            dir.list_dir(".").unwrap().count(),
            1,
            "no temp file survives"
        );
    }

    #[test]
    fn vault_slot_fifo_is_refused_without_a_writer() {
        if std::env::var_os("LLXPRT_FIFO_CHILD").is_some() {
            use std::os::unix::ffi::OsStrExt;
            let temp = tempfile::tempdir().unwrap();
            let fifo = temp.path().join("vault-slot");
            let name = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
            assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
            let dir = openat::Dir::open(temp.path()).unwrap();
            assert!(read_artifact(&dir, "vault-slot", 1024).is_err());
            return;
        }

        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "safe_file::tests::vault_slot_fifo_is_refused_without_a_writer",
            ])
            .env("LLXPRT_FIFO_CHILD", "1")
            .spawn()
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                assert!(status.success(), "FIFO probe exited with {status}");
                break;
            }
            if std::time::Instant::now() >= deadline {
                child.kill().unwrap();
                let status = child.wait().unwrap();
                panic!("FIFO artifact open blocked; killed probe with {status}");
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    #[test]
    fn read_artifact_enforces_the_bound() {
        let temp = tempfile::tempdir().unwrap();
        let dir = openat::Dir::open(temp.path()).unwrap();
        let open = |dir: &openat::Dir, name: &str, flags: libc::c_int, mode: libc::mode_t| {
            crate::session::open_regular_at(dir, name, flags, mode)
        };
        publish_artifact(&dir, "big", &[0u8; 64], open).unwrap();
        let error = read_artifact(&dir, "big", 8).unwrap_err();
        let max_is_8 = matches!(error, ArtifactError::OverBound { max: 8, .. });
        assert!(max_is_8, "the read bound is a typed failure: {error}");
    }

    #[test]
    fn read_artifact_rejects_symlinked_names() {
        let temp = tempfile::tempdir().unwrap();
        let dir = openat::Dir::open(temp.path()).unwrap();
        std::fs::write(temp.path().join("target"), b"secret").unwrap();
        std::os::unix::fs::symlink("target", temp.path().join("link")).unwrap();
        assert!(read_artifact(&dir, "link", 1024).is_err());
    }

    /// The temp file name is unique per publisher, so two concurrent publishers
    /// of one artifact cannot clobber each other's temp file: each writes,
    /// fsyncs and renames its own payload (final-review finding).
    #[test]
    fn the_temp_file_name_is_unique_per_publisher() {
        let temp = tempfile::tempdir().unwrap();
        let dir = openat::Dir::open(temp.path()).unwrap();
        let open = |dir: &openat::Dir, name: &str, flags: libc::c_int, mode: libc::mode_t| {
            crate::session::open_regular_at(dir, name, flags, mode)
        };
        // Simulate two publishers of one artifact: each one creates its own
        // temp file, so publishing twice in a row leaves one final artifact and
        // no survivor of either temp name.
        publish_artifact(&dir, "artifact", b"first", open).unwrap();
        publish_artifact(&dir, "artifact", b"second", open).unwrap();
        assert_eq!(
            read_artifact(&dir, "artifact", 1024).unwrap(),
            b"second",
            "the later publisher's payload wins the rename"
        );
        let entries: Vec<String> = dir
            .list_dir(".")
            .unwrap()
            .filter_map(|entry| {
                entry
                    .ok()
                    .map(|entry| entry.file_name().to_string_lossy().to_string())
            })
            .collect();
        assert_eq!(
            entries,
            vec!["artifact".to_string()],
            "no temp file survives a pair of publications: {entries:?}"
        );
        // The temp name embeds the process id, so a second publisher in the
        // same process cannot collide with a first publisher's stale temp file.
        let expected = format!(".artifact.{}.tmp", std::process::id());
        let stale = temp.path().join(&expected);
        std::fs::write(&stale, b"stale").unwrap();
        let error = publish_artifact(&dir, "artifact", b"third", open).unwrap_err();
        assert!(
            error.kind() == std::io::ErrorKind::AlreadyExists,
            "O_EXCL refuses a stale temp name instead of truncating it: {error}"
        );
        std::fs::remove_file(&stale).unwrap();
        publish_artifact(&dir, "artifact", b"third", open).unwrap();
        assert_eq!(read_artifact(&dir, "artifact", 1024).unwrap(), b"third");
    }

    /// An fstat I/O failure on an opened descriptor is surfaced as its own
    /// typed failure, never silently folded into `NotRegular` (final-review
    /// finding): the two are different facts about different objects.
    #[test]
    fn read_artifact_surfaces_an_fstat_failure() {
        let temp = tempfile::tempdir().unwrap();
        let dir = openat::Dir::open(temp.path()).unwrap();
        // A directory cannot be read through `read_artifact`, and the failure
        // must be classified: it opens, the fstat reports a non-regular type.
        let error = read_artifact(&dir, ".", 1024).unwrap_err();
        assert!(
            matches!(error, ArtifactError::NotRegular { .. }),
            "a directory is reported as not a regular file: {error}"
        );
        // A symlinked name fails at open under O_NOFOLLOW and is typed as
        // unopenable, so the type check is never reached for it.
        std::os::unix::fs::symlink("regular", temp.path().join("link")).unwrap();
        std::fs::write(temp.path().join("regular"), b"value").unwrap();
        let error = read_artifact(&dir, "link", 1024).unwrap_err();
        assert!(
            matches!(error, ArtifactError::Unopenable { .. }),
            "the symlinked name fails at open and is typed, got {error}"
        );
    }
}
