//! One authenticated selector and one lock per session. Journal data, including
//! the vault and provider ledger, is independent for each generation.
use super::*;
use crate::safe_file::{read_artifact, ArtifactError};
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};

const LOCATOR: &str = "journal-locator";
const PARENT: &str = "journal-parent";
const INITIAL: &str = "initial";
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct Head {
    pub id: String,
    pub generation: u64,
    pub branch: String,
    pub rounds: usize,
    pub requests: usize,
    pub turn: u32,
    pub operation: pages::Id,
    binding: pages::Id,
}
impl Head {
    fn initial() -> Self {
        Self {
            id: INITIAL.into(),
            generation: 0,
            branch: String::new(),
            rounds: 0,
            requests: 0,
            turn: 1,
            operation: [0; 32],
            binding: [0; 32],
        }
    }
    fn signed(&self, root: &openat::Dir, session: &str) -> Result<Vec<u8>, StoreError> {
        let tag = pages::authenticate(root, b"session locator 13", &(session, self))?;
        pages::encode(&(self, tag))
    }
    fn decode(bytes: &[u8], root: &openat::Dir, session: &str) -> Result<Self, StoreError> {
        let (head, tag): (Self, pages::Id) =
            serde_json::from_slice(bytes).map_err(|_| pages::corrupt())?;
        if !keyed_digest::constant_time_eq(
            &tag,
            &pages::authenticate(root, b"session locator 13", &(session, &head))?,
        ) || !is_safe_component(&head.id)
        {
            return Err(pages::corrupt());
        }
        Ok(head)
    }
    pub fn path(&self, root: &Path) -> PathBuf {
        if self.generation == 0 {
            root.to_owned()
        } else {
            root.join(&self.id)
        }
    }
    pub fn directory(&self, root: &openat::Dir) -> Result<openat::Dir, StoreError> {
        if self.generation == 0 {
            return root.sub_dir(".").map_err(io);
        }
        let dir = root.sub_dir(&self.id).map_err(|_| pages::corrupt())?;
        if self.binding != pages::authenticate(&dir, b"journal identity 13", &self.id)? {
            return Err(pages::corrupt());
        }
        snapshot::require_manifest(&dir)?;
        Ok(dir)
    }
}
fn io(error: std::io::Error) -> StoreError {
    StoreError::Io(format!("journal publication: {error}"))
}
fn sync(dir: &openat::Dir) -> Result<(), StoreError> {
    dir.open_file(".").and_then(|f| f.sync_all()).map_err(io)
}

pub(super) fn current(root: &openat::Dir, session: &str) -> Result<Head, StoreError> {
    match read_artifact(root, LOCATOR, 4096) {
        Ok(bytes) => Head::decode(&bytes, root, session),
        Err(ArtifactError::NotFound { .. }) if !snapshot::has_manifest(root)? => {
            Ok(Head::initial())
        }
        _ => Err(pages::corrupt()),
    }
}
pub(super) fn initialize(root: &openat::Dir, session: &str) -> Result<(), StoreError> {
    let bytes = Head::initial().signed(root, session)?;
    crate::safe_file::publish_artifact(root, LOCATOR, &bytes, open_regular_at).map_err(io)
}
pub(super) fn select(
    root: &openat::Dir,
    session: &str,
    id: Option<&str>,
) -> Result<(Head, openat::Dir), StoreError> {
    if id.is_some_and(|id| !is_safe_component(id)) {
        return Err(StoreError::Invalid("invalid journal id".into()));
    }
    let mut head = current(root, session)?;
    loop {
        let dir = head.directory(root)?;
        if id.is_none_or(|id| id == head.id) {
            return Ok((head, dir));
        }
        if head.generation == 0 {
            return Err(StoreError::Invalid("unknown journal".into()));
        }
        let bytes = read_artifact(&dir, PARENT, 4096).map_err(|_| pages::corrupt())?;
        let parent = Head::decode(&bytes, root, session)?;
        if parent.generation.checked_add(1) != Some(head.generation) {
            return Err(pages::corrupt());
        }
        head = parent;
    }
}

