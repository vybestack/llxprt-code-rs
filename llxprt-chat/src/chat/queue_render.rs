//! Queue drawer rendering, shared by the production terminal and the
//! memory driver so both paint the same rows.

use crate::chat::state::{ChatState, QueueStatus};
use crate::ui::grid::Rect;
use crate::ui::node::Node;
use crate::ui::theme::Theme;
use crate::ui::view::{Slot, View};

/// The queue drawer lives immediately above the composer. When the
/// queue is empty but paused, a single paused indication stays
/// visible so a hidden pause never looks like a drained queue.
pub struct QueueDrawerView;

impl View<ChatState> for QueueDrawerView {
    fn render(&self, data: &ChatState, area: Rect, theme: &Theme) -> Node {
        let mut nodes = Vec::new();
        let header = format!(
            "{} {} ({}) · {}",
            if data.queue_open { "▾" } else { "▸" },
            crate::i18n::text("queue.label"),
            data.queue.len(),
            if data.queue_paused {
                crate::i18n::text("queue.paused")
            } else {
                crate::i18n::text("queue.running")
            }
        );
        nodes.push(Node::text(
            area.x,
            area.y,
            header,
            theme.accent(),
            area.width,
        ));
        if data.queue_open {
            for (i, item) in data.queue.iter().enumerate() {
                let y = area.y + 1 + i as u16;
                if y >= area.bottom() {
                    break;
                }
                let status = status_label(&item.status);
                let preview = item.text.lines().next().unwrap_or("");
                let row = format!("{}  {}  [{}] {}", i + 1, item.id, status, preview);
                let style = if i == 0 && !data.queue_paused {
                    theme.accent()
                } else {
                    theme.text()
                };
                nodes.push(Node::text(area.x, y, row, style, area.width));
            }
        }
        Node::children(nodes)
    }

    fn measured_rows(&self, data: &ChatState, _area: Rect, _theme: &Theme) -> Vec<String> {
        let mut rows = vec![format!(
            "{} ({})",
            crate::i18n::text("queue.label"),
            data.queue.len()
        )];
        if data.queue_open {
            rows.extend(data.queue.iter().map(|i| i.id.clone()));
        }
        rows
    }
}

pub fn queue_slot() -> Slot<ChatState> {
    Slot::new("queue")
}

pub(super) fn status_label(status: &QueueStatus) -> &'static str {
    match status {
        QueueStatus::Waiting => crate::i18n::text("queue.wait"),
        QueueStatus::Ready => crate::i18n::text("queue.ready"),
        QueueStatus::Running => crate::i18n::text("queue.running"),
        QueueStatus::Paused => crate::i18n::text("queue.paused"),
        QueueStatus::Checking => crate::i18n::text("queue.check"),
    }
}
