//! Verified, read-only access to session metadata and one archived round at a time.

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
    store: SessionStore,
    state: SessionState,
    journal_id: String,
    generation: u64,
}

impl ReadView {
    /// `None` when the session does not exist. Opening is read-only and never initializes
    /// a missing store or repairs a log.
    pub(crate) fn open(
        session: &SessionId,
        config_root: &Path,
    ) -> Result<Option<Self>, StoreError> {
        let root = config_root.join("code-rs-sessions");
        if !root
            .try_exists()
            .map_err(|e| StoreError::Io(e.to_string()))?
            || log_file::discover(&root, &session.id)
                .map_err(log_file::StoreError::from)?
                .is_empty()
        {
            return Ok(None);
        }
        let store = SessionStore::open_in(session, config_root, None, true)?;
        let journal_id = store.journal_id();
        let generation = store.generation();
        let state = store.headings()?;
        Ok(Some(Self {
            store,
            state,
            journal_id,
            generation,
        }))
    }

    pub(crate) fn open_page(
        session: &SessionId,
        config_root: &Path,
        branch: Option<&str>,
        latest: bool,
    ) -> Result<Option<Self>, StoreError> {
        let root = config_root.join("code-rs-sessions");
        if !root
            .try_exists()
            .map_err(|e| StoreError::Io(e.to_string()))?
            || log_file::discover(&root, &session.id)
                .map_err(log_file::StoreError::from)?
                .is_empty()
        {
            return Ok(None);
        }
        let store = SessionStore::open_in(session, config_root, None, true)?;
        let log = store.log()?;
        let heading = log.page_heading(branch, latest)?;
        let state = store.inspection(&log, heading.into_iter().collect())?;
        let journal_id = log.journal_id().to_owned();
        let generation = log.generation();
        drop(log);
        Ok(Some(Self {
            store,
            state,
            journal_id,
            generation,
        }))
    }

    pub(crate) fn store(&self) -> &SessionStore {
        &self.store
    }

    pub(crate) fn journal_id(&self) -> &str {
        &self.journal_id
    }

    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    pub(crate) fn last_activity(&self) -> Result<u64, StoreError> {
        let modified = self.store.log()?.modified()?;
        let nanos = modified
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|error| StoreError::Io(error.to_string()))?
            .as_nanos();
        Ok(u64::try_from(nanos).unwrap_or(u64::MAX))
    }

    pub(crate) fn state(&self) -> &SessionState {
        &self.state
    }

    pub(crate) fn branch(&self, id: &str) -> Result<Option<BranchRecord>, StoreError> {
        let Some(row) = self.state.branches.iter().find(|row| row.branch_id == id) else {
            return Ok(None);
        };
        let mut branch = row.clone();
        branch.prompt = self.store.log()?.branch_prompt(id)?;
        branch.digest = crate::limits::prompt_digest(&branch.prompt);
        Ok(Some(branch))
    }

    pub(crate) fn round(
        &self,
        branch: &str,
        ordinal: usize,
        _committed: usize,
    ) -> Result<RoundRecord, StoreError> {
        self.store.read_archived_round(branch, ordinal)
    }

    /// Return a draft request projection without reserving or writing anything.
    pub(crate) fn next_request(
        &self,
        branch: Option<&str>,
        prompt: &str,
    ) -> Result<ReservedRequest, StoreError> {
        if let Some(branch) = branch {
            if !self
                .state
                .branches
                .iter()
                .any(|row| row.branch_id == branch)
            {
                return Err(StoreError::Invalid(format!("unknown branch {branch}")));
            }
        }
        let (request, history) = self
            .store
            .log()?
            .project_request(branch, prompt)
            .map_err(StoreError::from)?;
        Ok(ReservedRequest::new(request, history))
    }
}

/// Represent a first request draft without opening or writing a session store.
pub(crate) fn first_request(prompt: &str) -> ReservedRequest {
    ReservedRequest::new(log_file::Request::draft(prompt), Vec::new())
}
