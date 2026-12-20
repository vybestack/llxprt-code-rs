use super::*;

impl SessionStore {
    /// The chain of `start`'s ancestors from the root down to `start` (inclusive),
    /// by following `parent_branch` links.
    pub(super) fn lineage(state: &SessionState, start: usize) -> Vec<usize> {
        let mut chain = vec![start];
        let mut cur = start;
        let mut guard = 0usize;
        while guard < state.branches.len() {
            guard += 1;
            let next = match &state.branches[cur].parent_branch {
                Some(p) => match state.branches.iter().position(|b| &b.branch_id == p) {
                    Some(i) => i,
                    None => break,
                },
                None => break,
            };
            chain.push(next);
            cur = next;
        }
        chain.reverse();
        chain
    }

    /// Collapse a lineage chain (root..leaf) to the **last** branch per turn, so a
    /// re-run of an earlier turn becomes the sole representative of its turn and older
    /// sibling attempts are excluded.
    fn collapse_per_turn(branches: &[BranchRecord], chain: &[usize]) -> Vec<usize> {
        let mut by_turn: Vec<(u32, usize)> = chain.iter().map(|&i| (branches[i].turn, i)).collect();
        by_turn.sort_by_key(|(t, i)| (*t, *i));
        // Newest first, then dedup keeps the newest per turn.
        by_turn.reverse();
        by_turn.dedup_by_key(|(t, _)| *t);
        by_turn.reverse();
        let mut out: Vec<usize> = by_turn.into_iter().map(|(_, i)| i).collect();
        out.sort_by_key(|&i| branches[i].turn);
        out
    }

    /// Resolve the selected branch (must be completed), else the newest completed branch.
    pub(super) fn select_current(
        state: &SessionState,
        branch: Option<&str>,
    ) -> Result<Option<usize>, StoreError> {
        match branch {
            Some(b) => {
                let i = state
                    .branches
                    .iter()
                    .position(|x| x.branch_id == b)
                    .ok_or_else(|| StoreError::Invalid(format!("unknown branch {b}")))?;
                if state.branches[i].lifecycle != Lifecycle::Completed {
                    return Err(StoreError::Invalid(format!(
                        "selected branch {b} is not completed"
                    )));
                }
                Ok(Some(i))
            }
            None => Ok(state
                .branches
                .iter()
                .rposition(|b| b.lifecycle == Lifecycle::Completed)),
        }
    }

    /// The latest turn in the collapsed selected lineage (the turn of `current`).
    pub(super) fn lineage_latest(branches: &[BranchRecord], current: usize) -> u32 {
        branches[current].turn
    }

    /// Resolve the predecessor branch for a fork/retry at `target`: the branch in the
    /// selected lineage at turn `target - 1` (the immediate lower turn), so an explicit
    /// re-run of an earlier turn parents to its own predecessor, never a later turn.
    pub(super) fn predecessor_at(
        branches: &[BranchRecord],
        chain: &[usize],
        target: u32,
    ) -> Option<usize> {
        let pred_turn = target.checked_sub(1)?;
        chain
            .iter()
            .copied()
            .find(|&j| branches[j].turn == pred_turn)
    }

    /// Resolve the existing branch at `target` with the identical prompt that continues
    /// the **selected lineage**: either an ancestor of `current` at `target` (a replay
    /// or fork at or before it), or the newest child of the lineage's branch at
    /// `target - 1` (the predecessor). The child case is what makes a `pending`
    /// branch at a later turn visible to a second store, so a live lease returns
    /// `Busy` (never a duplicate reservation) and a stale lease is reclaimed in
    /// place; a failed child retries. A sibling lineage with the same prompt is never a
    /// match.
    pub(super) fn find_existing(
        state: &SessionState,
        current: Option<usize>,
        target: u32,
        prompt: &str,
    ) -> Option<usize> {
        let same = |b: &BranchRecord| b.turn == target && b.prompt == prompt;
        match current {
            None => state.branches.iter().rposition(same),
            Some(i) => {
                let chain = Self::lineage(state, i);
                let collapsed = Self::collapse_per_turn(&state.branches, &chain);
                // An ancestor at `target` (the current turn or an earlier one).
                let ancestor = collapsed.iter().rev().find(|&&j| {
                    state.branches[j].turn == target && state.branches[j].prompt == prompt
                });
                if let Some(&j) = ancestor {
                    return Some(j);
                }
                // The continuation at a later turn: the newest child of the
                // predecessor branch at `target - 1` with the same prompt.
                let pred_turn = target.checked_sub(1)?;
                let pred = collapsed
                    .iter()
                    .copied()
                    .find(|&j| state.branches[j].turn == pred_turn)?;
                let pred_id = state.branches[pred].branch_id.as_str();
                state.branches.iter().rposition(|b| {
                    b.turn == target
                        && b.parent_branch.as_deref() == Some(pred_id)
                        && b.prompt == prompt
                })
            }
        }
    }

