//! A transaction updates one branch. Other branches remain reachable through
//! immutable directory pages. Only explicit transcript reads expand the tree.
use super::*;
use pages::{corrupt, Draft, Index, Lookup};
use records::{BranchFrontier, SidecarFrontier};
use serde::{Deserialize, Serialize};

/// A committed root, or with [`Draft`] indexes the root one transaction is changing.
/// Only a committed root serializes, so a commit cannot authenticate unflushed rows.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Root<I = Index> {
    pub branches: I,
    pub provider: I,
    pub latest: Option<String>,
    pub count: usize,
    pub pending: usize,
    pub bytes: usize,
    pub tools: usize,
    pub control: Option<pages::Id>,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Row {
    pub branch: BranchRecord,
    pub frontier: BranchFrontier,
}

fn child(parent: Option<&str>, turn: u32, prompt: &str) -> (&'static str, String, u32, String) {
    (
        "child",
        parent.unwrap_or_default().into(),
        turn,
        log::full_digest(prompt.as_bytes()),
    )
}

impl Root {
    pub fn rebuild(
        &mut self,
        dir: &openat::Dir,
        rows: impl Iterator<Item = Row>,
    ) -> Result<(), StoreError> {
        let mut builder = Index::default().draft();
        let mut attempts = std::collections::BTreeMap::<u32, u32>::new();
        let mut children = std::collections::BTreeMap::new();
        for row in rows {
            let b = &row.branch;
            self.pending += usize::from(b.lifecycle == Lifecycle::Pending);
            builder.put(dir, ("ordinal", self.count), &b.branch_id)?;
            self.count += 1;
            attempts
                .entry(b.turn)
                .and_modify(|n| *n = (*n).max(b.attempt))
                .or_insert(b.attempt);
            children.insert(
                child(b.parent_branch.as_deref(), b.turn, &b.prompt),
                b.branch_id.clone(),
            );
            if b.lifecycle == Lifecycle::Completed {
                self.latest = Some(b.branch_id.clone());
            }
            self.bytes = self
                .bytes
                .checked_add(pages::encode(b)?.len() + 1)
                .ok_or_else(corrupt)?;
            self.tools = self
                .tools
                .checked_add(b.tool_entry_count)
                .ok_or_else(corrupt)?;
            if b.round_count != 0 {
                builder.put(dir, ("rounds", &b.branch_id), &row.frontier.rounds)?;
            }
            builder.put(dir, ("branch", &b.branch_id), &row)?;
        }
        for (turn, n) in attempts {
            builder.put(dir, ("attempt", turn), &n)?;
        }
        for (key, id) in children {
            builder.put(dir, key, &id)?;
        }
        self.branches = builder.flush(dir)?;
        Ok(())
    }

    pub fn draft(self) -> Root<Draft> {
        Root {
            branches: self.branches.draft(),
            provider: self.provider.draft(),
            latest: self.latest,
            count: self.count,
            pending: self.pending,
            bytes: self.bytes,
            tools: self.tools,
            control: self.control,
        }
    }
}

