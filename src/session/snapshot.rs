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
#[allow(dead_code)] // Parallel index persistence is consumed at the later writer cutover.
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
            let manifest = initial_manifest(dir, &state, &frontier, 0, [0; 16], None)?;
            let candidate =
                load_candidate(dir, &manifest, &manifest.current, true, Some(session_id))
                    .map_err(ReplayError::into_store)?;
            finish_current(dir, candidate)
        }
    }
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
    if let Some(reference) = round_references.first() {
        let frontier = loaded
            .sidecar_frontier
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
        for (round, reference) in rounds.iter().zip(&round_references) {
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
    let frame = log::encode_frame(seq, previous_digest, &stored_events)?;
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
        &frame,
    )?;
    loaded.cursor.seq = seq;
    loaded.cursor.offset = offset;
    loaded.cursor.digest = frame.digest;
    loaded.cursor.events = event_count;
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

fn recover_previous(
    dir: &openat::Dir,
    manifest: &Manifest,
    session_id: &str,
    current_error: StoreError,
) -> Result<LoadedStore, StoreError> {
    let Some(previous) = manifest.previous.as_ref() else {
        return Err(current_error);
    };
    let mut loaded = load_retained(dir, manifest, previous, session_id, current_error)?;
    let manifest = initial_manifest(
        dir,
        &loaded.state,
        &loaded.sidecar_frontier,
        loaded.cursor.seq,
        loaded.cursor.digest,
        Some(previous.clone()),
    )?;
    loaded.segment_identity = log::identity(&open_segment(dir, &manifest.current)?)?;
    loaded.manifest = manifest;
    loaded.cursor.offset = 0;
    loaded.cursor.events = 0;
    Ok(loaded)
}

fn load_retained(
    dir: &openat::Dir,
    manifest: &Manifest,
    previous: &RecoverySet,
    session_id: &str,
    current_error: StoreError,
) -> Result<LoadedStore, StoreError> {
    let candidate = match load_candidate(dir, manifest, previous, false, Some(session_id)) {
        Ok(candidate) => candidate,
        Err(ReplayError::Candidate(previous_error)) => {
            return Err(combined_recovery_error(current_error, previous_error))
        }
        Err(ReplayError::Sidecar(error)) => {
            return Err(retained_sidecar_error(current_error, error))
        }
    };
    if let Err(error) = recovery::preflight(
        dir,
        &candidate.base,
        &candidate.loaded.sidecar_frontier,
        &candidate.scan,
        None,
        Some(manifest),
        true,
    ) {
        return Err(retained_sidecar_error(current_error, error));
    }
    let check_ledgers = || {
        let retained = &candidate.loaded.sidecar_frontier.ledger;
        if *retained != previous.ledger {
            return Err(StoreError::Corrupt(
                "sealed provider ledger frontier mismatch".into(),
            ));
        }
        let current = &manifest.current.ledger;
        ledger::inspect_frontier(dir, current, current, &[], true)?;
        ledger::audit(dir, retained.generation)?;
        if current.generation != retained.generation {
            ledger::audit(dir, current.generation)?;
        }
        Ok(())
    };
    check_ledgers().map_err(|error| retained_sidecar_error(current_error, error))?;
    Ok(candidate.loaded)
}

fn retained_sidecar_error(current: StoreError, error: StoreError) -> StoreError {
    match error {
        StoreError::Corrupt(_) => StoreError::Corrupt(format!(
            "current recovery set failed ({current}); retained sidecar validation failed ({error})"
        )),
        error => combined_recovery_error(current, error),
    }
}

fn combined_recovery_error(current: StoreError, previous: StoreError) -> StoreError {
    let io = matches!(&current, StoreError::Io(_)) || matches!(&previous, StoreError::Io(_));
    let message = format!(
        "current recovery set failed ({current}); retained recovery set failed ({previous})"
    );
    if io {
        StoreError::Io(message)
    } else {
        StoreError::Corrupt(message)
    }
}

fn seal_current(dir: &openat::Dir, loaded: &LoadedStore) -> Result<RecoverySet, StoreError> {
    let mut sealed = loaded.manifest.current.clone();
    let bytes = read_artifact(
        dir,
        &sealed.segment,
        log::SEGMENT_BYTE_THRESHOLD as usize + MAX_SESSION_BYTES + 4096,
    )?;
    if bytes.len() as u64 != loaded.cursor.offset {
        return Err(StoreError::Corrupt(
            "active session segment length is inconsistent".into(),
        ));
    }
    sealed.last_seq = loaded.cursor.seq;
    sealed.ledger = loaded.sidecar_frontier.ledger.clone();
    sealed.sealed_len = Some(bytes.len() as u64);
    sealed.sealed_digest = Some(log::full_digest(&bytes));
    Ok(sealed)
}

#[cfg(test)]
pub(super) fn test_initial_manifest(
    dir: &openat::Dir,
    state: &SessionState,
) -> Result<(), StoreError> {
    initial_manifest(
        dir,
        state,
        &crate::session::records::SidecarFrontier::empty(state),
        0,
        [0; 16],
        None,
    )
    .map(|_| ())
}

fn initial_manifest(
    dir: &openat::Dir,
    state: &SessionState,
    sidecar_frontier: &crate::session::records::SidecarFrontier,
    seq: u64,
    frame_digest: [u8; 16],
    previous: Option<RecoverySet>,
) -> Result<Manifest, StoreError> {
    state.validate()?;
    check_logical_write(state)?;
    validate_frontier(state, sidecar_frontier)?;
    let generation = match read_manifest(dir)? {
        Some(value) => value
            .generation
            .checked_add(1)
            .ok_or_else(|| StoreError::Corrupt("manifest generation overflow".into()))?,
        None => 0,
    };
    publish_set(
        dir,
        state,
        sidecar_frontier,
        seq,
        frame_digest,
        previous,
        generation,
    )
}

fn publish_set(
    dir: &openat::Dir,
    state: &SessionState,
    sidecar_frontier: &SidecarFrontier,
    seq: u64,
    frame_digest: [u8; 16],
    previous: Option<RecoverySet>,
    generation: u64,
) -> Result<Manifest, StoreError> {
    let snapshot = format!("snapshot-{generation}-{seq}.json");
    let segment = format!("segment-{generation}-{}.log", seq.saturating_add(1));
    if let Some(installed) = read_manifest(dir)? {
        for set in std::iter::once(&installed.current).chain(installed.previous.iter()) {
            if [&set.segment, &set.snapshot]
                .iter()
                .any(|name| **name == segment || **name == snapshot)
            {
                return Err(StoreError::Corrupt(
                    "new session set aliases an installed artifact".into(),
                ));
            }
        }
    }
    let snapshot_digest =
        write_snapshot(dir, &snapshot, state, sidecar_frontier, seq, frame_digest)?;
    create_empty(dir, &segment)?;
    let current = RecoverySet {
        ledger: sidecar_frontier.ledger.clone(),
        snapshot,
        snapshot_digest,
        base_seq: seq,
        last_seq: seq,
        segment,
        first_seq: seq.saturating_add(1),
        sealed_len: None,
        sealed_digest: None,
    };
    let manifest = Manifest {
        format_version: log::FORMAT_VERSION,
        generation,
        current,
        previous,
    };
    publish_manifest(dir, &manifest)?;
    Ok(manifest)
}

fn rotate(
    dir: &openat::Dir,
    loaded: &LoadedStore,
    state: &SessionState,
    frontier: &mut SidecarFrontier,
) -> Result<Manifest, StoreError> {
    let previous = seal_current(dir, loaded)?;
    let generation = loaded
        .manifest
        .generation
        .checked_add(1)
        .ok_or_else(|| StoreError::Corrupt("manifest generation overflow".into()))?;
    frontier.ledger = ledger::stage_generation(dir, &previous.ledger, generation)?;
    let manifest = publish_set(
        dir,
        state,
        frontier,
        loaded.cursor.seq,
        loaded.cursor.digest,
        Some(previous),
        generation,
    )?;
    if let Some(old) = &loaded.manifest.previous {
        remove_set(dir, old, &manifest)?;
    }
    Ok(manifest)
}

fn compact(dir: &openat::Dir, loaded: &mut LoadedStore) -> Result<(), StoreError> {
    loaded.state.validate()?;
    check_logical_write(&loaded.state)?;
    let mut frontier = loaded.sidecar_frontier.clone();
    let manifest = rotate(dir, loaded, &loaded.state, &mut frontier)?;
    *loaded = finish_current(
        dir,
        load_candidate(
            dir,
            &manifest,
            &manifest.current,
            true,
            Some(&loaded.state.session_id),
        )
        .map_err(ReplayError::into_store)?,
    )?;
    Ok(())
}

struct ScannedCandidate {
    loaded: LoadedStore,
    base: SidecarFrontier,
    scan: ReplayScan,
    segment: std::fs::File,
}

#[cfg(test)]
fn load_set(
    dir: &openat::Dir,
    manifest: &Manifest,
    set: &RecoverySet,
    active: bool,
) -> Result<LoadedStore, StoreError> {
    let candidate =
        load_candidate(dir, manifest, set, active, None).map_err(ReplayError::into_store)?;
    if active {
        finish_current(dir, candidate)
    } else {
        Ok(candidate.loaded)
    }
}

fn finish_current(
    dir: &openat::Dir,
    mut candidate: ScannedCandidate,
) -> Result<LoadedStore, StoreError> {
    let loaded = &mut candidate.loaded;
    let plan = recovery::preflight(
        dir,
        &candidate.base,
        &loaded.sidecar_frontier,
        &candidate.scan,
        Some((&loaded.manifest.current.segment, loaded.segment_identity)),
        Some(&loaded.manifest),
        false,
    )?;
    if plan.needs_durability_confirmation() {
        let mut active = ActiveReplay {
            dir,
            manifest: &loaded.manifest,
            segment: &mut candidate.segment,
            identity: loaded.segment_identity,
        };
        active.confirm_replay_durability(
            &candidate.base,
            &candidate.scan,
            &loaded.sidecar_frontier,
            &plan,
            || {
                let (state, _, cursor) = read_snapshot_base(
                    dir,
                    &loaded.manifest.current,
                    Some(&loaded.state.session_id),
                )?;
                Ok((state, cursor))
            },
        )?;
    }
    loaded.repaired_tail = plan.apply(dir)?;
    Ok(candidate.loaded)
}

fn load_candidate(
    dir: &openat::Dir,
    manifest: &Manifest,
    set: &RecoverySet,
    active: bool,
    session_id: Option<&str>,
) -> Result<ScannedCandidate, ReplayError> {
    if manifest.format_version != log::FORMAT_VERSION || set.base_seq != set.last_seq && active {
        return Err(
            StoreError::Corrupt("unsupported or inconsistent session manifest".into()).into(),
        );
    }
    let (mut state, base, base_cursor) = read_snapshot_base(dir, set, session_id)?;
    if base.ledger.generation != set.ledger.generation || (active && base.ledger != set.ledger) {
        return Err(ReplayError::Sidecar(StoreError::Corrupt(
            "snapshot ledger checkpoint disagrees with session manifest".into(),
        )));
    }
    let mut sidecar_frontier = base.clone();
    let mut segment = open_segment(dir, set)?;
    if let (Some(length), Some(digest)) = (set.sealed_len, set.sealed_digest.as_ref()) {
        let bytes = read_artifact(
            dir,
            &set.segment,
            log::SEGMENT_BYTE_THRESHOLD as usize + MAX_SESSION_BYTES + 4096,
        )?;
        if bytes.len() as u64 != length || log::full_digest(&bytes) != *digest {
            return Err(
                StoreError::Corrupt("sealed session segment digest mismatch".into()).into(),
            );
        }
    } else if !active {
        return Err(StoreError::Corrupt("retained session segment is not sealed".into()).into());
    }
    let identity = log::identity(&segment)?;
    let scan = log::scan(
        dir,
        &mut segment,
        &mut state,
        &mut sidecar_frontier,
        base_cursor,
        active,
    )?;
    validate_frontier(&state, &sidecar_frontier)?;
    let cursor = scan.cursor;
    if !active && cursor.seq != set.last_seq {
        return Err(
            StoreError::Corrupt("retained session segment sequence mismatch".into()).into(),
        );
    }
    Ok(ScannedCandidate {
        loaded: LoadedStore {
            manifest: manifest.clone(),
            state,
            cursor,
            sidecar_frontier,
            segment_identity: identity,
            repaired_tail: false,
        },
        base,
        scan,
        segment,
    })
}

struct ActiveReplay<'a> {
    dir: &'a openat::Dir,
    manifest: &'a Manifest,
    segment: &'a mut std::fs::File,
    identity: (u64, u64),
}

