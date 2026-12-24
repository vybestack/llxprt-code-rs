//! Versioned session storage for the headless agent: a framed append-only
//! transaction log plus validated snapshots providing crash recovery and
//! bounded replay. The materialized state holds `session_id`, the
//! canonical pinned `cwd`, and an explicit list of `branches`. Each branch
//! carries its own `branch_id`, parent lineage (parent `branch_id` + turn +
//! attempt), a 1-based `turn`, an `attempt` id, the exact prompt and its
//! FNV-1a digest, the owner token + lease timestamps of its reservation, a
//! `lifecycle` enum (`pending`/`completed`/`failed`), every assistant response
//! as `rounds`, each tool call's id/name/raw args, each tool result, and the
//! final `summary`/`error`. Prompts are capped at
//! [`MAX_PROMPT_BYTES`] (the input limit) before anything is persisted; the
//! session id is a bounded single path component.

use fs2::FileExt;
use std::io::{ErrorKind, Read as _};

/// The one supported on-disk session format (including context artifacts).
/// Bump on any covered storage source change; update the versioned pin in
/// `tests/session_format_guard.rs`. No legacy readers or migrations are implied.
pub const STORE_VERSION: u32 = 14;
/// Upper bound on one prompt (bytes). A prompt over this is rejected up front so the
/// persisted transcript and the model request stay bounded.
pub const MAX_PROMPT_BYTES: usize = 512 * 1024;
/// Hard cap on one state slot (bytes). Each slot is read bounded (`cap + 1`) so an
/// oversized state file is rejected before any allocation, and every write checks the serialized
/// size before modifying the inactive slot.
pub const MAX_SESSION_BYTES: usize = 32 * 1024 * 1024;
/// Hard cap on the number of branches in one session.
pub const MAX_BRANCHES: usize = 4096;
/// Hard cap on the number of tool entries persisted for one branch.
pub const MAX_TOOL_ENTRIES: usize = 20_000;
/// Maximum time spent waiting for another process or thread to release a session lock.
const SESSION_LOCK_TIMEOUT: Duration = Duration::from_secs(5);
/// Poll interval while waiting for a contended session lock.
const SESSION_LOCK_RETRY: Duration = Duration::from_millis(10);

use std::path::{Path, PathBuf};
use std::sync::{Mutex, TryLockError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub(crate) mod context_persist;
pub(crate) mod context_publish;
pub(crate) mod context_recover;
mod directory;
mod history;
pub(crate) mod history_page;
mod journal;
mod lifecycle;
mod management_gateway;
mod pages;
mod provider_context;
pub(crate) mod provider_turn;
pub(crate) mod read_view;
pub(crate) mod sessions_list;
pub use management_gateway::SessionManagementGateway;
pub(crate) mod records;
mod stream_retry;
mod telemetry;
mod tool_lease;
pub use context_persist::ToolResultProjection;
pub use records::{
    BranchRecord, Lifecycle, RoundRecord, SessionState, StreamRetryRecord, ToolCallRecord,
};
pub(crate) mod interruption;
mod log;
mod output_ownership;
pub(crate) use output_ownership::validate_diagnostic_destination;
pub(crate) mod keyed_digest;
mod nonce_reservation;
mod payload_crypto;
mod policy_disk;
pub(crate) mod prefix;
mod replay;
pub(crate) mod request_epoch;
mod reserve;
mod snapshot;
mod spine_disk;
pub(crate) use snapshot::persisted_version;
mod validate;

/// Per-turn metadata for committed history. Round payloads are read from the archive on
/// demand by [`HistoryCursor`].
#[derive(Debug, Clone)]
pub struct HistoryTurn {
    pub turn: u32,
    pub attempt: u32,
    pub branch_id: String,
    pub prompt: String,
    pub round_count: usize,
    pub assistant_bytes: usize,
    pub argument_bytes: usize,
    pub result_bytes: usize,
    pub summary: String,
}

/// Metadata-only cursor over committed turns. It never retains round payloads; callers
/// request one archived round at a time using its branch and ordinal.
#[derive(Debug, Clone, Default)]
pub struct HistoryCursor {
    turns: Vec<HistoryTurn>,
}

impl HistoryCursor {
    pub(crate) fn new(turns: Vec<HistoryTurn>) -> Self {
        Self { turns }
    }

    pub(crate) fn read_round(
        &self,
        store: &SessionStore,
        turn_index: usize,
        ordinal: usize,
    ) -> Result<RoundRecord, StoreError> {
        let turn = self.turns.get(turn_index).ok_or_else(|| {
            StoreError::Corrupt("history cursor turn index is out of bounds".to_string())
        })?;
        if ordinal >= turn.round_count {
            return Err(StoreError::Corrupt(
                "history cursor round ordinal is out of bounds".to_string(),
            ));
        }
        store.read_archived_round(&turn.branch_id, ordinal)
    }

    /// Read a committed round from existing archive files without opening a writable
    /// SessionStore. Used by read-only transcript consumers.
    pub(crate) fn read_round_at(
        &self,
        session: &SessionId,
        config_root: &Path,
        journal: &str,
        turn_index: usize,
        ordinal: usize,
    ) -> Result<RoundRecord, StoreError> {
        let turn = self.turns.get(turn_index).ok_or_else(|| {
            StoreError::Corrupt("history cursor turn index is out of bounds".to_string())
        })?;
        if ordinal >= turn.round_count {
            return Err(StoreError::Corrupt(
                "history cursor round ordinal is out of bounds".to_string(),
            ));
        }
        SessionStore::read_archived_round_at(
            session,
            config_root,
            journal,
            &turn.branch_id,
            ordinal,
            turn.round_count,
        )
    }
}

impl std::ops::Deref for HistoryCursor {
    type Target = Vec<HistoryTurn>;

    fn deref(&self) -> &Self::Target {
        &self.turns
    }
}

impl std::ops::DerefMut for HistoryCursor {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.turns
    }
}

