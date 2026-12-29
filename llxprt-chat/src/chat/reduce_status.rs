//! The status bar's saved layout and its editor.

use super::reducer::{pop_panel, push_panel};
use super::state::{AppState, ChatState, Effect, PanelKind};
use crate::status::{default_layout, Cell, FieldInfo, Scope};
use crate::ui::keys::{Key, KeyKind, Mod};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Default)]
pub struct StatusState {
    /// Saved order of visible field ids.
    pub layout: Vec<String>,
    /// Latest reading per field id.
    pub cells: BTreeMap<String, Cell>,
    /// Registered fields, in registration order.
    pub fields: Vec<FieldInfo>,
    pub editor: Option<LayoutEditor>,
}

/// A draft: every registered field, checked ones shown in this order.
#[derive(Debug, Clone)]
pub struct LayoutEditor {
    pub rows: Vec<(String, bool)>,
    pub selected: usize,
    /// Saved state the draft started from; unset until it is read.
    pub base: Option<(Vec<String>, u64)>,
    pub error: Option<String>,
}

impl StatusState {
    fn rows_for(&self, order: &[String]) -> Vec<(String, bool)> {
        let hidden = self
            .fields
            .iter()
            .filter(|f| !order.contains(&f.id))
            .map(|f| (f.id.clone(), false));
        order
            .iter()
            .map(|id| (id.clone(), true))
            .chain(hidden)
            .collect()
    }

    pub fn label(&self, id: &str) -> String {
        match self.fields.iter().find(|f| f.id == id) {
            Some(field) => field.label.clone(),
            None => format!("{id} (unavailable)"),
        }
    }

    /// Ids whose sources must be live: the bar and any open draft.
    pub fn wanted(&self) -> Vec<String> {
        let mut wanted = self.layout.clone();
        if let Some(editor) = &self.editor {
            let selected = editor.rows.get(editor.selected).map(|r| &r.0);
            for (id, shown) in &editor.rows {
                if (*shown || Some(id) == selected) && !wanted.contains(id) {
                    wanted.push(id.clone());
                }
            }
        }
        wanted
    }
}

impl LayoutEditor {
    pub fn order(&self) -> Vec<String> {
        let shown = self.rows.iter().filter(|r| r.1);
        shown.map(|r| r.0.clone()).collect()
    }
}

/// The scope readings belong to, taken from the live chat.
pub fn scope(state: &AppState, base: &Scope) -> Scope {
    let chat = &state.chat;
    // An over-cap draft cannot be sent, so it is not estimated.
    let draft = chat.editor.expand().unwrap_or_default();
    Scope {
        context_route: format!(
            "{:?}:{:?}:{:?}",
            chat.binding.connection, chat.binding.model, chat.tools
        ),
        turn_mark: format!("{}:{}", chat.next_request, chat.running.is_some()),
        running: chat.running.is_some(),
        profile: chat.binding.profile.clone(),
        profile_revision: chat.binding.profile_revision,
        session: chat.session_id.clone(),
        branch: chat.branch_id.clone(),
        target: chat.binding.overrides.clone(),
        draft,
        ..base.clone()
    }
}

fn close(chat: &mut ChatState, status: &mut StatusState) {
    status.editor = None;
    pop_panel(chat);
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StatusAction {
    OpenEditor,
    Loaded { order: Vec<String>, revision: u64 },
    Saved { order: Vec<String> },
    Failed(String),
}

pub fn reduce(state: &mut AppState, action: StatusAction) -> Vec<Effect> {
    let AppState { chat, status, .. } = state;
    match action {
        StatusAction::OpenEditor => {
            status.editor = Some(LayoutEditor {
                rows: status.rows_for(&status.layout),
                selected: 0,
                base: None,
                error: None,
            });
            push_panel(chat, PanelKind::StatusEditor);
            return vec![Effect::LoadLayout];
        }
        StatusAction::Loaded { order, revision } => {
            let rows = status.rows_for(&order);
            status.layout = order.clone();
            if let Some(editor) = &mut status.editor {
                editor.rows = rows;
                editor.base = Some((order, revision));
            }
        }
        StatusAction::Saved { order } => {
            status.layout = order;
            if status.editor.take().is_some() {
                // Saved: back to the composer, not the palette.
                while pop_panel(chat).is_some() {}
            }
        }
        StatusAction::Failed(message) => match &mut status.editor {
            Some(editor) => editor.error = Some(message),
            None => chat.error = Some(message),
        },
    }
    vec![]
}

fn step(editor: &mut LayoutEditor, down: bool, carry: bool) {
    let from = editor.selected;
    let to = if down {
        (from + 1).min(editor.rows.len().saturating_sub(1))
    } else {
        from.saturating_sub(1)
    };
    if carry {
        editor.rows.swap(from, to);
    }
    editor.selected = to;
}

fn save(editor: &mut LayoutEditor) -> Vec<Effect> {
    let order = editor.order();
    match &editor.base {
        _ if order.is_empty() => editor.error = Some("choose at least one field".into()),
        None => editor.error = Some("saved layout has not been read".into()),
        Some((_, revision)) => {
            return vec![Effect::SaveLayout {
                order,
                revision: *revision,
            }]
        }
    }
    vec![]
}

pub fn editor_key(state: &mut AppState, key: Key) -> Vec<Effect> {
    let AppState { chat, status, .. } = state;
    if key.is_plain(KeyKind::Escape) {
        close(chat, status);
        return vec![];
    }
    let carry = key.mods.contains(Mod::CTRL) || key.mods.contains(Mod::SHIFT);
    let defaults = status.rows_for(&default_layout());
    let base = status.editor.as_ref().and_then(|e| e.base.clone());
    let reset = status.rows_for(&base.map_or_else(|| status.layout.clone(), |b| b.0));
    let Some(editor) = &mut status.editor else {
        return vec![];
    };
    match key.kind {
        KeyKind::Up => step(editor, false, carry),
        KeyKind::Down => step(editor, true, carry),
        KeyKind::Char(' ') => {
            if let Some(row) = editor.rows.get_mut(editor.selected) {
                row.1 = !row.1;
            }
        }
        KeyKind::Char('d' | 'D') => editor.rows = defaults,
        KeyKind::Char('r' | 'R') => editor.rows = reset,
        KeyKind::Enter => return save(editor),
        _ => {}
    }
    vec![]
}
