//! Workspace-aware UI projections. The format-18 store still enforces the pin.
use crate::session::{
    read_view::ReadView,
    sessions_list::{list_sessions, SessionSummary},
};
use std::path::{Path, PathBuf};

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

pub(super) fn page(
    root: &Path,
    cwd: Option<&Path>,
    offset: usize,
    limit: usize,
) -> Result<serde_json::Value, String> {
    let workspace = cwd.map(Workspace::resolve).transpose()?;
    let (summaries, states, _) = list_sessions(root, 0, usize::MAX).map_err(|e| e.to_string())?;
    let mut items: Vec<_> = summaries
        .into_iter()
        .map(|summary| {
            let pin = workspace.as_ref().zip(summary.pinned_cwd.as_deref());
            // Compare the pin from the same read as the activity timestamp.
            let workspace_error = pin.and_then(|(ws, pinned)| {
                (pinned != ws.cwd.to_string_lossy() || summary.workspace_identity != ws.identity)
                    .then(|| reason(pinned, &ws.cwd))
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
    Ok(serde_json::json!({
        "items": &items[offset.min(end)..end],
        "states": states,
        "next_cursor": next,
    }))
}
