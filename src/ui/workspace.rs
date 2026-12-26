//! Workspace-aware UI projections. The format-18 store still enforces the pin.
use crate::session::{
    read_view::ReadView,
    sessions_list::{list_sessions, SessionSummary},
    SessionId,
};
use std::{
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

struct Workspace {
    cwd: PathBuf,
    identity: (u64, u64),
}

impl Workspace {
    fn resolve(cwd: &Path) -> Result<Self, String> {
        let cwd = cwd.canonicalize().map_err(|e| e.to_string())?;
        let identity = crate::tools::WorkspaceCap::open(&cwd)?.identity();
        Ok(Self { cwd, identity })
    }

    fn mismatch(&self, root: &Path, session: &SessionId, pinned: &str) -> Option<String> {
        if pinned != self.cwd.to_string_lossy() {
            return Some(reason(pinned, &self.cwd));
        }
        // A path match alone is insufficient after a directory was replaced.
        match ReadView::open(session, root) {
            Ok(Some(view)) if view.state().pins(&self.cwd, self.identity) => None,
            Ok(Some(_)) => Some(reason(pinned, &self.cwd)),
            _ => Some("Could not recheck session identity. Refresh Sessions.".into()),
        }
    }
}

pub(super) fn reason(pinned: &str, cwd: &Path) -> String {
    if pinned == cwd.to_string_lossy() {
        format!("The directory at {pinned:?} was replaced. Choose New chat.")
    } else {
        format!(
            "Session is pinned to {pinned:?}. Choose New chat or relaunch with --cwd {pinned:?}."
        )
    }
}

pub(super) fn mismatch(req: &super::Request) -> Option<String> {
    let ws = Workspace::resolve(req.cwd.as_deref()?).ok()?;
    let root = super::config_root(req).ok()?;
    let session = super::parse_session(req).ok()?;
    let view = ReadView::open(&session, &root).ok()??;
    let state = view.state();
    let pinned = state.cwd.as_deref()?;
    (!state.pins(&ws.cwd, ws.identity)).then(|| reason(pinned, &ws.cwd))
}

#[derive(serde::Serialize)]
struct Item {
    #[serde(flatten)]
    summary: SessionSummary,
    matches_workspace: bool,
    workspace_error: Option<String>,
}

// Format 18 has no cross-session clock. Use the active generation's last
// write (Unix nanoseconds), never the per-session branch sequence.
pub(super) fn activity(root: &Path, session: &SessionSummary) -> u64 {
    let name = format!("{}.{:04}.log", session.id, session.generation);
    std::fs::symlink_metadata(root.join("code-rs-sessions").join(name))
        .ok()
        .filter(|m| m.is_file())
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX))
}

pub(super) fn page(
    root: &Path,
    cwd: Option<&Path>,
    offset: usize,
    limit: usize,
) -> Result<serde_json::Value, String> {
    let workspace = cwd.map(Workspace::resolve).transpose()?;
    // The store enumerates every summary before paging. Rank that complete set
    // here, not just the first 50 entries of the global picker.
    let (summaries, states, _) = list_sessions(root, 0, usize::MAX).map_err(|e| e.to_string())?;
    let mut items: Vec<_> = summaries
        .into_iter()
        .map(|mut summary| {
            summary.last_activity = activity(root, &summary);
            let pin = workspace.as_ref().zip(summary.pinned_cwd.as_deref());
            let workspace_error = pin.and_then(|(ws, pinned)| {
                ws.mismatch(
                    root,
                    &SessionId {
                        id: summary.id.clone(),
                    },
                    pinned,
                )
            });
            Item {
                matches_workspace: pin.is_some() && workspace_error.is_none(),
                workspace_error,
                summary,
            }
        })
        .collect();
    items.sort_by(|a, b| {
        b.matches_workspace
            .cmp(&a.matches_workspace)
            .then_with(|| b.summary.last_activity.cmp(&a.summary.last_activity))
            .then_with(|| a.summary.id.cmp(&b.summary.id))
    });
    let end = offset.saturating_add(limit).min(items.len());
    let next = (end < items.len()).then(|| end.to_string());
    Ok(
        serde_json::json!({"items":&items[offset.min(end)..end], "states":states,"next_cursor":next}),
    )
}
