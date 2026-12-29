//! Runs the action chosen in the command palette.

use super::reduce_status::StatusAction;
use super::reduce_terminal::TerminalAction;
use super::reduce_worktrees::TreeAction;
use super::reducer::{palette_actions, pop_panel, reduce as dispatch, Action, QueueEdit};
use super::state::{AppState, Effect};
use crate::host::registry::Registry;

pub fn reduce(state: &mut AppState, registry: &Registry, action: Action) -> Vec<Effect> {
    let Action::ActivatePalette(idx) = action else {
        return vec![];
    };
    let chosen = palette_actions(registry, &state.chat.palette_query)
        .into_iter()
        .nth(idx);
    let Some(chosen) = chosen else {
        return vec![Effect::ShowError("no such action".to_string())];
    };
    if !chosen.available {
        let reason = chosen.unavailable_reason.clone();
        return vec![Effect::ShowError(
            reason.unwrap_or_else(|| "unavailable".to_string()),
        )];
    }
    if chosen.id == "language" {
        use super::controls::{LoadState, PickerData, Row};
        let mut picker = PickerData::new("Language");
        picker.load = LoadState::Ready;
        let active = crate::i18n::current();
        picker.refresh(
            ["en", "es", "pt"]
                .into_iter()
                .map(|code| Row {
                    id: code.into(),
                    enabled: true,
                    hint: String::new(),
                    label: format!(
                        "{}{}",
                        if active == code { "✓ " } else { "" },
                        crate::i18n::text(&format!("action.language-{code}"))
                    ),
                })
                .collect(),
        );
        picker.selected_id = Some(active.into());
        state.chat.picker_generation += 1;
        state.chat.picker = picker;
        super::reducer::push_panel(
            &mut state.chat,
            super::state::PanelKind::Picker("Language".into()),
        );
        return vec![];
    }
    pop_panel(&mut state.chat);
    if let Some(key) = chosen.id.strip_prefix("bench-") {
        if key == "reader" {
            crate::workbench::focus_chat(state, registry);
            return dispatch(state, registry, Action::FocusReader);
        }
        if !state.bench.enabled {
            return dispatch(state, registry, Action::Projects);
        }
        return dispatch(state, registry, Action::ProjectCommand(key.into()));
    }
    if state.bench.enabled
        && matches!(
            chosen.id.as_str(),
            "profiles" | "recover-failed-prompt" | "recall-last-prompt"
        )
    {
        crate::workbench::focus_chat(state, registry);
    }
    if state.bench.enabled && chosen.id == "new-chat" {
        return dispatch(state, registry, Action::ProjectCommand("new".into()));
    }
    match command(&chosen.id) {
        Some(next) => dispatch(state, registry, next),
        None => local(state, &chosen.id),
    }
}

/// Palette entries that are exactly one action.
fn command(id: &str) -> Option<Action> {
    let action = match id {
        "projects" => Action::Projects,
        "tools" => Action::OpenTools,
        "sessions" => Action::OpenSessionsPicker,
        "configure-status" => Action::Status(StatusAction::OpenEditor),
        "worktrees" => Action::Trees(TreeAction::Open),
        "jump-top" => Action::JumpTop,
        "jump-latest" => Action::JumpBottom,
        "thinking" => Action::ThinkingCycle,
        "expand-all" => Action::ExpandAll,
        "collapse-all" => Action::CollapseAll,
        "format-toggle" => Action::ToggleFormat,
        "queue-show" => Action::QueueToggle,
        "queue-pause" => Action::QueuePauseToggle,
        "new-chat" => Action::NewChat,
        "cancel-turn" => Action::CancelTurn,
        "list-models" => Action::OpenProvidersPicker,
        "authentication" => Action::OpenAuthenticationPicker,
        "profiles" => Action::OpenProfilesPicker,
        "configure-model" => Action::OpenProfileForm(None),
        "new-connection" => Action::OpenConnectionForm(None),
        "inspect-recall" => Action::InspectRecall,
        "recall-last-prompt" => Action::RecallLastPrompt,
        "recover-failed-prompt" => Action::RecoverFailedPrompt,
        "inspect-pastes" => Action::InspectPastes,
        "queue-move-up" => Action::OpenQueueEdit(QueueEdit::MoveUp),
        "queue-move-down" => Action::OpenQueueEdit(QueueEdit::MoveDown),
        "queue-remove" => Action::OpenQueueEdit(QueueEdit::Remove),
        "queue-clear" => Action::QueueClear,
        "copy-reply" => Action::Terminal(TerminalAction::CopySource),
        "copy-visible" => Action::Terminal(TerminalAction::CopyVisible),
        "select-view" => Action::Terminal(TerminalAction::ViewSource),
        "select-draft" => Action::Terminal(TerminalAction::SelectDraft),
        "safe-paste" => Action::Terminal(TerminalAction::SafePaste),
        "mouse" => Action::Terminal(TerminalAction::ToggleMouse),
        "suspend" => Action::Terminal(TerminalAction::Suspend),
        _ => return None,
    };
    Some(action)
}

fn local(state: &mut AppState, id: &str) -> Vec<Effect> {
    match id {
        "emojis" => vec![Effect::ToggleEmoji],
        "shortcuts" => {
            let text = state.bindings.help();
            let view = TerminalAction::ViewText {
                text,
                note: String::new(),
            };
            crate::chat::reduce_terminal::reduce(state, view)
        }
        "rename-chat" => match state.chat.session_id.clone() {
            Some(_) => {
                let form = crate::chat::controls::Form::new(vec![crate::chat::controls::Field {
                    id: "label".into(),
                    label: "Chat name".into(),
                    value: state.chat.chat_label.clone().unwrap_or_default(),
                    required: true,
                    max_len: 128,
                }]);
                state.chat.form = Some(form);
                state.chat.form_kind = Some("rename".into());
                crate::chat::reducer::push_panel(
                    &mut state.chat,
                    super::state::PanelKind::Form("Rename chat".into()),
                );
                vec![]
            }
            None => vec![Effect::ShowError(
                crate::i18n::text("form.no_chat").to_string(),
            )],
        },
        _ => vec![Effect::Activate(id.to_string())],
    }
}
