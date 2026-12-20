//! Durable outgoing-request prefix authority. Records stay encrypted in the format 13
//! packs, not in policy telemetry or plaintext transcript artifacts.
use crate::context_policy::cache::{CheckpointCut, CutTrigger, EpochError};
use crate::session::prefix::{
    collect_bounded, Head, PinnedPrefix, PrefixWrite, Reuse, COLLECT_BUDGET,
};
use crate::session::{HistoryTurn, ReservedRequest, SessionStore, StoreError};
use serdes_ai::core::ModelRequest;
use sha2::{Digest, Sha256};

/// The head of a branch's request prefix that it shares unchanged with its parent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct InheritedPrefix {
    pub epoch: u64,
    pub requests: usize,
}

/// What a pass over the saved prefix learned about a complete request list.
struct Comparison {
    /// Leading requests whose compact JSON equals the saved record at the same index.
    matched: usize,
    /// SHA-256 of the list's JSON array encoding.
    head_digest: String,
    /// Length of that encoding.
    array_len: u64,
}

/// Compares `requests` with the saved prefix one record at a time and encodes the list's
/// array digest and length in the same pass. No prefix or list encoding is buffered.
fn compare(
    saved: Option<&PinnedPrefix>,
    requests: &[ModelRequest],
) -> Result<Comparison, StoreError> {
    let mut cursor = saved.map(PinnedPrefix::records);
    let saved_len = saved.map_or(0, PinnedPrefix::len);
    let mut hasher = Sha256::new();
    hasher.update(b"[");
    let mut array_len = 2u64;
    let mut matched = 0usize;
    let mut diverged = false;
    let mut encoded = Vec::new();
    for (index, request) in requests.iter().enumerate() {
        encoded.clear();
        serde_json::to_writer(&mut encoded, request)
            .map_err(|e| StoreError::Invalid(format!("encode request prefix: {e}")))?;
        if index > 0 {
            hasher.update(b",");
        }
        hasher.update(&encoded);
        array_len += encoded.len() as u64 + u64::from(index > 0);
        if !diverged && index < saved_len {
            let stored = cursor
                .as_mut()
                .expect("a saved prefix has a cursor")
                .next_raw()?
                .ok_or_else(|| StoreError::Corrupt("request prefix ended early".into()))?;
            if stored == encoded.as_slice() {
                matched += 1;
            } else {
                diverged = true;
            }
        }
    }
    hasher.update(b"]");
    Ok(Comparison {
        matched,
        head_digest: format!("{:x}", hasher.finalize()),
        array_len,
    })
}

fn reuse_of(pinned: &PinnedPrefix, count: usize) -> Reuse {
    if count == 0 {
        return Reuse::EMPTY;
    }
    Reuse {
        count: count as u64,
        array_len: pinned.array_len_of(count),
        tail: pinned.digest_at(count - 1),
    }
}

impl SessionStore {
    fn open_context(
        &self,
    ) -> Result<std::sync::MutexGuard<'_, Option<super::context_persist::ContextState>>, StoreError>
    {
        let mut guard = self.lock_context()?;
        if guard.is_none() {
            *guard = Some(
                super::context_persist::recover_context_state(self).map_err(StoreError::Invalid)?,
            );
        }
        Ok(guard)
    }

    /// Makes the parent's saved head the starting prefix of the reserved branch and pins
    /// it. `None` when the parent saved no prefix: store-only turns have none.
    fn inherit_parent_prefix(
        &self,
        reserved: &ReservedRequest,
    ) -> Result<Option<PinnedPrefix>, StoreError> {
        let mut guard = self.open_context()?;
        let state = guard
            .as_mut()
            .ok_or_else(|| StoreError::Lock("context state missing".into()))?;
        let Some(parent) = reserved.history.last() else {
            return Ok(None);
        };
        let Some(pinned) = state.prefix.pin_current(&parent.branch_id)? else {
            // Store-only turns (no provider request ever sent) have no prefix.
            if state.policy.epoch_cache().records().is_empty() {
                return Ok(None);
            }
            return Err(StoreError::Corrupt(
                "completed request prefix is missing".into(),
            ));
        };
        let head = pinned.head().clone();
        state.prefix.inherit(
            &reserved.branch_id,
            Head {
                base: Some((parent.branch_id.clone(), head.records)),
                ..head
            },
        );
        Ok(Some(pinned))
    }

    /// The prefix the parent sent, pinned for a new branch to extend by reference.
    pub(crate) fn resume_pinned_prefix(
        &self,
        reserved: &ReservedRequest,
    ) -> Result<Option<PinnedPrefix>, StoreError> {
        self.inherit_parent_prefix(reserved)
    }

