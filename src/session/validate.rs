#[cfg(test)]
mod tests;

use super::*;
use sha2::{Digest as _, Sha256};

/// The bound (bytes) for a persisted scalar (branch id, parent id, cwd) interpolated
/// into a corruption diagnostic, so one over-sized persisted field can never carry an
/// unbounded error payload. Over-limit bytes are replaced with a stable truncated prefix
/// plus a marker instead of being embedded; the CLI applies a final diagnostic bound on
/// top of every surfaced error.
const MAX_RENDERED_FIELD_BYTES: usize = 256;

/// Render a persisted scalar for a diagnostic, bounded at a UTF-8 boundary so the
/// resulting message stays small; an over-limit value shows a stable truncated prefix
/// plus `...`, never its full bytes.
fn render_field(s: &str) -> String {
    if s.len() <= MAX_RENDERED_FIELD_BYTES {
        return s.to_string();
    }
    let mut end = MAX_RENDERED_FIELD_BYTES;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    let mut out: String = s[..end].to_string();
    out.push_str("...");
    out
}

impl SessionState {
    // The immutable parent was checked at publication. Verify the new edge
    // against its authenticated row without expanding the other lineages.
    pub(super) fn validate_change(
        &self,
        dir: &openat::Dir,
        root: &directory::Root<impl pages::Lookup>,
        b: &BranchRecord,
    ) -> Result<(), StoreError> {
        self.validate_header()?;
        self.validate_cwd()?;
        let mut index = self.branch_index()?;
        if let Some(parent) = b.parent_branch.as_deref() {
            let row = root.get(dir, parent)?.ok_or_else(pages::corrupt)?;
            if row.branch.turn != b.parent_turn
                || row.branch.attempt != b.parent_attempt
                || b.parent_turn.checked_add(1) != Some(b.turn)
                || row.branch.lifecycle != Lifecycle::Completed
            {
                return Err(pages::corrupt());
            }
            index.insert(parent, 0);
        }
        self.validate_branch_shape(b, &index)?;
        self.validate_branch_lifecycle(b)?;
        self.validate_branch_sequence(b)?;
        self.validate_branch_totals(b)
    }

    /// Validate every semantic invariant of a persisted state. Physical
    /// (unreadable/wrong-version) problems are caught before this is called.
    pub(super) fn validate(&self) -> Result<(), StoreError> {
        self.validate_header()?;
        let index = self.branch_index()?;
        for branch in &self.branches {
            self.validate_branch(branch, &index)?;
        }
        self.validate_lineages(&index)?;
        self.validate_cwd()
    }

    fn validate_header(&self) -> Result<(), StoreError> {
        if self.version != STORE_VERSION {
            return Err(StoreError::Corrupt(format!(
                "unsupported state version {}",
                self.version
            )));
        }
        if self.session_id.is_empty() {
            return Err(StoreError::Corrupt("empty session_id".to_string()));
        }
        if self.branches.len() > MAX_BRANCHES {
            return Err(StoreError::Corrupt(format!(
                "too many branches (limit {MAX_BRANCHES})"
            )));
        }
        self.validate_tool_entry_total()?;
        self.validate_round_count_total()
    }

    fn validate_tool_entry_total(&self) -> Result<(), StoreError> {
        let mut total = 0usize;
        for branch in &self.branches {
            total = total
                .checked_add(branch.tool_entry_count)
                .ok_or_else(|| StoreError::Corrupt("session tool entry count overflow".into()))?;
            if total > MAX_TOOL_ENTRIES {
                return Err(StoreError::Corrupt(format!(
                    "too many tool entries (limit {MAX_TOOL_ENTRIES})"
                )));
            }
        }
        if total != self.tool_entry_count {
            return Err(StoreError::Corrupt(
                "session tool entry total disagrees with branch totals".into(),
            ));
        }
        Ok(())
    }

    fn validate_round_count_total(&self) -> Result<(), StoreError> {
        let mut total = 0usize;
        for branch in &self.branches {
            total = total
                .checked_add(branch.round_count)
                .ok_or_else(|| StoreError::Corrupt("session round total overflow".into()))?;
        }
        if total != self.round_count_total {
            return Err(StoreError::Corrupt(
                "session round total disagrees with branch totals".into(),
            ));
        }
        Ok(())
    }

    fn branch_index(&self) -> Result<std::collections::HashMap<&str, usize>, StoreError> {
        let mut index = std::collections::HashMap::with_capacity(self.branches.len());
        for (position, branch) in self.branches.iter().enumerate() {
            if branch.branch_id.is_empty()
                || index.insert(branch.branch_id.as_str(), position).is_some()
            {
                return Err(StoreError::Corrupt(format!(
                    "duplicate or empty branch_id {:?}",
                    render_field(&branch.branch_id)
                )));
            }
        }
        Ok(index)
    }