impl<'a> IntoIterator for &'a HistoryCursor {
    type Item = &'a HistoryTurn;
    type IntoIter = std::slice::Iter<'a, HistoryTurn>;

    fn into_iter(self) -> Self::IntoIter {
        self.turns.iter()
    }
}

impl<'a> IntoIterator for &'a mut HistoryCursor {
    type Item = &'a mut HistoryTurn;
    type IntoIter = std::slice::IterMut<'a, HistoryTurn>;

    fn into_iter(self) -> Self::IntoIter {
        self.turns.iter_mut()
    }
}

struct RequestLease {
    owner: String,
    now: u64,
    lease_end: u64,
}

/// The outcome of [`SessionStore::start_request`].
#[derive(Debug, Clone)]
pub struct ReservedRequest {
    /// The reserved (or replayed) branch.
    pub branch_id: String,
    pub turn: u32,
    pub attempt: u32,
    /// True when this is a network-free replay of an already-**completed** branch.
    pub replay: bool,
    /// True when this is a fresh retry attempt of a previously **failed** prompt at the
    /// same turn. A retry is never a replay and never reports ok on its own.
    pub retry: bool,
    /// Number of committed rounds on this branch; payloads remain in the archive.
    pub round_count: usize,
    pub summary: String,
    pub prompt: String,
    /// Prior-turn metadata for this branch (empty when `replay`). Round payloads are
    /// read from the archive on demand. Sibling branches are never mixed in.
    pub history: HistoryCursor,
    /// The unique owner token of this reservation.
    pub owner: String,
}

/// One journal's transcript state, read without creating or repairing any file.
#[derive(Debug, Clone)]
pub struct JournalTranscript {
    pub state: SessionState,
    pub journal_id: String,
    pub generation: u64,
    /// The selected journal's directory, which holds its cancellation records.
    pub dir: PathBuf,
}

/// Session id: a validated, bounded identifier (a single safe path component), so
/// `--session` cannot escape the sessions root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionId {
    pub id: String,
}

