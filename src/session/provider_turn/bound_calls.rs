//! Binds persisted per-call telemetry to the provider ledger record of the same send.
//!
//! Telemetry carries a call's usage and pre-send estimate but not which render contract
//! it ran under; the ledger carries the contract and the request hash but only the
//! reply's usage. A branch's telemetry snapshot lists its calls in dispatch order, and
//! every conversation send of one owner appends exactly one ledger intent in the same
//! order, so equal counts align them. Counts that differ (a crash between admission and
//! telemetry, a send refused after its intent, a reclaimed owner) prove nothing, and
//! that branch contributes no pair and no baseline.
use super::*;
use crate::context_gateway::{TurnKind, TurnRecord};
use std::collections::HashMap;

/// One completed call's pre-send estimate and the provider's normalized input count,
/// under the render contract the ledger recorded for the send.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CalibrationPair {
    pub contract_hash: String,
    pub estimated_input: u64,
    pub observed_input: u64,
}

/// The last admitted reply of a branch with the request that produced it.
#[derive(Debug, Clone)]
pub(crate) struct AdmittedCall {
    pub contract_hash: String,
    pub request_hash: String,
    /// The provider's count before input accounting is normalized.
    pub reported_input: Option<u64>,
    /// The provider's count normalized to include cached input.
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    /// The serialized admitted reply, exactly as the ledger staged it.
    pub reply: Vec<u8>,
}

struct CallFacts {
    completed: bool,
    estimated_input: u64,
    reported_input: Option<u64>,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
}

struct BranchCalls {
    branch_id: String,
    owner: String,
    calls: Vec<CallFacts>,
}

type Conversation<'a> = HashMap<(&'a str, &'a str), Vec<&'a TurnRecord>>;

fn conversations(turns: &[TurnRecord]) -> Conversation<'_> {
    let mut grouped = Conversation::new();
    for record in turns
        .iter()
        .filter(|r| r.intent.kind == TurnKind::Conversation)
    {
        grouped
            .entry((record.intent.branch.as_str(), record.intent.owner.as_str()))
            .or_default()
            .push(record);
    }
    grouped
}

/// The branch's ledger records paired with its telemetry calls, or `None` when the two
/// cannot be shown to describe the same sends.
fn align<'a>(
    conversations: &Conversation<'a>,
    branch: &'a BranchCalls,
) -> Option<Vec<(&'a TurnRecord, &'a CallFacts)>> {
    let records = conversations.get(&(branch.branch_id.as_str(), branch.owner.as_str()))?;
    if records.len() != branch.calls.len() {
        return None;
    }
    let pairs: Vec<_> = records.iter().copied().zip(&branch.calls).collect();
    pairs
        .iter()
        .all(|(record, call)| record.status != Status::Admitted || call.completed)
        .then_some(pairs)
}

impl SessionStore {
    fn branch_calls(&self, only: Option<&str>) -> Result<Vec<BranchCalls>, StoreError> {
        self.with_read(|state| {
            Ok(state
                .branches
                .iter()
                .filter(|b| only.is_none_or(|id| b.branch_id == id))
                .filter_map(|b| {
                    let telemetry = b.telemetry.as_ref()?;
                    Some(BranchCalls {
                        branch_id: b.branch_id.clone(),
                        owner: b.owner.clone(),
                        calls: telemetry
                            .rounds
                            .iter()
                            .map(|c| CallFacts {
                                completed: c.outcome == "completed",
                                estimated_input: c.request_token_estimate,
                                reported_input: c.reported_input_tokens,
                                input_tokens: c.input_tokens,
                                output_tokens: c.output_tokens,
                            })
                            .collect(),
                    })
                })
                .collect())
        })
    }

    /// Estimate/observation pairs of every branch whose telemetry aligns with its ledger,
    /// oldest first, bounded like the telemetry detail arrays.
    pub(crate) fn calibration_pairs(&self) -> Result<Vec<CalibrationPair>, StoreError> {
        self.locked(|| {
            let branches = self.branch_calls(None)?;
            self.with_provider_turns(|turns| {
                let conversations = conversations(turns);
                let mut pairs: Vec<_> = branches
                    .iter()
                    .filter_map(|branch| align(&conversations, branch))
                    .flatten()
                    .filter(|(_, call)| call.completed)
                    .filter_map(|(record, call)| {
                        Some(CalibrationPair {
                            contract_hash: record.intent.contract_hash.clone(),
                            estimated_input: call.estimated_input,
                            observed_input: call.input_tokens?,
                        })
                    })
                    .rev()
                    .take(crate::telemetry::MAX_RECORDS)
                    .collect();
                pairs.reverse();
                Ok(pairs)
            })
        })
    }

    /// The branch's last admitted reply, when the ledger and telemetry agree on which
    /// sends the branch made and on what the provider reported for that reply.
    pub(crate) fn last_admitted_call(
        &self,
        branch_id: &str,
    ) -> Result<Option<AdmittedCall>, StoreError> {
        self.locked(|| {
            let branches = self.branch_calls(Some(branch_id))?;
            self.with_provider_turns(|turns| {
                let conversations = conversations(turns);
                let Some((record, call)) = branches
                    .iter()
                    .find_map(|branch| align(&conversations, branch))
                    .and_then(|pairs| {
                        pairs
                            .into_iter()
                            .rev()
                            .find(|(record, _)| record.status == Status::Admitted)
                    })
                else {
                    return Ok(None);
                };
                let reply = record
                    .response
                    .clone()
                    .ok_or_else(|| StoreError::Corrupt("admitted reply missing".into()))?;
                Ok(Some(AdmittedCall {
                    contract_hash: record.intent.contract_hash.clone(),
                    request_hash: record.intent.request_hash.clone(),
                    reported_input: call.reported_input,
                    input_tokens: call.input_tokens,
                    output_tokens: call.output_tokens,
                    reply,
                }))
            })
        })
    }
}
