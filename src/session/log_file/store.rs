use super::{
    discover, format::OVERHEAD, records::*, reduce::Turn, LogError, LogFile, Offset, Record,
    MAX_SCAN_BYTES,
};
use std::{io::ErrorKind, path::Path};

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("session busy")]
    Busy,
    #[error("invalid session request: {0}")]
    Invalid(&'static str),
    #[error("invalid turn transition")]
    Transition,
    #[error("stale request")]
    Stale,
    #[error("invalid session log sequence")]
    Corrupt,
    #[error("session limit exceeded")]
    Limit,
    #[error("append durability unknown: {0}")]
    AppendDurabilityUnknown(LogError),
    #[error(transparent)]
    File(LogError),
    #[error(transparent)]
    Payload(#[from] PayloadError),
}
impl From<LogError> for StoreError {
    fn from(e: LogError) -> Self {
        match e {
            LogError::Busy => Self::Busy,
            other => Self::File(other),
        }
    }
}
pub(super) type Result<T> = std::result::Result<T, StoreError>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub branch_id: String,
    pub turn: u32,
    pub attempt: u32,
    pub replay: bool,
    pub retry: bool,
    pub round_count: usize,
    pub summary: String,
    pub prompt: String,
    pub start: Offset,
    pub(super) end: Option<Offset>,
    pub(super) file_salt: [u8; 16],
}

pub struct Store {
    pub(super) log: LogFile,
    pub(super) pinned: std::cell::RefCell<super::history::PinnedFrames>,
    pub(super) head: Head,
    pub(super) active: Option<Turn>,
    pub(super) admitted: Option<Turn>,
    pub(super) preview: Option<TurnEnd>,
    pub(super) settings_digest: [u8; 32],
    pub(crate) system_message: Option<Message>,
    pub(super) pending_policy: Option<Policy>,
    pub(super) pending_floor: Option<usize>,
    pub(super) pending_container: Option<ContainerBinding>,
    pub(super) syncs: usize,
    pub(super) poisoned: bool,
}

impl Workspace {
    pub(super) fn resolve(cwd: &Path) -> Result<Self> {
        let cwd = cwd.canonicalize().map_err(LogError::Io)?;
        let cap =
            crate::tools::WorkspaceCap::open(&cwd).map_err(|_| StoreError::Invalid("workspace"))?;
        let (dev, ino) = cap.identity();
        Ok(Self {
            cwd: cwd.to_string_lossy().into_owned(),
            dev,
            ino,
        })
    }
}

