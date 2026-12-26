//! Resolve the storage root consistently for turns and read-only inspection.
use crate::session::SessionId;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

pub(crate) fn location(config: &Path, id: &SessionId) -> PathBuf {
    config
        .join("code-rs-sessions")
        .join(format!("{}.0001.log", id.id))
}

pub(crate) fn root(config: &Path, id: &SessionId) -> io::Result<PathBuf> {
    let path = location(config, id);
    match fs::symlink_metadata(&path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            Err(io::Error::other("unsafe session storage path"))
        }
        Ok(meta) if meta.is_dir() => {
            private(&meta)?;
            Ok(path)
        }
        Ok(meta) if meta.is_file() => Ok(config.to_owned()),
        Ok(_) => Err(io::Error::other("unsafe session storage path")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(config.to_owned()),
        Err(e) => Err(e),
    }
}

pub(crate) fn private(meta: &fs::Metadata) -> io::Result<()> {
    // SAFETY: geteuid takes no arguments.
    if meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o077 != 0 {
        return Err(io::Error::other("expected owner-only session storage"));
    }
    Ok(())
}
