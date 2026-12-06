//! Semantic validation and rollback-safe application of log transactions.

use super::*;
use sha2::{Digest as _, Sha256};

use log::{Event, EventBatch};

pub(super) fn apply_committed_batch(
    dir: &openat::Dir,
    state: &mut SessionState,
    frontier: &mut crate::session::records::SidecarFrontier,
    batch: &EventBatch,
    sequence: u64,
    previous_digest: [u8; log::DIGEST_LEN],
) -> Result<Vec<log::SidecarAdvance>, log::ReplayError> {
    if batch.events.len() != 1 {
        return Err(corrupt("a transaction must contain exactly one logical event").into());
    }
    if let log::Event::IndexedProvider {
        sequence: bound_sequence,
        previous_digest: bound_previous,
        ledger_reference,
        branch_id,
        owner,
    } = &batch.events[0]
    {
        if *bound_sequence != sequence || *bound_previous != previous_digest {
            return Err(corrupt("indexed provider log binding is inconsistent").into());
        }
        let before = frontier.ledger.clone();
        records::advance_ledger_frontier(&mut frontier.ledger, ledger_reference)
            .map_err(log::ReplayError::Sidecar)?;
        let entry = provider_turn::ledger::read_reference(dir, ledger_reference)
            .map_err(log::ReplayError::Sidecar)?;
        if entry.branch != *branch_id || entry.owner != *owner || entry.epoch > state.provider_epoch
        {
            return Err(corrupt("provider ledger reference disagrees with its log event").into());
        }
        provider_event(state, branch_id, owner, &entry.command)?;
        return Ok(vec![log::SidecarAdvance::Ledger {
            reference: ledger_reference.clone(),
            before,
            after: frontier.ledger.clone(),
        }]);
    }
    let log::Event::IndexedHistory {
        sequence: bound_sequence,
        previous_digest: bound_previous,
        round_references,
        event,
    } = &batch.events[0]
    else {
        let has_unindexed_rounds = match &batch.events[0] {
            log::Event::Checkpoint { rounds, .. }
            | log::Event::BranchCompleted { rounds, .. }
            | log::Event::BranchFailed { rounds, .. } => !rounds.is_empty(),
            _ => false,
        };
        if has_unindexed_rounds {
            return Err(corrupt(
                "round records must be materialized through indexed history references",
            )
            .into());
        }
        if matches!(batch.events.first(), Some(log::Event::Provider { .. })) {
            return Err(corrupt(
                "provider commands must be materialized through ledger references",
            )
            .into());
        }
        apply_batch(state, batch)?;
        return Ok(Vec::new());
    };
    if *bound_sequence != sequence || *bound_previous != previous_digest {
        return Err(corrupt("indexed history log binding is inconsistent").into());
    }
    let advances = replay_indexed_rounds(dir, state, frontier, round_references, event)?;
    let materialized_batch = EventBatch {
        txn_id: batch.txn_id.clone(),
        events: vec![(**event).clone()],
    };
    apply_batch(state, &materialized_batch)?;
    Ok(advances)
}

fn indexed_round_event(event: &Event) -> Result<(String, Option<&str>), log::ReplayError> {
    match event {
        log::Event::Checkpoint {
            branch_id, rounds, ..
        }
        | log::Event::BranchCompleted {
            branch_id, rounds, ..
        }
        | log::Event::BranchFailed {
            branch_id, rounds, ..
        } => {
            if !rounds.is_empty() {
                return Err(corrupt("indexed history event contains materialized rounds").into());
            }
            let summary = match event {
                log::Event::BranchCompleted { summary, .. } => Some(summary.as_str()),
                _ => None,
            };
            Ok((branch_id.clone(), summary))
        }
        _ => Err(corrupt("indexed history does not wrap a round event").into()),
    }
}

