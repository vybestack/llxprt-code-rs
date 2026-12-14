//! The in-memory view of a generation's request prefixes: verified metadata, the record
//! index and open pack handles. Payload bytes are never retained here.

use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::sync::Arc;

use super::cursor::{PinnedPrefix, PrefixTail};
use super::frame::{
    read_record, stored_len, Digest, Scratch, FRAMES_PURPOSE, MANIFEST_PURPOSE, ZERO,
};
use super::index::{decode_index, Row, DISTINCT_RECORDS_MAX, INDEX_FILE_MAX};
use super::meta::{
    pack_name, unhex, Artifact, Head, Meta, PrefixProof, INDEX_FILE, META_FILE, META_FILE_MAX,
};
use crate::session::context_persist::ArtifactIdentity;
use crate::session::keyed_digest::derive_key;
use crate::session::log::round_archive::branch_handle;
use crate::session::payload_crypto::PayloadKey;
use crate::session::{open_regular_at, StoreError};

/// Records one branch and epoch can hold.
pub(crate) const PREFIX_RECORDS_MAX: u64 = 16_384;
/// JSON array bytes one branch and epoch can hold.
pub(crate) const PREFIX_ARRAY_BYTES_MAX: u64 = 512 << 20;
pub(super) const PACKS_MAX: usize = 64;
pub(super) const PACK_BYTES_MAX: u64 = 2 << 30;

fn corrupt(message: &str) -> StoreError {
    StoreError::Corrupt(format!("request prefix {message}"))
}

/// One immutable pack file, open for positional reads.
pub(crate) struct PackFile {
    pub(super) len: u64,
    pub(super) file: File,
    pub(super) identity: ArtifactIdentity,
}

impl PackFile {
    pub(super) fn open(dir: &openat::Dir, number: u32, len: u64) -> Result<Self, StoreError> {
        let name = pack_name(number);
        let file = open_regular_at(dir, &name, libc::O_RDONLY, 0)
            .map_err(|error| corrupt(&format!("pack {name} cannot be opened: {error}")))?;
        let actual = file
            .metadata()
            .map_err(|error| corrupt(&format!("pack {name} cannot be inspected: {error}")))?
            .len();
        if actual != len {
            return Err(corrupt(&format!(
                "pack {name} is {actual} bytes, its manifest says {len}"
            )));
        }
        let identity = ArtifactIdentity::of(&file)
            .map_err(|error| corrupt(&format!("pack {name} identity: {error}")))?;
        Ok(Self {
            len,
            file,
            identity,
        })
    }
}

pub(crate) struct PrefixStore {
    pub(super) session: String,
    pub(super) key: Arc<PayloadKey>,
    pub(super) manifest_key: [u8; 32],
    pub(super) meta: Meta,
    pub(super) rows: HashMap<Digest, Row>,
    pub(super) packs: BTreeMap<u32, Arc<PackFile>>,
    pub(super) dictionary: HashMap<[u8; 16], String>,
}

impl PrefixStore {
    pub(crate) fn new(session: &str, root: &[u8; 32]) -> Self {
        Self {
            session: session.to_string(),
            key: Arc::new(PayloadKey::new(root, FRAMES_PURPOSE)),
            manifest_key: derive_key(root, MANIFEST_PURPOSE),
            meta: Meta::default(),
            rows: HashMap::new(),
            packs: BTreeMap::new(),
            dictionary: HashMap::new(),
        }
    }

    pub(crate) fn head(&self, branch: &str) -> Option<&Head> {
        self.meta.heads.get(branch)
    }

    /// Records the exact head of `parent` as `branch`'s starting prefix.
    pub(crate) fn inherit(&mut self, branch: &str, head: Head) {
        self.meta.heads.insert(branch.to_string(), head);
    }

    /// Selects the exact current head of `branch` and its ordered rows.
    ///
    /// The epoch and tail must be the saved head's own: an older tail of the same branch
    /// and epoch does not satisfy it.
    #[cfg_attr(not(test), allow(dead_code))] // read by the streaming send in the next change
    pub(crate) fn pin(
        &self,
        branch: &str,
        epoch: u64,
        tail: PrefixTail,
    ) -> Result<PinnedPrefix, StoreError> {
        let head = self
            .head(branch)
            .ok_or_else(|| corrupt("branch has no saved prefix"))?;
        if head.epoch != epoch || head.records != tail.count || head.tail_digest()? != tail.digest {
            return Err(StoreError::Invalid(
                "request prefix head is not the requested epoch and tail".into(),
            ));
        }
        self.pin_head(head)
    }

    /// Pins whatever the branch's saved head is now.
    pub(crate) fn pin_current(&self, branch: &str) -> Result<Option<PinnedPrefix>, StoreError> {
        self.head(branch)
            .map(|head| self.pin_head(head))
            .transpose()
    }