/// Errors from the session store.
pub enum StoreError {
    Invalid(String),
    Io(String),
    Corrupt(String),
    Stale,
    /// The reservation still matches, but its bounded lease elapsed.
    LeaseExpired {
        elapsed_seconds: u64,
    },
    Busy(String),
    Lock(String),
    LockTimeout,
    /// A state-slot update completed, but retained-directory durability was not confirmed.
    InstalledDurabilityUnknown,
    /// A session append may have reached the log; recovery must resolve it before retry.
    AppendDurabilityUnknown(String),
    /// The event is durable, but post-commit snapshot maintenance failed.
    CommittedMaintenance(String),
    /// The stored session uses another storage format. This build has no reader or
    /// migration for it and changed nothing.
    UnsupportedFormat {
        found: u32,
    },
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let rendered = match self {
            StoreError::Invalid(m) => m.clone(),
            StoreError::Io(m) => format!("session io: {m}"),
            StoreError::Corrupt(m) => format!("corrupt session state: {m}"),
            StoreError::Stale => "session state changed since reservation; retry".to_string(),
            StoreError::LeaseExpired { elapsed_seconds } => format!(
                "lease expired during tool execution (elapsed {elapsed_seconds}s since reservation)"
            ),
            StoreError::Busy(m) => format!("session reservation active: {m}"),
            StoreError::Lock(m) => format!("session lock: {m}"),
            StoreError::LockTimeout => "session lock timed out; retry".to_string(),
            StoreError::InstalledDurabilityUnknown => {
                "session state was installed but directory durability is unconfirmed".to_string()
            }
            StoreError::AppendDurabilityUnknown(m) => format!(
                "session append durability is unknown; the transaction may exist and must be resolved before retry: {m}"
            ),
            StoreError::CommittedMaintenance(m) => {
                format!("session event committed but maintenance failed: {m}")
            }
            StoreError::UnsupportedFormat { found } => format!(
                "Session uses storage format {found}, but this build supports only format {STORE_VERSION}. Start a new session or use a format-{found} build to open this session. No files were changed."
            ),
        };
        f.write_str(&crate::redact::scrub_and_bound_diagnostic(&rendered))
    }
}

impl std::fmt::Debug for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
}

impl std::error::Error for StoreError {}

impl From<crate::request_source::InvalidPortableHistory> for StoreError {
    fn from(error: crate::request_source::InvalidPortableHistory) -> Self {
        StoreError::Corrupt(error.to_string())
    }
}

pub(crate) mod paths;
pub use paths::is_safe_component;

/// The on-disk session store. All state reads and writes happen under one exclusive lock
/// and validate invariants every time.
#[derive(Clone, Copy, Default)]
pub(crate) struct StoreMetrics {
    pub input_bytes: u64,
    pub output_bytes: u64,
}

pub struct SessionStore {
    pub session_dir: PathBuf,
    pub session_id: String,
    pub(crate) dir: openat::Dir,
    file: std::fs::File,
    /// Serializes this handle's locked operations and owns its unused nonce ranges.
    lock: Mutex<nonce_reservation::Reserved>,
    cache: Mutex<Option<snapshot::LoadedStore>>,
    operation_metrics: Mutex<StoreMetrics>,
    observations: Mutex<telemetry::Observations>,
    pub(crate) context: Mutex<Option<context_persist::ContextState>>,
    /// The active journal this handle was opened on. Publication of a newer journal
    /// fences every later locked operation on this handle with [`StoreError::Stale`].
    journal: journal::Journal,
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn new_owner() -> String {
    format!("{}-{}", std::process::id(), paths::random_token_hex())
}

fn fchmod(fd: std::os::fd::RawFd, mode: libc::mode_t) -> Result<(), StoreError> {
    if unsafe { libc::fchmod(fd, mode) } != 0 {
        return Err(StoreError::Io(
            "chmod retained session descriptor failed".into(),
        ));
    }
    Ok(())
}

pub(crate) fn open_regular_at(
    dir: &openat::Dir,
    name: &str,
    flags: libc::c_int,
    mode: libc::mode_t,
) -> std::io::Result<std::fs::File> {
    use std::os::fd::{AsRawFd as _, FromRawFd as _};

    let name = std::ffi::CString::new(name)
        .map_err(|_| std::io::Error::new(ErrorKind::InvalidInput, "invalid file name"))?;
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            name.as_ptr(),
            flags | libc::O_CLOEXEC | libc::O_NONBLOCK | libc::O_NOFOLLOW,
            mode as libc::c_uint,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let file = unsafe { std::fs::File::from_raw_fd(fd) };
    if !file.metadata()?.file_type().is_file() {
        return Err(std::io::Error::new(
            ErrorKind::InvalidInput,
            "session entry is not a regular file",
        ));
    }
    Ok(file)
}
fn same_file_identity(a: &std::fs::File, b: &std::fs::File) -> Result<bool, StoreError> {
    use std::os::unix::fs::MetadataExt as _;
    let a = a
        .metadata()
        .map_err(|_| StoreError::Io("inspect retained artifact failed".into()))?;
    let b = b
        .metadata()
        .map_err(|_| StoreError::Io("inspect installed artifact failed".into()))?;
    Ok((a.dev(), a.ino()) == (b.dev(), b.ino()))
}

/// Resolves the directory every reader of a session's context artifacts must
/// open: the committed generation slot when the store publishes generations
/// (issue 137), or the session's flat `context/` directory for the layouts
/// earlier builds wrote. Routing every reader through one helper keeps a
/// consumer from opening a flat layout a later publication no longer updates.
pub(crate) fn context_artifact_dir(session_dir: &std::path::Path) -> std::path::PathBuf {
    let context = session_dir.join("context");
    let committed = context.join(crate::session::context_persist::CONTEXT_COMMITTED_DIR);
    if committed.is_dir() {
        committed
    } else {
        context
    }
}

pub(crate) fn ensure_private_subdir(
    parent: &openat::Dir,
    name: &str,
) -> Result<openat::Dir, StoreError> {
    if parent.sub_dir(name).is_err() {
        match parent.create_dir(name, 0o700) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            Err(_) => {
                return Err(StoreError::Io("create session directory failed".into()));
            }
        }
    }
    let dir = parent
        .sub_dir(name)
        .map_err(|_| StoreError::Io("open session directory safely failed".into()))?;
    use std::os::fd::AsRawFd as _;
    let permission_handle = dir
        .open_file(".")
        .map_err(|_| StoreError::Io("open retained session descriptor failed".into()))?;
    fchmod(permission_handle.as_raw_fd(), 0o700)?;
    Ok(dir)
}