fn replay_indexed_rounds(
    dir: &openat::Dir,
    state: &mut SessionState,
    frontier: &mut records::SidecarFrontier,
    round_references: &[log::RoundReference],
    event: &Event,
) -> Result<Vec<log::SidecarAdvance>, log::ReplayError> {
    let (branch_id, completion_summary) = indexed_round_event(event)?;
    let branch_id_handle = log::round_archive::branch_handle(&branch_id);
    let position = state
        .branches
        .iter()
        .position(|record| record.branch_id == branch_id)
        .ok_or_else(|| corrupt("indexed round event names unknown branch"))?;
    let start: u64 = state.branches[position]
        .round_count
        .try_into()
        .map_err(|_| corrupt("indexed round count overflow"))?;
    let frontier_position = frontier
        .branches
        .iter()
        .position(|entry| entry.branch == branch_id_handle)
        .ok_or_else(|| corrupt("snapshot is missing a branch frontier"))?;
    let mut totals = RunningTotals::from(&state.branches[position]);
    let mut ids: std::collections::HashSet<String> =
        std::mem::take(&mut frontier.branches[frontier_position].tool_call_ids)
            .into_iter()
            .collect();
    validate_indexed_rounds(
        dir,
        IndexedRounds {
            branch_id: &branch_id,
            handle: branch_id_handle,
            start,
            completion_summary,
            references: round_references,
        },
        &mut ids,
        &mut totals,
    )?;
    let rounds = &mut frontier.branches[frontier_position].rounds;
    let mut advances = Vec::with_capacity(round_references.len());
    for reference in round_references {
        let before = rounds.clone();
        records::advance_round_frontier(branch_id_handle, rounds, reference.location)?;
        advances.push(log::SidecarAdvance::Round {
            reference: reference.clone(),
            before,
            after: rounds.clone(),
        });
    }
    let mut sorted_ids: Vec<String> = ids.into_iter().collect();
    sorted_ids.sort();
    frontier.branches[frontier_position].tool_call_ids = sorted_ids;
    // Replay state is discarded on any error, so this applies in place.
    apply_running_totals(state, position, totals)?;
    Ok(advances)
}

struct IndexedRounds<'a> {
    branch_id: &'a str,
    handle: records::RecordHandle,
    start: u64,
    completion_summary: Option<&'a str>,
    references: &'a [log::RoundReference],
}

fn validate_indexed_rounds(
    dir: &openat::Dir,
    rounds: IndexedRounds<'_>,
    ids: &mut std::collections::HashSet<String>,
    totals: &mut RunningTotals,
) -> Result<(), log::ReplayError> {
    let IndexedRounds {
        branch_id,
        handle: branch_id_handle,
        start,
        completion_summary,
        references: round_references,
    } = rounds;
    for (offset, reference) in round_references.iter().enumerate() {
        let ordinal = start
            .checked_add(offset as u64)
            .ok_or_else(|| corrupt("indexed round ordinal overflow"))?;
        if reference.branch_id != branch_id
            || reference.branch != branch_id_handle
            || reference.ordinal != ordinal
            || reference.location.handle
                != log::round_archive::round_handle(branch_id_handle, ordinal)
        {
            return Err(corrupt("indexed round reference identity is inconsistent").into());
        }
        let bytes =
            log::round_archive::read_round_at(dir, branch_id_handle, ordinal, reference.location)
                .map_err(log::ReplayError::Sidecar)?;
        let round: RoundRecord = serde_json::from_slice(&bytes)
            .map_err(|_| corrupt("indexed round payload is invalid"))?;
        let completed_final = completion_summary.is_some() && offset + 1 == round_references.len();
        validate_round(branch_id, &round, completed_final, ids, totals)?;
        if totals.tool_entry_count > crate::session::MAX_TOOL_ENTRIES {
            return Err(corrupt(&format!(
                "too many tool entries (limit {})",
                crate::session::MAX_TOOL_ENTRIES
            ))
            .into());
        }
    }
    if let Some(summary) = completion_summary {
        if totals.round_count == 0
            || totals.final_round_has_calls
            || totals.final_round_assistant_digest != assistant_digest(summary)
        {
            return Err(round_corrupt(
                branch_id,
                "completed summary disagrees with the final no-tool round",
            )
            .into());
        }
    }
    Ok(())
}

