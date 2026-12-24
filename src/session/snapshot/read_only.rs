//! Read-only manifest selection. The shared lock lasts as long as the returned view.
use super::*;

/// A verified view of one journal, opened without creating or repairing any file.
pub(in crate::session) struct SharedRead {
    pub head: journal::Head,
    pub dir: openat::Dir,
    pub loaded: LoadedStore,
    /// Holds the shared lock while the view is alive.
    _lock: std::fs::File,
}

pub(in crate::session) fn open_shared(
    session: &SessionId,
    root: &Path,
    id: Option<&str>,
) -> Result<SharedRead, StoreError> {
    let config = crate::tools::open_root(root).map_err(StoreError::Io)?;
    let sessions = config
        .sub_dir("code-rs-sessions")
        .map_err(|_| StoreError::Io("open existing sessions directory failed".into()))?;
    let dir = sessions
        .sub_dir(&session.id)
        .map_err(|_| StoreError::Io("open existing session directory failed".into()))?;
    preflight_format(&dir)?;
    let file = open_regular_at(&dir, ".lock", libc::O_RDONLY, 0)
        .map_err(|_| StoreError::Io("open existing session lock failed".into()))?;
    let deadline = Instant::now()
        .checked_add(SESSION_LOCK_TIMEOUT)
        .ok_or(StoreError::LockTimeout)?;
    loop {
        match FileExt::try_lock_shared(&file) {
            Ok(()) => break,
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == ErrorKind::WouldBlock => wait_for_lock(deadline)?,
            Err(_) => return Err(StoreError::Lock("read lock failed".into())),
        }
    }
    let (head, dir) = journal::select(&dir, &session.id, id)?;
    let manifest = read_manifest(&dir)?
        .ok_or_else(|| StoreError::Corrupt("session manifest is missing".into()))?;
    let loaded = match load_candidate(&dir, &manifest, &manifest.current, true, Some(&session.id)) {
        Ok(candidate) => {
            recovery::preflight(
                &dir,
                &candidate.base,
                &candidate.loaded.sidecar_frontier,
                &candidate.scan,
                None,
                Some(&manifest),
                false,
            )?;
            let frontier = &candidate.loaded.sidecar_frontier;
            ledger::verify_through(
                &dir,
                &frontier.ledger,
                &frontier.root.provider,
                Some(&candidate.scan),
            )?;
            candidate.loaded
        }
        Err(ReplayError::Candidate(current_error)) => {
            let Some(previous) = &manifest.previous else {
                return Err(current_error);
            };
            load_retained(&dir, &manifest, previous, &session.id, current_error)?
        }
        Err(ReplayError::Sidecar(error)) => return Err(error),
    };
    Ok(SharedRead {
        head,
        dir,
        loaded,
        _lock: file,
    })
}

pub(in crate::session) fn read_transcript(
    session: &SessionId,
    root: &Path,
    id: Option<&str>,
) -> Result<JournalTranscript, StoreError> {
    let read = open_shared(session, root, id)?;
    let (state, frontier) = read.loaded.materialize(&read.dir)?;
    validate_frontier(&state, &frontier)?;
    for row in &frontier.branches {
        log::round_archive::audit_branch(&read.dir, row.branch, &row.rounds)?;
    }
    let dir = read
        .head
        .path(&root.join("code-rs-sessions").join(&session.id));
    Ok(JournalTranscript {
        state,
        journal_id: read.head.id,
        generation: read.head.generation,
        dir,
    })
}

/// Identify an already-published current-format snapshot for an error envelope.
/// No creation, repair, lock acquisition or transcript replay: even a busy session or
/// corrupt log can still declare its format. Unidentifiable state is not mislabeled.
pub(crate) fn persisted_version(session_id: &str) -> Option<u32> {
    let session = SessionId::parse(session_id).ok()?;
    let root = crate::config::std_profile_dir().ok()?;
    let config = crate::tools::open_root(&root).ok()?;
    let sessions = config.sub_dir("code-rs-sessions").ok()?;
    let dir = sessions.sub_dir(&session.id).ok()?;
    let (_, dir) = journal::select(&dir, &session.id, None).ok()?;
    let manifest = read_manifest(&dir).ok()??;
    let bytes = read_artifact(&dir, &manifest.current.snapshot, MAX_SNAPSHOT_BYTES).ok()?;
    if log::full_digest(&bytes) != manifest.current.snapshot_digest {
        return None;
    }
    let snapshot: SnapshotFile = serde_json::from_slice(&bytes).ok()?;
    (snapshot.format_version == log::FORMAT_VERSION
        && snapshot.state.session_id == session.id
        && snapshot.state.version == STORE_VERSION)
        .then_some(snapshot.state.version)
}
