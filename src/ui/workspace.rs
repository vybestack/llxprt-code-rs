//! Workspace-aware UI projections. The format-18 store still enforces the pin.
use crate::session::{
    log_file,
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

    fn mismatch(&self, root: &Path, id: &str, pinned: &str) -> Result<Option<String>, String> {
        if pinned != self.cwd.to_string_lossy() {
            return Ok(Some(reason(pinned, &self.cwd)));
        }
        // A path match alone is insufficient after a directory was replaced.
        let view = ReadView::open(&SessionId::parse(id)?, root)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("Session {id} disappeared. Refresh Sessions."))?;
        Ok((!view.state().pins(&self.cwd, self.identity)).then(|| reason(pinned, &self.cwd)))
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

// Verified summaries use logical generations. Discover the physical journal
// instead: the first journal is 0001 even when the logical generation is zero.
pub(super) fn activity(root: &Path, id: &str) -> Result<u64, log_file::LogError> {
    let dir = root.join("code-rs-sessions");
    let latest = log_file::discover(&dir, id)?
        .pop()
        .ok_or(log_file::LogError::Generation)?;
    let metadata = std::fs::symlink_metadata(dir.join(format!("{id}.{latest:04}.log")))?;
    if !metadata.is_file() {
        return Err(log_file::LogError::UnsafeFile);
    }
    let nanos = metadata.modified()?.duration_since(UNIX_EPOCH)?.as_nanos();
    u64::try_from(nanos).map_err(|_| std::io::Error::other("session timestamp out of range").into())
}

pub(super) fn page(
    root: &Path,
    cwd: Option<&Path>,
    offset: usize,
    limit: usize,
) -> Result<serde_json::Value, String> {
    let workspace = cwd.map(Workspace::resolve).transpose()?;
    // Rank the complete set before applying the picker limit.
    let (summaries, states, _) = list_sessions(root, 0, usize::MAX).map_err(|e| e.to_string())?;
    let mut items = Vec::with_capacity(summaries.len());
    for mut summary in summaries {
        summary.last_activity =
            activity(root, &summary.id).map_err(|e| format!("{}: {e}", summary.id))?;
        let pin = workspace.as_ref().zip(summary.pinned_cwd.as_deref());
        let workspace_error = match pin {
            Some((ws, pinned)) => ws.mismatch(root, &summary.id, pinned)?,
            None => None,
        };
        items.push(Item {
            matches_workspace: pin.is_some() && workspace_error.is_none(),
            workspace_error,
            summary,
        });
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn activity_uses_latest_physical_generation_even_if_predecessor_is_newer() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("code-rs-sessions");
        std::fs::create_dir(&dir).unwrap();
        assert!(activity(root.path(), "chat").is_err());
        for (generation, seconds) in [(1, 500), (2, 100)] {
            std::fs::File::create(dir.join(format!("chat.{generation:04}.log")))
                .unwrap()
                .set_modified(UNIX_EPOCH + std::time::Duration::from_secs(seconds))
                .unwrap();
            assert_eq!(
                activity(root.path(), "chat").unwrap(),
                seconds * 1_000_000_000
            );
        }
    }
}