/// Applies one committed transaction in place. On error `state` may be
/// partly changed, so every caller applies to a candidate it discards on
/// failure: the writer clones once per append, and replay drops the whole
/// state it was rebuilding.
pub(super) fn apply_batch(state: &mut SessionState, batch: &EventBatch) -> Result<(), StoreError> {
    if batch.events.len() != 1 {
        return Err(corrupt(
            "a transaction must contain exactly one logical event",
        ));
    }
    apply_event(state, &batch.events[0])?;
    state.validate()
}

fn apply_event(state: &mut SessionState, event: &Event) -> Result<(), StoreError> {
    match event {
        Event::Provider {
            branch_id,
            owner,
            command,
            ..
        } => provider_event(state, branch_id, owner, command),
        Event::RenderContract {
            branch_id,
            owner,
            publication,
        } => publish_render(state, branch_id, owner, publication),
        Event::Telemetry {
            branch_id,
            owner,
            telemetry,
        } => {
            let branch = state
                .branches
                .iter_mut()
                .find(|b| &b.branch_id == branch_id)
                .ok_or_else(|| corrupt("telemetry names unknown branch"))?;
            if &branch.owner != owner || !telemetry.valid() {
                return Err(corrupt("invalid telemetry owner or payload"));
            }
            branch.telemetry = Some(*telemetry.clone());
            Ok(())
        }
        Event::BranchReserved {
            cwd,
            cwd_dev,
            cwd_ino,
            branch,
            next_branch_seq,
        } => reserve(state, cwd, *cwd_dev, *cwd_ino, branch, *next_branch_seq),
        Event::BranchReclaimed {
            branch_id,
            prompt,
            owner,
            reserved_at,
            lease_expiry,
        } => reclaim(state, branch_id, prompt, owner, *reserved_at, *lease_expiry),
        Event::StreamRetry {
            branch_id,
            owner,
            record,
        } => stream_retry(state, branch_id, owner, record),
        Event::LeaseRenewed {
            branch_id,
            owner,
            lease_expiry,
        } => renew(state, branch_id, owner, *lease_expiry),
        Event::Checkpoint {
            branch_id,
            owner,
            rounds,
            lease_expiry,
        } => checkpoint(state, branch_id, owner, rounds, *lease_expiry),
        Event::BranchCompleted {
            branch_id,
            owner,
            rounds,
            summary,
        } => complete(state, branch_id, owner, rounds, summary),
        Event::BranchFailed {
            branch_id,
            owner,
            rounds,
            error,
        } => fail(state, branch_id, owner, rounds, error),
        Event::IndexedHistory { .. } => Err(corrupt(
            "indexed history requires its committed sidecar adapter",
        )),
        Event::IndexedProvider { .. } => Err(corrupt(
            "indexed provider event requires its committed ledger adapter",
        )),
    }
}

fn reserve(
    state: &mut SessionState,
    cwd: &Option<String>,
    cwd_dev: u64,
    cwd_ino: u64,
    branch: &BranchRecord,
    next_branch_seq: u64,
) -> Result<(), StoreError> {
    if state
        .branches
        .iter()
        .any(|item| item.branch_id == branch.branch_id)
        || branch.lifecycle != Lifecycle::Pending
        || branch.round_count != 0
        || branch.tool_entry_count != 0
        || branch.assistant_bytes != 0
        || branch.argument_bytes != 0
        || branch.result_bytes != 0
        || branch.final_round_has_calls
        || branch.final_round_assistant_digest != [0; 32]
        || next_branch_seq
            != state
                .next_branch_seq
                .checked_add(1)
                .ok_or_else(|| corrupt("branch sequence overflow"))?
    {
        return Err(corrupt("branch reservation has an illegal source state"));
    }
    match (&state.cwd, cwd) {
        (None, Some(path)) if cwd_dev != 0 && cwd_ino != 0 => {
            state.cwd = Some(path.clone());
            state.cwd_dev = cwd_dev;
            state.cwd_ino = cwd_ino;
        }
        (Some(current), Some(path))
            if current == path && state.cwd_dev == cwd_dev && state.cwd_ino == cwd_ino => {}
        _ => return Err(corrupt("branch reservation has inconsistent cwd pinning")),
    }
    state.next_branch_seq = next_branch_seq;
    state.provider_epoch = state
        .provider_epoch
        .checked_add(1)
        .ok_or_else(|| corrupt("provider epoch overflow"))?;
    state.branches.push(branch.clone());
    Ok(())
}