    fn pin_head(&self, head: &Head) -> Result<PinnedPrefix, StoreError> {
        let rows = self.chain(head)?;
        let mut packs = HashMap::new();
        let mut dictionary = HashMap::new();
        for row in &rows {
            let pack = self
                .packs
                .get(&row.pack)
                .ok_or_else(|| corrupt("record names a missing pack"))?;
            packs.insert(row.pack, Arc::clone(pack));
            let origin = self
                .dictionary
                .get(&row.branch)
                .ok_or_else(|| corrupt("record names an unknown branch"))?;
            dictionary.insert(row.branch, origin.clone());
        }
        Ok(PinnedPrefix::new(
            self.session.clone(),
            Arc::clone(&self.key),
            head.clone(),
            rows.into_iter().copied().collect(),
            packs,
            dictionary,
        ))
    }

    /// The ordered rows of `head`, found by following predecessors from its signed tail.
    fn chain(&self, head: &Head) -> Result<Vec<&Row>, StoreError> {
        let mut rows = Vec::with_capacity(head.records.min(PREFIX_RECORDS_MAX) as usize);
        let mut at = head.tail_digest()?;
        while at != ZERO {
            if rows.len() as u64 >= head.records {
                return Err(corrupt("chain is longer than its head"));
            }
            let row = self
                .rows
                .get(&at)
                .ok_or_else(|| corrupt("chain names a record that is not in the index"))?;
            rows.push(row);
            at = row.predecessor;
        }
        rows.reverse();
        let mut json = 0u64;
        for (index, row) in rows.iter().enumerate() {
            if row.index != index as u64 {
                return Err(corrupt("chain index does not match its position"));
            }
            json += u64::from(row.json_len);
        }
        let array = if rows.is_empty() {
            2
        } else {
            2 + json + rows.len() as u64 - 1
        };
        if rows.len() as u64 != head.records || array != head.array_len {
            return Err(corrupt("chain count or length does not match its head"));
        }
        Ok(rows)
    }

    /// Opens a committed generation's prefix artifacts, checks the proof, the index, the
    /// head chains and every pack, and authenticates each reachable record once.
    pub(crate) fn recover(
        session: &str,
        root: &[u8; 32],
        dir: &openat::Dir,
        generation: u64,
        proof: &PrefixProof,
        epoch_known: &dyn Fn(u64) -> bool,
    ) -> Result<Self, StoreError> {
        let mut store = Self::new(session, root);
        let (meta_artifact, index_artifact) =
            proof.verify(&store.manifest_key, session, generation)?;
        let read = |name: &str, cap: usize, artifact: &Artifact| {
            if artifact.len > cap as u64 {
                return Err(corrupt(&format!("{name} exceeds its read bound")));
            }
            let bytes = crate::safe_file::read_artifact(dir, name, cap)
                .map_err(|error| corrupt(&format!("{name} is unreadable: {error}")))?;
            if Artifact::of(&bytes) != *artifact {
                return Err(corrupt(&format!("{name} does not match its proof")));
            }
            Ok(bytes)
        };
        let meta_bytes = read(META_FILE, META_FILE_MAX, &meta_artifact)?;
        let index_bytes = read(INDEX_FILE, INDEX_FILE_MAX, &index_artifact)?;
        store.meta = serde_json::from_slice(&meta_bytes)
            .map_err(|error| corrupt(&format!("metadata is corrupt: {error}")))?;
        let rows = decode_index(&index_bytes)?;
        store.install_dictionary()?;
        store.install_rows(rows)?;
        store.open_packs(dir)?;
        store.validate_heads(epoch_known)?;
        store.scan()?;
        Ok(store)
    }

    fn install_dictionary(&mut self) -> Result<(), StoreError> {
        let mut dictionary = HashMap::new();
        for entry in &self.meta.branches {
            let handle: [u8; 16] = unhex(&entry.handle)
                .ok_or_else(|| corrupt("branch dictionary handle is invalid"))?;
            if branch_handle(&entry.id).0 != handle
                || dictionary.insert(handle, entry.id.clone()).is_some()
            {
                return Err(corrupt("branch dictionary conflicts with a branch handle"));
            }
        }
        self.dictionary = dictionary;
        Ok(())
    }

    fn install_rows(&mut self, rows: Vec<Row>) -> Result<(), StoreError> {
        if rows.len() > DISTINCT_RECORDS_MAX {
            return Err(corrupt(
                "index has more records than one generation may hold",
            ));
        }
        self.rows = rows.into_iter().map(|row| (row.digest, row)).collect();
        Ok(())
    }

