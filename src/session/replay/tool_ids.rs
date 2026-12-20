use super::*;

impl SessionStore {
    /// Reject a duplicate before context publication. Prior IDs are part of the
    /// authenticated branch row. The archive prefix is verified separately.
    pub(in crate::session) fn validate_tool_id_suffix(
        &self,
        branch: &BranchRecord,
        suffix: &[RoundRecord],
    ) -> Result<(), StoreError> {
        let mut ids = std::collections::HashSet::new();
        for call in suffix.iter().flat_map(|round| &round.calls) {
            if call.id.is_empty() || !ids.insert(call.id.as_str()) {
                return Err(StoreError::Invalid(
                    "empty or duplicate tool call id in branch".into(),
                ));
            }
        }
        if !ids.is_empty() && branch.tool_entry_count != 0 {
            self.with_loaded(|loaded| {
                let row = loaded
                    .sidecar_frontier
                    .root
                    .get(&self.dir, &branch.branch_id)?
                    .ok_or_else(pages::corrupt)?;
                if row
                    .frontier
                    .tool_call_ids
                    .iter()
                    .any(|id| ids.contains(id.as_str()))
                {
                    return Err(StoreError::Invalid(
                        "duplicate tool call id in branch".into(),
                    ));
                }
                Ok(())
            })?;
        }
        Ok(())
    }
}