impl ActiveReplay<'_> {
    fn confirm_replay_durability(
        &mut self,
        base: &SidecarFrontier,
        scan: &ReplayScan,
        proved: &SidecarFrontier,
        plan: &recovery::RepairPlan<'_>,
        trusted_base: impl FnOnce() -> Result<(SessionState, ReplayCursor), StoreError>,
    ) -> Result<(), StoreError> {
        let observed = recovery::FileEvidence {
            identity: self.identity,
            len: scan.observed_len,
        };
        self.check_active(&observed)?;
        log::sync_for_recovery(self.segment)?;
        self.check_active(&observed)?;

        let (mut state, cursor) = trusted_base()?;
        let mut confirmed = base.clone();
        let rescanned = log::scan(
            self.dir,
            self.segment,
            &mut state,
            &mut confirmed,
            cursor,
            true,
        )
        .map_err(ReplayError::into_store)?;
        validate_frontier(&state, &confirmed)?;
        if &rescanned != scan || &confirmed != proved {
            return Err(StoreError::Corrupt(
                "session replay changed during recovery sync".into(),
            ));
        }
        let checked = recovery::preflight(
            self.dir,
            base,
            &confirmed,
            &rescanned,
            Some((&self.manifest.current.segment, self.identity)),
            Some(self.manifest),
            false,
        )?;
        if &checked != plan {
            return Err(StoreError::Corrupt(
                "session repair plan changed during recovery sync".into(),
            ));
        }
        self.check_active(&observed)
    }

    fn check_active(&self, observed: &recovery::FileEvidence) -> Result<(), StoreError> {
        if read_manifest(self.dir)?.as_ref() != Some(self.manifest) {
            return Err(StoreError::Corrupt(
                "session manifest changed during recovery sync".into(),
            ));
        }
        observed.open_checked(self.dir, &self.manifest.current.segment, libc::O_RDONLY)?;
        if recovery::FileEvidence::read(self.segment)? != *observed {
            return Err(StoreError::Io(
                "active session segment changed during recovery sync".into(),
            ));
        }
        Ok(())
    }
}