    /// Preserve the exact prior-turn wire projection on restart. A new turn appends the
    /// final response and its new prompt to the previous sent prefix. The history is
    /// collected under the bounded adapter limit.
    pub(crate) fn resume_request_prefix(
        &self,
        reserved: &ReservedRequest,
        fallback: impl FnOnce() -> Result<Vec<ModelRequest>, StoreError>,
        tail: impl FnOnce(&HistoryTurn) -> Result<Vec<ModelRequest>, StoreError>,
    ) -> Result<Vec<ModelRequest>, StoreError> {
        let Some(pinned) = self.inherit_parent_prefix(reserved)? else {
            return fallback();
        };
        let parent = reserved
            .history
            .last()
            .expect("an inherited prefix has a parent");
        let mut requests = collect_bounded(&pinned, COLLECT_BUDGET)?;
        requests.extend(tail(parent)?);
        Ok(requests)
    }

    /// Pins the branch's saved prefix as it is now.
    pub(crate) fn pin_current_prefix(
        &self,
        branch: &str,
    ) -> Result<Option<PinnedPrefix>, StoreError> {
        let guard = self.open_context()?;
        guard
            .as_ref()
            .ok_or_else(|| StoreError::Lock("context state missing".into()))?
            .prefix
            .pin_current(branch)
    }

    /// Pins the exact head named by `branch`, `epoch` and `tail`.
    #[cfg(test)]
    pub(crate) fn pin_prefix(
        &self,
        branch: &str,
        epoch: u64,
        tail: crate::session::prefix::PrefixTail,
    ) -> Result<PinnedPrefix, StoreError> {
        let guard = self.open_context()?;
        guard
            .as_ref()
            .ok_or_else(|| StoreError::Lock("context state missing".into()))?
            .prefix
            .pin(branch, epoch, tail)
    }

    /// Save before send, including failed sends: later retries must either
    /// append to these exact bytes or commit an explicit checkpoint first.
    ///
    /// A caller that submits the complete list proves byte equality with the saved
    /// prefix one record at a time. An append seals only the new records; a checkpoint
    /// keeps the longest unchanged leading run and seals everything from the first change.
    pub(crate) fn record_request_prefix(
        &self,
        reserved: &ReservedRequest,
        requests: &[ModelRequest],
        trigger: Option<CutTrigger>,
    ) -> Result<u64, StoreError> {
        self.record_prefix(reserved, requests, trigger, None)
    }

    /// Records a rollover seed as the child journal's first checkpoint. The child has no
    /// prior head, so the source journal's array length measures what the cut reclaimed.
    pub(super) fn record_seed_prefix(
        &self,
        reserved: &ReservedRequest,
        requests: &[ModelRequest],
        source_bytes: u64,
    ) -> Result<u64, StoreError> {
        self.record_prefix(
            reserved,
            requests,
            Some(CutTrigger::BudgetPressure),
            Some(source_bytes),
        )
    }

    fn record_prefix(
        &self,
        reserved: &ReservedRequest,
        requests: &[ModelRequest],
        trigger: Option<CutTrigger>,
        source_bytes: Option<u64>,
    ) -> Result<u64, StoreError> {
        let mut guard = self.open_context()?;
        let state = guard
            .as_mut()
            .ok_or_else(|| StoreError::Lock("context state missing".into()))?;
        let saved = state.prefix.pin_current(&reserved.branch_id)?;
        let saved_len = saved.as_ref().map_or(0, PinnedPrefix::len);
        let found = compare(saved.as_ref(), requests)?;
        let append = found.matched == saved_len;
        if !append && trigger.is_none() {
            return Err(StoreError::Invalid(EpochError::PrefixChanged.to_string()));
        }
        if let Some(trigger) = trigger {
            if !state.policy.checkpoint_allowed(trigger) {
                return Err(StoreError::Invalid(EpochError::GovernorRefused.to_string()));
            }
        }
        let prior = saved.as_ref().map(|pinned| pinned.head().clone());
        let epoch = if let Some(trigger) = trigger {
            // The old array length comes from the authenticated head, not a reload.
            let old_bytes = source_bytes
                .or_else(|| prior.as_ref().map(|head| head.array_len))
                .unwrap_or(0);
            state
                .policy
                .checkpoint(CheckpointCut {
                    head_digest: found.head_digest.clone(),
                    head_requests: requests.len(),
                    trigger,
                    armed: trigger == CutTrigger::BudgetPressure,
                    bytes_reclaimed: old_bytes.saturating_sub(found.array_len),
                    bytes_invalidated: old_bytes,
                    tokens_invalidated: None,
                })
                .map_err(|e| StoreError::Invalid(e.to_string()))?
        } else if let Some(prior) = &prior {
            prior.epoch
        } else {
            state
                .policy
                .epoch_cache_mut()
                .start(found.head_digest.clone(), requests.len())
                .map_err(|e| StoreError::Invalid(e.to_string()))?
        };
        let (kept, base) = match (&saved, trigger) {
            (Some(_), None) => (saved_len, prior.as_ref().and_then(|head| head.base.clone())),
            (Some(_), Some(_)) => (found.matched, None),
            (None, _) => (0, None),
        };
        let reuse = saved
            .as_ref()
            .map_or(Reuse::EMPTY, |pinned| reuse_of(pinned, kept));
        let write = PrefixWrite {
            branch: &reserved.branch_id,
            epoch,
            base,
            reuse,
            records: &requests[kept..],
        };
        super::context_publish::persist_context_with_prefix(self, state, Some(&write))
            .map_err(|error| StoreError::Invalid(error.to_string()))?;
        Ok(epoch)
    }

