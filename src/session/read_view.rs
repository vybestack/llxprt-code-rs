//! A verified, read-only view of a session for consumers that need one branch at a
//! time: history pages and next-request projections. Nothing is created or repaired, and
//! the session is never materialized as a whole.

use super::provider_turn::bound_calls::{self, CalibrationPair};
use super::provider_turn::AdmittedCall;
use super::*;

impl SessionState {
    /// Whether a turn could run in `cwd`, whose directory identity is `identity`.
    pub(crate) fn pins(&self, cwd: &Path, identity: (u64, u64)) -> bool {
        self.cwd.as_deref().is_none_or(|pinned| {
            pinned == cwd.to_string_lossy() && (self.cwd_dev, self.cwd_ino) == identity
        })
    }
}

pub(crate) struct ReadView {
    read: snapshot::SharedRead,
    session_id: String,
}

impl ReadView {
    /// `None` when the session does not exist.
    pub(crate) fn open(
        session: &SessionId,
        config_root: &Path,
    ) -> Result<Option<Self>, StoreError> {
        if !config_root
            .join("code-rs-sessions")
            .join(&session.id)
            .is_dir()
        {
            return Ok(None);
        }
        Ok(Some(Self {
            read: snapshot::open_shared(session, config_root, None)?,
            session_id: session.id.clone(),
        }))
    }

    pub(crate) fn journal_id(&self) -> &str {
        &self.read.head.id
    }

    pub(crate) fn generation(&self) -> u64 {
        self.read.head.generation
    }

    /// Session-wide facts. Its branch list is not populated; use [`Self::branch`].
    pub(crate) fn state(&self) -> &SessionState {
        &self.read.loaded.state
    }

    pub(crate) fn latest_completed(&self) -> Option<String> {
        self.read.loaded.sidecar_frontier.root.latest.clone()
    }

    pub(crate) fn newest(&self) -> Result<Option<String>, StoreError> {
        self.read
            .loaded
            .sidecar_frontier
            .root
            .newest(&self.read.dir)
    }

    pub(crate) fn branch(&self, id: &str) -> Result<Option<BranchRecord>, StoreError> {
        Ok(self
            .read
            .loaded
            .sidecar_frontier
            .root
            .get(&self.read.dir, id)?
            .map(|row| row.branch))
    }

    pub(crate) fn round(
        &self,
        branch: &str,
        ordinal: usize,
        committed: usize,
    ) -> Result<RoundRecord, StoreError> {
        SessionStore::read_archived_round_through_from_dir(
            &self.read.dir,
            branch,
            ordinal,
            committed,
        )
    }

    /// The reservation a new turn with `prompt` would get, without reserving it. `replay`
    /// is set when that prompt already completed there, so nothing would be sent.
    pub(crate) fn next_request(
        &self,
        branch: Option<&str>,
        prompt: &str,
    ) -> Result<ReservedRequest, StoreError> {
        let mut state = self.read.loaded.state.clone();
        let mut cursor = branch
            .map(str::to_owned)
            .or_else(|| self.latest_completed());
        while let Some(id) = cursor {
            let row = self
                .branch(&id)?
                .ok_or_else(|| StoreError::Invalid(format!("unknown branch {id}")))?;
            if state.branches.len() >= self.read.loaded.sidecar_frontier.root.count {
                return Err(pages::corrupt());
            }
            cursor = row.parent_branch.clone();
            state.branches.push(row);
        }
        state.branches.reverse();
        let current = SessionStore::select_current(&state, branch)?;
        let turn = SessionStore::request_target(&state, current, None)?;
        let parent = current.map(|index| state.branches[index].branch_id.clone());
        let replay = match self.read.loaded.sidecar_frontier.root.matching(
            &self.read.dir,
            parent.as_deref(),
            turn,
            prompt,
        )? {
            Some(id) => self
                .branch(&id)?
                .is_some_and(|b| b.lifecycle == Lifecycle::Completed),
            None => false,
        };
        Ok(ReservedRequest {
            branch_id: parent.unwrap_or_default(),
            turn,
            attempt: 1,
            replay,
            retry: false,
            round_count: 0,
            summary: String::new(),
            prompt: prompt.to_string(),
            history: SessionStore::prior_history(&state, current, turn)?,
            owner: String::new(),
        })
    }

    pub(crate) fn admitted_call(&self, branch: &str) -> Result<Option<AdmittedCall>, StoreError> {
        bound_calls::admitted_call_in(
            &self.read.dir,
            &self.read.loaded.sidecar_frontier.root.provider,
            branch,
        )
    }

    pub(crate) fn calibration_pairs(&self) -> Result<Vec<CalibrationPair>, StoreError> {
        bound_calls::calibration_pairs_in(
            &self.read.dir,
            &self.read.loaded.sidecar_frontier.root.provider,
        )
    }

    /// The saved request prefix `parent` sent, and whether any request was ever saved.
    pub(crate) fn sent_prefix(
        &self,
        parent: &str,
    ) -> Result<(Option<prefix::PinnedPrefix>, bool), StoreError> {
        let saved = context_recover::read_prefix(&self.read.dir, &self.session_id)
            .map_err(StoreError::Invalid)?;
        match saved {
            Some((prefix, sent)) => Ok((prefix.pin_current(parent)?, sent)),
            None => Ok((None, false)),
        }
    }
}
