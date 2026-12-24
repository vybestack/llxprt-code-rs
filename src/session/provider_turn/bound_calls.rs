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
use crate::context_gateway::TurnKind;
use serde::{Deserialize, Serialize};

/// One completed call's pre-send estimate and the provider's normalized input count,
/// under the render contract the ledger recorded for the send.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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

#[derive(Serialize, Deserialize)]
struct Observation {
    branch: String,
    pair: CalibrationPair,
}

#[derive(Serialize, Deserialize)]
struct Anchor {
    ordinal: u64,
    reported: Option<u64>,
    input: Option<u64>,
    output: Option<u64>,
}

/// A branch's last admitted call and its calibration pairs, once its telemetry aligns.
struct Aligned {
    anchor: Option<Anchor>,
    additions: Vec<Observation>,
}

/// Pair a branch's telemetry calls with its owner's conversation intents in dispatch
/// order. `None` when the counts or outcomes do not align, which proves nothing.
fn align(
    dir: &openat::Dir,
    idx: &impl pages::Lookup,
    b: &BranchRecord,
    telemetry: &crate::telemetry::Telemetry,
) -> Result<Option<Aligned>, StoreError> {
    let branch = &b.branch_id;
    let mut anchor = None;
    let mut additions = vec![];
    let mut calls = telemetry.rounds.iter();
    let mut aligned = true;
    for n in 0..index::count(dir, idx, branch)? {
        let fact = index::at(dir, idx, branch, n)?;
        if fact.intent.owner != b.owner || fact.intent.kind != TurnKind::Conversation {
            continue;
        }
        let Some(call) = calls.next() else {
            aligned = false;
            break;
        };
        if fact.status != Status::Admitted {
            continue;
        }
        if call.outcome != "completed" {
            aligned = false;
            break;
        }
        anchor = Some(Anchor {
            ordinal: n,
            reported: call.reported_input_tokens,
            input: call.input_tokens,
            output: call.output_tokens,
        });
        if let Some(observed_input) = call.input_tokens {
            additions.push(Observation {
                branch: branch.clone(),
                pair: CalibrationPair {
                    contract_hash: fact.intent.contract_hash,
                    estimated_input: call.request_token_estimate,
                    observed_input,
                },
            });
            if additions.len() > 32 {
                additions.remove(0);
            }
        }
    }
    Ok((aligned && calls.next().is_none()).then_some(Aligned { anchor, additions }))
}

/// Replace this owner's contribution, never append a second copy on a telemetry retry.
pub(in crate::session) fn update(
    dir: &openat::Dir,
    idx: &mut pages::Draft,
    b: &BranchRecord,
    event: &log::Event,
) -> Result<(), StoreError> {
    let branch = &b.branch_id;
    if matches!(event, log::Event::RenderContract { .. }) {
        return idx.put(dir, "observations", &Vec::<Observation>::new());
    }
    if !matches!(
        event,
        log::Event::Telemetry { .. }
            | log::Event::BranchReclaimed { .. }
            | log::Event::Provider {
                command: Command::Intent(_),
                ..
            }
    ) {
        return Ok(());
    }
    let mut rows: Vec<Observation> = idx.get(dir, "observations")?.unwrap_or_default();
    let old = rows.len();
    rows.retain(|r| r.branch != *branch);
    let mut anchor = None;
    if let (log::Event::Telemetry { .. }, Some(telemetry)) = (event, &b.telemetry) {
        if let Some(aligned) = align(dir, idx, b, telemetry)? {
            rows.extend(aligned.additions);
            anchor = aligned.anchor;
        }
    }
    if old != 0 || !rows.is_empty() {
        rows.drain(
            ..rows
                .len()
                .saturating_sub(32.min(crate::telemetry::MAX_RECORDS)),
        );
        idx.put(dir, "observations", &rows)?;
    }
    idx.put(dir, ("anchor", branch), &anchor)
}

impl SessionStore {
    pub(crate) fn calibration_pairs(&self) -> Result<Vec<CalibrationPair>, StoreError> {
        self.locked(|| {
            self.with_loaded(|loaded| {
                calibration_pairs_in(&self.dir, &loaded.sidecar_frontier.root.provider)
            })
        })
    }
    pub(crate) fn last_admitted_call(
        &self,
        branch_id: &str,
    ) -> Result<Option<AdmittedCall>, StoreError> {
        self.locked(|| {
            self.with_loaded(|loaded| {
                admitted_call_in(&self.dir, &loaded.sidecar_frontier.root.provider, branch_id)
            })
        })
    }
}

pub(in crate::session) fn calibration_pairs_in(
    dir: &openat::Dir,
    index: &pages::Index,
) -> Result<Vec<CalibrationPair>, StoreError> {
    let rows: Vec<Observation> = index.get(dir, "observations")?.unwrap_or_default();
    Ok(rows.into_iter().map(|r| r.pair).collect())
}

pub(in crate::session) fn admitted_call_in(
    dir: &openat::Dir,
    idx: &pages::Index,
    branch_id: &str,
) -> Result<Option<AdmittedCall>, StoreError> {
    let Some(anchor) = idx
        .get::<Option<Anchor>>(dir, ("anchor", branch_id))?
        .flatten()
    else {
        return Ok(None);
    };
    let fact = index::at(dir, idx, branch_id, anchor.ordinal)?;
    let reply = fact.reply(dir)?;
    Ok(Some(AdmittedCall {
        contract_hash: fact.intent.contract_hash,
        request_hash: fact.intent.request_hash,
        reported_input: anchor.reported,
        input_tokens: anchor.input,
        output_tokens: anchor.output,
        reply,
    }))
}
