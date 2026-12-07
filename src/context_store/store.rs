//! The store facade: modes, retrieval index, checkpoints, and the quiesce contract.

use crate::context_ingress::ingress::SpinePlacement;
use crate::context_store::spine::{Spine, SpineError, SpineFrame, SpineLoadError, SpinePrefix};
use crate::context_store::vault::{Vault, VaultError, VaultKey};
use std::ops::Range;
use std::sync::Arc;

/// Explicit store mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreMode {
    Normal,
    ReadOnly,
    Unavailable,
}

impl StoreMode {
    /// Stable name for manifests and reports.
    pub fn name(self) -> &'static str {
        match self {
            StoreMode::Normal => "normal",
            StoreMode::ReadOnly => "read-only",
            StoreMode::Unavailable => "unavailable",
        }
    }

    /// Whether the mode admits writes.
    pub fn writable(self) -> bool {
        matches!(self, StoreMode::Normal)
    }
}

/// Why a state-advancing turn was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreBlocked {
    Mode { mode: &'static str },
}

/// One retrieval-index entry: a handle, the spine ranges it covers, and its labels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexEntry {
    pub handle: String,
    pub ranges: Vec<Range<u64>>,
    pub labels: Vec<String>,
}

/// A checkpoint: applied record count and spine length at checkpoint time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Checkpoint {
    pub applied: u64,
    pub spine_len: u64,
}

/// Errors raised by the store facade.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreError {
    Spine(SpineError),
    Vault(VaultError),
    Blocked(StoreBlocked),
}

/// The external store: sanitized spine, encrypted vault, index, checkpoints, mode.
pub struct ContextStore {
    mode: StoreMode,
    spine: Spine,
    vault: Vault,
    index: Vec<IndexEntry>,
    checkpoint: Option<Checkpoint>,
}

impl ContextStore {
    /// Opens a store in normal mode with the given vault key.
    pub fn open(key: &VaultKey) -> Self {
        Self::with_vault(Vault::open(key))
    }

    pub(crate) fn with_reservation(key: &VaultKey, nonce: super::vault::ReserveNonce) -> Self {
        Self::with_vault(Vault::with_reservation(key, nonce))
    }

    fn with_vault(vault: Vault) -> Self {
        Self {
            mode: StoreMode::Normal,
            spine: Spine::new(),
            vault,
            index: Vec::new(),
            checkpoint: None,
        }
    }

    /// Current mode.
    pub fn mode(&self) -> StoreMode {
        self.mode
    }

    /// Sets the store mode; `store-mode` operation row.
    pub fn set_mode(&mut self, mode: StoreMode) {
        self.mode = mode;
    }

    /// Refuses a state-advancing turn or side effect in a non-writable mode.
    pub fn begin_state_advancing_turn(&self) -> Result<(), StoreBlocked> {
        if self.mode.writable() {
            Ok(())
        } else {
            Err(StoreBlocked::Mode {
                mode: self.mode.name(),
            })
        }
    }

    /// Appends sanitized bytes (the one exempt write) and indexes the handle.
    ///
    /// The handle is ALWAYS the canonical content-stable form
    /// (`sanitized-<frame digest>`), derived here from the frame's start
    /// offset and bytes. Both spine loaders re-derive it identically on
    /// reload, so the identity survives a round trip unchanged, and there is
    /// deliberately no caller-supplied identity: an explicit handle used to
    /// be stored only in the in-memory index and silently lost it on reload
    /// (issue #140). Returns the derived handle plus the appended range.
    pub fn sanitized_append(&mut self, bytes: &[u8]) -> Result<(String, Range<u64>), StoreError> {
        self.begin_state_advancing_turn()
            .map_err(StoreError::Blocked)?;
        let start = self.spine.len();
        let handle = SpineFrame::canonical_handle(start, bytes);
        let range = self.spine.append(&handle, bytes);
        self.index.push(IndexEntry {
            handle: handle.clone(),
            ranges: vec![range.clone()],
            labels: Vec::new(),
        });
        Ok((handle, range))
    }

    /// Seals quarantined plaintext into the vault.
    pub fn vault_put(&mut self, raw: &[u8], reason: &str) -> Result<String, StoreError> {
        self.begin_state_advancing_turn()
            .map_err(StoreError::Blocked)?;
        self.vault.put(raw, reason).map_err(StoreError::Vault)
    }

    /// Opens a vault handle.
    pub fn vault_get(&self, handle: &str) -> Result<Vec<u8>, StoreError> {
        self.vault.get(handle).map_err(StoreError::Vault)
    }

    /// Erases a vault handle, leaving a tombstone.
    pub fn vault_erase(&mut self, handle: &str) -> Result<(), StoreError> {
        self.begin_state_advancing_turn()
            .map_err(StoreError::Blocked)?;
        self.vault.erase(handle).map_err(StoreError::Vault)?;
        self.checkpoint();
        Ok(())
    }

    /// Bounded page read over the spine.
    pub fn read_page(
        &self,
        range: Range<u64>,
        limit: usize,
    ) -> Result<crate::context_store::spine::Page, StoreError> {
        self.spine
            .read_page(range, limit)
            .map_err(StoreError::Spine)
    }

    /// Rebuilds the retrieval index from the spine records; `index-rebuild` row.
    pub fn rebuild_index(&mut self) -> usize {
        let mut index = Vec::new();
        for record in self.spine.records() {
            index.push(IndexEntry {
                handle: record.handle.clone(),
                ranges: vec![record.range.clone()],
                labels: Vec::new(),
            });
        }
        let count = index.len();
        self.index = index;
        count
    }

    /// The retrieval index.
    pub fn index(&self) -> &[IndexEntry] {
        &self.index
    }

