//! Immutable encrypted rows and copy-on-write radix pages. The session transaction
//! authenticates the root. Unpublished objects have no path from a committed root.
use super::*;
use payload_crypto::{PayloadKey, PayloadWriter, NONCE_LEN, TAG_LEN};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

const PURPOSE: &[u8] = b"llxprt journal object v1";
const PAGE: usize = 16 * 1024;
const FANOUT: usize = 16;
const ROWS: usize = 24;
/// Encoded values up to this size live in their leaf instead of a separate object.
const INLINE: usize = 4096;
// A leaf splits when it exceeds ROWS rows or PAGE bytes, so one row must always fit:
// a 129-byte JSON key and a slot whose inline JSON string escaping at most doubles.
const _: () = assert!(11 + 3 + 129 + 13 + 2 * INLINE <= PAGE);
pub(super) type Id = [u8; 32];

/// A committed radix root, the only index form a commit can serialize and authenticate.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Index(Option<Id>);

/// A transaction's index: the committed root plus the rows put since. It has no
/// serialized form; [`Draft::flush`] is the only way back to an [`Index`].
#[derive(Debug, Default)]
pub(super) struct Draft {
    base: Index,
    pending: BTreeMap<Id, Slot>,
}

/// Reads rows from a committed index or from a draft, which sees its own puts.
pub(super) trait Lookup {
    fn get<T: DeserializeOwned>(
        &self,
        dir: &openat::Dir,
        key: impl Serialize,
    ) -> Result<Option<T>, StoreError>;
}

#[derive(Debug, Serialize, Deserialize)]
enum Slot {
    Object(Id),
    Inline(String),
}

#[derive(Serialize, Deserialize)]
enum Page {
    Leaf(Vec<(Id, Slot)>),
    Node(Box<[Option<Id>; FANOUT]>),
}

/// Encodes exactly as `Page::Leaf` without taking the rows.
#[derive(Serialize)]
enum LeafRef<'a> {
    Leaf(&'a [(Id, Slot)]),
}

pub(super) fn corrupt() -> StoreError {
    StoreError::Corrupt("journal object is missing or invalid".into())
}

pub(super) fn encode(value: &impl Serialize) -> Result<Vec<u8>, StoreError> {
    serde_json::to_vec(value).map_err(|_| corrupt())
}

pub(super) fn authenticate(
    dir: &openat::Dir,
    domain: &[u8],
    value: &impl Serialize,
) -> Result<Id, StoreError> {
    let root = nonce_reservation::existing_root(dir)?;
    let mut mac = keyed_digest::Hmac::new(&keyed_digest::derive_key(&root, domain));
    serde_json::to_writer(&mut mac, value).map_err(|_| corrupt())?;
    Ok(mac.finalize())
}

pub(super) fn name(id: &Id) -> String {
    use std::fmt::Write;
    let mut name = String::with_capacity(67);
    for b in id {
        write!(name, "{b:02x}").expect("format object id");
    }
    name
}

pub(super) fn seal(
    dir: &openat::Dir,
    value: &impl Serialize,
    cap: usize,
) -> Result<Id, StoreError> {
    seal_bytes(dir, &encode(value)?, cap)
}

pub(super) fn seal_bytes(dir: &openat::Dir, value: &[u8], cap: usize) -> Result<Id, StoreError> {
    if value.len() > cap {
        return Err(StoreError::Invalid(
            "journal payload exceeds byte limit".into(),
        ));
    }
    let mut bytes = Vec::with_capacity(NONCE_LEN + value.len() + TAG_LEN);
    bytes.resize(NONCE_LEN, 0);
    bytes.extend_from_slice(value);
    let (header, body) = bytes.split_at_mut(NONCE_LEN);
    let tag = PayloadWriter::open(dir, PURPOSE)?.seal(header, body)?;
    bytes.extend_from_slice(&tag);
    let id = Sha256::digest(&bytes).into();
    let objects = dir.sub_dir("journal-pages").map_err(|_| corrupt())?;
    snapshot::write_object(&objects, &name(&id), &bytes)?;
    Ok(id)
}

pub(super) fn open<T: DeserializeOwned>(
    dir: &openat::Dir,
    id: &Id,
    cap: usize,
) -> Result<T, StoreError> {
    serde_json::from_slice(&open_bytes(dir, id, cap)?).map_err(|_| corrupt())
}

pub(super) fn open_bytes(dir: &openat::Dir, id: &Id, cap: usize) -> Result<Vec<u8>, StoreError> {
    let objects = dir.sub_dir("journal-pages").map_err(|_| corrupt())?;
    let file = snapshot::recovery::inspect_file(&objects, &name(id))?.ok_or_else(corrupt)?;
    let len = file
        .metadata()
        .map_err(|_| StoreError::Io("stat journal object".into()))?
        .len();
    if !(NONCE_LEN as u64 + TAG_LEN as u64..=(cap + NONCE_LEN + TAG_LEN) as u64).contains(&len) {
        return Err(corrupt());
    }
    let mut bytes = Vec::with_capacity(len as usize);
    file.take(len + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| StoreError::Io("read journal object".into()))?;
    crate::telemetry::store_io::artifact("journal-object", bytes.len(), false);
    if bytes.len() as u64 != len || Sha256::digest(&bytes)[..] != id[..] {
        return Err(corrupt());
    }
    let (header, body) = bytes.split_at_mut(NONCE_LEN);
    PayloadKey::open_existing(dir, PURPOSE)?.open(header, body)?;
    bytes.truncate(bytes.len() - TAG_LEN);
    bytes.drain(..NONCE_LEN);
    Ok(bytes)
}

