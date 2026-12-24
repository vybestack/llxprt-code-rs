//! Session domain API. One locked log per open store, including across generation changes.
pub(crate) mod conversation;
pub mod log_file;
use log_file::{records::ContainerBinding, LogError, Store};
use std::{
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
};

pub const STORE_VERSION: u32 = 18;
pub mod buckets;
pub const MAX_PROMPT_BYTES: usize = 512 * 1024;
pub const MAX_BRANCHES: usize = 4096;
pub const MAX_TOOL_ENTRIES: usize = 20_000;

mod gateway;
mod ingress;
mod inspection;
pub(crate) mod keyed_digest;
pub(crate) mod messages;
mod output_ownership;
mod paths;
pub(crate) mod records;
mod telemetry;
mod turn;
pub use turn::ToolResultProjection;
mod stream_retry;
mod validate;
mod version;
pub(crate) use output_ownership::validate_diagnostic_destination;
pub use paths::is_safe_component;
pub use records::{
    BranchRecord, Lifecycle, RoundRecord, SessionState, StreamRetryRecord, ToolCallRecord,
};
pub(crate) use version::persisted_version;

/// Metadata for one selected completed turn.
#[derive(Debug, Clone)]
pub struct HistoryTurn {
    pub turn: u32,
    pub attempt: u32,
    pub branch_id: String,
    pub prompt_len: usize,
    pub summary_len: usize,
    pub round_count: usize,
    pub assistant_bytes: usize,
    pub argument_bytes: usize,
    pub result_bytes: usize,
    // Offsets are meaningful only in the log that authenticated the parent links.
    file_salt: [u8; 16],
    start: log_file::Offset,
    end: log_file::Offset,
}

impl HistoryTurn {
    pub fn read_prompt(&self, store: &SessionStore) -> Result<String, StoreError> {
        Ok(store.log()?.prior_prompt(self)?)
    }

    pub fn read_summary(&self, store: &SessionStore) -> Result<String, StoreError> {
        Ok(store.log()?.prior_summary(self)?)
    }

    #[cfg(test)]
    pub(crate) fn for_budget(prompt_len: usize, summary_len: usize) -> Self {
        Self {
            turn: 1,
            attempt: 1,
            branch_id: "b1".into(),
            prompt_len,
            summary_len,
            round_count: 0,
            assistant_bytes: 0,
            argument_bytes: 0,
            result_bytes: 0,
            file_salt: [0; 16],
            start: log_file::Offset::FIRST,
            end: log_file::Offset::FIRST,
        }
    }
}

/// Metadata-only cursor over committed turns. Prompts, summaries and rounds
/// remain in the log until requested.
#[derive(Debug, Clone, Default)]
pub struct HistoryCursor {
    turns: Vec<HistoryTurn>,
}

impl HistoryCursor {
    pub(crate) fn new(turns: Vec<HistoryTurn>) -> Self {
        Self { turns }
    }

    #[cfg(test)]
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
    /// Number of committed rounds on this branch; payloads remain in the log.
    pub round_count: usize,
    pub summary: String,
    pub prompt: String,
    /// Prior-turn metadata for this branch (empty when `replay`). Payloads are
    /// read from the log on demand. Sibling branches are never mixed in.
    pub history: HistoryCursor,
    /// The log validates this handle on each transition.
    pub(crate) request: log_file::Request,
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
    Busy,
    Lock(String),
    AppendDurabilityUnknown(String),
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
            StoreError::Busy => "session busy".to_string(),
            StoreError::Lock(m) => format!("session lock: {m}"),
            StoreError::AppendDurabilityUnknown(m) => format!(
                "session append durability is unknown; the transaction may exist and must be resolved before retry: {m}"
            ),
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
impl From<log_file::StoreError> for StoreError {
    fn from(error: log_file::StoreError) -> Self {
        use log_file::StoreError as E;
        match error {
            E::Busy => Self::Busy,
            E::Stale | E::File(LogError::Stale) => Self::Stale,
            E::File(LogError::Version(v)) => Self::UnsupportedFormat { found: v.into() },
            E::File(LogError::Io(e)) => Self::Io(e.to_string()),
            E::AppendDurabilityUnknown(e) => Self::AppendDurabilityUnknown(e.to_string()),
            E::Invalid(_) | E::Limit | E::Transition => Self::Invalid(error.to_string()),
            _ => Self::Corrupt(error.to_string()),
        }
    }
}

#[derive(Clone, Copy, Default)]
pub(crate) struct StoreMetrics {
    pub input_bytes: u64,
    pub output_bytes: u64,
}

pub struct SessionStore {
    pub session_dir: PathBuf,
    pub session_id: String,
    inner: Arc<Mutex<Store>>,
    observations: Mutex<telemetry::Observations>,
    ingress: Mutex<Option<ingress::Runtime>>,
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

