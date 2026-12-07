//! Session-root allocation for AES-GCM seals. Nothing in a recoverable generation owns this frontier.

use std::fs::File;
use std::io::Write as _;
use std::ops::Range;

use super::{keyed_digest, open_regular_at, wait_for_lock, StoreError, SESSION_LOCK_TIMEOUT};
use crate::context_store::vault::VaultKey;
use crate::safe_file::{publish_artifact, read_artifact, ArtifactError};

const ROOT: &str = "context-vault-key";
const MARK: &str = "context-nonce-high-water";
const LOCK: &str = ".context-nonce.lock";
const VERSION: &[u8; 4] = b"LXN\x01";
const RECORD_LEN: usize = 4 + 8 + 32;
const BATCH: u64 = 64;
// Count the entire reservation against the cap, including counters never used.
const CAP: u64 = 1 << 24;

fn io_error(error: std::io::Error) -> StoreError {
    StoreError::Io(format!("context nonce reservation: {error}"))
}

fn lock(dir: &openat::Dir, create: bool) -> Result<File, StoreError> {
    let flags = libc::O_RDWR | if create { libc::O_CREAT } else { 0 };
    let file = open_regular_at(dir, LOCK, flags, 0o600).map_err(io_error)?;
    let deadline = std::time::Instant::now() + SESSION_LOCK_TIMEOUT;
    loop {
        match fs2::FileExt::try_lock_exclusive(&file) {
            Ok(()) => return Ok(file),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                wait_for_lock(deadline)?
            }
            Err(error) => return Err(io_error(error)),
        }
    }
}

fn read_root(dir: &openat::Dir) -> Result<[u8; 32], ArtifactError> {
    read_artifact(dir, ROOT, 32)?
        .try_into()
        .map_err(|_| ArtifactError::Unreadable {
            name: ROOT.into(),
            kind: std::io::ErrorKind::InvalidData,
        })
}

pub(super) fn existing_root(dir: &openat::Dir) -> Result<[u8; 32], StoreError> {
    read_root(dir).map_err(|error| {
        StoreError::Corrupt(format!("context vault key artifact unreadable: {error}"))
    })
}

fn mark_key(root: &[u8; 32]) -> [u8; 32] {
    keyed_digest::derive_key(root, b"llxprt nonce reservation v11")
}

pub(super) fn vault_key(root: &[u8; 32]) -> VaultKey {
    keyed_digest::derive_key(root, b"llxprt vault slots v11").into()
}

fn encode(key: &[u8; 32], end: u64) -> [u8; RECORD_LEN] {
    let mut bytes = [0; RECORD_LEN];
    bytes[..4].copy_from_slice(VERSION);
    bytes[4..12].copy_from_slice(&end.to_be_bytes());
    let mac = keyed_digest::mac(key, &bytes[..12]);
    bytes[12..].copy_from_slice(&mac);
    bytes
}

fn read_mark(dir: &openat::Dir, key: &[u8; 32]) -> Result<u64, StoreError> {
    let bytes = read_artifact(dir, MARK, RECORD_LEN)
        .map_err(|error| StoreError::Corrupt(format!("context nonce high-water: {error}")))?;
    if bytes.len() != RECORD_LEN
        || &bytes[..4] != VERSION
        || !keyed_digest::constant_time_eq(&bytes[12..], &keyed_digest::mac(key, &bytes[..12]))
    {
        return Err(StoreError::Corrupt(
            "invalid context nonce high-water record".into(),
        ));
    }
    let end = u64::from_be_bytes(bytes[4..12].try_into().expect("counter field width"));
    if end > CAP || !end.is_multiple_of(BATCH) {
        return Err(StoreError::Corrupt(
            "invalid context nonce high-water counter".into(),
        ));
    }
    Ok(end)
}

/// Called only by the initial publisher after read-only session preflight, holding the session lock.
pub(super) fn initialize(dir: &openat::Dir) -> Result<(), StoreError> {
    let _lock = lock(dir, true)?;
    match read_root(dir) {
        Ok(root) if read_mark(dir, &mark_key(&root))? == 0 => dir
            .open_file(".")
            .and_then(|file| file.sync_all())
            .map_err(io_error),
        Ok(_) => Err(StoreError::Corrupt(
            "session manifest missing after nonce use".into(),
        )),
        Err(ArtifactError::NotFound { .. }) => initialize_empty(dir),
        Err(error) => Err(StoreError::Corrupt(format!(
            "context vault key artifact unreadable: {error}"
        ))),
    }
}

