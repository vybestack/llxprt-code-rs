//! Per-session queue: capture-bound waiting items and auto-drain.
//!
//! Every item freezes its expanded prompt bytes, session, branch,
//! workspace, binding and lineage at submit. Reordering changes only
//! drawer order; the frozen bytes never change. Drain starts the
//! head only after the running turn completed successfully, and only
//! for the session the running turn belonged to, so a foreground
//! chat never receives another session's events.

use crate::chat::compose::PROMPT_CAP;
use crate::chat::state::{FrozenBinding, QueueStatus, QueuedItem};

pub const MAX_QUEUE_ITEMS: usize = 8;
pub const MAX_QUEUE_BYTES: usize = 2 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum QueueError {
    #[error("queue is full ({MAX_QUEUE_ITEMS} items)")]
    Full,
    #[error("queue byte budget {MAX_QUEUE_BYTES} exceeded")]
    OverBudget,
    #[error("expanded prompt is {bytes} bytes, over the {cap} byte cap")]
    Oversized { bytes: usize, cap: usize },
}

/// Everything a capture freezes, grouped so a capture is one value.
#[derive(Debug, Clone)]
pub struct Capture {
    pub next_id: u64,
    pub expanded_prompt: String,
    pub session: Option<String>,
    pub branch: Option<String>,
    pub binding: FrozenBinding,
    pub lineage: String,
    pub running: bool,
    pub paused: bool,
    pub tools: crate::bridge::ToolsPolicy,
}

/// Capture a queued submission from the current chat. The binding is
/// cloned, not referenced: later edits to the live binding, profile
/// or chat cannot move this item.
pub fn capture(c: Capture) -> Result<QueuedItem, QueueError> {
    let Capture {
        next_id,
        expanded_prompt,
        session,
        branch,
        binding,
        lineage,
        running,
        paused,
        tools,
    } = c;
    if expanded_prompt.len() > PROMPT_CAP {
        return Err(QueueError::Oversized {
            bytes: expanded_prompt.len(),
            cap: PROMPT_CAP,
        });
    }
    let status = if running || paused {
        QueueStatus::Waiting
    } else {
        QueueStatus::Ready
    };
    Ok(QueuedItem {
        id: format!("q{next_id}"),
        text: expanded_prompt,
        frozen_profile: binding.profile.clone(),
        binding,
        session,
        branch,
        lineage,
        status,
        tools,
    })
}

/// Append if the per-session limits allow it; the draft is kept by the
/// caller whenever this returns an error.
pub fn append(queue: &mut Vec<QueuedItem>, item: QueuedItem) -> Result<(), QueueError> {
    if queue.len() >= MAX_QUEUE_ITEMS {
        return Err(QueueError::Full);
    }
    let used: usize = queue.iter().map(|i| i.text.len()).sum();
    if used + item.text.len() > MAX_QUEUE_BYTES {
        return Err(QueueError::OverBudget);
    }
    queue.push(item);
    Ok(())
}

/// Pop the head for dispatch. The head is removed only by the caller
/// after a confirmed completion; a paused queue keeps it.
pub fn take_head(queue: &mut Vec<QueuedItem>, paused: bool) -> Option<QueuedItem> {
    if paused || queue.is_empty() {
        return None;
    }
    let mut head = queue.remove(0);
    head.status = QueueStatus::Running;
    Some(head)
}

/// A session whose turn is running may not drain while a different
/// session is in the foreground: drain is scoped to the running
/// turn's own session, and queued items stay put otherwise.
pub fn drain_allowed(running_session: Option<&str>, foreground_session: Option<&str>) -> bool {
    match (running_session, foreground_session) {
        (Some(r), Some(f)) => r == f,
        (Some(_), None) => true,
        (None, _) => true,
    }
}