fn pending<'a>(
    state: &'a mut SessionState,
    branch_id: &str,
    owner: &str,
) -> Result<&'a mut BranchRecord, StoreError> {
    let branch = state
        .branches
        .iter_mut()
        .find(|branch| branch.branch_id == branch_id)
        .ok_or_else(|| corrupt("transaction names an unknown branch"))?;
    if branch.lifecycle != Lifecycle::Pending || branch.owner != owner {
        return Err(corrupt("transaction has an illegal lifecycle or owner"));
    }
    Ok(branch)
}

fn reclaim(
    state: &mut SessionState,
    branch_id: &str,
    prompt: &str,
    owner: &str,
    reserved_at: u64,
    lease_expiry: u64,
) -> Result<(), StoreError> {
    state.provider_epoch = state
        .provider_epoch
        .checked_add(1)
        .ok_or_else(|| corrupt("provider epoch overflow"))?;
    let branch = state
        .branches
        .iter_mut()
        .find(|branch| branch.branch_id == branch_id)
        .ok_or_else(|| corrupt("reclaim names an unknown branch"))?;
    if branch.lifecycle != Lifecycle::Pending
        || branch.lease_expiry > reserved_at
        || owner.is_empty()
        || lease_expiry <= reserved_at
    {
        return Err(corrupt("branch reclaim has an illegal source state"));
    }
    branch.prompt = prompt.to_string();
    branch.digest = crate::limits::prompt_digest(prompt);
    branch.owner = owner.to_string();
    branch.reserved_at = reserved_at;
    branch.lease_expiry = lease_expiry;
    branch.telemetry = None;
    // Committed completions survive lease acquisition.

    branch.stream_retries.clear();
    branch.summary.clear();
    branch.error.clear();
    Ok(())
}

fn renew(
    state: &mut SessionState,
    branch_id: &str,
    owner: &str,
    lease_expiry: u64,
) -> Result<(), StoreError> {
    let branch = pending(state, branch_id, owner)?;
    if lease_expiry <= branch.reserved_at {
        return Err(corrupt("lease renewal has an invalid expiry"));
    }
    branch.lease_expiry = lease_expiry;
    Ok(())
}

#[derive(Clone, Copy)]
struct RunningTotals {
    round_count: usize,
    tool_entry_count: usize,
    assistant_bytes: usize,
    argument_bytes: usize,
    result_bytes: usize,
    final_round_has_calls: bool,
    final_round_assistant_digest: [u8; 32],
}

impl From<&BranchRecord> for RunningTotals {
    fn from(branch: &BranchRecord) -> Self {
        Self {
            round_count: branch.round_count,
            tool_entry_count: branch.tool_entry_count,
            assistant_bytes: branch.assistant_bytes,
            argument_bytes: branch.argument_bytes,
            result_bytes: branch.result_bytes,
            final_round_has_calls: branch.final_round_has_calls,
            final_round_assistant_digest: branch.final_round_assistant_digest,
        }
    }
}

fn assistant_digest(text: &str) -> [u8; 32] {
    Sha256::digest(text.as_bytes()).into()
}

fn round_corrupt(branch_id: &str, message: &str) -> StoreError {
    StoreError::Corrupt(format!("branch {branch_id}: {message}"))
}

fn checked_round_total(branch_id: &str, total: usize, amount: usize) -> Result<usize, StoreError> {
    total
        .checked_add(amount)
        .ok_or_else(|| round_corrupt(branch_id, "transcript byte count overflow"))
}