impl SessionId {
    /// Generate a collision-resistant identifier using OS-backed randomness.
    pub fn fresh() -> Self {
        Self {
            id: format!("session-{}", paths::random_token_hex()),
        }
    }

    /// Resolve the session id, rejecting unsafe components.
    pub fn parse(id: &str) -> Result<SessionId, String> {
        if !is_safe_component(id) {
            return Err(format!(
                "invalid session id {id:?}: must be [A-Za-z0-9_-], 1..64 chars"
            ));
        }
        Ok(SessionId { id: id.to_string() })
    }

    /// The on-disk directory for this session.
    pub fn path(&self) -> Result<PathBuf, String> {
        let sessions_dir = paths::sessions_root()?;
        Ok(sessions_dir.join(&self.id))
    }
}

impl SessionStore {
    fn open(session: &SessionId) -> Result<Self, StoreError> {
        let config_path = paths::config_root().map_err(StoreError::Invalid)?;
        Self::open_in(session, &config_path)
    }

    fn open_in(session: &SessionId, config_path: &Path) -> Result<Self, StoreError> {
        std::fs::create_dir_all(config_path)
            .map_err(|_| StoreError::Io("create configuration directory failed".into()))?;
        let config = crate::tools::open_root(config_path)
            .map_err(|_| StoreError::Io("open configuration directory safely failed".into()))?;
        // An existing session in another format is refused before the opener creates a
        // lock file or changes any mode.
        snapshot::refuse_other_format(&config, &session.id)?;
        let sessions = ensure_private_subdir(&config, "code-rs-sessions")?;
        let root = ensure_private_subdir(&sessions, &session.id)?;
        let file = open_regular_at(&root, ".lock", libc::O_RDWR | libc::O_CREAT, 0o600)
            .map_err(|_| StoreError::Lock("lock could not be opened safely".into()))?;
        use std::os::fd::AsRawFd as _;
        fchmod(file.as_raw_fd(), 0o600)?;
        // The locator names the only journal a normal open may read. Publication installs
        // and syncs the child before it renames the locator, so an unlocked read sees one
        // complete head. Opening never waits for a busy session: every locked operation
        // re-checks the head through `Journal::check` and refuses a stale handle.
        let head = journal::current(&root, &session.id)?;
        let dir = head.directory(&root)?;
        let path = config_path.join("code-rs-sessions").join(&session.id);
        Ok(Self::from_journal(
            journal::Journal::new(root, path, head),
            dir,
            file,
            session.id.clone(),
        ))
    }

