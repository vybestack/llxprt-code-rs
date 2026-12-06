//! The plain persisted record types of the session store: one round of the
//! turn loop, a recorded tool call, the branch lifecycle, one addressable
//! branch attempt, and the versioned state slot payload. Moved verbatim from
//! `src/session.rs` so the session module owns its records; `src/session.rs`
//! re-exports them so every existing path keeps compiling unchanged.

use crate::session::STORE_VERSION;
use serde::{Deserialize, Serialize};

/// One round of the turn loop: the assistant message (with its tool calls) and the
/// executed results. A final no-tool round has empty `calls`; this is the
/// assistant's final response and is always persisted.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoundRecord {
    /// Safe readable thinking projection owned by this round.
    pub thinking: String,
    /// Private provider replay state; never a transcript display field.
    #[serde(deserialize_with = "required_continuation")]
    pub continuation: Option<crate::reasoning::Continuation>,
    /// Assistant text emitted alongside the tool calls of this round.
    pub assistant: String,
    /// The tool calls made in this round (empty for the final response).
    pub calls: Vec<ToolCallRecord>,
}

/// A recorded tool call for a persisted tool transcript.
#[derive(Clone, Serialize, Deserialize)]
pub struct ToolCallRecord {
    /// The provider-assigned tool call id (persisted and replayed verbatim).
    pub id: String,
    pub name: String,
    /// Valid argument-object JSON in the adapter's semantic representation. Providers preserve
    /// malformed raw strings only long enough for the host to reject them before execution.
    pub args: String,
    /// Whether the tool run reported success.
    pub ok: bool,
    /// True when the host refused to run the call (budget exhaustion);
    /// refused records never consume tool-call budget. Naming failures have
    /// `ok=false, refused=false`: they consume budget without executing a capability.
    #[serde(default)]
    pub refused: bool,
    /// The persisted filter representation of the result: the compact record the
    /// checkpointed transcript and the context store keep (the CTXDIGEST or drop
    /// stub, or verbatim bytes below the bulk threshold).
    pub result: String,
    /// The live projection the provider request carries: the sanitized admitted
    /// content released only after the same ingress record was admitted and
    /// published (#66). Diverges from `result` only for bulk evidence.
    ///
    /// Transient by design: it is exactly the payload the durable representation
    /// exists to keep OUT of the transcript, so it is never serialized. The
    /// agent-owned rounds keep it until the provider request and forced-summary
    /// usage reconstruction have consumed it. Store-side transcript clones
    /// release it before checkpoint/finalize/fail publication; a reloaded
    /// record reads it back as the empty string (the compact `result` stays the
    /// only persisted form).
    #[serde(default, skip_serializing)]
    pub result_live: String,
}

/// Debug intentionally omits the transient live payload.  Unlike `result`, that
/// payload is the admitted provider evidence and must never be exposed by a
/// diagnostic of an in-memory session record.
impl std::fmt::Debug for ToolCallRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolCallRecord")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("args", &self.args)
            .field("ok", &self.ok)
            .field("refused", &self.refused)
            .field("result", &self.result)
            .field("result_live_len", &self.result_live.len())
            .finish()
    }
}

/// One scheduled reissue of an interrupted SSE request. No partial reply is stored.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamRetryRecord {
    pub round: usize,
    pub retry: u8,
    pub delay_ms: u64,
    pub events: usize,
}

/// Lifecycle of one branch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Lifecycle {
    Pending,
    Completed,
    Failed,
}