fn slot(key: &Id, depth: usize) -> Result<usize, StoreError> {
    let b = key.get(depth / 2).ok_or_else(corrupt)?;
    Ok(usize::from(if depth.is_multiple_of(2) {
        b >> 4
    } else {
        b & 15
    }))
}

fn digest(key: impl Serialize) -> Result<Id, StoreError> {
    Ok(Sha256::digest(encode(&key)?).into())
}

impl Slot {
    /// Small values stay inline. A larger value is sealed now so a transaction holds
    /// only its id; the object is unreachable until a flushed root names it.
    fn new(dir: &openat::Dir, value: &impl Serialize) -> Result<Self, StoreError> {
        let bytes = encode(value)?;
        if bytes.len() > INLINE {
            return Ok(Self::Object(seal_bytes(dir, &bytes, MAX_SESSION_BYTES)?));
        }
        Ok(Self::Inline(
            String::from_utf8(bytes).expect("serde_json writes UTF-8"),
        ))
    }

    fn value<T: DeserializeOwned>(&self, dir: &openat::Dir) -> Result<T, StoreError> {
        match self {
            Self::Object(id) => open(dir, id, MAX_SESSION_BYTES),
            Self::Inline(json) if json.len() <= INLINE => {
                serde_json::from_str(json).map_err(|_| corrupt())
            }
            Self::Inline(_) => Err(corrupt()),
        }
    }
}

impl Index {
    pub(super) fn draft(self) -> Draft {
        Draft {
            base: self,
            pending: BTreeMap::new(),
        }
    }
}

impl Lookup for Index {
    fn get<T: DeserializeOwned>(
        &self,
        dir: &openat::Dir,
        key: impl Serialize,
    ) -> Result<Option<T>, StoreError> {
        let key = digest(key)?;
        let mut page = self.0;
        let mut depth = 0;
        while let Some(id) = page {
            match open(dir, &id, PAGE)? {
                Page::Leaf(rows) => {
                    return rows
                        .iter()
                        .find(|row| row.0 == key)
                        .map(|row| row.1.value(dir))
                        .transpose()
                }
                Page::Node(children) => page = children[slot(&key, depth)?],
            }
            depth += 1;
        }
        Ok(None)
    }
}

impl Lookup for Draft {
    fn get<T: DeserializeOwned>(
        &self,
        dir: &openat::Dir,
        key: impl Serialize,
    ) -> Result<Option<T>, StoreError> {
        let id = digest(&key)?;
        match self.pending.get(&id) {
            Some(slot) => slot.value(dir).map(Some),
            None => self.base.get(dir, key),
        }
    }
}

impl Draft {
    pub(super) fn put(
        &mut self,
        dir: &openat::Dir,
        key: impl Serialize,
        value: &impl Serialize,
    ) -> Result<(), StoreError> {
        let slot = Slot::new(dir, value)?;
        self.pending.insert(digest(key)?, slot);
        Ok(())
    }

    /// Writes each page on the paths to this transaction's rows once, so a commit
    /// publishes one copy of each changed page instead of one per put.
    pub(super) fn flush(self, dir: &openat::Dir) -> Result<Index, StoreError> {
        if self.pending.is_empty() {
            return Ok(self.base);
        }
        let rows = self.pending.into_iter().collect();
        Ok(Index(Some(update(dir, self.base.0, rows, 0)?)))
    }
}

/// Applies rows sorted by key to the subtree at `id`.
fn update(
    dir: &openat::Dir,
    id: Option<Id>,
    rows: Vec<(Id, Slot)>,
    depth: usize,
) -> Result<Id, StoreError> {
    let page = match id {
        Some(id) => open(dir, &id, PAGE)?,
        None => Page::Leaf(Vec::new()),
    };
    match page {
        Page::Node(mut children) => {
            for (i, group) in groups(rows, depth)?.into_iter().enumerate() {
                if !group.is_empty() {
                    children[i] = Some(update(dir, children[i], group, depth + 1)?);
                }
            }
            seal(dir, &Page::Node(children), PAGE)
        }
        Page::Leaf(mut old) => {
            old.retain(|r| rows.binary_search_by(|row| row.0.cmp(&r.0)).is_err());
            old.extend(rows);
            split(dir, old, depth)
        }
    }
}

fn groups(rows: Vec<(Id, Slot)>, depth: usize) -> Result<[Vec<(Id, Slot)>; FANOUT], StoreError> {
    let mut groups: [Vec<_>; FANOUT] = Default::default();
    for row in rows {
        groups[slot(&row.0, depth)?].push(row);
    }
    Ok(groups)
}

fn split(dir: &openat::Dir, rows: Vec<(Id, Slot)>, depth: usize) -> Result<Id, StoreError> {
    if rows.len() <= ROWS {
        let leaf = encode(&LeafRef::Leaf(&rows))?;
        if leaf.len() <= PAGE {
            return seal_bytes(dir, &leaf, PAGE);
        }
    }
    let mut children: Box<[Option<Id>; FANOUT]> = Box::default();
    for (i, group) in groups(rows, depth)?.into_iter().enumerate() {
        if !group.is_empty() {
            children[i] = Some(split(dir, group, depth + 1)?);
        }
    }
    seal(dir, &Page::Node(children), PAGE)
}

#[cfg(test)]
mod tests;