    /// Range selector: every index entry overlapping `range`.
    pub fn select(&self, range: Range<u64>) -> Vec<&IndexEntry> {
        self.index
            .iter()
            .filter(|entry| {
                entry
                    .ranges
                    .iter()
                    .any(|candidate| candidate.start < range.end && candidate.end > range.start)
            })
            .collect()
    }

    /// Writes a checkpoint at the current position.
    pub fn checkpoint(&mut self) -> Checkpoint {
        let checkpoint = Checkpoint {
            applied: self.spine.records().len() as u64,
            spine_len: self.spine.len(),
        };
        self.checkpoint = Some(checkpoint);
        checkpoint
    }

    /// Latest checkpoint.
    pub fn latest_checkpoint(&self) -> Option<Checkpoint> {
        self.checkpoint
    }

    /// Replays a tail of spine records after a checkpoint.
    pub fn replay_tail(
        &self,
        checkpoint: Checkpoint,
    ) -> Vec<crate::context_store::spine::SpineRecord> {
        // The handle must be the canonical content-stable one the sink
        // recorded, so a replayed tail or a reloaded spine resolves the same
        // evidence under the same name (issue #120).
        self.spine
            .records()
            .iter()
            .skip(checkpoint.applied as usize)
            .cloned()
            .collect()
    }

    /// Encoded spine bytes.
    pub fn spine_bytes(&self) -> Vec<u8> {
        self.spine.encode()
    }

    /// Read-only view of the spine itself.
    ///
    /// Durable checkpoint lines are digested over a record prefix, so the
    /// publication seam needs the spine's own record list, not just its
    /// encoding.
    pub fn spine_ref(&self) -> &crate::context_store::spine::Spine {
        &self.spine
    }

    pub(crate) fn bind_spine(&mut self, prefix: Arc<dyn SpinePrefix>) {
        self.spine.bind(prefix);
    }

    /// Replaces the spine from encoded bytes, rebuilding the index.
    ///
    /// Returns the corrupt-tail count of the loaded spine.
    pub fn load_spine(&mut self, encoded: &[u8]) -> usize {
        self.spine = Spine::load(encoded);
        self.rebuild_index();
        self.spine.recovered_tail_records()
    }

    /// Typed replacement of the spine from encoded bytes: a corrupt frame is
    /// an integrity failure, never a silent truncation (issue #102).
    pub fn load_spine_typed(&mut self, encoded: &[u8]) -> Result<(), SpineLoadError> {
        let spine = Spine::load_typed(encoded)?;
        self.install_verified_spine(spine);
        Ok(())
    }

    pub(crate) fn install_verified_spine(&mut self, spine: Spine) {
        self.spine = spine;
        self.rebuild_index();
    }

    /// Corrupt-tail count of the loaded spine.
    pub fn recovered_tail_records(&self) -> usize {
        self.spine.recovered_tail_records()
    }

    /// Deterministic serialized vault state for durable artifacts.
    /// In-memory vault change counter (see [`crate::context_store::vault::Vault::revision`]).
    pub fn vault_revision(&self) -> u64 {
        self.vault.revision()
    }

    pub fn vault_snapshot(&self) -> crate::context_store::vault::VaultSnapshot {
        self.vault.snapshot()
    }

    pub fn vault_manifest(&self) -> crate::context_store::vault::VaultManifest {
        self.vault.manifest()
    }

    /// Number of live (non-erased) vault slots.
    pub fn vault_live_slots(&self) -> usize {
        self.vault.live_slots()
    }

    pub fn vault_slot_file(&self, handle: &str) -> Option<Vec<u8>> {
        self.vault.slot_file(handle)
    }

    pub fn restore_vault_files(
        &mut self,
        manifest: crate::context_store::vault::VaultManifest,
        files: std::collections::HashMap<String, Vec<u8>>,
    ) -> Result<(), StoreError> {
        self.vault
            .restore_files(manifest, files)
            .map_err(StoreError::Vault)
    }

    /// Restores a vault from its durable snapshot: live slots re-open under
    /// their recorded ciphertext and the slot counter advances past every
    /// recorded handle, so restored handles read back and new seals never
    /// repeat a handle (issue #120).
    pub fn restore_vault(
        &mut self,
        snapshot: crate::context_store::vault::VaultSnapshot,
    ) -> Result<(), StoreError> {
        self.vault.restore(snapshot).map_err(StoreError::Vault)
    }
}

impl crate::context_ingress::ingress::IngressSink for ContextStore {
    fn sanitized_append(
        &mut self,
        bytes: &[u8],
    ) -> Result<SpinePlacement, crate::context_ingress::ingress::SinkRefusal> {
        let (handle, range) = ContextStore::sanitized_append(self, bytes).map_err(|error| {
            match error {
                // The store's own mode name is carried through typed, so the
                // transaction never has to recover it from a rendered string.
                StoreError::Blocked(StoreBlocked::Mode { mode }) => {
                    crate::context_ingress::ingress::SinkRefusal::Mode { mode }
                }
                _ => crate::context_ingress::ingress::SinkRefusal::Vault,
            }
        })?;
        Ok(SpinePlacement { handle, range })
    }

    fn vault_put(
        &mut self,
        raw: &[u8],
        reason: &str,
    ) -> Result<String, crate::context_ingress::ingress::SinkRefusal> {
        ContextStore::vault_put(self, raw, reason).map_err(|error| match error {
            StoreError::Blocked(StoreBlocked::Mode { mode }) => {
                crate::context_ingress::ingress::SinkRefusal::Mode { mode }
            }
            _ => crate::context_ingress::ingress::SinkRefusal::Vault,
        })
    }

    fn mode(&self) -> &'static str {
        self.mode().name()
    }
}