    fn from_journal(
        journal: journal::Journal,
        dir: openat::Dir,
        file: std::fs::File,
        session_id: String,
    ) -> Self {
        SessionStore {
            session_dir: journal.head.path(&journal.path),
            session_id,
            dir,
            file,
            lock: Mutex::default(),
            cache: Mutex::new(None),
            operation_metrics: Mutex::new(StoreMetrics::default()),
            observations: Mutex::new(telemetry::Observations::default()),
            context: Mutex::new(None),
            journal,
        }
    }

    /// Read current-format transcript state without creating or repairing any file.
    pub fn read_transcript_at(
        session: &SessionId,
        config_root: &Path,
    ) -> Result<SessionState, StoreError> {
        snapshot::selected_transcript(session, config_root, None).map(|read| read.state)
    }

    /// Read one journal's transcript without creating or repairing any file. `None`
    /// selects the active journal; an older journal must be named explicitly.
    pub fn read_journal_transcript_at(
        session: &SessionId,
        config_root: &Path,
        journal: Option<&str>,
    ) -> Result<JournalTranscript, StoreError> {
        snapshot::selected_transcript(session, config_root, journal)
    }

    /// Open (or create) the store for a session.
    pub fn load(session: &SessionId) -> Result<SessionStore, StoreError> {
        Self::open(session)
    }

    pub(crate) fn load_in(
        session: &SessionId,
        config_root: &crate::config::ConfigHomeRoot,
    ) -> Result<SessionStore, StoreError> {
        Self::open_in(session, config_root.as_path())
    }

    /// Open a store under an explicit configuration directory.
    #[doc(hidden)]
    pub fn load_at(session: &SessionId, config_root: &Path) -> Result<SessionStore, StoreError> {
        Self::open_in(session, config_root)
    }

    fn add_profile_metrics(&self, input: u64, output: u64) {
        if let Ok(mut metrics) = self.operation_metrics.lock() {
            metrics.input_bytes = metrics.input_bytes.saturating_add(input);
            metrics.output_bytes = metrics.output_bytes.saturating_add(output);
        }
    }

    pub(crate) fn take_profile_metrics(&self) -> StoreMetrics {
        self.operation_metrics
            .lock()
            .map(|mut metrics| std::mem::take(&mut *metrics))
            .unwrap_or_default()
    }

    /// Number of branches in the current in-memory store cache, without extra disk work.
    pub fn profile_branch_count(&self) -> Option<u64> {
        let cache = self.cache.lock().ok()?;
        cache
            .as_ref()
            .and_then(|loaded| u64::try_from(loaded.sidecar_frontier.root.count).ok())
    }

    /// The directory of the journal this handle was opened on.
    pub fn session_dir(&self) -> &Path {
        &self.session_dir
    }

    /// The configuration-root-derived session directory that holds every journal.
    pub fn session_root(&self) -> &Path {
        &self.journal.path
    }

    /// Require a retained workspace capability to match the identity pinned by this session.
    pub fn verify_workspace_identity(&self, identity: (u64, u64)) -> Result<(), StoreError> {
        self.locked(|| {
            let pinned = self.with_loaded(|l| {
                Ok(l.state
                    .cwd
                    .as_ref()
                    .map(|_| (l.state.cwd_dev, l.state.cwd_ino)))
            })?;
            if pinned != Some(identity) {
                return Err(StoreError::Invalid(
                    "session workspace identity changed".to_string(),
                ));
            }
            Ok(())
        })
    }

    /// Hold the exclusive lock for a bounded critical section. `f` must not call another locked
    /// method.
    fn locked<T>(&self, f: impl FnOnce() -> Result<T, StoreError>) -> Result<T, StoreError> {
        self.locked_unfenced(|| {
            self.journal.check(&self.session_id)?;
            f()
        })
    }