impl Root<Draft> {
    /// Publishes the pages this transaction changed; see [`Draft::flush`].
    pub fn flush(self, dir: &openat::Dir) -> Result<Root, StoreError> {
        Ok(Root {
            branches: self.branches.flush(dir)?,
            provider: self.provider.flush(dir)?,
            latest: self.latest,
            count: self.count,
            pending: self.pending,
            bytes: self.bytes,
            tools: self.tools,
            control: self.control,
        })
    }
    pub fn insert(
        &mut self,
        dir: &openat::Dir,
        row: Row,
        old: Option<(usize, usize)>,
    ) -> Result<(), StoreError> {
        let b = &row.branch;
        self.pending += usize::from(b.lifecycle == Lifecycle::Pending);
        if old.is_none() {
            if self.count >= MAX_BRANCHES {
                return Err(StoreError::Invalid("too many branches".into()));
            }
            self.branches
                .put(dir, ("ordinal", self.count), &b.branch_id)?;
            self.count += 1;
            let attempt = self.attempt(dir, b.turn)?.max(b.attempt);
            self.branches.put(dir, ("attempt", b.turn), &attempt)?;
            self.branches.put(
                dir,
                child(b.parent_branch.as_deref(), b.turn, &b.prompt),
                &b.branch_id,
            )?;
        }
        if b.lifecycle == Lifecycle::Completed
            && self
                .latest
                .as_ref()
                .is_none_or(|id| sequence(id) < sequence(&b.branch_id))
        {
            self.latest = Some(b.branch_id.clone());
        }
        let (bytes, tools) = old.unwrap_or_default();
        self.bytes = self
            .bytes
            .checked_sub(bytes)
            .and_then(|v| v.checked_add(pages::encode(b).ok()?.len() + 1))
            .ok_or_else(corrupt)?;
        self.tools = self
            .tools
            .checked_sub(tools)
            .and_then(|v| v.checked_add(b.tool_entry_count))
            .ok_or_else(corrupt)?;
        if self.tools > MAX_TOOL_ENTRIES || self.bytes > MAX_SESSION_BYTES {
            return Err(StoreError::Invalid("session exceeds storage limits".into()));
        }
        if b.round_count != 0 {
            self.branches
                .put(dir, ("rounds", &b.branch_id), &row.frontier.rounds)?;
        }
        self.branches.put(dir, ("branch", &b.branch_id), &row)
    }
}

impl<I: Lookup> Root<I> {
    pub fn get(&self, dir: &openat::Dir, id: &str) -> Result<Option<Row>, StoreError> {
        self.branches.get(dir, ("branch", id))
    }
    pub fn rounds(
        &self,
        dir: &openat::Dir,
        id: &str,
    ) -> Result<records::RoundFrontier, StoreError> {
        Ok(self.branches.get(dir, ("rounds", id))?.unwrap_or_default())
    }
    pub fn attempt(&self, dir: &openat::Dir, turn: u32) -> Result<u32, StoreError> {
        Ok(self.branches.get(dir, ("attempt", turn))?.unwrap_or(0))
    }
    /// The most recently reserved branch.
    pub fn newest(&self, dir: &openat::Dir) -> Result<Option<String>, StoreError> {
        match self.count.checked_sub(1) {
            Some(last) => self.branches.get(dir, ("ordinal", last)),
            None => Ok(None),
        }
    }
    pub fn matching(
        &self,
        dir: &openat::Dir,
        parent: Option<&str>,
        turn: u32,
        prompt: &str,
    ) -> Result<Option<String>, StoreError> {
        self.branches.get(dir, child(parent, turn, prompt))
    }
    pub fn check_size(&self, state: &SessionState) -> Result<(), StoreError> {
        let bytes = pages::encode(state)?.len();
        if bytes > 128 * 1024 || self.bytes.saturating_add(bytes) > MAX_SESSION_BYTES {
            return Err(StoreError::Invalid(
                "session state exceeds the session byte cap".into(),
            ));
        }
        Ok(())
    }
    pub fn expand(
        &self,
        dir: &openat::Dir,
        state: &mut SessionState,
        frontier: &mut SidecarFrontier,
    ) -> Result<(), StoreError> {
        for n in 0..self.count {
            let id: String = self
                .branches
                .get(dir, ("ordinal", n))?
                .ok_or_else(corrupt)?;
            let row = self.get(dir, &id)?.ok_or_else(corrupt)?;
            state.branches.push(row.branch);
            frontier.branches.push(row.frontier);
        }
        state.tool_entry_count = self.tools;
        state.restore_round_count_total()?;
        state.validate()
    }
}

fn sequence(id: &str) -> Option<u64> {
    id.strip_prefix('b')?.parse().ok()
}

impl snapshot::LoadedStore {
    pub(super) fn materialize(
        &self,
        dir: &openat::Dir,
    ) -> Result<(SessionState, SidecarFrontier), StoreError> {
        let mut state = self.state.clone();
        let mut frontier = self.sidecar_frontier.clone();
        self.sidecar_frontier
            .root
            .expand(dir, &mut state, &mut frontier)?;
        Ok((state, frontier))
    }
}
