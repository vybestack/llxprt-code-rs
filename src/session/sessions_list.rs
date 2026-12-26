//! Read-only session enumeration for the UI protocol.

use super::*;
use serde::Serialize;
use std::path::Path;

#[derive(Debug, Clone, Serialize)]
pub struct BranchHead {
    pub branch_id: String,
    pub turn: u32,
    pub attempt: u32,
    pub lifecycle: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct SessionSummary {
    pub scope: &'static str,
    pub id: String,
    pub instance: String,
    pub pinned_cwd: Option<String>,
    pub journal: String,
    pub generation: u64,
    pub branch_heads: Vec<BranchHead>,
    pub last_activity: u64,
    pub revision: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct SessionStateEntry {
    pub id: String,
    pub status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Probe one session without creating or repairing anything.
pub fn probe_session(
    session: &SessionId,
    config_root: &Path,
) -> Result<Option<(String, u64, SessionState)>, StoreError> {
    let Some(view) = read_view::ReadView::open(session, config_root)? else {
        return Ok(None);
    };
    Ok(Some((
        view.journal_id().to_owned(),
        view.generation(),
        view.state().clone(),
    )))
}

fn summary_from(id: &str, journal: &str, generation: u64, state: &SessionState) -> SessionSummary {
    let branch_heads = state
        .branches
        .iter()
        .map(|branch| BranchHead {
            branch_id: branch.branch_id.clone(),
            turn: branch.turn,
            attempt: branch.attempt,
            lifecycle: match branch.lifecycle {
                Lifecycle::Pending => "pending",
                Lifecycle::Completed => "completed",
                Lifecycle::Failed => "failed",
                Lifecycle::Interrupted => "interrupted",
            }
            .to_string(),
        })
        .collect();
    SessionSummary {
        scope: "local",
        id: id.to_string(),
        instance: format!("{journal}:{generation}"),
        pinned_cwd: state.cwd.clone(),

        journal: journal.to_string(),
        generation,
        branch_heads,
        last_activity: state.next_branch_seq,
        revision: format!("{}:{}", state.next_branch_seq, state.provider_epoch),
    }
}

fn session_name_from_log(filename: &str) -> Option<&str> {
    let stem = filename.strip_suffix(".log")?;
    let (name, generation) = stem.rsplit_once('.')?;
    (!name.is_empty() && !generation.is_empty() && generation.bytes().all(|b| b.is_ascii_digit()))
        .then_some(name)
}

/// List session summaries, newest activity first. Inaccessible stores appear as
/// state entries, not failures.
pub type ListResult = (Vec<SessionSummary>, Vec<SessionStateEntry>, Option<usize>);
pub fn list_sessions(
    config_root: &Path,
    cursor: usize,
    limit: usize,
) -> Result<ListResult, StoreError> {
    let root = config_root.join("code-rs-sessions");
    let mut ids = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&root) {
        for entry in entries.flatten() {
            if !entry.file_type().is_ok_and(|kind| kind.is_file()) {
                continue;
            }
            let Some(filename) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let Some(name) = session_name_from_log(&filename) else {
                continue;
            };
            if is_safe_component(name) && !name.starts_with('.') {
                ids.push(name.to_string());
            }
        }
    }
    ids.sort();
    ids.dedup();
    let mut summaries = Vec::new();
    let mut states = Vec::new();
    for id in &ids {
        let session = SessionId { id: id.clone() };
        match probe_session(&session, config_root) {
            Ok(Some((journal, generation, state))) => {
                summaries.push(summary_from(id, &journal, generation, &state))
            }
            Ok(None) => {}
            Err(StoreError::UnsupportedFormat { .. }) => states.push(SessionStateEntry {
                id: id.clone(),
                status: "incompatible",
                reason: Some("stored in a format this build cannot read".into()),
            }),
            Err(StoreError::Busy) => states.push(SessionStateEntry {
                id: id.clone(),
                status: "busy",
                reason: Some("session is in use".into()),
            }),
            Err(StoreError::Corrupt(_)) => states.push(SessionStateEntry {
                id: id.clone(),
                status: "unreadable",
                reason: Some("stored state is corrupt".into()),
            }),
            Err(_) => states.push(SessionStateEntry {
                id: id.clone(),
                status: "unreadable",
                reason: Some("stored state could not be read".into()),
            }),
        }
    }
    summaries.sort_by_key(|summary| std::cmp::Reverse(summary.last_activity));
    let total = summaries.len();
    let page: Vec<_> = summaries.into_iter().skip(cursor).take(limit).collect();
    let next = (cursor + page.len() < total).then_some(cursor + page.len());
    Ok((page, states, next))
}

/// One session's summary, or `None` when no store exists.
pub fn get_session(
    session: &SessionId,
    config_root: &Path,
) -> Result<Option<SessionSummary>, StoreError> {
    Ok(
        probe_session(session, config_root)?.map(|(journal, generation, state)| {
            summary_from(&session.id, &journal, generation, &state)
        }),
    )
}
