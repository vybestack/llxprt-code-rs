//! The log authenticates a root change and the boundaries needed to finish a
//! lagging publication. No conversation payload is required to replay it.
use super::*;
use log::{Event, RoundReference, SidecarAdvance};
use pages::corrupt;
use records::RoundFrontier;

#[derive(Clone, Serialize, Deserialize)]
pub(in crate::session) struct Change {
    root: directory::Root,
    provider: Option<ledger::LedgerReference>,
    rounds: Vec<RoundReference>,
    before: Option<RoundFrontier>,
}

fn tag(
    dir: &openat::Dir,
    session: &str,
    sequence: u64,
    previous: [u8; 16],
    change: &Change,
) -> Result<pages::Id, StoreError> {
    pages::authenticate(
        dir,
        b"journal commit v1",
        &(session, sequence, previous, change),
    )
}

pub(in crate::session) fn replay(
    dir: &openat::Dir,
    state: &SessionState,
    frontier: &mut SidecarFrontier,
    batch: &log::EventBatch,
    seq: u64,
    prev: [u8; 16],
) -> Result<Vec<SidecarAdvance>, StoreError> {
    let [Event::Commit {
        change,
        authentication,
    }] = batch.events.as_slice()
    else {
        return Err(corrupt());
    };
    if !keyed_digest::constant_time_eq(
        authentication,
        &tag(dir, &state.session_id, seq, prev, change)?,
    ) {
        return Err(corrupt());
    }
    let mut advances = Vec::new();
    if let Some(reference) = &change.provider {
        let before = frontier.ledger.clone();
        records::advance_ledger_frontier(&mut frontier.ledger, reference)?;
        advances.push(SidecarAdvance::Ledger {
            before,
            after: frontier.ledger.clone(),
            reference: reference.clone(),
        });
    }
    if let Some(mut before) = change.before.clone() {
        for reference in &change.rounds {
            let mut after = before.clone();
            records::advance_round_frontier(reference.branch, &mut after, reference.location)?;
            advances.push(SidecarAdvance::Round {
                before,
                after: after.clone(),
                reference: reference.clone(),
            });
            before = after;
        }
    }
    frontier.root = change.root.clone();
    Ok(advances)
}

fn target(event: &Event) -> Result<&str, StoreError> {
    match event {
        Event::BranchReserved { branch, .. } => Ok(&branch.branch_id),
        Event::Provider { branch_id, .. }
        | Event::BranchReclaimed { branch_id, .. }
        | Event::Checkpoint { branch_id, .. }
        | Event::BranchCompleted { branch_id, .. }
        | Event::BranchFailed { branch_id, .. }
        | Event::LeaseRenewed { branch_id, .. }
        | Event::Telemetry { branch_id, .. }
        | Event::RenderContract { branch_id, .. }
        | Event::StreamRetry { branch_id, .. } => Ok(branch_id),
        _ => Err(corrupt()),
    }
}

/// Move the targeted branch row, if any, out of the root into the working state. Returns
/// the replaced row's encoded size and tool entry count.
fn load_target(
    dir: &openat::Dir,
    state: &mut SessionState,
    (frontier, root): (&mut SidecarFrontier, &mut directory::Root<pages::Draft>),
    event: &Event,
    id: &str,
) -> Result<Option<(usize, usize)>, StoreError> {
    let Some(row) = root.get(dir, id)? else {
        return Ok(None);
    };
    let size = pages::encode(&row.branch)?.len() + 1;
    state.tool_entry_count = row.branch.tool_entry_count;
    state.round_count_total = row.branch.round_count;
    if !matches!(event, Event::Provider { .. } | Event::RenderContract { .. })
        && row.branch.lifecycle == Lifecycle::Pending
    {
        root.pending = root.pending.checked_sub(1).ok_or_else(corrupt)?;
    }
    state.branches.push(row.branch);
    frontier.branches.push(row.frontier);
    Ok(Some((size, state.tool_entry_count)))
}