fn read_snapshot_base(
    dir: &openat::Dir,
    set: &RecoverySet,
    session_id: Option<&str>,
) -> Result<(SessionState, SidecarFrontier, ReplayCursor), StoreError> {
    let snapshot_bytes = read_artifact(dir, &set.snapshot, MAX_SNAPSHOT_BYTES)?;
    if log::full_digest(&snapshot_bytes) != set.snapshot_digest {
        return Err(StoreError::Corrupt(
            "session snapshot digest mismatch".into(),
        ));
    }
    let snapshot: SnapshotFile = serde_json::from_slice(&snapshot_bytes)
        .map_err(|_| StoreError::Corrupt("session snapshot is invalid".into()))?;
    if snapshot.format_version != log::FORMAT_VERSION
        || snapshot.base_seq != set.base_seq
        || snapshot.last_seq != set.base_seq
    {
        return Err(StoreError::Corrupt(
            "session snapshot metadata is inconsistent".into(),
        ));
    }
    let mut state = snapshot.state;
    if session_id.is_some_and(|expected| state.session_id != expected) {
        return Err(StoreError::Corrupt("session id mismatch".into()));
    }
    let base = snapshot.sidecar_frontier;
    validate_frontier(&state, &base)?;
    state.restore_round_count_total()?;
    check_logical_read(&state)?;
    let cursor = ReplayCursor {
        seq: snapshot.last_seq,
        offset: 0,
        digest: snapshot.last_frame_digest,
        events: 0,
    };
    Ok((state, base, cursor))
}