    /// Appends `pending` to the exact saved head `base` names, without a checkpoint, and
    /// returns the epoch with a pin on the new head. The branch's saved head must still
    /// be `base` (or the branch must have none when `base` is `None`); anything else is a
    /// prefix change that needs a checkpoint.
    pub(crate) fn append_request_prefix(
        &self,
        reserved: &ReservedRequest,
        base: Option<&PinnedPrefix>,
        pending: &[ModelRequest],
    ) -> Result<(u64, PinnedPrefix), StoreError> {
        let mut guard = self.open_context()?;
        let state = guard
            .as_mut()
            .ok_or_else(|| StoreError::Lock("context state missing".into()))?;
        let prior = state.prefix.head(&reserved.branch_id).cloned();
        let matches = match (&prior, base) {
            (None, None) => true,
            (Some(head), Some(base)) => {
                let tail = base.tail();
                head.epoch == base.epoch()
                    && head.records == tail.count
                    && head.tail_digest()? == tail.digest
            }
            _ => false,
        };
        if !matches {
            return Err(StoreError::Invalid(EpochError::PrefixChanged.to_string()));
        }
        let epoch = if let Some(prior) = &prior {
            prior.epoch
        } else {
            let found = compare(None, pending)?;
            state
                .policy
                .epoch_cache_mut()
                .start(found.head_digest, pending.len())
                .map_err(|e| StoreError::Invalid(e.to_string()))?
        };
        let write = PrefixWrite {
            branch: &reserved.branch_id,
            epoch,
            base: prior.as_ref().and_then(|head| head.base.clone()),
            reuse: base.map_or(Reuse::EMPTY, |base| reuse_of(base, base.len())),
            records: pending,
        };
        super::context_publish::persist_context_with_prefix(self, state, Some(&write))
            .map_err(|error| StoreError::Invalid(error.to_string()))?;
        let pinned = state
            .prefix
            .pin_current(&reserved.branch_id)?
            .expect("a published prefix has a head");
        Ok((epoch, pinned))
    }

    /// The prefix this branch inherited from `parent` and has not replaced by a
    /// checkpoint since: its epoch and how many of its requests the parent had sent.
    pub(crate) fn inherited_prefix(
        &self,
        branch: &str,
        parent: &str,
    ) -> Result<Option<InheritedPrefix>, StoreError> {
        let guard = self.lock_context()?;
        let state = guard
            .as_ref()
            .ok_or_else(|| StoreError::Lock("context state missing".into()))?;
        Ok(state.prefix.head(branch).and_then(|head| {
            let (base, requests) = head.base.as_ref()?;
            (base == parent).then_some(InheritedPrefix {
                epoch: head.epoch,
                requests: *requests as usize,
            })
        }))
    }

    pub(crate) fn observe_epoch_usage(
        &self,
        epoch: u64,
        input: Option<u64>,
        cached: Option<u64>,
        pressure_cut: bool,
    ) -> Result<(), StoreError> {
        let mut guard = self.lock_context()?;
        let state = guard
            .as_mut()
            .ok_or_else(|| StoreError::Lock("context state missing".into()))?;
        let armed = pressure_cut || state.policy.armed();
        state
            .policy
            .epoch_cache_mut()
            .observe(epoch, input, cached, armed)
            .map_err(|e| StoreError::Invalid(e.to_string()))?;
        super::context_publish::persist_context(self, state)
            .map_err(|error| StoreError::Invalid(error.to_string()))
    }
}
