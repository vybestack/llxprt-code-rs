//! Shared validation for manager-created lease files.

use std::fs::{File, OpenOptions};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

/// Open a lease that must already have been created by the manager.
pub fn open_existing(path: &Path) -> Result<File, String> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|error| format!("lease {}: {error}", path.display()))?;
    validate_file(&file, path)?;
    Ok(file)
}

/// Validate the open file and ensure the pathname still identifies that inode.
pub fn validate_file(file: &File, path: &Path) -> Result<(), String> {
    let expected = std::fs::symlink_metadata(path)
        .map_err(|error| format!("lease {}: {error}", path.display()))?;
    let actual = file.metadata().map_err(|error| error.to_string())?;
    // SAFETY: getuid has no preconditions.
    let uid = unsafe { libc::getuid() };
    let valid = |meta: &std::fs::Metadata| {
        meta.is_file() && meta.uid() == uid && meta.mode() & 0o777 == 0o600 && meta.nlink() == 1
    };
    if !valid(&expected)
        || !valid(&actual)
        || (expected.dev(), expected.ino()) != (actual.dev(), actual.ino())
    {
        return Err(format!(
            "lease {} is not the same owner-only regular file without additional links",
            path.display()
        ));
    }
    Ok(())
}