    fn validate_branch(
        &self,
        branch: &BranchRecord,
        index: &std::collections::HashMap<&str, usize>,
    ) -> Result<(), StoreError> {
        if branch.telemetry.as_ref().is_some_and(|t| !t.valid()) {
            return Err(StoreError::Corrupt("invalid branch telemetry".into()));
        }
        for retry in &branch.stream_retries {
            super::stream_retry::validate(retry)?;
        }
        self.validate_branch_shape(branch, index)?;
        self.validate_parent_relation(branch, index)?;
        self.validate_branch_lifecycle(branch)?;
        self.validate_branch_sequence(branch)?;
        self.validate_branch_totals(branch)
    }

    fn validate_branch_shape(
        &self,
        branch: &BranchRecord,
        index: &std::collections::HashMap<&str, usize>,
    ) -> Result<(), StoreError> {
        if branch.turn == 0 {
            return Err(branch_corrupt(branch, "turn must be 1-based"));
        }
        if branch.attempt == 0 {
            return Err(branch_corrupt(branch, "attempt must be 1-based"));
        }
        match branch.parent_branch.as_deref() {
            None if branch.parent_turn != 0 || branch.parent_attempt != 0 => {
                return Err(branch_corrupt(branch, "parent metadata on a root"));
            }
            None if branch.turn != self.first_turn => {
                return Err(branch_corrupt(
                    branch,
                    "a branch without a parent must be at the journal first turn",
                ));
            }
            Some(_) if branch.turn < 2 => {
                return Err(branch_corrupt(
                    branch,
                    "a turn-1 child is corrupt (a child of a parent cannot be turn 1)",
                ));
            }
            _ => {}
        }
        if let Some(parent) = branch.parent_branch.as_deref() {
            if !index.contains_key(parent) {
                return Err(StoreError::Corrupt(format!(
                    "branch {}: unknown parent {}",
                    render_field(&branch.branch_id),
                    render_field(parent)
                )));
            }
        }
        if crate::limits::prompt_digest(&branch.prompt) != branch.digest {
            return Err(branch_corrupt(branch, "prompt digest mismatch"));
        }
        Ok(())
    }

    fn validate_parent_relation(
        &self,
        branch: &BranchRecord,
        index: &std::collections::HashMap<&str, usize>,
    ) -> Result<(), StoreError> {
        let Some(parent_id) = branch.parent_branch.as_deref() else {
            return Ok(());
        };
        let parent = &self.branches[index[parent_id]];
        if parent.turn != branch.parent_turn || parent.attempt != branch.parent_attempt {
            return Err(branch_corrupt(
                branch,
                "parent metadata turn/attempt disagree with the parent branch",
            ));
        }
        let expected_turn = parent
            .turn
            .checked_add(1)
            .ok_or_else(|| branch_corrupt(branch, "parent turn overflow"))?;
        if branch.turn != expected_turn {
            return Err(branch_corrupt(
                branch,
                "child turn must be the parent's turn + 1",
            ));
        }
        if parent.lifecycle != Lifecycle::Completed {
            return Err(branch_corrupt(branch, "parent branch is not completed"));
        }
        Ok(())
    }

    fn validate_branch_lifecycle(&self, branch: &BranchRecord) -> Result<(), StoreError> {
        if branch.prompt.len() > MAX_PROMPT_BYTES {
            return Err(branch_corrupt(branch, "prompt exceeds its byte cap"));
        }
        if branch.owner.len() > MAX_RENDERED_FIELD_BYTES {
            return Err(branch_corrupt(branch, "owner token exceeds its byte cap"));
        }
        match branch.lifecycle {
            Lifecycle::Pending => {
                if branch.reserved_at == 0 || branch.lease_expiry <= branch.reserved_at {
                    return Err(branch_corrupt(branch, "invalid reservation lease fields"));
                }
                if branch.owner.is_empty() || !branch.summary.is_empty() || !branch.error.is_empty()
                {
                    return Err(branch_corrupt(
                        branch,
                        "pending lifecycle fields are inconsistent",
                    ));
                }
            }
            Lifecycle::Completed => {
                if branch.reserved_at != 0 || branch.lease_expiry != 0 {
                    return Err(branch_corrupt(
                        branch,
                        "terminal branch retains reservation lease fields",
                    ));
                }
                if !branch.error.is_empty() {
                    return Err(branch_corrupt(
                        branch,
                        "completed lifecycle fields are inconsistent",
                    ));
                }
                if branch.round_count == 0 {
                    return Err(branch_corrupt(
                        branch,
                        "completed branch has no final round",
                    ));
                }
                let summary_digest: [u8; 32] = Sha256::digest(branch.summary.as_bytes()).into();
                if branch.final_round_has_calls
                    || branch.final_round_assistant_digest != summary_digest
                {
                    return Err(branch_corrupt(
                        branch,
                        "completed summary disagrees with the final no-tool round",
                    ));
                }
            }
            Lifecycle::Failed => {
                if branch.reserved_at != 0 || branch.lease_expiry != 0 {
                    return Err(branch_corrupt(
                        branch,
                        "terminal branch retains reservation lease fields",
                    ));
                }
                if branch.error.is_empty() || !branch.summary.is_empty() {
                    return Err(branch_corrupt(
                        branch,
                        "failed lifecycle fields are inconsistent",
                    ));
                }
            }
        }
        if branch.summary.len() > crate::limits::MAX_TURN_ASSISTANT_BYTES {
            return Err(branch_corrupt(branch, "summary exceeds its byte cap"));
        }
        if branch.error.len() > crate::redact::MAX_ERROR_TEXT_BYTES {
            return Err(branch_corrupt(branch, "error exceeds its byte cap"));
        }
        Ok(())
    }