fn open_segment(dir: &openat::Dir, set: &RecoverySet) -> Result<std::fs::File, StoreError> {
    super::open_regular_at(dir, &set.segment, libc::O_RDONLY, 0).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            StoreError::Corrupt("session segment is missing".into())
        } else {
            StoreError::Io("open session segment safely failed".into())
        }
    })
}

fn write_snapshot(
    dir: &openat::Dir,
    name: &str,
    state: &SessionState,
    sidecar_frontier: &crate::session::records::SidecarFrontier,
    seq: u64,
    digest: [u8; 16],
) -> Result<String, StoreError> {
    state.validate()?;
    check_logical_write(state)?;
    validate_frontier(state, sidecar_frontier)?;
    let value = SnapshotFile {
        format_version: log::FORMAT_VERSION,
        base_seq: seq,
        last_seq: seq,
        last_frame_digest: digest,
        state: state.clone(),
        sidecar_frontier: sidecar_frontier.clone(),
    };
    let bytes = serde_json::to_vec(&value)
        .map_err(|error| StoreError::Corrupt(format!("serialize snapshot: {error}")))?;
    if bytes.len() > MAX_SNAPSHOT_BYTES {
        return Err(StoreError::Invalid(
            "session snapshot exceeds its byte cap".into(),
        ));
    }
    let temp = format!(".{name}.tmp");
    write_temp_rename(dir, &temp, name, &bytes)?;
    Ok(log::full_digest(&bytes))
}

