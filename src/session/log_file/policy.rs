//! Session-wide policy follows publication order. A fork changes the provider
//! baseline, not the executor sequence or the rules used to interpret old spans.
use super::{
    records::*,
    store::{Batch, Result},
    RecordKind, Request, Store, StoreError,
};
use crate::{
    context_ingress::filter::{FilterRegistry, FilterRules, VocabularySnapshot},
    context_kernel::events::{FIRST_SEQUENCE, GENESIS_CHECKSUM},
    context_policy::{cache::EpochCache, progress::TerminalOutcome},
    context_store::store::StoreMode,
    session::DigestFloorError,
};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
#[serde(remote = "StoreMode", rename_all = "kebab-case")]
enum Mode {
    Normal,
    ReadOnly,
    Unavailable,
}

#[derive(Serialize, Deserialize)]
struct Terminal(#[serde(with = "OutcomeValue")] TerminalOutcome);
#[derive(Serialize, Deserialize)]
#[serde(remote = "TerminalOutcome", rename_all = "snake_case")]
enum OutcomeValue {
    Disarmed,
    WrapUp,
    Quiesced,
}
fn serialize_terminal<S: serde::Serializer>(
    value: &Option<TerminalOutcome>,
    s: S,
) -> std::result::Result<S::Ok, S::Error> {
    value.map(Terminal).serialize(s)
}
fn deserialize_terminal<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<Option<TerminalOutcome>, D::Error> {
    Ok(Option::<Terminal>::deserialize(d)?.map(|t| t.0))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextCheckpoint {
    pub revision: u64,
    /// Executor next sequence and checksum, independent of storage authentication.
    pub kernel_chain: (u64, u64),
    pub applied: u64,
    pub spine_len: u64,
    #[serde(default)]
    pub region_admitted: u64,
    pub spine_digest: u64,
    pub logical_time: u64,
    #[serde(with = "Mode")]
    pub mode: StoreMode,
    pub quiesce: Option<String>,
    pub detail: Option<String>,
    pub preserved: Vec<String>,
    #[serde(
        serialize_with = "serialize_terminal",
        deserialize_with = "deserialize_terminal"
    )]
    pub terminal: Option<TerminalOutcome>,
    pub terminal_fit_saturated: Option<bool>,
    pub terminal_fit_available: Option<u64>,
}
impl Default for ContextCheckpoint {
    fn default() -> Self {
        Self {
            revision: 0,
            kernel_chain: (FIRST_SEQUENCE, GENESIS_CHECKSUM),
            applied: 0,
            spine_len: 0,
            region_admitted: 0,
            spine_digest: 0,
            logical_time: 0,
            mode: StoreMode::Normal,
            quiesce: None,
            detail: None,
            preserved: vec![],
            terminal: None,
            terminal_fit_saturated: None,
            terminal_fit_available: None,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct ContextState {
    #[serde(default)]
    pub(crate) evidence_tip: Option<super::EvidencePlace>,
    pub rules: Vec<FilterRules>,
    pub vocabularies: Vec<VocabularySnapshot>,
    pub checkpoint: ContextCheckpoint,
    // Compression starts a generation. Permission changes cut the epoch in place.
    pub epochs: EpochCache,
}
impl Default for ContextState {
    fn default() -> Self {
        let registry = FilterRegistry::new();
        Self {
            evidence_tip: None,
            rules: registry.rules_history().to_vec(),
            vocabularies: registry.vocabulary_snapshots(),
            checkpoint: Default::default(),
            epochs: Default::default(),
        }
    }
}

#[derive(Serialize, Deserialize)]
pub(super) enum Delta {
    Binding(Policy),
    Floor(usize),
    Checkpoint(Box<ContextCheckpoint>),
    Epoch(EpochCache),
    SystemHead {
        digest: String,
        requests: usize,
        invalidated: u64,
    },
    Usage {
        epoch: u64,
        input: Option<u64>,
        cached: Option<u64>,
        armed: bool,
    },
}
impl Payload for Delta {
    const KIND: RecordKind = RecordKind::Policy;
    const LIMIT: usize = Policy::LIMIT + 64;
    fn validate(&self) -> std::result::Result<(), PayloadError> {
        if let Self::Binding(value) = self {
            value.validate()?;
        }
        Ok(())
    }
}
impl ContextState {
    fn floor(&self) -> usize {
        self.rules.last().expect("validated baseline").size_floor
    }
    pub(super) fn validate(&self) -> std::result::Result<(), PayloadError> {
        if self.rules.first() != Some(&FilterRules::v1()) || self.epochs.validate().is_err() {
            return Err(PayloadError::Json(RecordKind::Policy));
        }
        Ok(())
    }
    pub(super) fn apply(&mut self, change: Delta) -> Result<()> {
        match change {
            Delta::Binding(_) => return Err(StoreError::Transition),
            Delta::Floor(floor) => {
                let mut next = self.rules.last().ok_or(StoreError::Corrupt)?.clone();
                if floor <= next.size_floor {
                    return Err(StoreError::Transition);
                }
                next.version = next.version.checked_add(1).ok_or(StoreError::Limit)?;
                next.size_floor = floor;
                self.rules.push(next);
            }
            Delta::Checkpoint(next) => {
                let old = &self.checkpoint;
                if next.revision <= old.revision
                    || next.logical_time < old.logical_time
                    || next.kernel_chain.0 < old.kernel_chain.0
                    || (next.kernel_chain.0 == old.kernel_chain.0
                        && next.kernel_chain.1 != old.kernel_chain.1)
                {
                    return Err(StoreError::Transition);
                }
                self.checkpoint = *next;
            }
            Delta::SystemHead {
                digest,
                requests,
                invalidated,
            } => {
                use crate::context_policy::cache::{CheckpointCut, CutTrigger};
                self.epochs
                    .cut(CheckpointCut {
                        head_digest: digest,
                        head_requests: requests,
                        trigger: CutTrigger::ExplicitRequest,
                        armed: false,
                        bytes_reclaimed: 0,
                        bytes_invalidated: invalidated,
                        tokens_invalidated: None,
                    })
                    .map_err(|_| StoreError::Limit)?;
            }
            Delta::Epoch(cache) => {
                if !self.epochs.records().is_empty() || cache.records().len() != 1 {
                    return Err(StoreError::Transition);
                }
                cache.validate().map_err(|_| StoreError::Corrupt)?;
                self.epochs = cache;
            }
            Delta::Usage {
                epoch,
                input,
                cached,
                armed,
            } => self
                .epochs
                .observe(epoch, input, cached, armed)
                .map_err(|_| StoreError::Invalid("epoch usage"))?,
        }
        Ok(())
    }
}
impl Store {
    pub fn context(&self) -> &ContextState {
        self.active
            .as_ref()
            .map_or(&self.head.context, |turn| &turn.context)
    }
    pub fn digest_size_floor(&self) -> usize {
        self.pending_floor.unwrap_or_else(|| self.context().floor())
    }
    pub fn set_digest_size_floor(
        &mut self,
        floor: usize,
    ) -> std::result::Result<(), DigestFloorError> {
        let error = |e: StoreError| DigestFloorError::Publish(e.to_string());
        self.idle().map_err(error)?;
        let active = self.digest_size_floor();
        if floor < active {
            return Err(DigestFloorError::Refused {
                requested: floor,
                active,
            });
        }
        if floor > active {
            let mut staged = self.head.clone();
            staged.context.apply(Delta::Floor(floor)).map_err(error)?;
            staged.encode().map_err(|e| error(e.into()))?;
            self.pending_floor = Some(floor);
        }
        Ok(())
    }
    fn delta(&mut self, r: &Request, change: Delta) -> Result<()> {
        let turn = self.current(r)?;
        let mut batch = Batch::new(&self.log, Some(turn.tip));
        batch.push(&change)?;
        self.commit_turn(turn.clone(), batch, 0, false)
    }
    pub fn record_context(&mut self, r: &Request, value: ContextCheckpoint) -> Result<()> {
        self.delta(r, Delta::Checkpoint(Box::new(value)))
    }
    pub fn epoch_cache(&self) -> Result<EpochCache> {
        Ok(self.context().epochs.clone())
    }
    pub fn start_epoch(&mut self, r: &Request) -> Result<u64> {
        self.current(r)?;
        if let Some(record) = self.context().epochs.records().last() {
            return Ok(record.epoch);
        }
        let history = self.history(r)?;
        let mut cache = EpochCache::default();
        let epoch = cache
            .start(
                format!(
                    "{:064x}",
                    sha2::digest::Output::<sha2::Sha256>::from(history.prefix(0)?.tail_digest)
                ),
                history.offsets().len(),
            )
            .map_err(|_| StoreError::Limit)?;
        self.delta(r, Delta::Epoch(cache))?;
        Ok(epoch)
    }
    pub fn observe_epoch_usage(
        &mut self,
        r: &Request,
        epoch: u64,
        input: Option<u64>,
        cached: Option<u64>,
        armed: bool,
    ) -> Result<()> {
        self.delta(
            r,
            Delta::Usage {
                epoch,
                input,
                cached,
                armed,
            },
        )
    }
}

impl Store {
    /// Publish the governor-approved change before the first send. Only a
    /// completed turn can pass the replacement on to its descendants.
    pub(crate) fn replace_system(&mut self, r: &Request, head: &Message) -> Result<()> {
        use sha2::{Digest, Sha256};
        let turn = self.current(r)?;
        let history = self.history(r)?;
        let prior = history.prefix(0)?;
        let mut hash = Sha256::new_with_prefix(b"[");
        hash.update(head.encode()?);
        for &offset in history.offsets().iter().skip(1) {
            hash.update(b",");
            hash.update(self.log.read_at(offset)?.body);
        }
        hash.update(b"]");
        let mut batch = Batch::new(&self.log, Some(turn.tip));
        batch.push(&Delta::SystemHead {
            digest: format!("{:x}", hash.finalize()),
            requests: prior.requests,
            invalidated: prior.array_len,
        })?;
        batch.push(head)?;
        self.commit_turn(turn.clone(), batch, 0, true)
    }
}
