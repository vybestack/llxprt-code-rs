use super::{key, LogError};
use openat::Dir;
use std::{
    ffi::CString,
    fs::{File, OpenOptions},
    io::{self, Write},
    os::unix::{
        fs::{MetadataExt, OpenOptionsExt},
        io::{AsRawFd, FromRawFd, IntoRawFd},
    },
    path::Path,
};

pub(super) fn directory(root: &Path) -> Result<Dir, LogError> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(root)?;
    // SAFETY: transfer the sole descriptor for an open directory to Dir.
    Ok(unsafe { Dir::from_raw_fd(file.into_raw_fd()) })
}

pub(super) fn sync_dir(dir: &Dir) -> io::Result<()> {
    // SAFETY: dir owns a live directory descriptor for the duration of fsync.
    if unsafe { libc::fsync(dir.as_raw_fd()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn open(dir: &Dir, name: &str, flags: i32) -> Result<File, LogError> {
    let name = CString::new(name).map_err(|_| LogError::Name)?;
    let flags = flags | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK;
    // SAFETY: live dir, nul-terminated component and promoted creation mode.
    let fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), flags, 0o600_u32) };
    if fd < 0 {
        return Err(io::Error::last_os_error().into());
    }
    // SAFETY: openat returned a new owned descriptor.
    Ok(unsafe { File::from_raw_fd(fd) })
}

pub(super) fn revalidate(dir: &Dir, name: &str, file: &File) -> Result<u64, LogError> {
    let meta = file.metadata()?;
    // SAFETY: geteuid takes no arguments and has no preconditions.
    if !meta.is_file()
        || meta.uid() != unsafe { libc::geteuid() }
        || meta.nlink() != 1
        || meta.mode() & 0o077 != 0
    {
        return Err(LogError::UnsafeFile);
    }
    let entry = dir.metadata(name)?;
    if entry.stat().st_dev != meta.dev() as libc::dev_t || entry.stat().st_ino != meta.ino() {
        return Err(LogError::Stale);
    }
    Ok(meta.len())
}

fn lock(file: &File) -> Result<(), LogError> {
    fs2::FileExt::try_lock_exclusive(file).map_err(|err| match err.kind() {
        io::ErrorKind::WouldBlock => LogError::Busy,
        _ => err.into(),
    })
}

pub(super) fn open_key(dir: &Dir) -> Result<File, LogError> {
    let file = open(dir, ".key", libc::O_RDONLY)?;
    if revalidate(dir, ".key", &file)? != 32 {
        return Err(LogError::InvalidKey);
    }
    Ok(file)
}

pub(super) fn acquire(dir: &Dir, name: &str, writable: bool) -> Result<File, LogError> {
    let flags = if writable {
        libc::O_RDWR | libc::O_APPEND
    } else {
        libc::O_RDONLY
    };
    let file = open(dir, name, flags)?;
    lock(&file)?;
    revalidate(dir, name, &file)?;
    Ok(file)
}

// Publish only complete headers and keys. The log descriptor stays locked across rename.
pub(super) fn publish(dir: &Dir, name: &str, bytes: &[u8]) -> Result<File, LogError> {
    let tmp = format!(".new-{:032x}", u128::from_le_bytes(key::random()?));
    let flags = libc::O_RDWR | libc::O_APPEND | libc::O_CREAT | libc::O_EXCL;
    let mut file = open(dir, &tmp, flags)?;
    let mut init = || -> Result<(), LogError> {
        if name != ".key" {
            lock(&file)?;
        }
        revalidate(dir, &tmp, &file)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        no_replace(dir, &tmp, name)?;
        Ok(())
    };
    if let Err(err) = init() {
        dir.remove_file(tmp.as_str())?;
        sync_dir(dir)?;
        return Err(err);
    }
    sync_dir(dir)?;
    revalidate(dir, name, &file)?;
    Ok(file)
}

#[cfg(target_vendor = "apple")]
fn no_replace(dir: &Dir, from: &str, to: &str) -> io::Result<()> {
    let from = CString::new(from)?;
    let to = CString::new(to)?;
    let fd = dir.as_raw_fd();
    // SAFETY: both C strings and the directory descriptor outlive the syscall.
    let rc = unsafe { libc::renameatx_np(fd, from.as_ptr(), fd, to.as_ptr(), libc::RENAME_EXCL) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn no_replace(dir: &Dir, from: &str, to: &str) -> io::Result<()> {
    let from = CString::new(from)?;
    let to = CString::new(to)?;
    let fd = dir.as_raw_fd();
    // SAFETY: both C strings and the directory descriptor outlive the syscall.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            fd,
            from.as_ptr(),
            fd,
            to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
fn no_replace(dir: &Dir, from: &str, to: &str) -> io::Result<()> {
    openat::hardlink(dir, from, dir, to)?;
    dir.remove_file(from)
}