fn publish_manifest(dir: &openat::Dir, manifest: &Manifest) -> Result<(), StoreError> {
    let bytes = serde_json::to_vec(manifest)
        .map_err(|error| StoreError::Corrupt(format!("serialize manifest: {error}")))?;
    write_temp_rename(dir, MANIFEST_TEMP, MANIFEST, &bytes)
}

fn write_temp_rename(
    dir: &openat::Dir,
    temp: &str,
    name: &str,
    bytes: &[u8],
) -> Result<(), StoreError> {
    let _ = dir.remove_file(temp);
    let mut file = super::open_regular_at(
        dir,
        temp,
        libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
        0o600,
    )
    .map_err(|_| StoreError::Io("create session artifact temporary failed".into()))?;
    super::fchmod(file.as_raw_fd(), 0o600)?;
    file.write_all(bytes)
        .map_err(|_| StoreError::Io("write session artifact failed".into()))?;
    crate::telemetry::store_io::artifact(name, bytes.len(), true);
    file.sync_all()
        .map_err(|_| StoreError::Io("sync session artifact failed".into()))?;
    dir.local_rename(temp, name)
        .map_err(|_| StoreError::Io("publish session artifact failed".into()))?;
    sync_dir(dir)?;
    let installed = super::open_regular_at(dir, name, libc::O_RDONLY, 0)
        .map_err(|_| StoreError::InstalledDurabilityUnknown)?;
    if !super::same_file_identity(&file, &installed)? {
        return Err(StoreError::InstalledDurabilityUnknown);
    }
    Ok(())
}

fn create_empty(dir: &openat::Dir, name: &str) -> Result<(), StoreError> {
    let file = match open_regular_at(
        dir,
        name,
        libc::O_RDWR | libc::O_CREAT | libc::O_EXCL,
        0o600,
    ) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {
            // A failed manifest switch can leave the new set's empty segment staged.
            let file = recovery::inspect_file(dir, name)?
                .ok_or_else(|| StoreError::Io("staged session segment disappeared".into()))?;
            if recovery::FileEvidence::read(&file)?.len != 0 {
                return Err(StoreError::Corrupt(
                    "staged session segment is not empty".into(),
                ));
            }
            file
        }
        Err(_) => return Err(StoreError::Io("create session segment failed".into())),
    };
    super::fchmod(file.as_raw_fd(), 0o600)?;
    file.sync_all()
        .map_err(|_| StoreError::Io("sync new session segment failed".into()))?;
    sync_dir(dir)
}

