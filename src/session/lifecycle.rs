//! Lease renewal, retry metadata, checkpoints and the terminal transitions of a
//! reserved branch. Each appends one bounded transaction under the session lock.
use super::*;

impl SessionStore {
    /// Persist retry metadata before sleeping or reissuing; never model input.
    pub fn record_stream_retry(
        &self,
        reserved: &ReservedRequest,
        record: StreamRetryRecord,
    ) -> Result<(), StoreError> {
        self.locked(|| {
            self.with_branch(reserved, |state| {
                self.live_branch(state, reserved).map(|_| ())
            })?;
            self.append_event(log::Event::StreamRetry {
                branch_id: reserved.branch_id.clone(),
                owner: reserved.owner.clone(),
                record,
            })
        })
    }

    /// Renew the lease of a live reservation by appending one bounded transaction.
    pub fn renew_lease(&self, reserved: &ReservedRequest) -> Result<(), StoreError> {
        self.locked(|| {
            self.with_branch(reserved, |state| {
                self.live_branch(state, reserved).map(|_| ())
            })?;
            let expiry = now_secs().saturating_add(crate::limits::TIMEOUT_LEASE_SECONDS);
            self.append_event(log::Event::LeaseRenewed {
                branch_id: reserved.branch_id.clone(),
                owner: reserved.owner.clone(),
                lease_expiry: expiry,
            })
        })
    }

    /// Append the suffix of a partial transcript and renew its lease atomically.
    /// Persisted rounds must be an exact prefix of `rounds`; divergence is invalid.
    pub fn checkpoint(
        &self,
        reserved: &ReservedRequest,
        rounds: &[RoundRecord],
    ) -> Result<(), StoreError> {
        self.locked(|| {
            let branch =
                self.with_branch(reserved, |state| self.live_branch(state, reserved).cloned())?;
            let suffix = rounds.get(branch.round_count..).ok_or_else(|| {
                StoreError::Invalid("persisted rounds are not a prefix of supplied rounds".into())
            })?;
            self.validate_tool_id_suffix(&branch, suffix)?;
            let rounds = self.context_exchange(rounds)?;
            let persisted = self.archived_round_prefix(&branch.branch_id, &rounds)?;
            self.append_event(log::Event::Checkpoint {
                branch_id: branch.branch_id.clone(),
                owner: reserved.owner.clone(),
                rounds: rounds.into_iter().skip(persisted).collect(),
                lease_expiry: now_secs().saturating_add(crate::limits::TIMEOUT_LEASE_SECONDS),
            })
        })
    }

    /// Append only the final transcript suffix and complete the branch atomically.
    /// Persisted rounds must be an exact prefix of `rounds`; divergence is invalid.
    /// An idempotent retry of an already-completed branch requires the same recorded owner.
    pub fn finalize(
        &self,
        reserved: &ReservedRequest,
        summary: &str,
        rounds: &[RoundRecord],
    ) -> Result<(), StoreError> {
        self.locked(|| {
            let branch = self.with_branch(reserved, |state| {
                self.branch_for_terminal(state, reserved).cloned()
            })?;
            if branch.lifecycle == Lifecycle::Completed {
                if branch.owner != reserved.owner {
                    return Err(StoreError::Stale);
                }
                if branch.summary == summary
                    && self.archived_rounds_equal(&branch.branch_id, rounds)?
                {
                    return Ok(());
                }
                return Err(StoreError::Invalid(
                    "completed retry diverges from persisted branch".into(),
                ));
            }
            if branch.lifecycle == Lifecycle::Failed {
                return Err(StoreError::Invalid(
                    "cannot complete a failed branch".into(),
                ));
            }
            let suffix = rounds.get(branch.round_count..).ok_or_else(|| {
                StoreError::Invalid("persisted rounds are not a prefix of supplied rounds".into())
            })?;
            self.validate_tool_id_suffix(&branch, suffix)?;
            let rounds = self.context_exchange(rounds)?;
            let persisted = self.archived_round_prefix(&branch.branch_id, &rounds)?;
            // The context artifacts are durable before BranchCompleted is
            // appended: the event is what makes completion observable to a
            // later process, so it must not be able to fire for state the
            // context store never accepted (106).
            context_persist::finalize_context(self)?;
            self.append_event(log::Event::BranchCompleted {
                branch_id: branch.branch_id.clone(),
                owner: reserved.owner.clone(),
                rounds: rounds.into_iter().skip(persisted).collect(),
                summary: summary.to_string(),
            })
        })
    }

    /// Append the uncheckpointed transcript suffix and fail the branch atomically.
    /// Persisted rounds must be an exact prefix of `rounds`; divergence is invalid.
    /// An idempotent retry of an already-failed branch requires the same recorded owner.
    pub fn fail(
        &self,
        reserved: &ReservedRequest,
        error: &str,
        rounds: &[RoundRecord],
    ) -> Result<(), StoreError> {
        self.locked(|| {
            let branch = self.with_branch(reserved, |state| {
                self.branch_for_terminal(state, reserved).cloned()
            })?;
            if branch.lifecycle == Lifecycle::Failed {
                if branch.owner != reserved.owner {
                    return Err(StoreError::Stale);
                }
                if branch.error == error && self.archived_rounds_equal(&branch.branch_id, rounds)? {
                    return Ok(());
                }
                return Err(StoreError::Invalid(
                    "failure retry diverges from persisted branch".into(),
                ));
            }
            if branch.lifecycle == Lifecycle::Completed {
                return Err(StoreError::Invalid("cannot fail a completed branch".into()));
            }
            let suffix = rounds.get(branch.round_count..).ok_or_else(|| {
                StoreError::Invalid("persisted rounds are not a prefix of supplied rounds".into())
            })?;
            self.validate_tool_id_suffix(&branch, suffix)?;
            let rounds = self.context_exchange(rounds)?;
            let persisted = self.archived_round_prefix(&branch.branch_id, &rounds)?;
            self.append_event(log::Event::BranchFailed {
                branch_id: branch.branch_id.clone(),
                owner: reserved.owner.clone(),
                rounds: rounds.into_iter().skip(persisted).collect(),
                error: error.to_string(),
            })
        })
    }
}