/// A single addressable attempt at one turn. `parent_*` records the lineage this
/// branch continues: the branch it was forked from, plus that parent's turn and attempt.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BranchRecord {
    /// Per-call observations, never materialized as model context.
    pub telemetry: Option<crate::telemetry::Telemetry>,
    /// Globally unique branch id, allocated from a checked counter.
    pub branch_id: String,
    /// 1-based turn number within the session.
    pub turn: u32,
    /// Attempt id within this turn (1 for the first attempt, 2+ for branches).
    pub attempt: u32,
    /// The branch this one continues (its parent lineage). `None` for the root branch.
    pub parent_branch: Option<String>,
    pub parent_turn: u32,
    pub parent_attempt: u32,
    /// The exact prompt that started this attempt.
    pub prompt: String,
    pub digest: String,
    /// Lifecycle state of this branch.
    pub lifecycle: Lifecycle,
    /// Writer-maintained round count and transcript totals.
    #[serde(default)]
    pub round_count: usize,
    #[serde(default)]
    pub tool_entry_count: usize,
    #[serde(default)]
    pub assistant_bytes: usize,
    #[serde(default)]
    pub argument_bytes: usize,
    #[serde(default)]
    pub result_bytes: usize,
    /// Facts about the latest round used to validate completed lifecycle metadata.
    #[serde(default)]
    pub final_round_has_calls: bool,
    #[serde(default)]
    pub final_round_assistant_digest: [u8; 32],
    /// Transport reissues, independent of assistant/tool history.
    pub stream_retries: Vec<StreamRetryRecord>,
    /// Final plain-text summary (completed branches).
    #[serde(default)]
    pub summary: String,
    /// Terminal error description (failed branches).
    #[serde(default)]
    pub error: String,
    /// Unique owner token of the process that most recently held the reservation.
    #[serde(default)]
    pub owner: String,
    /// Wall-clock unix seconds when the reservation was made; zero once the
    /// branch reaches a terminal lifecycle.
    #[serde(default)]
    pub reserved_at: u64,
    /// Wall-clock unix seconds when the lease expires; past means stale. Zero
    /// once the branch reaches a terminal lifecycle: a completed or failed
    /// branch is no longer leased and cannot be reclaimed.
    #[serde(default)]
    pub lease_expiry: u64,
}

/// The versioned persistent payload stored inside each state slot.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionState {
    /// Durable universal gateway protocol, replayed with the session transaction log.
    pub provider_epoch: u64,
    /// Running number of tool entries across every branch.
    #[serde(default)]
    pub tool_entry_count: usize,
    /// In-memory cross-check for branch round counts; reconstructed from branch metadata
    /// when a snapshot is loaded and never serialized.
    #[serde(skip)]
    pub round_count_total: usize,
    pub render_contracts: Vec<crate::context_gateway::RenderPublication>,
    pub version: u32,
    pub session_id: String,
    /// Canonical working directory pinned on the first turn.
    pub cwd: Option<String>,
    /// Filesystem device and inode of the atomically opened workspace root.
    #[serde(default)]
    pub cwd_dev: u64,
    #[serde(default)]
    pub cwd_ino: u64,
    #[serde(default)]
    pub branches: Vec<BranchRecord>,
    /// Source of unique branch ids (checked increments).
    #[serde(default)]
    pub next_branch_seq: u64,
}

impl SessionState {
    pub(crate) fn restore_round_count_total(&mut self) -> Result<(), crate::session::StoreError> {
        self.round_count_total = self.branches.iter().try_fold(0usize, |total, branch| {
            total.checked_add(branch.round_count).ok_or_else(|| {
                crate::session::StoreError::Corrupt("session round total overflow".into())
            })
        })?;
        Ok(())
    }

    pub(crate) fn empty(session_id: &str) -> SessionState {
        SessionState {
            version: STORE_VERSION,
            provider_epoch: 0,
            tool_entry_count: 0,
            round_count_total: 0,
            render_contracts: Vec::new(),
            session_id: session_id.to_string(),
            cwd: None,
            cwd_dev: 0,
            cwd_ino: 0,
            branches: Vec::new(),
            next_branch_seq: 0,
        }
    }
}

fn required_continuation<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<crate::reasoning::Continuation>, D::Error> {
    Option::deserialize(d)
}

/// Opaque 128-bit identifier used by the indexed session record format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[allow(dead_code)]
pub(crate) struct RecordHandle(pub(crate) [u8; 16]);

