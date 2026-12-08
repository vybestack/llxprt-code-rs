//! Encrypted vault port for quarantined plaintext (issue #39).
//!
//! AES-256-GCM with a caller-supplied key: the runtime derives key material from the
//! platform keychain in a later phase, and tests pass a fixed key. Erasure replaces the
//! ciphertext with a tombstone, after which the plaintext is unreachable through the port.

use aes_gcm::aead::{AeadInPlace, KeyInit};
use aes_gcm::{Aes256Gcm, Key, Nonce};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Vault key material (32 bytes for AES-256-GCM).
pub type VaultKey = Key<Aes256Gcm>;

pub(crate) struct PayloadCipher(Aes256Gcm);

impl PayloadCipher {
    pub(crate) fn new(key: &[u8; 32]) -> Self {
        Self(Aes256Gcm::new(key.into()))
    }

    pub(crate) fn seal(&self, nonce: &[u8; 12], aad: &[u8], bytes: &mut [u8]) -> [u8; 16] {
        self.0
            .encrypt_in_place_detached(Nonce::from_slice(nonce), aad, bytes)
            .expect("bounded AES-GCM payload")
            .into()
    }

    pub(crate) fn open(
        &self,
        nonce: &[u8; 12],
        aad: &[u8],
        bytes: &mut [u8],
        tag: &[u8; 16],
    ) -> Result<(), VaultError> {
        self.0
            .decrypt_in_place_detached(Nonce::from_slice(nonce), aad, bytes, tag.into())
            .map_err(|_| VaultError::OpenFailure)
    }
}

/// Errors raised by the vault.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VaultError {
    Unavailable,
    UnknownHandle,
    Erased,
    OpenFailure,
    /// The restored nonce bytes are not the length the AEAD in use requires,
    /// so the snapshot cannot be accepted: accepting it would leave a slot
    /// whose first read panics inside `Nonce::from_slice`.
    NonceLength,
    InvalidHandle,
    CorruptSlot,
    NonceReservation(String),
}

/// One vault slot: ciphertext plus its nonce, or a tombstone.
enum Slot {
    Live { nonce: Vec<u8>, ciphertext: Vec<u8> },
    Tombstone,
}

/// Draws one 64-bit word of OS entropy: a single bounded read from
/// `/dev/urandom`, with no fallback of any kind.
///
/// The read is exactly 8 bytes, and any failure - a missing device, a short
/// read, an I/O error - is a hard failure (a panic, matching the fail-fast
/// style of this plane) rather than a degraded source such as a hashed counter
/// or a per-thread `RandomState` seed. The nonce prefix and the session's
/// vault key are derived from this, so the entropy behind a 256-bit AES key
/// must be the OS's own and not one 128-bit seed stretched by a hasher that
/// carries no CSPRNG contract (issue 120).
pub(crate) fn os_entropy_u64() -> u64 {
    use std::io::Read as _;

    const WORD: usize = 8;
    let mut bytes = [0u8; WORD];
    let mut file = std::fs::File::open("/dev/urandom")
        .unwrap_or_else(|error| panic!("open /dev/urandom failed: {error}"));
    file.read_exact(&mut bytes)
        .unwrap_or_else(|error| panic!("read 8 bytes of OS entropy failed: {error}"));
    u64::from_le_bytes(bytes)
}

pub(crate) type ReserveNonce = Box<dyn FnMut() -> Result<[u8; 12], VaultError> + Send>;

enum NonceSource {
    Memory(u32),
    Reserved(ReserveNonce),
}

impl NonceSource {
    fn prefix(&self) -> u32 {
        match self {
            Self::Memory(prefix) => *prefix,
            Self::Reserved(_) => 0,
        }
    }

    fn refresh_memory_prefix(&mut self) {
        if let Self::Memory(prefix) = self {
            *prefix = os_entropy_u64() as u32;
        }
    }

    fn next(&mut self, slot: u64) -> Result<[u8; 12], VaultError> {
        match self {
            Self::Reserved(next) => next(),
            Self::Memory(prefix) => {
                let mut nonce = [0; 12];
                nonce[..4].copy_from_slice(&prefix.to_le_bytes());
                nonce[4..].copy_from_slice(&slot.to_le_bytes());
                Ok(nonce)
            }
        }
    }
}