    /// Lock without the journal fence: only explicit reads of a sealed journal use this.
    fn locked_unfenced<T>(
        &self,
        f: impl FnOnce() -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        let (result, operation) = crate::telemetry::store_io::capture(|| {
            self.locked_with_timeout(SESSION_LOCK_TIMEOUT, f)
        });
        let mut observations = self.observations.lock().expect("store observations mutex");
        if observations.operations.len() < crate::telemetry::MAX_RECORDS {
            observations.operations.push(operation);
        } else {
            observations.dropped = observations.dropped.saturating_add(1);
        }
        result
    }

    fn locked_with_timeout<T>(
        &self,
        timeout: Duration,
        f: impl FnOnce() -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        let deadline = Instant::now()
            .checked_add(timeout)
            .ok_or(StoreError::LockTimeout)?;
        let mut thread_guard = loop {
            match self.lock.try_lock() {
                Ok(guard) => break guard,
                Err(TryLockError::Poisoned(_)) => {
                    return Err(StoreError::Lock("lock poisoned".into()));
                }
                Err(TryLockError::WouldBlock) => wait_for_lock(deadline)?,
            }
        };
        let _file_guard = lock_file(&self.file, deadline)?;
        nonce_reservation::lend(&mut thread_guard, f)
    }

    #[cfg(test)]
    fn read(&self) -> Result<SessionState, StoreError> {
        self.with_loaded(|l| l.materialize(&self.dir).map(|(state, _)| state))
    }

    fn with_branch<T>(
        &self,
        reserved: &ReservedRequest,
        f: impl FnOnce(&SessionState) -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        self.with_loaded(|loaded| {
            let mut state = loaded.state.clone();
            let row = loaded
                .sidecar_frontier
                .root
                .get(&self.dir, &reserved.branch_id)?
                .ok_or(StoreError::Stale)?;
            state.branches.push(row.branch);
            f(&state)
        })
    }

    fn with_loaded<T>(
        &self,
        f: impl FnOnce(&snapshot::LoadedStore) -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        let mut cache = self
            .cache
            .lock()
            .map_err(|_| StoreError::Lock("session cache lock poisoned".into()))?;
        let before = cache.as_ref().map_or(0, |loaded| loaded.cursor.offset);
        match cache.as_mut() {
            Some(loaded) => snapshot::catch_up(&self.dir, loaded)?,
            None => *cache = Some(snapshot::load_state(&self.dir, &self.session_id)?),
        }
        let loaded = cache.as_ref().expect("session cache initialized");
        let input = loaded.cursor.offset.saturating_sub(before);
        self.observations
            .lock()
            .expect("store observations mutex")
            .repaired_tail |= loaded.repaired_tail;
        self.add_profile_metrics(input, 0);
        f(loaded)
    }

    fn append_event(&self, event: log::Event) -> Result<(), StoreError> {
        let mut cache = self
            .cache
            .lock()
            .map_err(|_| StoreError::Lock("session cache lock poisoned".into()))?;
        if cache.is_none() {
            *cache = Some(snapshot::load_state(&self.dir, &self.session_id)?);
        }
        let loaded = cache.take().expect("session cache initialized");
        let before = loaded.cursor.offset;
        let loaded = snapshot::append(&self.dir, loaded, vec![event])?;
        let appended = loaded.cursor.offset.saturating_sub(before);
        *cache = Some(loaded);
        self.add_profile_metrics(0, appended);
        Ok(())
    }

    /// Digests bulk tool results and persists the phase-2 context artifacts,
    /// returning the transcript the session log should store.
    fn context_exchange(&self, rounds: &[RoundRecord]) -> Result<Vec<RoundRecord>, StoreError> {
        context_persist::context_exchange(self, rounds)
    }

    /// Applies the resolved digest admission floor (issue 125) to the session's registry.
    ///
    /// A floor above the version-1 baseline is an in-session relaxation of the same table:
    /// the floor is an admission parameter, so the rule version label moves and version 1
    /// keeps its baseline rules. The default floor leaves version 1 untouched. A floor below
    /// the session's active floor is a tightening the registry refuses, and the refusal names
    /// both numbers and the remediation instead of a bare "refused" (issue 125).
    pub(crate) fn apply_digest_size_floor(
        state: &mut context_persist::ContextState,
        floor: usize,
    ) -> Result<(), DigestFloorError> {
        let mut rules = state.filters.rules().clone();
        if rules.size_floor == floor {
            return Ok(());
        }
        rules.version += 1;
        rules.size_floor = floor;
        state
            .filters
            .update_rules(rules)
            .map(|_| ())
            .map_err(|_| DigestFloorError::Refused {
                requested: floor,
                active: state.filters.rules().size_floor,
            })
    }

