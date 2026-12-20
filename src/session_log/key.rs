use super::LogError;
use crate::session::keyed_digest::{mac, Hmac};
use aes_gcm::aead::{rand_core::RngCore, OsRng};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
};

pub(super) fn random<const N: usize>() -> Result<[u8; N], LogError> {
    let mut bytes = [0; N];
    OsRng
        .try_fill_bytes(&mut bytes)
        .map_err(|_| LogError::Entropy)?;
    Ok(bytes)
}

// HKDF-SHA256, RFC 5869. A 32-byte AES key needs only expansion block 1.
pub(super) fn derive(user: &[u8; 32], salt: &[u8; 16], name: &str) -> [u8; 32] {
    let mut expand = Hmac::new(&mac(salt, user));
    expand.update(b"llxprt/session-log/v14\0");
    expand.update(name.as_bytes());
    expand.update(&[1]);
    expand.finalize()
}

pub(super) fn private_file(file: &File) -> Result<fs::Metadata, LogError> {
    let meta = file.metadata()?;
    // SAFETY: geteuid takes no arguments and has no preconditions.
    if !meta.is_file()
        || meta.uid() != unsafe { libc::geteuid() }
        || meta.nlink() != 1
        || meta.mode() & 0o077 != 0
    {
        return Err(LogError::UnsafeFile);
    }
    Ok(meta)
}

fn load(path: &Path) -> Result<[u8; 32], LogError> {
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if private_file(&file)?.len() != 32 {
        return Err(LogError::InvalidKey);
    }
    let mut key = [0; 32];
    file.read_exact(&mut key)?;
    Ok(key)
}

pub(super) fn user_key(root: &Path, create: bool) -> Result<[u8; 32], LogError> {
    let path = root.join(".key");
    match load(&path) {
        Err(LogError::Io(e)) if create && e.kind() == io::ErrorKind::NotFound => (),
        result => return result,
    }
    // A missing key in an existing store must not strand its logs under a new key.
    for entry in fs::read_dir(root)? {
        if entry?.path().extension().is_some_and(|ext| ext == "log") {
            return load(&path);
        }
    }
    let key = random()?;
    let mut file = match OpenOptions::new()
        .write(true)
        .mode(0o600)
        .create_new(true)
        .open(&path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return load(&path),
        Err(e) => return Err(e.into()),
    };
    file.write_all(&key)?;
    file.sync_all()?;
    File::open(root)?.sync_all()?;
    Ok(key)
}
