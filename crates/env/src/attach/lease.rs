//! The agent's lease, inherited as an open file description.

use std::fs::File;
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::fs::MetadataExt;

use crate::EnvError;

pub const ENV_LEASE_FD: &str = "LLXPRT_ENV_LEASE_FD";

/// Holding this keeps the shared description, and so the lock, alive.
pub struct Inherited(File);

/// Take ownership of an inherited descriptor, marking it close-on-exec.
pub fn claim(variable: &str) -> Result<File, String> {
    let raw = std::env::var(variable).map_err(|_| format!("{variable} is unset"))?;
    let fd: RawFd = raw
        .parse()
        .ok()
        .filter(|fd| *fd > 2)
        .ok_or_else(|| format!("{variable} is not an inherited descriptor: {raw:?}"))?;
    // SAFETY: fcntl only inspects and flags the descriptor number.
    if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } != 0 {
        return Err(format!("{variable} names a closed descriptor"));
    }
    // SAFETY: the parent passed this descriptor to this process alone.
    Ok(unsafe { File::from_raw_fd(fd) })
}

impl Inherited {
    pub fn from_env() -> Result<Inherited, EnvError> {
        claim(ENV_LEASE_FD).map(Inherited).map_err(EnvError::Usage)
    }

    /// The descriptor must be this environment's lease file and hold its
    /// lock. Re-locking the holder's own description succeeds.
    pub fn verify(self, name: &str) -> Result<Inherited, EnvError> {
        let path = crate::registry::lease_path(name)?;
        let expected = std::fs::symlink_metadata(&path)?;
        let actual = self.0.metadata()?;
        if (expected.dev(), expected.ino()) != (actual.dev(), actual.ino()) {
            return Err(EnvError::UnsafePath(
                "inherited lease is not this environment's lease file".into(),
            ));
        }
        // SAFETY: flock on an owned open descriptor.
        if unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(EnvError::Busy(name.to_string()));
        }
        Ok(self)
    }
}