    /// Applies the resolved digest admission floor (issue 125) to a store's filter
    /// registry, creating the lazily opened context state first so the floor is never
    /// lost. A recovery failure stays a recovery error; only the registry's own refusal
    /// is a floor refusal.
    ///
    /// As an in-session relaxation of the filter registry: every CTXDIGEST record this
    /// process renders names the floor its re-fetch recipe must stay under. A refusal is
    /// a typed configuration error; a context-recovery failure stays a recovery error.
    pub fn set_digest_size_floor(&self, floor: usize) -> Result<(), DigestFloorError> {
        // The CLI publishes this policy before reserving the first turn.
        self.locked(|| {
            if !snapshot::has_manifest(&self.dir)? {
                self.with_loaded(|_| Ok(()))?;
            }
            Ok(())
        })
        .map_err(|error| DigestFloorError::Recovery(error.to_string()))?;
        let mut guard = self
            .lock_context()
            .map_err(|error| DigestFloorError::Recovery(error.to_string()))?;
        if guard.is_none() {
            *guard = Some(
                context_persist::recover_context_state(self).map_err(DigestFloorError::Recovery)?,
            );
        }
        let state = guard
            .as_mut()
            .ok_or_else(|| DigestFloorError::Recovery("context store missing".to_string()))?;
        // Snapshot before the apply: a raise whose durable publication fails must not stay
        // live in memory while reporting failure — the next compaction would publish it
        // anyway, making the "failed" raise durable behind the caller's back (issue 125
        // cycle 2).
        let previous = state.filters.rules().clone();
        SessionStore::apply_digest_size_floor(state, floor)?;
        // An accepted raise is durable the moment it lands: a process that reopens
        // the session must see the same active floor, and the manifest must carry
        // the rule history (issue 125). A raise that cannot persist rolls the
        // in-memory rules back and reports the publication failure as itself.
        if let Err(error) = crate::session::context_publish::persist_context(self, state) {
            let _ = state.filters.update_rules(previous);
            return Err(DigestFloorError::Publish(error.to_string()));
        }
        Ok(())
    }

    /// Compacts one tool result before it is recorded into the round, returning
    /// the live and persisted projections of the same ingress record (#66).
    pub fn compact_tool_result(
        &self,
        tool: &str,
        result: &str,
    ) -> Result<ToolResultProjection, StoreError> {
        context_persist::compact_tool_result(self, tool, result)
    }

    fn live_branch<'a>(
        &self,
        state: &'a SessionState,
        reserved: &ReservedRequest,
    ) -> Result<&'a BranchRecord, StoreError> {
        let branch = state
            .branches
            .iter()
            .find(|branch| branch.branch_id == reserved.branch_id)
            .ok_or(StoreError::Stale)?;
        if branch.lifecycle != Lifecycle::Pending
            || branch.owner != reserved.owner
            || branch.turn != reserved.turn
            || branch.attempt != reserved.attempt
            || branch.digest != crate::limits::prompt_digest(&reserved.prompt)
        {
            return Err(StoreError::Stale);
        }
        let now = now_secs();
        if branch.lease_expiry <= now {
            return Err(StoreError::LeaseExpired {
                elapsed_seconds: now.saturating_sub(branch.reserved_at),
            });
        }
        Ok(branch)
    }

    fn branch_for_terminal<'a>(
        &self,
        state: &'a SessionState,
        reserved: &ReservedRequest,
    ) -> Result<&'a BranchRecord, StoreError> {
        let branch = state
            .branches
            .iter()
            .find(|branch| branch.branch_id == reserved.branch_id)
            .ok_or(StoreError::Stale)?;
        if branch.turn != reserved.turn
            || branch.attempt != reserved.attempt
            || branch.digest != crate::limits::prompt_digest(&reserved.prompt)
        {
            return Err(StoreError::Stale);
        }
        if branch.lifecycle == Lifecycle::Pending {
            return self.live_branch(state, reserved);
        }
        Ok(branch)
    }

    /// Replace the materialized state through a fresh snapshot. This is a hidden test and
    /// recovery hook; normal mutations always append transactions.
    #[doc(hidden)]
    pub fn replace_snapshot(&self, state: &SessionState) -> Result<(), StoreError> {
        self.locked(|| {
            let loaded = snapshot::replace_materialized(&self.dir, state)?;
            let mut cache = self
                .cache
                .lock()
                .map_err(|_| StoreError::Lock("session cache lock poisoned".into()))?;
            *cache = Some(loaded);
            Ok(())
        })
    }

    /// Explicitly materialize all branches. Normal workspace and lease checks use scoped reads.
    pub fn snapshot(&self) -> Result<SessionState, StoreError> {
        self.locked(|| self.read_snapshot())
    }

    fn read_snapshot(&self) -> Result<SessionState, StoreError> {
        match snapshot::unpublished_state(&self.dir, &self.session_id)? {
            Some(state) => Ok(state),
            None => self.with_loaded(|loaded| {
                let (state, frontier) = loaded.materialize(&self.dir)?;
                log::round_archive::BranchInspection::new(&self.dir, false)
                    .verify_snapshot(&frontier.branches)?;
                Ok(state)
            }),
        }
    }
}