fn validate_round(
    branch_id: &str,
    round: &RoundRecord,
    completed_final: bool,
    ids: &mut std::collections::HashSet<String>,
    totals: &mut RunningTotals,
) -> Result<(), StoreError> {
    if let Some(state) = &round.continuation {
        state
            .validate(&[])
            .map_err(|error| round_corrupt(branch_id, error))?;
    }
    totals.assistant_bytes =
        checked_round_total(branch_id, totals.assistant_bytes, round.assistant.len())?;
    totals.assistant_bytes =
        checked_round_total(branch_id, totals.assistant_bytes, round.thinking.len())?;
    totals.assistant_bytes = checked_round_total(
        branch_id,
        totals.assistant_bytes,
        round.continuation.as_ref().map_or(0, |state| state.bytes()),
    )?;
    let mut mapped_bytes = round
        .assistant
        .len()
        .saturating_add(round.thinking.len())
        .saturating_add(round.continuation.as_ref().map_or(0, |state| state.bytes()));
    if mapped_bytes > crate::limits::MAX_RESPONSE_BYTES {
        return Err(round_corrupt(
            branch_id,
            "mapped response exceeds the model response byte cap",
        ));
    }
    for call in &round.calls {
        validate_tool_call(branch_id, call, ids)?;
        totals.tool_entry_count = totals
            .tool_entry_count
            .checked_add(1)
            .ok_or_else(|| round_corrupt(branch_id, "tool entry count overflow"))?;
        totals.argument_bytes =
            checked_round_total(branch_id, totals.argument_bytes, call.args.len())?;
        totals.result_bytes =
            checked_round_total(branch_id, totals.result_bytes, call.result.len())?;
        mapped_bytes = mapped_bytes
            .checked_add(call.id.len())
            .and_then(|total| total.checked_add(call.name.len()))
            .and_then(|total| total.checked_add(call.args.len()))
            .ok_or_else(|| round_corrupt(branch_id, "mapped response size overflow"))?;
        if mapped_bytes > crate::limits::MAX_RESPONSE_BYTES {
            return Err(round_corrupt(
                branch_id,
                "mapped response exceeds the model response byte cap",
            ));
        }
    }
    validate_transcript_caps(branch_id, totals)?;
    if round.calls.is_empty()
        && !completed_final
        && round.continuation.is_none()
        && round.thinking.is_empty()
    {
        return Err(round_corrupt(
            branch_id,
            "only a completed branch may have a final no-tool round",
        ));
    }
    totals.round_count = totals
        .round_count
        .checked_add(1)
        .ok_or_else(|| round_corrupt(branch_id, "round count overflow"))?;
    totals.final_round_has_calls = !round.calls.is_empty();
    totals.final_round_assistant_digest = assistant_digest(&round.assistant);
    Ok(())
}

fn validate_tool_call(
    branch_id: &str,
    call: &ToolCallRecord,
    ids: &mut std::collections::HashSet<String>,
) -> Result<(), StoreError> {
    if call.id.is_empty() || !ids.insert(call.id.clone()) {
        return Err(round_corrupt(branch_id, "empty or duplicate tool call id"));
    }
    if call.id.len() > crate::limits::MAX_TOOL_CALL_ID_BYTES {
        return Err(round_corrupt(
            branch_id,
            "tool call id exceeds its byte cap",
        ));
    }
    if call.name.len() > crate::limits::MAX_TOOL_NAME_BYTES {
        return Err(round_corrupt(branch_id, "tool name exceeds its byte cap"));
    }
    if !crate::tools::is_safe_tool_name(&call.name) {
        return Err(round_corrupt(branch_id, "invalid tool name identifier"));
    }
    if !crate::tools::is_known_tool_name(&call.name) && call.ok {
        return Err(round_corrupt(branch_id, "unknown tool name"));
    }
    let object = serde_json::from_str::<serde_json::Value>(&call.args)
        .map(|value| value.is_object())
        .unwrap_or(false);
    if !object {
        return Err(round_corrupt(
            branch_id,
            "tool call args are not a JSON object",
        ));
    }
    Ok(())
}