    /// Resolve completed prior-turn history for a new branch at `target`: the collapsed
    /// lineage of `current`, restricted to turns strictly below `target`.
    pub(super) fn prior_history(
        &self,
        state: &SessionState,
        current: Option<usize>,
        target: u32,
    ) -> Result<HistoryCursor, StoreError> {
        let Some(i) = current else {
            return Ok(HistoryCursor::default());
        };
        let turns = Self::collapse_per_turn(&state.branches, &Self::lineage(state, i))
            .into_iter()
            .filter(|&j| state.branches[j].turn < target)
            .map(|j| {
                let branch = &state.branches[j];
                Ok(HistoryTurn {
                    turn: branch.turn,
                    attempt: branch.attempt,
                    branch_id: branch.branch_id.clone(),
                    prompt: branch.prompt.clone(),
                    round_count: branch.round_count,
                    assistant_bytes: branch.assistant_bytes,
                    argument_bytes: branch.argument_bytes,
                    result_bytes: branch.result_bytes,
                    summary: branch.summary.clone(),
                })
            })
            .collect::<Result<Vec<_>, StoreError>>()?;
        Ok(HistoryCursor::new(turns))
    }

    pub(crate) fn archived_round_count(&self, branch_id: &str) -> Result<usize, StoreError> {
        let branch = log::round_archive::branch_handle(branch_id);
        usize::try_from(log::round_archive::round_count(&self.dir, branch)?)
            .map_err(|_| StoreError::Corrupt("archived round count exceeds address space".into()))
    }

    pub(super) fn archived_round_prefix(
        &self,
        branch_id: &str,
        supplied: &[RoundRecord],
    ) -> Result<usize, StoreError> {
        let count = self.archived_round_count(branch_id)?;
        if count > supplied.len() {
            return Err(StoreError::Invalid(
                "persisted rounds are not a prefix of supplied rounds".into(),
            ));
        }
        for (ordinal, proposed) in supplied.iter().enumerate().take(count) {
            let stored = self.read_archived_round(branch_id, ordinal)?;
            let stored = serde_json::to_vec(&stored).map_err(|error| {
                StoreError::Corrupt(format!("serialize archived round: {error}"))
            })?;
            let proposed = serde_json::to_vec(proposed).map_err(|error| {
                StoreError::Corrupt(format!("serialize supplied round: {error}"))
            })?;
            if stored != proposed {
                return Err(StoreError::Invalid(
                    "persisted rounds are not a prefix of supplied rounds".into(),
                ));
            }
        }
        Ok(count)
    }

    pub(super) fn archived_rounds_equal(
        &self,
        branch_id: &str,
        supplied: &[RoundRecord],
    ) -> Result<bool, StoreError> {
        if self.archived_round_count(branch_id)? != supplied.len() {
            return Ok(false);
        }
        self.archived_round_prefix(branch_id, supplied)
            .map(|_| true)
    }

    /// Read one committed round without materializing the session's full history.
    pub fn read_archived_round(
        &self,
        branch_id: &str,
        ordinal: usize,
    ) -> Result<RoundRecord, StoreError> {
        Self::read_archived_round_from_dir(&self.dir, branch_id, ordinal)
    }

    fn read_archived_round_from_dir(
        dir: &openat::Dir,
        branch_id: &str,
        ordinal: usize,
    ) -> Result<RoundRecord, StoreError> {
        let branch = log::round_archive::branch_handle(branch_id);
        let ordinal = u64::try_from(ordinal)
            .map_err(|_| StoreError::Corrupt("round ordinal overflow".into()))?;
        let location = log::round_archive::lookup_round(dir, branch, ordinal)?
            .ok_or_else(|| StoreError::Corrupt("committed round is missing from archive".into()))?;
        let bytes = log::round_archive::read_round_at(dir, branch, ordinal, location)?;
        serde_json::from_slice(&bytes)
            .map_err(|_| StoreError::Corrupt("archived round payload is invalid".into()))
    }

    fn read_archived_round_through_from_dir(
        dir: &openat::Dir,
        branch_id: &str,
        ordinal: usize,
        committed_count: usize,
    ) -> Result<RoundRecord, StoreError> {
        let branch = log::round_archive::branch_handle(branch_id);
        let ordinal = u64::try_from(ordinal)
            .map_err(|_| StoreError::Corrupt("round ordinal overflow".into()))?;
        let committed_count = u64::try_from(committed_count)
            .map_err(|_| StoreError::Corrupt("round count overflow".into()))?;
        let bytes = log::round_archive::read_round_through(dir, branch, ordinal, committed_count)?;
        serde_json::from_slice(&bytes)
            .map_err(|_| StoreError::Corrupt("archived round payload is invalid".into()))
    }

    /// Read one committed transcript round using the count verified by read-only replay.
    /// This path does not publish a head or repair the archive.
    pub(crate) fn read_archived_round_at(
        session: &SessionId,
        config_root: &Path,
        journal: &str,
        branch_id: &str,
        ordinal: usize,
        committed_count: usize,
    ) -> Result<RoundRecord, StoreError> {
        let config = crate::tools::open_root(config_root).map_err(StoreError::Io)?;
        let sessions = config
            .sub_dir("code-rs-sessions")
            .map_err(|_| StoreError::Io("open existing sessions directory failed".into()))?;
        let dir = sessions
            .sub_dir(&session.id)
            .map_err(|_| StoreError::Io("open existing session directory failed".into()))?;
        let (_, dir) = journal::select(&dir, &session.id, Some(journal))?;
        Self::read_archived_round_through_from_dir(&dir, branch_id, ordinal, committed_count)
    }
}