    /// Logical session path for the output envelope.
    pub fn path(&self) -> Result<PathBuf, String> {
        let sessions_dir = paths::sessions_root()?;
        Ok(sessions_dir.join(&self.id))
    }
}
impl SessionStore {
    pub(crate) fn verify_at(session: &SessionId, config: &Path) -> Result<(), StoreError> {
        let root = config.join("code-rs-sessions");
        version::refuse_directory(&root, &session.id)?;
        log_file::verify(&root, &session.id).map_err(log_file::StoreError::from)?;
        Ok(())
    }
    pub fn load(session: &SessionId) -> Result<Self, StoreError> {
        Self::load_at(session, &paths::config_root().map_err(StoreError::Io)?)
    }
    pub fn load_at(session: &SessionId, config: &Path) -> Result<Self, StoreError> {
        Self::open_in(session, config, None, false)
    }
    pub(crate) fn open_existing(
        session: &SessionId,
        config: &Path,
        cwd: &Path,
    ) -> Result<Option<Self>, StoreError> {
        let root = config.join("code-rs-sessions");
        if !root
            .try_exists()
            .map_err(|e| StoreError::Io(e.to_string()))?
            || log_file::discover(&root, &session.id)
                .map_err(log_file::StoreError::from)?
                .is_empty()
        {
            return Ok(None);
        }
        Self::open_in(session, config, Some(cwd), false).map(Some)
    }
    pub(crate) fn open_in(
        session: &SessionId,
        config: &Path,
        cwd: Option<&Path>,
        read_only: bool,
    ) -> Result<Self, StoreError> {
        let root = config.join("code-rs-sessions");
        version::refuse_directory(&root, &session.id)?;
        let inner = match cwd {
            Some(path) if !read_only => Store::open(&root, &session.id, path)?,
            Some(path) => Store::open_read_only(&root, &session.id, path)?,
            None => Store::open_unbound(&root, &session.id, !read_only)?,
        };
        Ok(Self {
            session_dir: root.join(&session.id),
            session_id: session.id.clone(),
            inner: Arc::new(Mutex::new(inner)),
            observations: Default::default(),
            ingress: Default::default(),
        })
    }
    pub(crate) fn log(&self) -> Result<MutexGuard<'_, Store>, StoreError> {
        self.inner
            .lock()
            .map_err(|_| StoreError::Lock("store mutex poisoned".into()))
    }
    pub fn session_dir(&self) -> &Path {
        &self.session_dir
    }
    pub fn session_root(&self) -> &Path {
        &self.session_dir
    }
    pub(crate) fn container_binding(&self) -> Result<Option<ContainerBinding>, StoreError> {
        Ok(self.log()?.container_binding().cloned())
    }

    /// Whether any turn has been reserved in this session.
    pub(crate) fn has_turns(&self) -> Result<bool, StoreError> {
        Ok(self.log()?.has_turns())
    }

    /// Whether this request returns a completed turn from the journal.
    pub(crate) fn replays_request(
        &self,
        turn: Option<u32>,
        branch: Option<&str>,
        prompt: &str,
    ) -> Result<bool, StoreError> {
        Ok(self.log()?.replays(turn, branch, prompt)?)
    }

    /// Bind an unused session; the binding rides its first reservation.
    pub(crate) fn bind_container(&self, binding: ContainerBinding) -> Result<(), StoreError> {
        Ok(self.log()?.bind_container(binding)?)
    }