    fn validate_branch_sequence(&self, branch: &BranchRecord) -> Result<(), StoreError> {
        let sequence = branch
            .branch_id
            .strip_prefix('b')
            .and_then(|digits| digits.parse::<u64>().ok());
        match sequence {
            Some(number) if number >= 1 && number <= self.next_branch_seq => {}
            _ => {
                return Err(StoreError::Corrupt(format!(
                    "branch {}: branch id is outside the allocated sequence (next_branch_seq {})",
                    render_field(&branch.branch_id),
                    self.next_branch_seq
                )));
            }
        }
        Ok(())
    }

    fn validate_branch_totals(&self, branch: &BranchRecord) -> Result<(), StoreError> {
        if branch.assistant_bytes > crate::limits::MAX_TURN_ASSISTANT_BYTES {
            return Err(branch_corrupt(
                branch,
                "assistant transcript exceeds its byte cap",
            ));
        }
        if branch.argument_bytes > crate::limits::MAX_TURN_ARGS_BYTES {
            return Err(branch_corrupt(
                branch,
                "tool arguments exceed their byte cap",
            ));
        }
        if branch.result_bytes > crate::limits::MAX_TURN_OUTPUT_BYTES {
            return Err(branch_corrupt(branch, "tool results exceed their byte cap"));
        }
        Ok(())
    }

    fn validate_lineages(
        &self,
        index: &std::collections::HashMap<&str, usize>,
    ) -> Result<(), StoreError> {
        let parents: Vec<Option<usize>> = self
            .branches
            .iter()
            .map(|branch| {
                branch
                    .parent_branch
                    .as_deref()
                    .and_then(|parent| index.get(parent).copied())
            })
            .collect();
        let mut color = vec![0u8; self.branches.len()];
        let mut path = Vec::with_capacity(64);
        for start in 0..self.branches.len() {
            if color[start] == 2 {
                continue;
            }
            self.validate_lineage(start, &parents, &mut color, &mut path)?;
        }
        Ok(())
    }

    fn validate_lineage(
        &self,
        start: usize,
        parents: &[Option<usize>],
        color: &mut [u8],
        path: &mut Vec<usize>,
    ) -> Result<(), StoreError> {
        let mut current = start;
        path.clear();
        loop {
            match color[current] {
                1 => {
                    return Err(branch_corrupt(
                        &self.branches[current],
                        "cycle among parent links",
                    ));
                }
                2 => break,
                _ => {
                    color[current] = 1;
                    path.push(current);
                    match parents[current] {
                        Some(parent) => current = parent,
                        None => break,
                    }
                }
            }
        }
        let mut keys = std::collections::HashSet::with_capacity(path.len());
        for &node in path.iter() {
            keys.insert((self.branches[node].turn, self.branches[node].attempt));
            color[node] = 2;
        }
        if keys.len() != path.len() {
            return Err(branch_corrupt(
                &self.branches[path[0]],
                "duplicate (turn,attempt) identity in lineage",
            ));
        }
        Ok(())
    }

    fn validate_cwd(&self) -> Result<(), StoreError> {
        match &self.cwd {
            Some(cwd) if cwd.is_empty() || !Path::new(cwd).is_absolute() => {
                Err(StoreError::Corrupt(format!(
                    "session cwd {:?} is not an absolute path",
                    render_field(cwd)
                )))
            }
            Some(_) if self.cwd_dev == 0 || self.cwd_ino == 0 => Err(StoreError::Corrupt(
                "session cwd has no filesystem identity".to_string(),
            )),
            None if self.cwd_dev != 0 || self.cwd_ino != 0 => Err(StoreError::Corrupt(
                "session filesystem identity has no cwd".to_string(),
            )),
            _ => Ok(()),
        }
    }
}

fn branch_corrupt(branch: &BranchRecord, message: &str) -> StoreError {
    StoreError::Corrupt(format!(
        "branch {}: {message}",
        render_field(&branch.branch_id)
    ))
}