fn validate_transcript_caps(branch_id: &str, totals: &RunningTotals) -> Result<(), StoreError> {
    if totals.assistant_bytes > crate::limits::MAX_TURN_ASSISTANT_BYTES {
        return Err(round_corrupt(
            branch_id,
            "assistant text exceeds its byte cap",
        ));
    }
    if totals.argument_bytes > crate::limits::MAX_TURN_ARGS_BYTES {
        return Err(round_corrupt(
            branch_id,
            "tool arguments exceed their byte cap",
        ));
    }
    if totals.result_bytes > crate::limits::MAX_TURN_OUTPUT_BYTES {
        return Err(round_corrupt(
            branch_id,
            "tool results exceed their byte cap",
        ));
    }
    Ok(())
}

mod tool_ids;
pub(super) use tool_ids::validate_tool_id_suffix;

fn read_committed_tool_ids(
    round_count: u64,
    mut read_round: impl FnMut(u64) -> Result<Vec<u8>, StoreError>,
) -> Result<std::collections::HashSet<String>, StoreError> {
    let mut ids = std::collections::HashSet::new();
    for ordinal in 0..round_count {
        let bytes = read_round(ordinal)?;
        let round: RoundRecord = serde_json::from_slice(&bytes)
            .map_err(|_| corrupt("committed round payload is invalid"))?;
        for call in round.calls {
            if !ids.insert(call.id) {
                return Err(corrupt("duplicate tool call id in committed branch"));
            }
        }
    }
    Ok(ids)
}

fn append_rounds(
    state: &mut SessionState,
    branch_id: &str,
    rounds: &[RoundRecord],
    completion_summary: Option<&str>,
) -> Result<(), StoreError> {
    let position = state
        .branches
        .iter()
        .position(|branch| branch.branch_id == branch_id)
        .ok_or_else(|| corrupt("transaction names an unknown branch"))?;
    let branch = &state.branches[position];
    let mut totals = RunningTotals::from(branch);
    let mut ids = std::collections::HashSet::new();
    for (index, round) in rounds.iter().enumerate() {
        let completed_final = completion_summary.is_some() && index + 1 == rounds.len();
        validate_round(branch_id, round, completed_final, &mut ids, &mut totals)?;
        if totals.tool_entry_count > crate::session::MAX_TOOL_ENTRIES {
            return Err(corrupt(&format!(
                "too many tool entries (limit {})",
                crate::session::MAX_TOOL_ENTRIES
            )));
        }
    }
    if let Some(summary) = completion_summary {
        if totals.round_count == 0
            || totals.final_round_has_calls
            || totals.final_round_assistant_digest != assistant_digest(summary)
        {
            return Err(round_corrupt(
                branch_id,
                "completed summary disagrees with the final no-tool round",
            ));
        }
    }
    apply_running_totals(state, position, totals)
}

fn apply_running_totals(
    state: &mut SessionState,
    position: usize,
    totals: RunningTotals,
) -> Result<(), StoreError> {
    let branch = &state.branches[position];
    let added_entries = totals
        .tool_entry_count
        .checked_sub(branch.tool_entry_count)
        .ok_or_else(|| corrupt("branch tool entry total moved backwards"))?;
    let added_rounds = totals
        .round_count
        .checked_sub(branch.round_count)
        .ok_or_else(|| corrupt("branch round total moved backwards"))?;
    let session_round_total = state
        .round_count_total
        .checked_add(added_rounds)
        .ok_or_else(|| corrupt("session round total overflow"))?;
    let session_total = state
        .tool_entry_count
        .checked_add(added_entries)
        .ok_or_else(|| corrupt("session tool entry count overflow"))?;
    if session_total > crate::session::MAX_TOOL_ENTRIES {
        return Err(corrupt(&format!(
            "too many tool entries (limit {})",
            crate::session::MAX_TOOL_ENTRIES
        )));
    }
    state.tool_entry_count = session_total;
    state.round_count_total = session_round_total;
    let branch = &mut state.branches[position];
    branch.round_count = totals.round_count;
    branch.tool_entry_count = totals.tool_entry_count;
    branch.assistant_bytes = totals.assistant_bytes;
    branch.argument_bytes = totals.argument_bytes;
    branch.result_bytes = totals.result_bytes;
    branch.final_round_has_calls = totals.final_round_has_calls;
    branch.final_round_assistant_digest = totals.final_round_assistant_digest;
    Ok(())
}

