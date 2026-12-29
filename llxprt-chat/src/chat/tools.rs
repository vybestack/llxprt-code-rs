//! Tool permissions apply to this launch. Revoking access also narrows queued work.
use super::controls::{LoadState, Row};
use super::reducer::pop_panel;
use super::state::{ChatState, Effect, PanelKind};
use crate::bridge::ToolsPolicy;

pub(super) const TITLE: &str = "Tools";

impl ToolsPolicy {
    fn choice(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Self::None => (
                "none",
                crate::i18n::text("tools.off"),
                crate::i18n::text("tools.none"),
            ),
            Self::Native => ("native", "Native", crate::i18n::text("tools.read")),
            Self::Yolo => ("yolo", "YOLO", crate::i18n::text("tools.shell")),
        }
    }

    pub fn status(self) -> &'static str {
        match self {
            Self::None => crate::i18n::text("tools.status.off"),
            Self::Native => crate::i18n::text("tools.status.native"),
            Self::Yolo => crate::i18n::text("tools.status.yolo"),
        }
    }
}

fn row(id: &str, label: &str, hint: &str) -> Row {
    Row {
        id: id.into(),
        label: label.into(),
        hint: hint.into(),
        enabled: true,
    }
}

pub(super) fn choices(chat: &mut ChatState) {
    let mut rows = Vec::new();
    for &policy in &chat.tools_supported {
        let (id, label, hint) = policy.choice();
        let mut item = row(id, label, hint);
        if policy == chat.tools {
            item.label.push_str(crate::i18n::text("tools.current"));
            chat.picker.selected_id = Some(id.into());
        }
        rows.push(item);
    }
    if rows.len() == 1 {
        rows[0].hint = crate::i18n::text("tools.unsupported").into();
    }
    chat.picker.load = LoadState::Ready;
    chat.picker.refresh(rows);
}

pub(super) fn confirm(chat: &mut ChatState, id: &str) -> Vec<Effect> {
    if !matches!(chat.panel_stack.last().map(|p| &p.kind), Some(PanelKind::Picker(t)) if t == TITLE)
    {
        return vec![];
    }
    if id == "yolo" && chat.tools != ToolsPolicy::Yolo {
        chat.picker.query.clear();
        chat.picker.refresh(vec![
            row(
                "cancel",
                crate::i18n::text("tools.cancel"),
                crate::i18n::text("tools.keep"),
            ),
            row(
                "allow-shell",
                crate::i18n::text("tools.enable"),
                crate::i18n::text("tools.allow"),
            ),
        ]);
        return vec![];
    }
    let choice = if id == "allow-shell" { "yolo" } else { id };
    if let Some(&mode) = chat
        .tools_supported
        .iter()
        .find(|mode| mode.choice().0 == choice)
    {
        chat.tools = mode;
        for item in chat
            .queue
            .iter_mut()
            .chain(chat.chats.values_mut().flat_map(|s| &mut s.queue))
        {
            item.tools = item.tools.min(mode);
        }
        chat.notice = Some(crate::i18n::render("tools.next", &[mode.status()]));
    }
    pop_panel(chat);
    vec![Effect::RestoreFocus]
}