impl Store {
    pub fn open(root: &Path, name: &str, cwd: &Path) -> Result<Self> {
        Self::load(root, name, Some(cwd), true)
    }
    pub fn open_read_only(root: &Path, name: &str, cwd: &Path) -> Result<Self> {
        Self::load(root, name, Some(cwd), false)
    }
    /// Inspection has no caller workspace. The first authenticated start or Head
    /// supplies the identity, and subsequent reservations still verify it.
    pub(crate) fn open_unbound(root: &Path, name: &str, writable: bool) -> Result<Self> {
        Self::load(root, name, None, writable)
    }
    fn load(root: &Path, name: &str, cwd: Option<&Path>, writable: bool) -> Result<Self> {
        if !crate::session::is_safe_component(name) {
            return Err(StoreError::Invalid("session name"));
        }
        let workspace = cwd.map(Workspace::resolve).transpose()?;
        let log = if !writable && cwd.is_none() {
            LogFile::open_transcript(root, name)?
        } else if !writable {
            LogFile::open_latest_read_only(root, name)?
        } else if !root.try_exists().map_err(LogError::Io)? || discover(root, name)?.is_empty() {
            match LogFile::create(root, name, 1) {
                Err(LogError::Io(e)) if e.kind() == ErrorKind::AlreadyExists => {
                    LogFile::open_latest(root, name)?
                }
                other => other?,
            }
        } else {
            LogFile::open_latest(root, name)?
        };
        Self::from_log(log, workspace)
    }
    pub(super) fn from_log(log: LogFile, workspace: Option<Workspace>) -> Result<Self> {
        let head = Head {
            generation: 0,
            journal_id: "initial".into(),
            progress: None,
            seed_tip: None,
            calls: Default::default(),
            active_tip: None,
            latest_completed: None,
            next_branch_seq: 1,
            first_turn: 1,
            turn_count: 0,
            totals: Totals::default(),
            policy: Policy::default(),
            context: Default::default(),
            workspace: workspace.unwrap_or_default(),
            last_attempt: None,
            container: None,
        };
        let mut store = Self {
            pinned: Default::default(),
            log,
            head,
            active: None,
            admitted: None,
            preview: None,
            settings_digest: [0; 32],
            system_message: None,
            pending_policy: None,
            pending_floor: None,
            pending_container: None,
            syncs: 0,
            poisoned: false,
        };
        store.recover()?;
        Ok(store)
    }
    pub(crate) fn branch_count(&self) -> Option<u64> {
        self.head
            .turn_count
            .checked_add(u64::from(self.active.is_some()))
    }
    pub fn head(&self) -> &Head {
        &self.head
    }
    pub fn last_end(&self) -> Result<Option<TurnEnd>> {
        if let Some(end) = &self.preview {
            return Ok(Some(end.clone()));
        }
        self.head
            .active_tip
            .map(|pos| Ok(TurnEnd::decode(&self.log.read_at(pos)?)?))
            .transpose()
    }
    pub fn sync_count(&self) -> usize {
        self.syncs
    }
    pub fn configure(&mut self, settings_digest: [u8; 32], policy: Option<Policy>) -> Result<()> {
        self.idle()?;
        if let Some(p) = &policy {
            p.encode()?;
        }
        self.settings_digest = settings_digest;
        self.pending_policy = policy;
        Ok(())
    }
    fn open_turn(&self) -> Option<&Turn> {
        self.active.as_ref().or(self.admitted.as_ref())
    }
    /// The session's container binding, including an open turn's.
    pub(crate) fn container_binding(&self) -> Option<&ContainerBinding> {
        self.open_turn()
            .and_then(|turn| turn.container.as_ref())
            .or(self.head.container.as_ref())
    }
    /// Whether any turn was ever reserved, including an open one.
    pub(crate) fn has_turns(&self) -> bool {
        self.open_turn().is_some() || self.head.turn_count > 0
    }
    /// Bind the first reservation. A session that already has a turn keeps
    /// the execution mode it started with.
    pub(crate) fn bind_container(&mut self, binding: ContainerBinding) -> Result<()> {
        self.idle()?;
        if self.has_turns() {
            return Err(StoreError::Invalid(
                "execution binding is fixed by the first turn",
            ));
        }
        self.pending_container = Some(binding);
        Ok(())
    }
    pub(super) fn idle(&self) -> Result<()> {
        self.log.check_writer()?;
        if self.active.is_some() || self.poisoned {
            return Err(StoreError::Transition);
        }
        Ok(())
    }
    pub(super) fn current(&self, r: &Request) -> Result<&Turn> {
        let turn = self.active.as_ref().ok_or(StoreError::Transition)?;
        if self.poisoned || &turn.request != r {
            return Err(StoreError::Stale);
        }
        Ok(turn)
    }
    pub(super) fn write(&mut self, batch: Batch, sync: bool) -> Result<()> {
        self.log.check_writer()?;
        if self.poisoned {
            return Err(StoreError::Stale);
        }
        // A partial group must be resolved on reopen, never retried here.
        self.poisoned = true;
        for frame in batch.frames {
            self.log
                .append(frame.back, frame.kind, &frame.body)
                .map_err(StoreError::AppendDurabilityUnknown)?;
        }
        if sync {
            self.log
                .sync()
                .map_err(StoreError::AppendDurabilityUnknown)?;
            self.syncs += 1;
        }
        self.poisoned = false;
        Ok(())
    }
}

/// Prepare the entire group before its first append, including all size checks.
pub(super) struct Batch {
    pub frames: Vec<Record>,
    pub next: u64,
    back: Option<Offset>,
}
impl Batch {
    pub fn fresh() -> Self {
        Self {
            frames: vec![],
            next: Offset::FIRST.get(),
            back: None,
        }
    }
    pub fn new(log: &LogFile, back: Option<Offset>) -> Self {
        Self {
            frames: Vec::new(),
            next: log.end,
            back,
        }
    }
    pub fn push<P: Payload>(&mut self, value: &P) -> Result<Offset> {
        let offset = Offset::new(self.next)?;
        let body = value.encode()?;
        self.next += (body.len() + OVERHEAD) as u64;
        self.frames.push(Record {
            offset,
            kind: P::KIND,
            back: self.back,
            body,
        });
        self.back = Some(offset);
        Ok(offset)
    }
    pub fn check_budget(&self, start: Offset) -> Result<()> {
        // Even a crash during the close must leave the preceding Head in scan range.
        let reserve = (Head::LIMIT + TurnEnd::LIMIT + Telemetry::LIMIT + 3 * OVERHEAD) as u64;
        if self.next - start.get() + reserve > MAX_SCAN_BYTES {
            return Err(StoreError::Limit);
        }
        Ok(())
    }
}
