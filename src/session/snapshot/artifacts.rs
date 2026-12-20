use super::*;

pub(super) fn read_snapshot_base(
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

pub(super) fn open_segment(
    dir: &openat::Dir,
    set: &RecoverySet,
) -> Result<std::fs::File, StoreError> {
    super::open_regular_at(dir, &set.segment, libc::O_RDONLY, 0).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            StoreError::Corrupt("session segment is missing".into())
        } else {
            StoreError::Io("open session segment safely failed".into())
        }
    })
}

pub(super) fn write_snapshot(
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

pub(super) fn publish_manifest(dir: &openat::Dir, manifest: &Manifest) -> Result<(), StoreError> {
    let mut signed = manifest.clone();
    signed.authentication = None;
    signed.authentication = Some(pages::authenticate(dir, b"journal manifest v1", &signed)?);
    let bytes = serde_json::to_vec(&signed)
        .map_err(|error| StoreError::Corrupt(format!("serialize manifest: {error}")))?;
    write_temp_rename(dir, MANIFEST_TEMP, MANIFEST, &bytes)
}

pub(super) fn write_temp_rename(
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

pub(super) fn create_empty(dir: &openat::Dir, name: &str) -> Result<(), StoreError> {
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

/// The manifest fields that identify a session's storage format.
#[derive(Deserialize)]
struct FormatProbe {
    format_version: u32,
    current: SetProbe,
}

#[derive(Deserialize)]
struct SetProbe {
    snapshot: String,
}

/// The store format a snapshot's state records. Older layouts keep their store format here
/// rather than in the manifest, whose top-level version is the layout version.
#[derive(Deserialize)]
struct SnapshotProbe {
    state: StateProbe,
}

#[derive(Deserialize)]
struct StateProbe {
    version: u32,
}

/// The storage format of a session whose manifest is not this build's, or `None` when the
/// manifest is current. Only the fields that identify the format are read.
/// The largest snapshot format 12 could write. Reading an older session's format must
/// not fail on this build's tighter snapshot limit and report corruption instead.
const FOREIGN_SNAPSHOT_MAX: usize = crate::session::MAX_SESSION_BYTES
    + 4096
    + 4 * 1024 * 1024
    + crate::session::MAX_TOOL_ENTRIES * (6 * crate::limits::MAX_TOOL_CALL_ID_BYTES + 3);

fn foreign_format(dir: &openat::Dir, bytes: &[u8]) -> Result<Option<u32>, StoreError> {
    let probe: FormatProbe = serde_json::from_slice(bytes)
        .map_err(|_| StoreError::Corrupt("session manifest is invalid".into()))?;
    if probe.format_version == STORE_VERSION {
        return Ok(None);
    }
    let snapshot = read_artifact(dir, &probe.current.snapshot, FOREIGN_SNAPSHOT_MAX)?;
    let state: SnapshotProbe = serde_json::from_slice(&snapshot)
        .map_err(|_| StoreError::Corrupt("session snapshot is invalid".into()))?;
    Ok(Some(state.state.version))
}

/// Refuses a manifest written by another storage format before any other field is trusted.
fn require_current_format(dir: &openat::Dir, bytes: &[u8]) -> Result<(), StoreError> {
    match foreign_format(dir, bytes)? {
        Some(found) => Err(StoreError::UnsupportedFormat { found }),
        None => Ok(()),
    }
}

/// Read-only: refuses a session in another storage format before anything is opened for
/// writing. A manifest that cannot be parsed is left to the readers that report it as
/// corruption, so this preflight never turns it into a different error.
pub(super) fn preflight_format(dir: &openat::Dir) -> Result<(), StoreError> {
    match read_optional(dir, MANIFEST, 256 * 1024)? {
        Some(bytes) => match serde_json::from_slice::<FormatProbe>(&bytes) {
            Ok(_) => require_current_format(dir, &bytes),
            Err(_) => Ok(()),
        },
        None => Ok(()),
    }
}

pub(super) fn read_manifest(dir: &openat::Dir) -> Result<Option<Manifest>, StoreError> {
    let bytes = match read_optional(dir, MANIFEST, 256 * 1024)? {
        Some(bytes) => bytes,
        None => return Ok(None),
    };
    require_current_format(dir, &bytes)?;
    let mut manifest: Manifest = serde_json::from_slice(&bytes)
        .map_err(|_| StoreError::Corrupt("session manifest is invalid".into()))?;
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
    let tag = manifest.authentication.take().ok_or_else(pages::corrupt)?;
    if !keyed_digest::constant_time_eq(
        &tag,
        &pages::authenticate(dir, b"journal manifest v1", &manifest)?,
    ) {
        return Err(pages::corrupt());
    }
    Ok(Some(manifest))
}

pub(super) fn read_artifact(
    dir: &openat::Dir,
    name: &str,
    cap: usize,
) -> Result<Vec<u8>, StoreError> {
    read_optional(dir, name, cap)?
        .ok_or_else(|| StoreError::Corrupt("session artifact is missing".into()))
}

pub(super) fn read_optional(
    dir: &openat::Dir,
    name: &str,
    cap: usize,
) -> Result<Option<Vec<u8>>, StoreError> {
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

pub(super) fn read_bounded_into(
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

pub(super) fn check_logical_read(state: &SessionState) -> Result<(), StoreError> {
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

pub(super) fn check_logical_write(state: &SessionState) -> Result<(), StoreError> {
    state.validate()?;
    if encoded_len(state)? > MAX_SESSION_BYTES {
        return Err(StoreError::Invalid(format!(
            "session state exceeds the {MAX_SESSION_BYTES} byte cap"
        )));
    }
    Ok(())
}

pub(super) fn remove_set(
    dir: &openat::Dir,
    set: &RecoverySet,
    retained: &Manifest,
) -> Result<(), StoreError> {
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

pub(super) fn sync_dir(dir: &openat::Dir) -> Result<(), StoreError> {
    let file = dir
        .open_file(".")
        .map_err(|_| StoreError::InstalledDurabilityUnknown)?;
    if unsafe { libc::fsync(file.as_raw_fd()) } != 0 {
        return Err(StoreError::InstalledDurabilityUnknown);
    }
    Ok(())
}

pub(super) fn validate_frontier(
    state: &SessionState,
    frontier: &crate::session::records::SidecarFrontier,
) -> Result<(), StoreError> {
    let ledger = &frontier.ledger;
    // An empty ledger end is all zeros in generation 0; a nonempty end names a
    // head frame that fits inside the committed bytes.
    let ledger_shape_ok = if ledger.sequence == 0 {
        ledger.generation == 0
            && ledger.end_offset == 0
            && ledger.head_digest == [0; 16]
            && ledger.head_frame_len == 0
    } else {
        ledger.end_offset != 0
            && ledger.head_frame_len != 0
            && u64::from(ledger.head_frame_len) <= ledger.end_offset
    };
    if !ledger_shape_ok || frontier.branches.len() != state.branches.len() {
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

pub(super) fn remap_frontier(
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
        root: previous.root.clone(),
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
