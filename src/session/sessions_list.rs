//! Read-only session enumeration for the UI protocol.
//!
//! [`list_sessions`] scans the sessions root without opening any
//! store for writing: directories that are not safe session ids are
//! skipped, and each candidate is probed through the read-only
//! transcript path so a corrupt, foreign-format, or busy store is
//! reported as its own typed state instead of aborting the list.
//! [`get_session`] reuses the same probe for one id.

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
/// `Ok(None)` means no store exists for the id.
pub fn probe_session(
    session: &SessionId,
    config_root: &Path,
) -> Result<Option<(JournalTranscript, SessionState)>, StoreError> {
    let sessions = config_root.join("code-rs-sessions").join(&session.id);
    if !sessions.is_dir() {
        return Ok(None);
    }
    let transcript = SessionStore::read_journal_transcript_at(session, config_root, None)?;
    let state = transcript.state.clone();
    Ok(Some((transcript, state)))
}

fn summary_from(id: &str, transcript: &JournalTranscript, state: &SessionState) -> SessionSummary {
    let branch_heads = state
        .branches
        .iter()
        .map(|b| BranchHead {
            branch_id: b.branch_id.clone(),
            turn: b.turn,
            attempt: b.attempt,
            lifecycle: match b.lifecycle {
                Lifecycle::Pending => "pending",
                Lifecycle::Completed => "completed",
                Lifecycle::Failed => "failed",
            }
            .to_string(),
        })
        .collect();
    let last_activity = state
        .branches
        .iter()
        .map(|b| b.reserved_at.max(b.lease_expiry))
        .max()
        .unwrap_or(0);
    SessionSummary {
        scope: "local",
        id: id.to_string(),
        instance: format!("{}:{}", transcript.journal_id, transcript.generation),
        pinned_cwd: state.cwd.clone(),
        journal: transcript.journal_id.clone(),
        generation: transcript.generation,
        branch_heads,
        last_activity,
        revision: format!("{}:{}", state.next_branch_seq, state.provider_epoch),
    }
}

/// List session summaries, newest activity first. `limit` bounds the
/// returned page; `cursor` is a zero-based offset into the sorted
/// list. Inaccessible stores appear as state entries, not failures.
/// The bounded result of a `sessions.list` probe: ok entries, the
/// per-entry states for the page, and the next offset cursor.
pub type ListResult = (Vec<SessionSummary>, Vec<SessionStateEntry>, Option<usize>);
pub fn list_sessions(
    config_root: &Path,
    cursor: usize,
    limit: usize,
) -> Result<ListResult, StoreError> {
    let root = config_root.join("code-rs-sessions");
    let mut ids: Vec<String> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&root) {
        for entry in entries.flatten() {
            if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                if let Some(name) = entry.file_name().to_str() {
                    if is_safe_component(name) && !name.starts_with('.') {
                        ids.push(name.to_string());
                    }
                }
            }
        }
    }
    ids.sort();
    let mut summaries: Vec<SessionSummary> = Vec::new();
    let mut states: Vec<SessionStateEntry> = Vec::new();
    for id in &ids {
        let session = SessionId { id: id.clone() };
        match probe_session(&session, config_root) {
            Ok(Some((transcript, state))) => summaries.push(summary_from(id, &transcript, &state)),
            Ok(None) => {}
            Err(StoreError::UnsupportedFormat { .. }) => states.push(SessionStateEntry {
                id: id.clone(),
                status: "incompatible",
                reason: Some("stored in a format this build cannot read".into()),
            }),
            Err(StoreError::Busy(_)) => states.push(SessionStateEntry {
                id: id.clone(),
                status: "busy",
                reason: Some("session is in use".into()),
            }),
            Err(StoreError::LockTimeout) => states.push(SessionStateEntry {
                id: id.clone(),
                status: "busy",
                reason: Some("session lock timed out".into()),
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
    summaries.sort_by_key(|s| std::cmp::Reverse(s.last_activity));
    let total = summaries.len();
    let page: Vec<SessionSummary> = summaries.into_iter().skip(cursor).take(limit).collect();
    let next = (cursor + page.len() < total).then_some(cursor + page.len());
    Ok((page, states, next))
}

/// One session's summary, or `None` when no store exists.
pub fn get_session(
    session: &SessionId,
    config_root: &Path,
) -> Result<Option<SessionSummary>, StoreError> {
    match probe_session(session, config_root)? {
        Some((transcript, state)) => Ok(Some(summary_from(&session.id, &transcript, &state))),
        None => Ok(None),
    }
}