/// Encrypted vault holding quarantined plaintext outside the sanitized spine.
pub struct Vault {
    cipher: PayloadCipher,
    slots: HashMap<String, Slot>,
    next: u64,
    nonces: NonceSource,
    /// In-memory change counter, never persisted: bumped by every mutation so a
    /// publisher can tell that the vault matches the snapshot it last wrote.
    revision: u64,
}

impl Vault {
    /// Opens a standalone in-memory vault. Session-backed vaults use reserved nonces.
    pub fn open(key: &VaultKey) -> Self {
        Self::open_with_prefix(key, os_entropy_u64() as u32)
    }

    /// Opens a standalone vault with an explicit nonce prefix.
    pub fn open_with_prefix(key: &VaultKey, nonce_prefix: u32) -> Self {
        Self::with_source(key, NonceSource::Memory(nonce_prefix))
    }

    pub(crate) fn with_reservation(key: &VaultKey, nonce: ReserveNonce) -> Self {
        Self::with_source(key, NonceSource::Reserved(nonce))
    }

    fn with_source(key: &VaultKey, nonces: NonceSource) -> Self {
        Self {
            cipher: PayloadCipher(Aes256Gcm::new(key)),
            slots: HashMap::new(),
            next: 0,
            nonces,
            revision: 0,
        }
    }

    /// Seals `raw` and returns its handle.
    pub fn put(&mut self, raw: &[u8], reason: &str) -> Result<String, VaultError> {
        let slot = self.next;
        let handle = format!("vault-{reason}-{slot}");
        if valid_handle_slot(&handle).is_none() {
            return Err(VaultError::InvalidHandle);
        }
        let next = slot.checked_add(1).ok_or(VaultError::CorruptSlot)?;
        let nonce_bytes = self.nonces.next(slot)?;
        self.next = next;
        let mut ciphertext = Vec::with_capacity(raw.len() + 16);
        ciphertext.extend_from_slice(raw);
        let tag = self
            .cipher
            .seal(&nonce_bytes, handle.as_bytes(), &mut ciphertext);
        ciphertext.extend_from_slice(&tag);
        self.slots.insert(
            handle.clone(),
            Slot::Live {
                nonce: nonce_bytes.to_vec(),
                ciphertext,
            },
        );
        self.revision += 1;
        Ok(handle)
    }

    /// Opens a handle back into plaintext.
    pub fn get(&self, handle: &str) -> Result<Vec<u8>, VaultError> {
        match self.slots.get(handle) {
            None | Some(Slot::Tombstone) => Err(VaultError::UnknownHandle),
            Some(Slot::Live { nonce, ciphertext }) => {
                let tag_at = ciphertext
                    .len()
                    .checked_sub(16)
                    .ok_or(VaultError::OpenFailure)?;
                let (body, tag) = ciphertext.split_at(tag_at);
                let mut plaintext = body.to_vec();
                self.cipher.open(
                    nonce.as_slice().try_into().unwrap(),
                    handle.as_bytes(),
                    &mut plaintext,
                    tag.try_into().unwrap(),
                )?;
                Ok(plaintext)
            }
        }
    }

    /// Erases a handle: the ciphertext is dropped and a tombstone remains.
    pub fn erase(&mut self, handle: &str) -> Result<(), VaultError> {
        match self.slots.get_mut(handle) {
            None => Err(VaultError::UnknownHandle),
            Some(slot) => {
                *slot = Slot::Tombstone;
                self.revision += 1;
                Ok(())
            }
        }
    }

    /// Whether a handle is a tombstone.
    pub fn is_erased(&self, handle: &str) -> bool {
        matches!(self.slots.get(handle), Some(Slot::Tombstone))
    }

    /// Number of live (non-erased) slots.
    pub fn live_slots(&self) -> usize {
        self.slots
            .values()
            .filter(|slot| matches!(slot, Slot::Live { .. }))
            .count()
    }

    /// Deterministic, serde-ready snapshot of the vault state for durable artifacts.
    ///
    /// Slots are sorted by handle (hash-map iteration order is random) and byte fields
    /// are hex-encoded, so the same vault state always serializes to the same bytes.
    pub fn snapshot(&self) -> VaultSnapshot {
        let mut slots = Vec::with_capacity(self.slots.len());
        for (handle, slot) in &self.slots {
            let snapshot = match slot {
                Slot::Live { nonce, ciphertext } => VaultSlotSnapshot {
                    handle: handle.clone(),
                    nonce: hex(nonce),
                    ciphertext: hex(ciphertext),
                    erased: false,
                },
                Slot::Tombstone => VaultSlotSnapshot {
                    handle: handle.clone(),
                    nonce: String::new(),
                    ciphertext: String::new(),
                    erased: true,
                },
            };
            slots.push(snapshot);
        }
        slots.sort_by(|left, right| left.handle.cmp(&right.handle));
        VaultSnapshot {
            nonce_prefix: self.nonces.prefix(),
            next: self.next,
            slots,
        }
    }

