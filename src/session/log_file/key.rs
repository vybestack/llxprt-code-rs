use super::ownership;
use super::LogError;
use crate::session::keyed_digest::{mac, Hmac};
use aes_gcm::aead::{rand_core::RngCore, OsRng};
use openat::Dir;
use std::{
    io::{self, Read},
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
    expand.update(b"llxprt/session-log/v15\0");
    expand.update(name.as_bytes());
    expand.update(&[1]);
    expand.finalize()
}

fn load(root: &Dir) -> Result<[u8; 32], LogError> {
    let mut key = [0; 32];
    ownership::open_key(root)?.read_exact(&mut key)?;
    Ok(key)
}

pub(super) fn user_key(root: &Dir, create: bool) -> Result<[u8; 32], LogError> {
    match load(root) {
        Err(LogError::Io(e)) if create && e.kind() == io::ErrorKind::NotFound => (),
        result => return result,
    }
    // A missing key in an existing store must not strand its logs under a new key.
    for entry in root.list_dir(".")? {
        if Path::new(entry?.file_name())
            .extension()
            .is_some_and(|ext| ext == "log")
        {
            return load(root);
        }
    }
    let key = random()?;
    match ownership::publish(root, ".key", &key) {
        Ok(_) => Ok(key),
        Err(LogError::Io(e)) if e.kind() == io::ErrorKind::AlreadyExists => load(root),
        Err(e) => Err(e),
    }
}