    pub fn verify_workspace_identity(&self, identity: (u64, u64)) -> Result<(), StoreError> {
        let log = self.log()?;
        let ws = &log.head().workspace;
        if (ws.dev, ws.ino) != identity {
            return Err(StoreError::Invalid("workspace identity changed".into()));
        }
        Ok(())
    }
    pub fn set_digest_size_floor(&self, floor: usize) -> Result<(), DigestFloorError> {
        self.log()
            .map_err(|e| DigestFloorError::Recovery(e.to_string()))?
            .set_digest_size_floor(floor)
    }
    pub fn start_request(
        &self,
        turn: Option<u32>,
        branch: Option<&str>,
        prompt: &str,
        cwd: &Path,
    ) -> Result<ReservedRequest, StoreError> {
        let workspace = crate::tools::WorkspaceCap::open(cwd).map_err(StoreError::Invalid)?;
        self.start_request_with_workspace(turn, branch, prompt, cwd, &workspace)
    }
    pub fn start_request_with_workspace(
        &self,
        turn: Option<u32>,
        branch: Option<&str>,
        prompt: &str,
        cwd: &Path,
        workspace: &crate::tools::WorkspaceCap,
    ) -> Result<ReservedRequest, StoreError> {
        self.begin_reservation_observation();
        let result = (|| {
            let mut log = self.log()?;
            let current = crate::tools::WorkspaceCap::open(cwd).map_err(StoreError::Invalid)?;
            if workspace.identity() != current.identity() {
                return Err(StoreError::Invalid(
                    "workspace identity changed before reservation".into(),
                ));
            }
            let pinned = &log.head().workspace;
            // The pin stores the canonical path; compare it with the canonical request path
            // so a symlinked spelling such as /var for /private/var cannot skip the check.
            let canonical = cwd
                .canonicalize()
                .map_err(|e| StoreError::Invalid(format!("workspace path: {e}")))?;
            if Path::new(&pinned.cwd) == canonical && (pinned.dev, pinned.ino) != current.identity()
            {
                return Err(StoreError::Invalid(
                    "session workspace identity changed".into(),
                ));
            }
            let request = log.start_request(turn, branch, prompt, cwd)?;
            let history = log.prior_turns(&request)?;
            Ok(ReservedRequest::new(request, history))
        })();
        self.reservation_observed(&result);
        result
    }
    pub fn read_archived_round(
        &self,
        branch: &str,
        ordinal: usize,
    ) -> Result<RoundRecord, StoreError> {
        Ok(self.log()?.read_round(branch, ordinal)?)
    }
    pub fn generation(&self) -> u64 {
        self.inner.lock().expect("session log").generation()
    }
    pub fn journal_id(&self) -> String {
        self.inner
            .lock()
            .expect("session log")
            .journal_id()
            .to_owned()
    }
    pub fn profile_branch_count(&self) -> Option<u64> {
        self.log().ok()?.branch_count()
    }
    /// Whether the turn is between sends, which is the only point it can move to a new log.
    pub(crate) fn can_cut(&self, r: &ReservedRequest) -> Result<bool, StoreError> {
        Ok(self.log()?.can_cut(&r.request)?)
    }

    pub(crate) fn seed_progress(&self, r: &ReservedRequest) -> Option<(usize, usize)> {
        self.inner
            .lock()
            .expect("session log")
            .seed_progress(&r.request)
    }
}

impl ReservedRequest {
    pub(crate) fn new(request: log_file::Request, history: Vec<HistoryTurn>) -> Self {
        Self {
            branch_id: request.branch_id.clone(),
            turn: request.turn,
            attempt: request.attempt,
            replay: request.replay,
            retry: request.retry,
            round_count: request.round_count,
            summary: request.summary.clone(),
            prompt: request.prompt.clone(),
            history: HistoryCursor::new(history),
            request,
        }
    }
}

/// Why a digest-size-floor application failed: a tightening the registry refused (an
/// actionable configuration refusal) or a failure recovering the durable context state
/// this store was opened from. The arms surface differently at the CLI boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DigestFloorError {
    /// The resolved floor is below the session's active floor: name both numbers and the
    /// remediation so the operator can raise the flag or start a new session.
    Refused { requested: usize, active: usize },
    /// The store could not be accessed to read the current floor.
    Recovery(String),
    /// The floor could not be staged for the next turn.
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