    /// Small metadata projection used by the generation manifest.
    pub fn manifest(&self) -> VaultManifest {
        let mut slots: Vec<_> = self
            .slots
            .iter()
            .map(|(handle, slot)| VaultManifestSlot {
                handle: handle.clone(),
                erased: matches!(slot, Slot::Tombstone),
            })
            .collect();
        slots.sort_by(|left, right| left.handle.cmp(&right.handle));
        VaultManifest {
            nonce_prefix: self.nonces.prefix(),
            next: self.next,
            slots,
        }
    }

    /// Raw nonce and ciphertext for one live slot, without a hex or JSON copy.
    pub fn slot_file(&self, handle: &str) -> Option<Vec<u8>> {
        match self.slots.get(handle)? {
            Slot::Live { nonce, ciphertext } => {
                let mut bytes = Vec::with_capacity(nonce.len() + ciphertext.len());
                bytes.extend_from_slice(nonce);
                bytes.extend_from_slice(ciphertext);
                Some(bytes)
            }
            Slot::Tombstone => None,
        }
    }

    /// Restores a manifest and its individually bounded live-slot payloads.
    pub fn restore_files(
        &mut self,
        manifest: VaultManifest,
        files: HashMap<String, Vec<u8>>,
    ) -> Result<(), VaultError> {
        let mut slots = HashMap::new();
        let mut floor = 0u64;
        for item in &manifest.slots {
            let number = valid_handle_slot(&item.handle).ok_or(VaultError::InvalidHandle)?;
            if slots.contains_key(&item.handle) || number >= manifest.next {
                return Err(VaultError::Unavailable);
            }
            floor = floor.max(number.saturating_add(1));
            let restored = if item.erased {
                Slot::Tombstone
            } else {
                let bytes = files.get(&item.handle).ok_or(VaultError::CorruptSlot)?;
                if bytes.len() < NONCE_LEN + 16 {
                    return Err(VaultError::CorruptSlot);
                }
                Slot::Live {
                    nonce: bytes[..NONCE_LEN].to_vec(),
                    ciphertext: bytes[NONCE_LEN..].to_vec(),
                }
            };
            slots.insert(item.handle.clone(), restored);
        }
        if files.len() != manifest.slots.iter().filter(|slot| !slot.erased).count() {
            return Err(VaultError::Unavailable);
        }
        self.slots = slots;
        self.next = manifest.next.max(floor);
        self.nonces.refresh_memory_prefix();
        self.revision = 0;
        Ok(())
    }

    /// Restores a vault from its durable snapshot: live slots re-open under
    /// their recorded ciphertext and nonces (refused unless every nonce has
    /// the length the AEAD in use requires), the slot counter advances past
    /// every recorded handle. Standalone vaults refresh their in-memory prefix;
    /// session vaults retain their independent reservation source.
    pub fn restore(&mut self, snapshot: VaultSnapshot) -> Result<(), VaultError> {
        let mut slots = HashMap::new();
        // Floor the slot counter at one past the highest embedded slot
        // number: every live and erased handle carries `vault-<reason>-<slot>`,
        // so a snapshot whose recorded `next` is smaller than its own slots
        // would otherwise mint a reused `vault-<reason>-<slot>` handle (and
        // therefore a reused nonce) on the first seal after the restart.
        let mut floor = 0u64;
        for slot in &snapshot.slots {
            if slots.contains_key(&slot.handle) {
                return Err(VaultError::Unavailable);
            }
            let restored = if slot.erased {
                Slot::Tombstone
            } else {
                let nonce = unhex(&slot.nonce).ok_or(VaultError::Unavailable)?;
                // The AEAD in use is AES-256-GCM, whose nonce is exactly 12
                // bytes. Validate the restored length here, at restore time,
                // instead of panicking in `get` when `Nonce::from_slice`
                // slices a snapshot of the wrong length.
                if nonce.len() != NONCE_LEN {
                    return Err(VaultError::NonceLength);
                }
                Slot::Live {
                    nonce,
                    ciphertext: unhex(&slot.ciphertext).ok_or(VaultError::Unavailable)?,
                }
            };
            // Refuse a snapshot inconsistent with its own slots rather than
            // silently widening the counter floor past the recorded `next`.
            if let Some(slot_number) = embedded_slot_number(&slot.handle) {
                if slot_number >= snapshot.next {
                    return Err(VaultError::Unavailable);
                }
                floor = floor.max(slot_number.saturating_add(1));
            } else if !slot.erased {
                // A live handle the vault itself never minted cannot be
                // decrypted through this port, so refuse it up front.
                return Err(VaultError::Unavailable);
            }
            slots.insert(slot.handle.clone(), restored);
        }
        self.slots = slots;
        self.next = snapshot.next.max(floor);
        // Fresh per-process prefix: the recorded prefix described the previous
        // process, and resuming it under the same key would reuse a nonce.
        // Drawn from the OS entropy pool, never from a hashed counter seed.
        self.nonces.refresh_memory_prefix();
        self.revision += 1;
        Ok(())
    }