fn read_manifest(dir: &openat::Dir) -> Result<Option<Manifest>, StoreError> {
    let bytes = match read_optional(dir, MANIFEST, 256 * 1024)? {
        Some(bytes) => bytes,
        None => return Ok(None),
    };
    let manifest: Manifest = serde_json::from_slice(&bytes)
        .map_err(|_| StoreError::Corrupt("session manifest is invalid".into()))?;
    if manifest.format_version != log::FORMAT_VERSION {
        return Err(StoreError::Corrupt(
            "unsupported session manifest version".into(),
        ));
    }
    // Validate every untrusted artifact name before selection: an invalid current
    // or retained name is not recoverable corruption in an otherwise safe set.
    // O_NOFOLLOW on the opener protects only the final component.
    for set in std::iter::once(&manifest.current).chain(manifest.previous.iter()) {
        for name in [&set.snapshot, &set.segment] {
            if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\\', '\0']) {
                return Err(StoreError::Corrupt(
                    "session manifest artifact name must be a single local basename".into(),
                ));
            }
        }
    }
    Ok(Some(manifest))
}

fn read_artifact(dir: &openat::Dir, name: &str, cap: usize) -> Result<Vec<u8>, StoreError> {
    read_optional(dir, name, cap)?
        .ok_or_else(|| StoreError::Corrupt("session artifact is missing".into()))
}

fn read_optional(dir: &openat::Dir, name: &str, cap: usize) -> Result<Option<Vec<u8>>, StoreError> {
    let file = match super::open_regular_at(dir, name, libc::O_RDONLY, 0) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(StoreError::Io("open session artifact safely failed".into())),
    };
    read_bounded(file, name, cap).map(Some)
}

fn read_bounded(file: std::fs::File, name: &str, cap: usize) -> Result<Vec<u8>, StoreError> {
    let mut bytes = Vec::new();
    read_bounded_into(file, name, cap, &mut bytes)?;
    Ok(bytes)
}

fn read_bounded_into(
    file: std::fs::File,
    name: &str,
    cap: usize,
    bytes: &mut Vec<u8>,
) -> Result<(), StoreError> {
    bytes.clear();
    file.take(cap as u64 + 1)
        .read_to_end(bytes)
        .map_err(|_| StoreError::Io("read session artifact failed".into()))?;
    crate::telemetry::store_io::artifact(name, bytes.len(), false);
    if bytes.len() > cap {
        return Err(StoreError::Corrupt(
            "session artifact exceeds its byte cap".into(),
        ));
    }
    Ok(())
}

fn check_logical_read(state: &SessionState) -> Result<(), StoreError> {
    state.validate()?;
    if encoded_len(state)? > MAX_SESSION_BYTES {
        return Err(StoreError::Corrupt(
            "session state exceeds the session byte cap".into(),
        ));
    }
    Ok(())
}