fn lock_file(file: &std::fs::File, deadline: Instant) -> Result<SessionFileLock<'_>, StoreError> {
    loop {
        match FileExt::try_lock_exclusive(file) {
            Ok(()) => return Ok(SessionFileLock(file)),
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == ErrorKind::WouldBlock => {
                wait_for_lock(deadline)?;
            }
            Err(_) => return Err(StoreError::Lock("lock operation failed".into())),
        }
    }
}

fn wait_for_lock(deadline: Instant) -> Result<(), StoreError> {
    let now = Instant::now();
    if now >= deadline {
        return Err(StoreError::LockTimeout);
    }
    std::thread::sleep(SESSION_LOCK_RETRY.min(deadline.duration_since(now)));
    Ok(())
}

struct SessionFileLock<'a>(&'a std::fs::File);

impl Drop for SessionFileLock<'_> {
    fn drop(&mut self) {
        let _ = FileExt::unlock(self.0);
    }
}

/// The active journal directory under a session directory, for best-effort reporting
/// after a run. Selection authenticates the locator; nothing is created or repaired.
pub(crate) fn active_journal_dir(session_root: &Path) -> Option<PathBuf> {
    let root = openat::Dir::open(session_root).ok()?;
    let session = session_root.file_name()?.to_str()?;
    let (head, _) = journal::select(&root, session, None).ok()?;
    Some(head.path(session_root))
}

/// Convenience: open a store for a session (used by the CLI).
pub fn load_session_store(session: &SessionId) -> Result<SessionStore, String> {
    SessionStore::load(session).map_err(|e| e.to_string())
}

pub(crate) fn load_session_store_in(
    session: &SessionId,
    config_root: &crate::config::ConfigHomeRoot,
) -> Result<SessionStore, String> {
    SessionStore::load_in(session, config_root).map_err(|e| e.to_string())
}

/// Why a digest-size-floor application failed: a tightening the registry refused (an
/// actionable configuration refusal) or a failure recovering the durable context state
/// this store was opened from. The arms surface differently at the CLI boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DigestFloorError {
    /// The resolved floor is below the session's active floor: name both numbers and the
    /// remediation so the operator can raise the flag or start a new session.
    Refused { requested: usize, active: usize },
    /// The durable `context/` artifacts could not be recovered.
    Recovery(String),
    /// The raise was applied in memory but durable publication failed; the in-memory
    /// rules were rolled back so the session continues at its previous floor.
    Publish(String),
}

impl DigestFloorError {
    /// The actionable refusal message (issue 125).
    pub(crate) fn refusal_message(&self) -> String {
        match self {
            DigestFloorError::Refused { requested, active } => format!(
                "digest-size-floor {requested} is below this session's active floor {active}; pass --digest-size-floor {active} or higher, or start a new session"
            ),
            DigestFloorError::Recovery(message) => message.clone(),
            DigestFloorError::Publish(message) => message.clone(),
        }
    }
}

impl std::fmt::Display for DigestFloorError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.refusal_message())
    }
}

impl std::error::Error for DigestFloorError {}

#[cfg(test)]
mod tests;