pub(super) struct Journal {
    pub root: openat::Dir,
    pub path: PathBuf,
    pub head: Head,
    invalid: AtomicBool,
}
impl Journal {
    pub fn new(root: openat::Dir, path: PathBuf, head: Head) -> Self {
        Self {
            root,
            path,
            head,
            invalid: AtomicBool::new(false),
        }
    }
    pub fn check(&self, session: &str) -> Result<(), StoreError> {
        if self.invalid.load(Ordering::Acquire) || current(&self.root, session)? != self.head {
            return Err(StoreError::Stale);
        }
        Ok(())
    }
}
impl SessionStore {
    pub fn journal_id(&self) -> &str {
        &self.journal.head.id
    }
    pub fn generation(&self) -> u64 {
        self.journal.head.generation
    }
    pub(crate) fn seed_progress(&self, r: &ReservedRequest) -> Option<(usize, usize)> {
        let head = &self.journal.head;
        (head.branch == r.branch_id).then_some((head.rounds, head.requests))
    }
    pub(crate) fn promotion_head(
        &self,
        r: &ReservedRequest,
    ) -> Result<(u64, [u8; 16]), StoreError> {
        self.locked(|| {
            self.with_branch(r, |s| self.live_branch(s, r).map(|_| ()))?;
            self.with_loaded(|l| Ok((l.cursor.seq, l.cursor.digest)))
        })
    }
    pub(crate) fn promote(
        &self,
        r: &ReservedRequest,
        expected: (u64, [u8; 16]),
        requests: &[serdes_ai::core::ModelRequest],
        rounds: usize,
    ) -> Result<(Self, ReservedRequest), StoreError> {
        self.locked(|| {
            let (fresh, next) = self.promotion_state(r, expected, rounds)?;
            let root = &self.journal.root;
            let operation = pages::authenticate(
                root,
                b"promotion 13",
                &(self.journal_id(), expected, &r.owner, &r.branch_id),
            )?;
            let id = format!("j{}", paths::random_token_hex());
            let staging = format!(".stage-{id}");
            root.create_dir(&staging, 0o700).map_err(io)?;
            let dir = root.sub_dir(&staging).map_err(io)?;
            point("stage")?;
            let loaded = snapshot::replace_materialized(&dir, &fresh)?;
            point("snapshot")?;
            let head = Head {
                id: id.clone(),
                generation: self
                    .generation()
                    .checked_add(1)
                    .ok_or_else(pages::corrupt)?,
                branch: r.branch_id.clone(),
                turn: r.turn,
                rounds,
                requests: requests.len(),
                operation,
                binding: pages::authenticate(&dir, b"journal identity 13", &id)?,
            };
            let mut child = Self::from_journal(
                Journal::new(
                    root.sub_dir(".").map_err(io)?,
                    self.journal.path.clone(),
                    head,
                ),
                dir,
                self.file.try_clone().map_err(io)?,
                self.session_id.clone(),
            );
            child.session_dir = self.journal.path.join(&staging);
            *child.cache.get_mut().map_err(|_| pages::corrupt())? = Some(loaded);
            self.stage_progress(&child, &next, requests)?;
            point("seed")?;
            crate::safe_file::publish_artifact(
                &child.dir,
                PARENT,
                &self.journal.head.signed(root, &self.session_id)?,
                open_regular_at,
            )
            .map_err(io)?;
            sync(&child.dir)?;
            point("child-sync")?;
            root.local_rename(&staging, &id).map_err(io)?;
            point("install")?;
            sync(root)?;
            point("install-sync")?;
            child.session_dir = self.journal.path.join(&id);
            child
                .context
                .get_mut()
                .map_err(|_| pages::corrupt())?
                .take();
            self.with_branch(r, |s| self.live_branch(s, r).map(|_| ()))?;
            self.publish(&child.journal.head)?;
            Ok((child, next))
        })
    }
    /// Validate the promotion preconditions and build the fresh journal state and the
    /// reservation that continues in it. Reads only; nothing durable happens here.
    fn promotion_state(
        &self,
        r: &ReservedRequest,
        expected: (u64, [u8; 16]),
        rounds: usize,
    ) -> Result<(SessionState, ReservedRequest), StoreError> {
        let mut state = self.with_loaded(|l| {
            if (l.cursor.seq, l.cursor.digest) != expected {
                return Err(StoreError::Stale);
            }
            if l.sidecar_frontier.root.pending != 1 {
                return Err(StoreError::Busy(
                    "reclaim or finish competing reservations before rollover".into(),
                ));
            }
            Ok(l.state.clone())
        })?;
        let mut branch = self.with_branch(r, |s| self.live_branch(s, r).cloned())?;
        if branch.round_count != rounds {
            return Err(StoreError::Stale);
        }
        self.check_promotion_boundary(r, rounds)?;
        let mut next = r.clone();
        next.owner = new_owner();
        next.history = HistoryCursor::default();
        next.round_count = rounds;
        branch.owner.clone_from(&next.owner);
        branch.parent_branch = None;
        branch.parent_turn = 0;
        branch.parent_attempt = 0;
        branch.telemetry = None;
        branch.stream_retries.clear();
        branch.round_count = 0;
        branch.tool_entry_count = 0;
        branch.assistant_bytes = 0;
        branch.argument_bytes = 0;
        branch.result_bytes = 0;
        branch.final_round_has_calls = false;
        branch.final_round_assistant_digest = [0; 32];
        let mut fresh = SessionState::empty(&self.session_id);
        fresh.provider_epoch = state
            .provider_epoch
            .checked_add(1)
            .ok_or_else(pages::corrupt)?;
        fresh.first_turn = r.turn;
        fresh.cwd = state.cwd.take();
        fresh.cwd_dev = state.cwd_dev;
        fresh.cwd_ino = state.cwd_ino;
        fresh.next_branch_seq = state.next_branch_seq;
        fresh.branches.push(branch);
        Ok((fresh, next))
    }
    fn stage_progress(
        &self,
        child: &Self,
        r: &ReservedRequest,
        requests: &[serdes_ai::core::ModelRequest],
    ) -> Result<(), StoreError> {
        let floor = self
            .lock_context()?
            .as_ref()
            .map(|s| s.filters.rules().size_floor);
        if let Some(floor) = floor {
            let mut context = context_persist::existing_context_state(child)?;
            Self::apply_digest_size_floor(&mut context, floor)
                .map_err(|e| StoreError::Invalid(e.to_string()))?;
            *child.lock_context()? = Some(context);
        }
        for ordinal in 0..r.round_count {
            let mut round = self.read_archived_round(&r.branch_id, ordinal)?;
            round.thinking.clear();
            round.continuation = None;
            child.append_event(log::Event::Checkpoint {
                branch_id: r.branch_id.clone(),
                owner: r.owner.clone(),
                rounds: vec![round],
                lease_expiry: now_secs().saturating_add(crate::limits::TIMEOUT_LEASE_SECONDS),
            })?;
        }
        let source = self
            .pin_current_prefix(&r.branch_id)?
            .map_or(0, |pin| pin.head().array_len);
        child.record_seed_prefix(r, requests, source)?;
        Ok(())
    }
    fn publish(&self, head: &Head) -> Result<(), StoreError> {
        let root = &self.journal.root;
        let temp = format!(".locator-{}", head.id);
        let mut file = open_regular_at(
            root,
            &temp,
            libc::O_CREAT | libc::O_EXCL | libc::O_WRONLY,
            0o600,
        )
        .map_err(io)?;
        file.write_all(&head.signed(root, &self.session_id)?)
            .map_err(io)?;
        point("write")?;
        file.sync_all().map_err(io)?;
        point("locator-sync")?;
        root.local_rename(&temp, LOCATOR).map_err(io)?;
        self.journal.invalid.store(true, Ordering::Release);
        point("replace")
            .and_then(|_| sync(root))
            .and_then(|_| point("ack"))
            .map_err(|_| StoreError::InstalledDurabilityUnknown)
    }
}
#[cfg(not(test))]
fn point(_: &str) -> Result<(), StoreError> {
    Ok(())
}
#[cfg(test)]
fn point(name: &str) -> Result<(), StoreError> {
    tests::fault(name)
}
#[cfg(test)]
mod tests;