/// Location of one bounded immutable record frame in a session segment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[allow(dead_code)]
pub(crate) struct RecordLocation {
    pub handle: RecordHandle,
    /// Zero-based immutable segment within the owning branch's round stream.
    pub segment: u32,
    pub offset: u64,
    pub frame_len: u32,
    pub digest: [u8; 16],
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct LedgerFrontier {
    pub end_offset: u64,
    pub sequence: u64,
    pub head_digest: [u8; 16],
    pub head_frame_len: u32,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RoundFrontier {
    pub round_count: u64,
    pub index_digest: [u8; 16],
    pub last_location: Option<RecordLocation>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct BranchFrontier {
    pub branch: RecordHandle,
    pub rounds: RoundFrontier,
    pub tool_call_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SidecarFrontier {
    pub ledger: LedgerFrontier,
    pub branches: Vec<BranchFrontier>,
}

impl SidecarFrontier {
    pub(crate) fn empty(state: &SessionState) -> Self {
        Self {
            ledger: LedgerFrontier {
                end_offset: 0,
                sequence: 0,
                head_digest: [0; 16],
                head_frame_len: 0,
            },
            branches: state
                .branches
                .iter()
                .map(|branch| BranchFrontier {
                    branch: crate::session::log::round_archive::branch_handle(&branch.branch_id),
                    rounds: RoundFrontier {
                        round_count: 0,
                        index_digest: [0; 16],
                        last_location: None,
                    },
                    tool_call_ids: Vec::new(),
                })
                .collect(),
        }
    }

    pub(crate) fn sync_branches(
        &mut self,
        state: &SessionState,
    ) -> Result<(), crate::session::StoreError> {
        if self.branches.len() > state.branches.len()
            || self
                .branches
                .iter()
                .zip(&state.branches)
                .any(|(frontier, record)| {
                    frontier.branch
                        != crate::session::log::round_archive::branch_handle(&record.branch_id)
                })
        {
            return Err(crate::session::StoreError::Corrupt(
                "branch frontier order disagrees with session state".into(),
            ));
        }
        self.branches
            .extend(
                state.branches[self.branches.len()..]
                    .iter()
                    .map(|record| BranchFrontier {
                        branch: crate::session::log::round_archive::branch_handle(
                            &record.branch_id,
                        ),
                        rounds: RoundFrontier {
                            round_count: 0,
                            index_digest: [0; 16],
                            last_location: None,
                        },
                        tool_call_ids: Vec::new(),
                    }),
            );
        Ok(())
    }
}
pub(in crate::session) fn advance_ledger_frontier(
    frontier: &mut LedgerFrontier,
    reference: &crate::session::provider_turn::ledger::LedgerReference,
) -> Result<(), crate::session::StoreError> {
    if frontier.sequence.checked_add(1) != Some(reference.sequence)
        || frontier.end_offset != reference.offset
        || frontier.head_digest != reference.previous_digest
    {
        return Err(crate::session::StoreError::Corrupt(
            "provider ledger reference is not at the frontier boundary".into(),
        ));
    }
    let end_offset = reference
        .offset
        .checked_add(u64::from(reference.frame_len))
        .ok_or_else(|| {
            crate::session::StoreError::Corrupt("provider ledger frontier offset overflow".into())
        })?;
    frontier.end_offset = end_offset;
    frontier.sequence = reference.sequence;
    frontier.head_digest = reference.digest;
    frontier.head_frame_len = reference.frame_len;
    Ok(())
}

pub(crate) fn advance_round_frontier(
    branch: RecordHandle,
    frontier: &mut RoundFrontier,
    location: RecordLocation,
) -> Result<(), crate::session::StoreError> {
    let ordinal = frontier.round_count;
    let mut bytes = b"llxprt-round-frontier-v1".to_vec();
    bytes.extend_from_slice(&frontier.index_digest);
    bytes.extend_from_slice(&branch.0);
    bytes.extend_from_slice(&ordinal.to_le_bytes());
    bytes.extend_from_slice(&location.handle.0);
    bytes.extend_from_slice(&location.segment.to_le_bytes());
    bytes.extend_from_slice(&location.offset.to_le_bytes());
    bytes.extend_from_slice(&location.frame_len.to_le_bytes());
    bytes.extend_from_slice(&location.digest);
    frontier.index_digest = crate::session::log::digest_prefix(&bytes);
    frontier.round_count = ordinal.checked_add(1).ok_or_else(|| {
        crate::session::StoreError::Corrupt("round frontier count overflow".into())
    })?;
    frontier.last_location = Some(location);
    Ok(())
}

#[allow(dead_code)]
impl RecordLocation {
    pub(crate) fn validate(&self) -> Result<(), crate::session::StoreError> {
        const MAX_RECORD_FRAME_BYTES: u32 = 64 * 1024 + 128;
        if self.frame_len == 0 || self.frame_len > MAX_RECORD_FRAME_BYTES {
            return Err(crate::session::StoreError::Corrupt(
                "indexed session record has an invalid frame length".into(),
            ));
        }
        self.offset
            .checked_add(u64::from(self.frame_len))
            .ok_or_else(|| {
                crate::session::StoreError::Corrupt(
                    "indexed session record offset overflows".into(),
                )
            })?;
        Ok(())
    }
}

/// Bounded ordered page mapping one branch's round ordinals to immutable frames.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[allow(dead_code)]
pub(crate) struct RoundIndexPage<Entries = Vec<RoundIndexEntry>> {
    pub format_version: u32,
    pub branch: RecordHandle,
    pub page_number: u64,
    pub entries: Entries,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[allow(dead_code)]
pub(crate) struct RoundIndexEntry {
    pub ordinal: u64,
    pub record: RecordLocation,
}

#[allow(dead_code)]
impl RoundIndexPage {
    pub(crate) const FORMAT_VERSION: u32 = 1;
    pub(crate) const MAX_ENTRIES: usize = 128;
}

impl<Entries: AsRef<[RoundIndexEntry]>> RoundIndexPage<Entries> {
    pub(crate) fn validate(&self) -> Result<(), crate::session::StoreError> {
        let entries = self.entries.as_ref();
        if self.format_version != RoundIndexPage::FORMAT_VERSION
            || entries.len() > RoundIndexPage::MAX_ENTRIES
        {
            return Err(crate::session::StoreError::Corrupt(
                "round index page has an unsupported version or size".into(),
            ));
        }
        let mut previous = None;
        for entry in entries {
            entry.record.validate()?;
            if previous.is_some_and(|ordinal: u64| ordinal.checked_add(1) != Some(entry.ordinal)) {
                return Err(crate::session::StoreError::Corrupt(
                    "round index ordinals are not contiguous".into(),
                ));
            }
            previous = Some(entry.ordinal);
        }
        Ok(())
    }
}

/// Ordered durable reference to one provider-turn ledger record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[allow(dead_code)]
pub(crate) struct ProviderTurnIndexEntry {
    pub sequence: u64,
    pub transaction: RecordHandle,
    pub lease: RecordHandle,
    pub record: RecordLocation,
}

/// Bounded ordered page of provider-turn ledger references.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[allow(dead_code)]
pub(crate) struct ProviderTurnIndexPage {
    pub format_version: u32,
    pub entries: Vec<ProviderTurnIndexEntry>,
}

#[test]
fn round_frontier_digest_binds_earlier_page_locations() {
    let branch = RecordHandle([0x44; 16]);
    let location = |offset, id| RecordLocation {
        handle: RecordHandle([id; 16]),
        segment: 0,
        offset,
        frame_len: 64,
        digest: [id; 16],
    };
    let locations = (0..130)
        .map(|ordinal| location(ordinal * 64, ordinal as u8))
        .collect::<Vec<_>>();
    let mut original = RoundFrontier {
        round_count: 0,
        index_digest: [0; 16],
        last_location: None,
    };
    for location in &locations {
        advance_round_frontier(branch, &mut original, *location).unwrap();
    }
    let mut changed = RoundFrontier {
        round_count: 0,
        index_digest: [0; 16],
        last_location: None,
    };
    for (ordinal, location) in locations.iter().enumerate() {
        let mut location = *location;
        if ordinal == 0 {
            location.segment = 1;
        }
        advance_round_frontier(branch, &mut changed, location).unwrap();
    }
    assert_eq!(original.round_count, changed.round_count);
    assert_eq!(original.last_location, changed.last_location);
    assert_ne!(original.index_digest, changed.index_digest);
}

#[allow(dead_code)]
impl ProviderTurnIndexPage {
    pub(crate) const FORMAT_VERSION: u32 = 1;
    pub(crate) const MAX_ENTRIES: usize = 128;

    pub(crate) fn validate(&self) -> Result<(), crate::session::StoreError> {
        if self.format_version != Self::FORMAT_VERSION || self.entries.len() > Self::MAX_ENTRIES {
            return Err(crate::session::StoreError::Corrupt(
                "provider-turn index page has an unsupported version or size".into(),
            ));
        }
        let mut previous = None;
        for entry in &self.entries {
            entry.record.validate()?;
            if previous.is_some_and(|sequence: u64| sequence >= entry.sequence) {
                return Err(crate::session::StoreError::Corrupt(
                    "provider-turn index sequence is not increasing".into(),
                ));
            }
            previous = Some(entry.sequence);
        }
        Ok(())
    }
}

#[cfg(test)]
mod index_tests {
    use super::*;

    fn location(offset: u64, handle: u8) -> RecordLocation {
        RecordLocation {
            handle: RecordHandle([handle; 16]),
            segment: 0,
            offset,
            frame_len: 64,
            digest: [handle; 16],
        }
    }

    #[test]
    fn round_index_pages_are_bounded_contiguous_and_roundtrip() {
        let page = RoundIndexPage {
            format_version: RoundIndexPage::FORMAT_VERSION,
            branch: RecordHandle([7; 16]),
            page_number: 0,
            entries: vec![
                RoundIndexEntry {
                    ordinal: 4,
                    record: location(0, 1),
                },
                RoundIndexEntry {
                    ordinal: 5,
                    record: location(64, 2),
                },
            ],
        };
        page.validate().unwrap();
        let encoded = serde_json::to_vec(&page).unwrap();
        let decoded: RoundIndexPage = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(decoded, page);

        let mut gap = page.clone();
        gap.entries[1].ordinal = 6;
        assert!(matches!(
            gap.validate(),
            Err(crate::session::StoreError::Corrupt(_))
        ));
        let mut oversized = page;
        oversized.entries.resize(
            RoundIndexPage::MAX_ENTRIES + 1,
            RoundIndexEntry {
                ordinal: 0,
                record: location(0, 3),
            },
        );
        assert!(matches!(
            oversized.validate(),
            Err(crate::session::StoreError::Corrupt(_))
        ));
    }

    #[test]
    fn provider_turn_pages_require_order_and_valid_locations() {
        let entry = |sequence, id| ProviderTurnIndexEntry {
            sequence,
            transaction: RecordHandle([id; 16]),
            lease: RecordHandle([id.wrapping_add(1); 16]),
            record: location(sequence * 64, id),
        };
        let page = ProviderTurnIndexPage {
            format_version: ProviderTurnIndexPage::FORMAT_VERSION,
            entries: vec![entry(2, 1), entry(5, 3)],
        };
        page.validate().unwrap();
        let mut duplicate = page;
        duplicate.entries[1].sequence = 2;
        assert!(matches!(
            duplicate.validate(),
            Err(crate::session::StoreError::Corrupt(_))
        ));
        let mut invalid_location = entry(1, 9);
        invalid_location.record.frame_len = u32::MAX;
        assert!(matches!(
            invalid_location.record.validate(),
            Err(crate::session::StoreError::Corrupt(_))
        ));
    }
}
