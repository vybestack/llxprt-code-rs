//! Switching, creating and renaming chats, and closing panels.

use super::reducer::{pop_panel, push_panel, reduce as dispatch, Action};
use super::state::{AppState, ChatSnapshot, ChatState, Effect, PanelKind};
use crate::host::registry::Registry;
use crate::reader::Reader;

pub fn reduce(state: &mut AppState, registry: &Registry, action: Action) -> Vec<Effect> {
    if (state.bench.loaded || state.bench.enabled)
        && matches!(action, Action::NewChat | Action::SwitchChat { .. })
        && state.chat.running.is_some()
    {
        return vec![Effect::ShowError(
            "Wait for the current turn or cancel it before switching in this trial".into(),
        )];
    }
    let chat = &mut state.chat;
    match action {
        Action::SwitchChat {
            session_id,
            branch_id,
            label,
        } => {
            if state.bench.loaded && state.bench.belongs_elsewhere(&session_id) {
                return vec![Effect::ShowError(crate::i18n::text("bench.other").into())];
            }
            if state.bench.loaded || state.bench.enabled {
                state.bench.remember(chat);
            }
            park(chat);
            let saved = chat.chats.remove(&session_id);
            chat.error = None;
            chat.notice = None;
            chat.session_id = Some(session_id.clone());
            chat.branch_id = branch_id.clone();
            chat.chat_label = label;
            chat.running = None;
            chat.live_warnings.clear();
            if let Some(snapshot) = saved {
                snapshot.restore_into(chat);
            } else {
                reset_chat(chat);
                if state.bench.loaded || state.bench.enabled {
                    chat.binding = state
                        .bench
                        .project
                        .members
                        .get(&session_id)
                        .cloned()
                        .unwrap_or_default()
                        .binding();
                    chat.tools = crate::bridge::ToolsPolicy::None;
                }
            }
            let mut effects = vec![Effect::OpenHistory {
                session: session_id,
            }];
            if (state.bench.loaded || state.bench.enabled) && chat.binding.profile.is_empty() {
                effects.extend(dispatch(state, registry, Action::OpenProfilesPicker));
            }
            effects
        }
        Action::NewChat => {
            if state.bench.loaded || state.bench.enabled {
                state.bench.remember(chat);
            }
            park(chat);
            chat.session_id = Some(fresh_session_id());
            chat.branch_id = None;
            chat.chat_label = None;
            reset_chat(chat);
            if state.bench.loaded || state.bench.enabled {
                chat.binding = state
                    .bench
                    .project
                    .default
                    .clone()
                    .unwrap_or_else(|| crate::workbench::Profile {
                        name: state.profile.clone(),
                        revision: None,
                    })
                    .binding();
                chat.tools = crate::bridge::ToolsPolicy::None;
                state.bench.remember(chat);
            }
            chat.running = None;
            vec![]
        }
        Action::RenameChat { session_id, label } => {
            if chat.session_id.as_deref() == Some(session_id.as_str()) {
                chat.chat_label = Some(label.clone());
            }
            vec![Effect::RenameChat { session_id, label }]
        }
        Action::PushConfirmation(msg) => {
            push_panel(chat, PanelKind::Confirmation(msg));
            vec![]
        }
        Action::ConfirmYes => confirm_switch(state, registry),
        Action::ConfirmNo => {
            chat.pending_switch = None;
            pop_panel(chat);
            vec![Effect::RestoreFocus]
        }
        Action::ClosePanel => {
            if pop_panel(chat).is_some() {
                vec![Effect::RestoreFocus]
            } else {
                vec![]
            }
        }
        _ => vec![],
    }
}

fn confirm_switch(state: &mut AppState, registry: &Registry) -> Vec<Effect> {
    let chat = &mut state.chat;
    pop_panel(chat);
    let pending = chat.pending_switch.take();
    let row = pending.and_then(|id| chat.picker.rows.iter().find(|r| r.id == id).cloned());
    let Some(row) = row else {
        return vec![Effect::ClosePanel];
    };
    // The hint carries `branch|label`, either side possibly empty.
    let (branch, label) = row.hint.split_once('|').unwrap_or(("", ""));
    let present = |text: &str| (!text.is_empty()).then(|| text.to_string());
    let switch = Action::SwitchChat {
        branch_id: present(branch),
        label: present(label),
        session_id: row.id,
    };
    dispatch(state, registry, switch)
}

fn fresh_session_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static NEXT: AtomicU64 = AtomicU64::new(0);
    let micros = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros();
    format!("chat-{micros}-{}", NEXT.fetch_add(1, Ordering::Relaxed))
}

/// Keep the departing chat's composer and reading position.
fn park(chat: &mut ChatState) {
    if matches!(chat.panel_stack.last().map(|p| &p.kind), Some(PanelKind::Picker(t)) if t == "Authentication")
    {
        pop_panel(chat);
    }
    if let Some(current) = chat.session_id.clone() {
        chat.chats.insert(current, ChatSnapshot::from_chat(chat));
    }
}

/// An empty chat that keeps nothing from the previous one.
fn reset_chat(chat: &mut ChatState) {
    chat.error = None;
    chat.notice = None;
    chat.editor = super::controls::TextEditor::new();
    chat.reader = Reader::default();
    chat.queue.clear();
    chat.queue_paused = false;
    chat.prompts = Default::default();
    chat.last_prompt = None;
    chat.failed_prompt = None;
}