fn checkpoint(
    state: &mut SessionState,
    branch_id: &str,
    owner: &str,
    rounds: &[RoundRecord],
    lease_expiry: u64,
) -> Result<(), StoreError> {
    let reserved_at = pending(state, branch_id, owner)?.reserved_at;
    if lease_expiry <= reserved_at {
        return Err(corrupt("checkpoint has an invalid lease expiry"));
    }
    append_rounds(state, branch_id, rounds, None)?;
    pending(state, branch_id, owner)?.lease_expiry = lease_expiry;
    Ok(())
}

fn complete(
    state: &mut SessionState,
    branch_id: &str,
    owner: &str,
    rounds: &[RoundRecord],
    summary: &str,
) -> Result<(), StoreError> {
    pending(state, branch_id, owner)?;
    append_rounds(state, branch_id, rounds, Some(summary))?;
    let branch = pending(state, branch_id, owner)?;
    branch.summary = summary.to_string();
    branch.lifecycle = Lifecycle::Completed;
    clear_lease(branch);
    Ok(())
}

fn fail(
    state: &mut SessionState,
    branch_id: &str,
    owner: &str,
    rounds: &[RoundRecord],
    error: &str,
) -> Result<(), StoreError> {
    pending(state, branch_id, owner)?;
    append_rounds(state, branch_id, rounds, None)?;
    let branch = pending(state, branch_id, owner)?;
    branch.error = error.to_string();
    branch.lifecycle = Lifecycle::Failed;
    clear_lease(branch);
    Ok(())
}

fn clear_lease(branch: &mut BranchRecord) {
    branch.reserved_at = 0;
    branch.lease_expiry = 0;
}

fn corrupt(message: &str) -> StoreError {
    StoreError::Corrupt(message.to_string())
}

fn publish_render(
    state: &mut SessionState,
    branch: &str,
    owner: &str,
    publication: &crate::context_gateway::RenderPublication,
) -> Result<(), StoreError> {
    pending(state, branch, owner)?;
    publication
        .validate()
        .map_err(|error| StoreError::Corrupt(error.to_string()))?;
    if state.render_contracts.last() != Some(publication) {
        state.render_contracts.push(publication.clone());
    }
    Ok(())
}

fn stream_retry(
    state: &mut SessionState,
    branch: &str,
    owner: &str,
    record: &StreamRetryRecord,
) -> Result<(), StoreError> {
    let branch = pending(state, branch, owner)?;
    super::stream_retry::validate(record)?;
    branch.stream_retries.push(record.clone());
    Ok(())
}

fn provider_event(
    state: &mut SessionState,
    branch: &str,
    owner: &str,
    command: &crate::context_gateway::Command,
) -> Result<(), StoreError> {
    use crate::context_gateway::Command;
    pending(state, branch, owner)?;
    match command {
        Command::Intent(intent)
            if intent.branch == branch
                && intent.owner == owner
                && intent.epoch == state.provider_epoch =>
        {
            Ok(())
        }
        Command::Recover { branch: target } if target == branch => Ok(()),
        Command::Stage { identity, .. }
        | Command::Admit { identity, .. }
        | Command::Reject { identity }
        | Command::Complete { identity, .. }
            if !identity.is_empty() =>
        {
            Ok(())
        }
        _ => Err(corrupt("provider intent has invalid owner or epoch")),
    }
}