/// Serialized size of `state` without building the encoding.
fn encoded_len(state: &SessionState) -> Result<usize, StoreError> {
    struct Count(usize);
    impl std::io::Write for Count {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 += bytes.len();
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut count = Count(0);
    serde_json::to_writer(&mut count, state)
        .map_err(|_| StoreError::Corrupt("serialize materialized session state failed".into()))?;
    Ok(count.0)
}

fn check_logical_write(state: &SessionState) -> Result<(), StoreError> {
    state.validate()?;
    if encoded_len(state)? > MAX_SESSION_BYTES {
        return Err(StoreError::Invalid(format!(
            "session state exceeds the {MAX_SESSION_BYTES} byte cap"
        )));
    }
    Ok(())
}

fn remove_set(dir: &openat::Dir, set: &RecoverySet, retained: &Manifest) -> Result<(), StoreError> {
    let retained_names = [
        retained.current.snapshot.as_str(),
        retained.current.segment.as_str(),
        retained
            .previous
            .as_ref()
            .map(|set| set.snapshot.as_str())
            .unwrap_or(""),
        retained
            .previous
            .as_ref()
            .map(|set| set.segment.as_str())
            .unwrap_or(""),
    ];
    let mut changed = false;
    for name in [&set.snapshot, &set.segment] {
        if retained_names.contains(&name.as_str()) {
            continue;
        }
        match dir.remove_file(name) {
            Ok(()) => changed = true,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => {
                return Err(StoreError::Io(
                    "remove superseded session artifact failed".into(),
                ))
            }
        }
    }
    if changed {
        sync_dir(dir)?;
    }
    Ok(())
}

fn sync_dir(dir: &openat::Dir) -> Result<(), StoreError> {
    let file = dir
        .open_file(".")
        .map_err(|_| StoreError::InstalledDurabilityUnknown)?;
    if unsafe { libc::fsync(file.as_raw_fd()) } != 0 {
        return Err(StoreError::InstalledDurabilityUnknown);
    }
    Ok(())
}

fn validate_frontier(
    state: &SessionState,
    frontier: &crate::session::records::SidecarFrontier,
) -> Result<(), StoreError> {
    let ledger = &frontier.ledger;
    if (ledger.generation != 0 && ledger.sequence == 0)
        || (ledger.sequence == 0
            && (ledger.end_offset != 0
                || ledger.head_digest != [0; 16]
                || ledger.head_frame_len != 0))
        || (ledger.sequence != 0
            && (ledger.end_offset == 0
                || ledger.head_frame_len == 0
                || u64::from(ledger.head_frame_len) > ledger.end_offset))
        || frontier.branches.len() != state.branches.len()
    {
        return Err(StoreError::Corrupt(
            "snapshot sidecar frontier shape is invalid".into(),
        ));
    }
    let mut seen = std::collections::HashSet::with_capacity(frontier.branches.len());
    for (branch, entry) in state.branches.iter().zip(&frontier.branches) {
        let handle = log::round_archive::branch_handle(&branch.branch_id);
        let round_count = u64::try_from(branch.round_count)
            .map_err(|_| StoreError::Corrupt("branch round count overflow".into()))?;
        if entry.branch != handle
            || !seen.insert(entry.branch)
            || entry.rounds.round_count != round_count
            || (round_count == 0) != entry.rounds.last_location.is_none()
            || (round_count == 0 && entry.rounds.index_digest != [0; 16])
            || entry.tool_call_ids.len() != branch.tool_entry_count
            || entry
                .tool_call_ids
                .iter()
                .any(|id| id.is_empty() || id.len() > crate::limits::MAX_TOOL_CALL_ID_BYTES)
            || entry.tool_call_ids.windows(2).any(|ids| ids[0] >= ids[1])
        {
            return Err(StoreError::Corrupt(
                "snapshot sidecar frontier disagrees with branch state".into(),
            ));
        }
        if let Some(location) = entry.rounds.last_location {
            location.validate()?;
        }
    }
    Ok(())
}

fn remap_frontier(
    previous_state: &SessionState,
    state: &SessionState,
    previous: &crate::session::records::SidecarFrontier,
) -> Result<crate::session::records::SidecarFrontier, StoreError> {
    validate_frontier(previous_state, previous)?;
    let mut by_handle: std::collections::HashMap<_, _> = previous
        .branches
        .iter()
        .cloned()
        .map(|branch| (branch.branch, branch))
        .collect();
    let mut frontier = crate::session::records::SidecarFrontier {
        ledger: previous.ledger.clone(),
        branches: Vec::with_capacity(state.branches.len()),
    };
    for branch in &state.branches {
        let handle = log::round_archive::branch_handle(&branch.branch_id);
        let entry = match by_handle.remove(&handle) {
            Some(entry) => {
                if usize::try_from(entry.rounds.round_count).ok() != Some(branch.round_count)
                    || entry.tool_call_ids.len() != branch.tool_entry_count
                {
                    return Err(StoreError::Corrupt(
                        "materialized state changes committed branch history".into(),
                    ));
                }
                entry
            }
            None if branch.round_count == 0 && branch.tool_entry_count == 0 => {
                crate::session::records::BranchFrontier {
                    branch: handle,
                    rounds: crate::session::records::RoundFrontier {
                        round_count: 0,
                        index_digest: [0; 16],
                        last_location: None,
                    },
                    tool_call_ids: Vec::new(),
                }
            }
            None => {
                return Err(StoreError::Corrupt(
                    "materialized state imports committed history".into(),
                ))
            }
        };
        frontier.branches.push(entry);
    }
    if !by_handle.is_empty() {
        return Err(StoreError::Corrupt(
            "materialized state removes a committed branch".into(),
        ));
    }
    validate_frontier(state, &frontier)?;
    Ok(frontier)
}

#[cfg(test)]
mod tests;
