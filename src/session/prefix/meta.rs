//! `request-prefixes.json`: packs, the branch dictionary and one head per saved branch,
//! and the keyed proof that binds it and the index to a context generation.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use super::frame::Digest;
use crate::session::keyed_digest::{constant_time_eq, Hmac};
use crate::session::StoreError;

pub(super) const META_FILE_MAX: usize = 1 << 20;
pub(crate) const META_FILE: &str = "request-prefixes.json";
pub(crate) const INDEX_FILE: &str = "request-prefix-index.bin";

pub(super) fn pack_name(number: u32) -> String {
    format!("prefix-data-{number}.bin")
}

pub(super) fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(out, "{byte:02x}").expect("writing to a string cannot fail");
    }
    out
}

pub(super) fn unhex<const N: usize>(text: &str) -> Option<[u8; N]> {
    if text.len() != N * 2 || !text.is_ascii() {
        return None;
    }
    let mut out = [0; N];
    for (at, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[at * 2..at * 2 + 2], 16).ok()?;
    }
    Some(out)
}

/// The exact stored head of one branch's prefix: its epoch, how many records it holds,
/// the length of their JSON array encoding and the digest of the last record.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Head {
    pub epoch: u64,
    pub records: u64,
    pub array_len: u64,
    pub tail: String,
    /// The parent branch and record count this branch inherited and has not replaced by a
    /// checkpoint.
    pub base: Option<(String, u64)>,
}

impl Head {
    pub(crate) fn tail_digest(&self) -> Result<Digest, StoreError> {
        unhex(&self.tail)
            .ok_or_else(|| StoreError::Corrupt("request prefix head tail is invalid".into()))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PackMeta {
    pub number: u32,
    pub len: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct BranchEntry {
    pub handle: String,
    pub id: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Meta {
    pub next_pack: u32,
    pub packs: Vec<PackMeta>,
    pub branches: Vec<BranchEntry>,
    pub heads: BTreeMap<String, Head>,
}

impl Meta {
    pub(super) fn encode(&self) -> Result<Vec<u8>, StoreError> {
        serde_json::to_vec(self)
            .map_err(|error| StoreError::Invalid(format!("encode request prefixes: {error}")))
    }
}

/// Length and SHA-256 of one stored artifact.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Artifact {
    pub len: u64,
    pub sha256: Digest,
}

impl Artifact {
    pub(super) fn of(bytes: &[u8]) -> Self {
        Self {
            len: bytes.len() as u64,
            sha256: Sha256::digest(bytes).into(),
        }
    }
}

/// The context manifest's keyed commitment to both prefix artifacts for one generation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PrefixProof {
    meta: Artifact,
    index: Artifact,
    mac: Digest,
}

fn mac(
    key: &[u8; 32],
    session: &str,
    generation: u64,
    meta: &Artifact,
    index: &Artifact,
) -> Digest {
    let mut hmac = Hmac::new(key);
    hmac.update(&crate::session::STORE_VERSION.to_le_bytes());
    hmac.update(&(session.len() as u32).to_le_bytes());
    hmac.update(session.as_bytes());
    hmac.update(&generation.to_le_bytes());
    for artifact in [meta, index] {
        hmac.update(&artifact.len.to_le_bytes());
        hmac.update(&artifact.sha256);
    }
    hmac.finalize()
}

impl PrefixProof {
    pub(super) fn sign(
        key: &[u8; 32],
        session: &str,
        generation: u64,
        meta: Artifact,
        index: Artifact,
    ) -> Self {
        Self {
            meta,
            index,
            mac: mac(key, session, generation, &meta, &index),
        }
    }

    pub(super) fn verify(
        &self,
        key: &[u8; 32],
        session: &str,
        generation: u64,
    ) -> Result<(Artifact, Artifact), StoreError> {
        let expected = mac(key, session, generation, &self.meta, &self.index);
        if !constant_time_eq(&expected, &self.mac) {
            return Err(StoreError::Corrupt(
                "request prefix proof authentication failed".into(),
            ));
        }
        Ok((self.meta, self.index))
    }
}