    fn open_packs(&mut self, dir: &openat::Dir) -> Result<(), StoreError> {
        if self.meta.packs.len() > PACKS_MAX
            || self.meta.packs.iter().map(|pack| pack.len).sum::<u64>() > PACK_BYTES_MAX
        {
            return Err(corrupt("packs exceed the generation limits"));
        }
        let mut packs = BTreeMap::new();
        for pack in &self.meta.packs {
            if pack.number >= self.meta.next_pack {
                return Err(corrupt("pack number is not below the next pack number"));
            }
            let file = PackFile::open(dir, pack.number, pack.len)?;
            if packs.insert(pack.number, Arc::new(file)).is_some() {
                return Err(corrupt("pack is listed twice"));
            }
        }
        self.packs = packs;
        // Extents must stay inside their pack and never overlap.
        let mut order: Vec<&Row> = self.rows.values().collect();
        order.sort_by_key(|row| (row.pack, row.offset));
        let mut end = 0u64;
        let mut current = None;
        let mut used = std::collections::HashSet::new();
        for row in order {
            let pack = self
                .packs
                .get(&row.pack)
                .ok_or_else(|| corrupt("record names a missing pack"))?;
            used.insert(row.pack);
            if current != Some(row.pack) {
                current = Some(row.pack);
                end = 0;
            }
            let record_end = row
                .offset
                .checked_add(stored_len(row.json_len))
                .ok_or_else(|| corrupt("record extent overflows"))?;
            if row.offset < end || record_end > pack.len {
                return Err(corrupt("record extents overlap or leave their pack"));
            }
            end = record_end;
            if !self.dictionary.contains_key(&row.branch) {
                return Err(corrupt("record names an unknown branch"));
            }
        }
        if used.len() != self.packs.len() {
            return Err(corrupt("a pack holds no reachable record"));
        }
        Ok(())
    }

    fn validate_heads(&self, epoch_known: &dyn Fn(u64) -> bool) -> Result<(), StoreError> {
        let mut known: HashMap<Digest, (u64, u64)> = HashMap::with_capacity(self.rows.len());
        for head in self.meta.heads.values() {
            if !epoch_known(head.epoch) {
                return Err(corrupt("head names an unknown epoch"));
            }
            let (count, json) = self.resolve(head.tail_digest()?, &mut known)?;
            let array = if count == 0 { 2 } else { 2 + json + count - 1 };
            if head.records != count
                || head.array_len != array
                || count > PREFIX_RECORDS_MAX
                || array > PREFIX_ARRAY_BYTES_MAX
            {
                return Err(corrupt("head count or length does not match its chain"));
            }
        }
        if known.len() != self.rows.len() {
            return Err(corrupt("index holds a record no head reaches"));
        }
        for row in self.rows.values() {
            if !epoch_known(row.epoch) {
                return Err(corrupt("record names an unknown epoch"));
            }
        }
        Ok(())
    }

    /// Count and total JSON length of the chain ending at `tail`, memoized.
    fn resolve(
        &self,
        tail: Digest,
        known: &mut HashMap<Digest, (u64, u64)>,
    ) -> Result<(u64, u64), StoreError> {
        let mut pending = Vec::new();
        let mut at = tail;
        let mut state = loop {
            if at == ZERO {
                break (0, 0);
            }
            if let Some(state) = known.get(&at) {
                break *state;
            }
            if pending.len() > self.rows.len() {
                return Err(corrupt("chain does not end"));
            }
            let row = self
                .rows
                .get(&at)
                .ok_or_else(|| corrupt("chain names a record that is not in the index"))?;
            pending.push(row);
            at = row.predecessor;
        };
        while let Some(row) = pending.pop() {
            if row.index != state.0 {
                return Err(corrupt("chain index does not match its position"));
            }
            state = (state.0 + 1, state.1 + u64::from(row.json_len));
            known.insert(row.digest, state);
        }
        Ok(state)
    }

    /// Authenticates every reachable record once, retaining nothing.
    fn scan(&self) -> Result<(), StoreError> {
        let mut order: Vec<&Row> = self.rows.values().collect();
        order.sort_by_key(|row| (row.pack, row.offset));
        let mut scratch = Scratch::default();
        for row in order {
            let pack = &self.packs[&row.pack];
            let origin = &self.dictionary[&row.branch];
            read_record(
                &mut scratch,
                &pack.file,
                &self.key,
                &self.session,
                origin,
                row,
                None,
            )?;
        }
        Ok(())
    }

    /// Distinct records the generation holds.
    #[cfg(test)]
    pub(crate) fn record_count(&self) -> usize {
        self.rows.len()
    }

    #[cfg(test)]
    pub(crate) fn pack_count(&self) -> usize {
        self.packs.len()
    }
}
