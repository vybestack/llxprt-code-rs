//! Snapshots, manifest publication, migration, recovery-set selection, and compaction.

use super::*;
mod read_only;
pub(in crate::session) mod recovery;
use log::{ReplayCursor, ReplayError, ReplayScan};
use provider_turn::ledger;
pub(crate) use read_only::persisted_version;
pub(super) use read_only::read_transcript;
use records::{LedgerFrontier, SidecarFrontier};
use serde::{Deserialize, Serialize};
use std::io::Write as _;
use std::os::fd::AsRawFd as _;
pub(crate) mod round_index;

const MANIFEST: &str = "session.manifest.json";
const MANIFEST_TEMP: &str = ".session.manifest.tmp";
const MAX_SNAPSHOT_BYTES: usize = MAX_SESSION_BYTES
    + 4096
    + 4 * 1024 * 1024
    + crate::session::MAX_TOOL_ENTRIES * (6 * crate::limits::MAX_TOOL_CALL_ID_BYTES + 3);

#[derive(Clone, Serialize, Deserialize)]
struct SnapshotFile {
    format_version: u32,
    base_seq: u64,
    last_seq: u64,
    last_frame_digest: [u8; 16],
    state: SessionState,
    sidecar_frontier: crate::session::records::SidecarFrontier,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct RecoverySet {
    // The current set records its snapshot base; sealing records its final end.
    ledger: LedgerFrontier,
    snapshot: String,
    snapshot_digest: String,
    base_seq: u64,
    last_seq: u64,
    segment: String,
    first_seq: u64,
    #[serde(default)]
    sealed_len: Option<u64>,
    #[serde(default)]
    sealed_digest: Option<String>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Manifest {
    format_version: u32,
    generation: u64,
    current: RecoverySet,
    previous: Option<RecoverySet>,
}

pub(super) struct LoadedStore {
    manifest: Manifest,
    pub state: SessionState,
    pub cursor: ReplayCursor,
    pub sidecar_frontier: crate::session::records::SidecarFrontier,
    segment_identity: (u64, u64),
    pub repaired_tail: bool,
}

pub(super) fn load_state(dir: &openat::Dir, session_id: &str) -> Result<LoadedStore, StoreError> {
    match read_manifest(dir)? {
        Some(manifest) => {
            match load_candidate(dir, &manifest, &manifest.current, true, Some(session_id)) {
                Ok(candidate) => finish_current(dir, candidate),
                Err(ReplayError::Candidate(error)) => {
                    recover_previous(dir, &manifest, session_id, error)
                }
                Err(ReplayError::Sidecar(error)) => Err(error),
            }
        }
        None => {
            let (state, frontier) = preflight_unpublished(dir, session_id)?;
            super::nonce_reservation::initialize(dir)?;
            let manifest = initial_manifest(dir, &state, &frontier, 0, [0; 16], None)?;
            let candidate =
                load_candidate(dir, &manifest, &manifest.current, true, Some(session_id))
                    .map_err(ReplayError::into_store)?;
            finish_current(dir, candidate)
        }
    }
}

pub(super) fn unpublished_state(
    dir: &openat::Dir,
    session_id: &str,
) -> Result<Option<SessionState>, StoreError> {
    if has_manifest(dir)? {
        return Ok(None);
    }
    preflight_unpublished(dir, session_id).map(|(state, _)| Some(state))
}

/// Refuses an existing session whose manifest is another format, touching nothing.
pub(super) fn refuse_other_format(config: &openat::Dir, session: &str) -> Result<(), StoreError> {
    use std::io::ErrorKind::NotFound;
    let sessions = match config.sub_dir("code-rs-sessions") {
        Ok(sessions) => sessions,
        Err(error) if error.kind() == NotFound => return Ok(()),
        Err(_) => {
            return Err(StoreError::Io(
                "open existing sessions directory failed".into(),
            ))
        }
    };
    match sessions.sub_dir(session) {
        Ok(dir) => preflight_format(&dir),
        Err(error) if error.kind() == NotFound => Ok(()),
        Err(_) => Err(StoreError::Io(
            "open existing session directory failed".into(),
        )),
    }
}

pub(super) fn has_manifest(dir: &openat::Dir) -> Result<bool, StoreError> {
    Ok(read_manifest(dir)?.is_some())
}

pub(super) fn require_manifest(dir: &openat::Dir) -> Result<(), StoreError> {
    if !has_manifest(dir)? {
        return Err(StoreError::Corrupt("session manifest is missing".into()));
    }
    Ok(())
}

fn preflight_unpublished(
    dir: &openat::Dir,
    session_id: &str,
) -> Result<(SessionState, SidecarFrontier), StoreError> {
    // A directory without a manifest is legitimate only before the
    // first persist (open creates the directory and its lock file).
    // State files beside a missing manifest belong to a session
    // written by an older build; the no-compat policy refuses them.
    if super::open_regular_at(dir, "session.json", libc::O_RDONLY, 0).is_ok()
        || super::open_regular_at(dir, "session.alt.json", libc::O_RDONLY, 0).is_ok()
    {
        return Err(StoreError::Corrupt(
            "no snapshot manifest: the session predates the slot format; start a new session"
                .into(),
        ));
    }
    let state = SessionState::empty(session_id);
    check_logical_read(&state)?;
    let frontier = SidecarFrontier::empty(&state);
    let cursor = ReplayCursor {
        seq: 0,
        offset: 0,
        digest: [0; 16],
        events: 0,
    };
    recovery::preflight(
        dir,
        &frontier,
        &frontier,
        &ReplayScan::at_cursor(cursor, 0),
        None,
        None,
        false,
    )?;
    Ok((state, frontier))
}

pub(super) fn replace_materialized(
    dir: &openat::Dir,
    state: &SessionState,
) -> Result<LoadedStore, StoreError> {
    let loaded = load_state(dir, &state.session_id)?;
    state.validate()?;
    check_logical_write(state)?;
    let mut frontier = remap_frontier(&loaded.state, state, &loaded.sidecar_frontier)?;
    let manifest = rotate(dir, &loaded, state, &mut frontier)?;
    finish_current(
        dir,
        load_candidate(
            dir,
            &manifest,
            &manifest.current,
            true,
            Some(&state.session_id),
        )
        .map_err(ReplayError::into_store)?,
    )
}

pub(super) fn catch_up(dir: &openat::Dir, loaded: &mut LoadedStore) -> Result<(), StoreError> {
    let manifest = read_manifest(dir)?
        .ok_or_else(|| StoreError::Corrupt("session manifest disappeared".into()))?;
    if manifest != loaded.manifest {
        *loaded = load_state(dir, &loaded.state.session_id)?;
        return Ok(());
    }
    let mut file = open_segment(dir, &manifest.current)?;
    if log::identity(&file)? != loaded.segment_identity {
        *loaded = load_state(dir, &loaded.state.session_id)?;
        return Ok(());
    }
    let len = file
        .metadata()
        .map_err(|_| StoreError::Io("stat active session segment failed".into()))?
        .len();
    let base = &loaded.sidecar_frontier;
    let active = Some((manifest.current.segment.as_str(), loaded.segment_identity));
    if len < loaded.cursor.offset {
        return Err(StoreError::Corrupt(
            "session segment shrank below its verified cursor".into(),
        ));
    }
    if len == loaded.cursor.offset {
        let scan = ReplayScan::at_cursor(loaded.cursor, len);
        let plan = recovery::preflight(dir, base, base, &scan, active, Some(&manifest), false)?;
        loaded.repaired_tail |= plan.apply(dir)?;
        return Ok(());
    }
    let mut state = loaded.state.clone();
    let mut proved = base.clone();
    let scan = match log::scan(dir, &mut file, &mut state, &mut proved, loaded.cursor, true) {
        Ok(scan) => scan,
        Err(ReplayError::Candidate(error @ StoreError::Corrupt(_))) => {
            *loaded = recover_previous(dir, &manifest, &loaded.state.session_id, error)?;
            return Ok(());
        }
        Err(error) => return Err(error.into_store()),
    };
    validate_frontier(&state, &proved)?;
    let plan = recovery::preflight(dir, base, &proved, &scan, active, Some(&manifest), false)?;
    if plan.needs_durability_confirmation() {
        let mut active = ActiveReplay {
            dir,
            manifest: &manifest,
            segment: &mut file,
            identity: loaded.segment_identity,
        };
        active.confirm_replay_durability(base, &scan, &proved, &plan, || {
            Ok((loaded.state.clone(), loaded.cursor))
        })?;
    }
    let repaired = plan.apply(dir)?;
    loaded.state = state;
    loaded.sidecar_frontier = proved;
    loaded.cursor = scan.cursor;
    loaded.repaired_tail |= repaired;
    Ok(())
}

pub(super) fn append(
    dir: &openat::Dir,
    mut loaded: LoadedStore,
    events: Vec<log::Event>,
) -> Result<LoadedStore, StoreError> {
    append_inner(dir, &mut loaded, events)?;
    Ok(loaded)
}

fn append_inner(
    dir: &openat::Dir,
    loaded: &mut LoadedStore,
    events: Vec<log::Event>,
) -> Result<(), StoreError> {
    catch_up(dir, loaded)?;
    let seq = loaded
        .cursor
        .seq
        .checked_add(1)
        .ok_or_else(|| StoreError::Corrupt("session sequence overflow".into()))?;
    let previous_digest = loaded.cursor.digest;
    let provider_epoch = loaded.state.provider_epoch;
    let logical_frame = log::encode_frame(seq, previous_digest, &events)?;
    replay::apply_batch(&mut loaded.state, &logical_frame.batch)?;
    check_logical_write(&loaded.state)?;
    let (stored_events, round_references) =
        bind_round_references(dir, &loaded.sidecar_frontier, seq, previous_digest, &events)?;
    let (stored_events, provider_reference) = bind_provider_ledger_reference(
        dir,
        &loaded.sidecar_frontier.ledger,
        provider_epoch,
        seq,
        previous_digest,
        &stored_events,
    )?;
    loaded.sidecar_frontier.sync_branches(&loaded.state)?;
    if let Some(reference) = &provider_reference {
        crate::session::records::advance_ledger_frontier(
            &mut loaded.sidecar_frontier.ledger,
            reference,
        )?;
    }
    advance_rounds(&mut loaded.sidecar_frontier, &events, &round_references)?;
    let frame = log::encode_frame(seq, previous_digest, &stored_events)?;
    commit_frame(dir, loaded, &frame, seq)?;
    for reference in &round_references {
        log::round_archive::publish_staged_round(
            dir,
            reference.branch,
            reference.ordinal,
            reference.location,
        )
        .map_err(|error| {
            StoreError::CommittedMaintenance(format!(
                "round archive head publication failed after log commit: {error}"
            ))
        })?;
    }
    if let Some(reference) = &provider_reference {
        provider_turn::ledger::publish_staged(dir, reference).map_err(|error| {
            StoreError::CommittedMaintenance(format!(
                "provider ledger manifest publication failed after log commit: {error}"
            ))
        })?;
    }
    if loaded.cursor.offset >= log::SEGMENT_BYTE_THRESHOLD
        || loaded.cursor.events >= log::EVENT_THRESHOLD
    {
        compact(dir, loaded).map_err(|error| {
            StoreError::CommittedMaintenance(format!("snapshot rotation failed: {error}"))
        })?;
    }
    Ok(())
}

fn advance_rounds(
    sidecar_frontier: &mut SidecarFrontier,
    events: &[log::Event],
    round_references: &[log::RoundReference],
) -> Result<(), StoreError> {
    if let Some(reference) = round_references.first() {
        let frontier = sidecar_frontier
            .branches
            .iter_mut()
            .find(|branch| branch.branch == reference.branch)
            .ok_or_else(|| StoreError::Corrupt("round reference has no branch frontier".into()))?;
        let rounds = match &events[0] {
            log::Event::Checkpoint { rounds, .. }
            | log::Event::BranchCompleted { rounds, .. }
            | log::Event::BranchFailed { rounds, .. } => rounds,
            _ => unreachable!("round references were bound only for round events"),
        };
        for (round, reference) in rounds.iter().zip(round_references) {
            crate::session::records::advance_round_frontier(
                reference.branch,
                &mut frontier.rounds,
                reference.location,
            )?;
            frontier
                .tool_call_ids
                .extend(round.calls.iter().map(|call| call.id.clone()));
        }
        frontier.tool_call_ids.sort();
    }
    Ok(())
}

fn commit_frame(
    dir: &openat::Dir,
    loaded: &mut LoadedStore,
    frame: &log::EncodedFrame,
    seq: u64,
) -> Result<(), StoreError> {
    let offset = loaded
        .cursor
        .offset
        .checked_add(frame.bytes.len() as u64)
        .ok_or_else(|| StoreError::Corrupt("session segment offset overflow".into()))?;
    let event_count = loaded
        .cursor
        .events
        .checked_add(1)
        .ok_or_else(|| StoreError::Corrupt("session event count overflow".into()))?;
    log::append_frame(
        dir,
        &loaded.manifest.current.segment,
        loaded.cursor.offset,
        frame,
    )?;
    loaded.cursor.seq = seq;
    loaded.cursor.offset = offset;
    loaded.cursor.digest = frame.digest;
    loaded.cursor.events = event_count;
    Ok(())
}

fn bind_round_references(
    dir: &openat::Dir,
    frontier: &SidecarFrontier,
    sequence: u64,
    previous_digest: [u8; log::DIGEST_LEN],
    events: &[log::Event],
) -> Result<(Vec<log::Event>, Vec<log::RoundReference>), StoreError> {
    if events.len() != 1 {
        return Err(StoreError::Corrupt(
            "a transaction must contain exactly one logical event".into(),
        ));
    }
    let mut event = events[0].clone();
    let (branch_id, rounds) = match &mut event {
        log::Event::Checkpoint {
            branch_id, rounds, ..
        }
        | log::Event::BranchCompleted {
            branch_id, rounds, ..
        }
        | log::Event::BranchFailed {
            branch_id, rounds, ..
        } => (branch_id.clone(), rounds),
        log::Event::IndexedHistory { .. } | log::Event::IndexedProvider { .. } => {
            return Err(StoreError::Corrupt(
                "indexed event cannot be nested in a logical event".into(),
            ));
        }
        _ => return Ok((vec![event], Vec::new())),
    };
    let branch = log::round_archive::branch_handle(&branch_id);
    let checked = frontier
        .branches
        .iter()
        .find(|entry| entry.branch == branch)
        .ok_or_else(|| StoreError::Corrupt("round event names unknown branch".into()))?;
    log::round_archive::check_staging_head(dir, branch, &checked.rounds)?;
    let mut references = Vec::with_capacity(rounds.len());
    let first = checked.rounds.round_count;
    for (offset, round) in rounds.iter().enumerate() {
        let ordinal = first
            .checked_add(offset as u64)
            .ok_or_else(|| StoreError::Corrupt("round ordinal overflow".into()))?;
        let payload = serde_json::to_vec(round)
            .map_err(|error| StoreError::Corrupt(format!("serialize indexed round: {error}")))?;
        let location = log::round_archive::stage_round(
            dir,
            branch,
            ordinal,
            log::round_archive::round_handle(branch, ordinal),
            &payload,
        )?;
        references.push(log::RoundReference {
            branch_id: branch_id.clone(),
            branch,
            ordinal,
            location,
        });
    }
    rounds.clear();
    Ok((
        vec![log::Event::IndexedHistory {
            sequence,
            previous_digest,
            round_references: references.clone(),
            event: Box::new(event),
        }],
        references,
    ))
}

fn bind_provider_ledger_reference(
    dir: &openat::Dir,
    expected: &records::LedgerFrontier,
    provider_epoch: u64,
    sequence: u64,
    previous_digest: [u8; log::DIGEST_LEN],
    events: &[log::Event],
) -> Result<
    (
        Vec<log::Event>,
        Option<provider_turn::ledger::LedgerReference>,
    ),
    StoreError,
> {
    if events.len() != 1 {
        return Err(StoreError::Corrupt(
            "a transaction must contain exactly one logical event".into(),
        ));
    }
    let event = events[0].clone();
    let log::Event::Provider {
        branch_id,
        owner,
        command,
    } = &event
    else {
        return Ok((vec![event], None));
    };
    let epoch = match command {
        crate::context_gateway::Command::Intent(intent) => intent.epoch,
        _ => provider_epoch,
    };
    let mut transaction_bytes = b"llxprt-provider-ledger-transaction-v1".to_vec();
    transaction_bytes.extend_from_slice(&sequence.to_le_bytes());
    transaction_bytes.extend_from_slice(&previous_digest);
    let transaction_id =
        provider_turn::ledger::TransactionId(log::digest_prefix(&transaction_bytes));
    let mut lease_bytes = b"llxprt-provider-ledger-lease-v1".to_vec();
    lease_bytes.extend_from_slice(branch_id.as_bytes());
    lease_bytes.push(0);
    lease_bytes.extend_from_slice(owner.as_bytes());
    lease_bytes.extend_from_slice(&epoch.to_le_bytes());
    let lease_id = provider_turn::ledger::LeaseId(log::digest_prefix(&lease_bytes));
    let entry = provider_turn::ledger::LedgerEntry {
        transaction_id,
        lease_id,
        branch: branch_id.clone(),
        owner: owner.clone(),
        epoch,
        command: command.clone(),
    };
    let reference = provider_turn::ledger::stage(dir, &entry, expected)?;
    Ok((
        vec![log::Event::IndexedProvider {
            sequence,
            previous_digest,
            ledger_reference: reference.clone(),
            branch_id: branch_id.clone(),
            owner: owner.clone(),
        }],
        Some(reference),
    ))
}

mod sets;
#[cfg(test)]
pub(super) use sets::test_initial_manifest;
use sets::*;

mod artifacts;
use artifacts::*;

#[cfg(test)]
mod tests;
