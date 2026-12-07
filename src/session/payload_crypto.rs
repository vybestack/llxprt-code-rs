use super::{keyed_digest::derive_key, nonce_reservation, StoreError};
use crate::context_store::vault::PayloadCipher;

pub(super) const NONCE_LEN: usize = 12;
pub(super) const TAG_LEN: usize = 16;

pub(super) struct PayloadKey(PayloadCipher);

impl PayloadKey {
    pub(super) fn new(root: &[u8; 32], purpose: &[u8]) -> Self {
        Self(PayloadCipher::new(&derive_key(root, purpose)))
    }

    pub(super) fn open_existing(dir: &openat::Dir, purpose: &[u8]) -> Result<Self, StoreError> {
        Ok(Self::new(&nonce_reservation::existing_root(dir)?, purpose))
    }

    pub(super) fn open(&self, header: &[u8], sealed: &mut [u8]) -> Result<(), StoreError> {
        let nonce = header[header.len() - NONCE_LEN..].try_into().unwrap();
        let (body, tag) = sealed.split_at_mut(sealed.len() - TAG_LEN);
        self.0
            .open(nonce, header, body, (&*tag).try_into().unwrap())
            .map_err(|_| StoreError::Corrupt("session payload authentication failed".into()))
    }
}

pub(super) struct PayloadWriter {
    key: PayloadKey,
    nonces: nonce_reservation::NonceReservation,
}

impl PayloadWriter {
    pub(super) fn open(dir: &openat::Dir, purpose: &[u8]) -> Result<Self, StoreError> {
        let root = nonce_reservation::existing_root(dir)?;
        Ok(Self {
            key: PayloadKey::new(&root, purpose),
            nonces: nonce_reservation::NonceReservation::open(dir, root)?,
        })
    }

    pub(super) fn seal(
        &mut self,
        header: &mut [u8],
        body: &mut [u8],
    ) -> Result<[u8; TAG_LEN], StoreError> {
        let nonce = self.nonces.next_nonce()?;
        let nonce_start = header.len() - NONCE_LEN;
        header[nonce_start..].copy_from_slice(&nonce);
        Ok(self.key.0.seal(&nonce, header, body))
    }
}