fn initialize_empty(dir: &openat::Dir) -> Result<(), StoreError> {
    for entry in dir.list_dir(".").map_err(io_error)? {
        let entry = entry.map_err(io_error)?;
        if ![".", "..", ".lock", LOCK]
            .iter()
            .any(|name| entry.file_name() == *name)
        {
            return Err(StoreError::Corrupt(
                "cannot initialize nonce state in a nonempty session".into(),
            ));
        }
    }
    let mut root = [0; 32];
    for word in root.as_chunks_mut::<8>().0 {
        word.copy_from_slice(&crate::context_store::vault::os_entropy_u64().to_le_bytes());
    }
    publish_artifact(dir, ROOT, &root, open_regular_at).map_err(io_error)?;
    publish_artifact(dir, MARK, &encode(&mark_key(&root), 0), open_regular_at).map_err(io_error)
}

pub(super) struct NonceReservation {
    dir: openat::Dir,
    root: [u8; 32],
    mac_key: [u8; 32],
    remaining: Range<u64>,
}

impl NonceReservation {
    pub(super) fn open(dir: &openat::Dir, root: [u8; 32]) -> Result<Self, StoreError> {
        let dir = dir.sub_dir(".").map_err(io_error)?;
        Ok(Self {
            dir,
            root,
            mac_key: mark_key(&root),
            remaining: 0..0,
        })
    }

    pub(super) fn next_nonce(&mut self) -> Result<[u8; 12], StoreError> {
        let result = self.allocate();
        if result.is_err() {
            self.remaining.start = self.remaining.end;
        }
        result.map(|counter| {
            let mut nonce = [0; 12];
            nonce[..4].copy_from_slice(b"V11\0");
            nonce[4..].copy_from_slice(&counter.to_be_bytes());
            nonce
        })
    }

    fn allocate(&mut self) -> Result<u64, StoreError> {
        // The lock is acquired last, and must never be replaced or acquired by a reader.
        let _lock = lock(&self.dir, false)?;
        if !keyed_digest::constant_time_eq(&existing_root(&self.dir)?, &self.root) {
            return Err(StoreError::Corrupt(
                "context vault key changed since open".into(),
            ));
        }
        let start = read_mark(&self.dir, &self.mac_key)?;
        if start < self.remaining.end {
            return Err(StoreError::Corrupt(
                "context nonce high-water moved backwards".into(),
            ));
        }
        if self.remaining.is_empty() {
            let end = start + BATCH; // The decoded frontier is at most CAP.
            if end > CAP {
                return Err(StoreError::Invalid(
                    "context nonce allocation exhausted".into(),
                ));
            }
            publish_reservation(&self.dir, &encode(&self.mac_key, end)).map_err(io_error)?;
            self.remaining = start..end;
        }
        Ok(self
            .remaining
            .next()
            .expect("reserve a nonempty nonce range"))
    }
}

fn publish_reservation(dir: &openat::Dir, bytes: &[u8; RECORD_LEN]) -> std::io::Result<()> {
    let temp = format!(".{MARK}.{}.tmp", super::paths::random_token_hex());
    let mut file = open_regular_at(
        dir,
        &temp,
        libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
        0o600,
    )?;
    file.write_all(bytes)?;
    #[cfg(test)]
    tests::check_fault(tests::Fault::BeforeFileSync)?;
    file.sync_all()?;
    #[cfg(test)]
    tests::check_fault(tests::Fault::AfterFileSync)?;
    dir.local_rename(&temp, MARK)?;
    #[cfg(test)]
    tests::check_fault(tests::Fault::AfterRename)?;
    dir.open_file(".")?.sync_all()?;
    #[cfg(test)]
    tests::check_fault(tests::Fault::AfterDirectorySync)?;
    Ok(())
}

#[cfg(test)]
mod tests;