    /// In-memory change counter; equal values mean an identical snapshot.
    pub fn revision(&self) -> u64 {
        self.revision
    }
}

/// Nonce length the AEAD in use requires (AES-256-GCM: 12 bytes).
const NONCE_LEN: usize = 12;

/// The slot number embedded in a handle the vault itself minted
/// (`vault-<reason>-<slot>`), or `None` for any other handle shape.
fn embedded_slot_number(handle: &str) -> Option<u64> {
    let rest = handle.strip_prefix("vault-")?;
    let slot = rest.rsplit_once('-')?.1;
    slot.parse().ok()
}

pub fn validate_handle(handle: &str) -> bool {
    valid_handle_slot(handle).is_some()
}

pub fn slot_file_name(handle: &str) -> String {
    let mut name = String::with_capacity(handle.len() * 2);
    for byte in handle.bytes() {
        use std::fmt::Write as _;
        write!(&mut name, "{byte:02x}").expect("writing to a string cannot fail");
    }
    name
}

fn valid_handle_slot(handle: &str) -> Option<u64> {
    let rest = handle.strip_prefix("vault-")?;
    let (reason, slot) = rest.rsplit_once('-')?;
    if reason.is_empty()
        || !reason
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
        || slot.is_empty()
        || !slot.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    slot.parse().ok()
}

/// Decodes lowercase hex without an external codec dependency.
fn unhex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(text.len() / 2);
    for pair in bytes.chunks(2) {
        let high = (pair[0] as char).to_digit(16)?;
        let low = (pair[1] as char).to_digit(16)?;
        out.push(((high << 4) | low) as u8);
    }
    Some(out)
}

/// One serialized vault slot: ciphertext plus nonce, or a tombstone.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VaultSlotSnapshot {
    pub handle: String,
    pub nonce: String,
    pub ciphertext: String,
    pub erased: bool,
}

/// Deterministic serialized vault state, including the slot counter.
///
/// `nonce_prefix` is the per-process random prefix mixed into every nonce, so
/// snapshots expose the prefix chosen by each open or restore. Independent
/// 32-bit draws can collide; cross-process nonce uniqueness is not guaranteed.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VaultSnapshot {
    pub nonce_prefix: u32,
    pub next: u64,
    pub slots: Vec<VaultSlotSnapshot>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VaultManifest {
    pub nonce_prefix: u32,
    pub next: u64,
    pub slots: Vec<VaultManifestSlot>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VaultManifestSlot {
    pub handle: String,
    pub erased: bool,
}

/// Lowercase hex encoding without an external codec dependency.
fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len().saturating_mul(2));
    for byte in bytes {
        out.push(DIGITS[usize::from(byte >> 4)] as char);
        out.push(DIGITS[usize::from(byte & 0x0f)] as char);
    }
    out
}

#[cfg(test)]
mod hex_tests {
    #[test]
    fn hex_matches_two_digit_lowercase_formatting_and_round_trips() {
        let bytes: Vec<u8> = (0..=255).collect();
        let expected: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
        assert_eq!(super::hex(&bytes), expected);
        assert_eq!(super::unhex(&expected), Some(bytes));
        assert_eq!(super::hex(&[]), "");
    }
}