fn reject_duplicate_calls(frontier: &SidecarFrontier, event: &Event) -> Result<(), StoreError> {
    if let Event::Checkpoint { rounds, .. }
    | Event::BranchCompleted { rounds, .. }
    | Event::BranchFailed { rounds, .. } = event
    {
        let prior = &frontier.branches[0].tool_call_ids;
        if rounds
            .iter()
            .flat_map(|r| &r.calls)
            .any(|c| prior.binary_search(&c.id).is_ok())
        {
            return Err(StoreError::Corrupt("duplicate tool call id".into()));
        }
    }
    Ok(())
}

/// Check a provider command against the index, bind its ledger reference and advance the
/// ledger frontier and provider index with it.
fn bind_provider(
    dir: &openat::Dir,
    (frontier, index): (&mut SidecarFrontier, &mut pages::Draft),
    epoch: u64,
    seq: u64,
    prev: [u8; 16],
    event: &Event,
) -> Result<Option<ledger::LedgerReference>, StoreError> {
    if let Event::Provider {
        branch_id,
        owner,
        command,
    } = event
    {
        provider_turn::index::check(dir, index, branch_id, owner, command)?;
    }
    let provider = bind_provider_ledger_reference(dir, &frontier.ledger, epoch, seq, prev, event)?;
    if let (Some(reference), Event::Provider { command, .. }) = (&provider, event) {
        records::advance_ledger_frontier(&mut frontier.ledger, reference)?;
        provider_turn::index::advance(dir, index, command, reference)?;
    }
    Ok(provider)
}

pub(super) fn prepare(
    dir: &openat::Dir,
    loaded: &mut LoadedStore,
    events: &[Event],
    seq: u64,
) -> Result<
    (
        log::EncodedFrame,
        Vec<RoundReference>,
        Option<ledger::LedgerReference>,
    ),
    StoreError,
> {
    let [event] = events else {
        return Err(corrupt());
    };
    let id = target(event)?;
    let prev = loaded.cursor.digest;
    let state = &mut loaded.state;
    let frontier = &mut loaded.sidecar_frontier;
    let epoch = state.provider_epoch;
    // The root changes only as a draft; the commit below authenticates its flushed form.
    let mut root = frontier.root.clone().draft();
    let old = load_target(dir, state, (frontier, &mut root), event, id)?;
    replay::apply_event(state, event)?;
    reject_duplicate_calls(frontier, event)?;
    let b = state.branches.first().ok_or_else(corrupt)?;
    state.validate_change(dir, &root, b)?;
    frontier.sync_branches(state)?;
    let before = frontier.branches.first().map(|entry| entry.rounds.clone());
    let rounds = bind_round_references(dir, frontier, event)?;
    let provider = bind_provider(dir, (frontier, &mut root.provider), epoch, seq, prev, event)?;
    advance_rounds(frontier, events, &rounds)?;
    validate_frontier(state, frontier)?;
    let branch = state.branches.pop().ok_or_else(corrupt)?;
    let entry = frontier.branches.pop().ok_or_else(corrupt)?;
    provider_turn::bound_calls::update(dir, &mut root.provider, &branch, event)?;
    if !matches!(event, Event::Provider { .. } | Event::RenderContract { .. }) {
        root.insert(
            dir,
            directory::Row {
                branch,
                frontier: entry,
            },
            old,
        )?;
    }
    state.tool_entry_count = 0;
    state.round_count_total = 0;
    frontier.root = root.flush(dir)?;
    frontier.root.check_size(state)?;
    if matches!(
        event,
        Event::BranchReserved { .. } | Event::BranchReclaimed { .. } | Event::RenderContract { .. }
    ) {
        frontier.root.control = Some(pages::seal(dir, state, 128 * 1024)?);
    }
    let change = Box::new(Change {
        root: frontier.root.clone(),
        provider: provider.clone(),
        before: before.filter(|_| !rounds.is_empty()),
        rounds: rounds.clone(),
    });
    let authentication = tag(dir, &state.session_id, seq, prev, &change)?;
    let frame = log::encode_frame(
        seq,
        prev,
        &[Event::Commit {
            change,
            authentication,
        }],
    )?;
    Ok((frame, rounds, provider))
}
