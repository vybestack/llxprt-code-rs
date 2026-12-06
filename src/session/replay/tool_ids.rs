use super::*;

pub(in crate::session) fn validate_tool_id_suffix(
    dir: &openat::Dir,
    branch: &BranchRecord,
    suffix: &[RoundRecord],
) -> Result<(), StoreError> {
    let mut ids = committed_tool_ids(dir, &branch.branch_id, branch.round_count)?;
    for call in suffix.iter().flat_map(|round| &round.calls) {
        if call.id.is_empty() || !ids.insert(call.id.clone()) {
            return Err(StoreError::Invalid(
                "empty or duplicate tool call id in branch".into(),
            ));
        }
    }
    Ok(())
}

fn committed_tool_ids(
    dir: &openat::Dir,
    branch_id: &str,
    round_count: usize,
) -> Result<std::collections::HashSet<String>, StoreError> {
    let handle = log::round_archive::branch_handle(branch_id);
    read_committed_tool_ids(round_count as u64, |ordinal| {
        log::round_archive::read_round(dir, handle, ordinal)?
            .ok_or_else(|| corrupt("committed round is missing from archive"))
    })
}
