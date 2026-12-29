use crate::chat::controls::Row;
use crate::chat::state::{AppState, Effect, PanelFrame, PanelKind, QueuedItem};
use crate::host::registry::Registry;

pub use crate::chat::keys::{handle_event, handle_key};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueEdit {
    MoveUp,
    MoveDown,
    Remove,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Projects,
    ProjectCommand(String),
    OpenPalette,
    OpenTools,
    ActivatePalette(usize),
    OpenPicker(String),
    PickerNext,
    PickerPrev,
    PickerPageDown,
    PickerPageUp,
    PickerConfirm,
    PushConfirmation(String),
    ConfirmYes,
    ConfirmNo,
    ClosePanel,
    Submit,
    QueueToggle,
    QueuePauseToggle,
    QueueMoveUp(usize),
    QueueMoveDown(usize),
    QueueRemove(usize),
    QueueClear,
    QueueFocus,
    InspectPastes,
    RecallLastPrompt,
    BrowsePrompt {
        newer: bool,
    },
    RecoverFailedPrompt,
    InspectRecall,
    RecallUse,
    PasteBlockRemove(u32),
    PasteBlockExpand(u32),
    OpenQueuePicker,
    OpenQueueEdit(QueueEdit),
    Newline,
    PlainPaste(String),
    ThinkingCycle,
    SetTheme(String),
    ScrollDown,
    ScrollUp,
    /// Wheel movement in rows; negative is older.
    Scroll(isize),
    FocusReader,
    LeaveReader,
    SelectTarget {
        forward: bool,
    },
    ActivateTarget,
    Click {
        x: u16,
        y: u16,
    },
    ExpandAll,
    CollapseAll,
    ToggleFormat,
    JumpTop,
    JumpBottom,
    SetError(String),
    ClearError,
    CompletePicker {
        generation: u64,
        rows: Vec<Row>,
    },
    TurnStarted {
        request_id: String,
        prompt: String,
    },
    WorkerEvent {
        request_id: String,
        event: crate::bridge::WorkerEvent,
    },
    TurnCompleted {
        request_id: String,
        summary: String,
        session_id: Option<String>,
        branch_id: Option<String>,
        turn: Option<u32>,
        attempt: Option<u32>,
        replayed: bool,
    },
    TurnFailed {
        request_id: String,
        code: String,
        message: String,
        exit: i32,
    },
    CancelTurn,
    OpenSessionsPicker,
    SwitchChat {
        session_id: String,
        branch_id: Option<String>,
        label: Option<String>,
    },
    NewChat,
    RenameChat {
        session_id: String,
        label: String,
    },
    /// A worker read or save failed.
    OpFailed(String),
    OpenProvidersPicker,
    OpenAuthenticationPicker,
    DeviceReady {
        generation: u64,
        code: super::device::DeviceCode,
    },
    DeviceFinished {
        generation: u64,
        result: Result<(), &'static str>,
    },
    CodexStatus {
        generation: u64,
        after_login: bool,
        status: &'static str,
    },
    AuthenticationConnectionsLoaded {
        generation: u64,
        result: Result<Vec<crate::chat::providers::ConnectionRow>, String>,
    },
    AuthenticationStatusLoaded {
        generation: u64,
        id: String,
        revision: u64,
        result: Result<crate::chat::providers::AuthenticationStatus, String>,
    },
    AuthLoginInstructionsLoaded {
        generation: u64,
        id: String,
        revision: u64,
        result: Result<String, String>,
    },
    OpenProfilesPicker,
    OpenModelsPicker {
        connection: String,
        revision: u64,
    },
    OpenConnectionForm(Option<crate::chat::providers::ConnectionRow>),
    OpenProfileForm(Option<crate::chat::providers::ProfileRow>),
    FormFieldEdit {
        field: String,
        value: String,
    },
    FormSubmit,
    FormUseLocally,
    ConnectionSaved(crate::chat::providers::ConnectionRow),
    ProfileSaved(crate::chat::providers::ProfileRow),
    SetBinding(crate::chat::state::FrozenBinding),
    Status(crate::chat::reduce_status::StatusAction),
    Terminal(crate::chat::reduce_terminal::TerminalAction),
    Trees(crate::chat::reduce_worktrees::TreeAction),
}

pub fn reduce(state: &mut AppState, registry: &Registry, action: Action) -> Vec<Effect> {
    if matches!(
        action,
        Action::TurnStarted { .. }
            | Action::TurnCompleted { .. }
            | Action::TurnFailed { .. }
            | Action::FocusReader
            | Action::OpenPalette
    ) {
        state.draft_escape = None;
    }
    match action {
        Action::FormSubmit if state.chat.form_kind.as_deref() == Some("project") => {
            crate::workbench::create(state, registry)
        }
        Action::OpenSessionsPicker
            if state.bench.enabled && registry.panels.instance("sessions").is_some() =>
        {
            crate::workbench::activate(state, registry, "sessions")
        }
        Action::Projects => crate::workbench::open(state, registry),
        Action::ProjectCommand(id) => crate::workbench::activate(state, registry, &id),
        Action::CodexStatus {
            generation,
            after_login,
            status,
        } => {
            let chat = &mut state.chat;
            if generation != chat.picker_generation {
                return vec![];
            }
            let store = if chat.localoauth { "disk" } else { "system" };
            let message = format!("Codex ({store}): {status}");
            if after_login {
                if chat.notice.as_deref().is_some_and(|s| {
                    s == crate::i18n::text("device.success_disk")
                        || s == crate::i18n::text("device.success_key")
                }) {
                    chat.notice = Some(message);
                }
            } else if matches!(chat.device, super::device::Phase::Idle)
                && matches!(chat.panel_stack.last().map(|p|&p.kind),Some(super::state::PanelKind::Picker(title)) if title=="Authentication")
            {
                if let Some(row) = chat
                    .picker
                    .rows
                    .iter_mut()
                    .find(|r| r.id == "device:start:")
                {
                    row.hint = message;
                } else {
                    chat.picker.rows.push(super::controls::Row {
                        id: "device:status".into(),
                        label: message,
                        hint: String::new(),
                        enabled: false,
                    });
                }
            }
            vec![]
        }
        Action::DeviceReady { generation, code } => {
            if super::device::active(&state.chat, generation) {
                state.chat.device = super::device::Phase::Waiting(Some(code));
            }
            vec![]
        }
        Action::DeviceFinished { generation, result } => {
            super::device::finish(&mut state.chat, generation, result)
        }
        action @ Action::ActivatePalette(_) => {
            crate::chat::reduce_palette::reduce(state, registry, action)
        }
        action @ (Action::OpenPicker(_)
        | Action::PickerNext
        | Action::PickerPrev
        | Action::PickerPageDown
        | Action::PickerPageUp
        | Action::PickerConfirm
        | Action::OpenTools
        | Action::OpenSessionsPicker
        | Action::OpenProvidersPicker
        | Action::OpenAuthenticationPicker
        | Action::AuthenticationConnectionsLoaded { .. }
        | Action::AuthenticationStatusLoaded { .. }
        | Action::AuthLoginInstructionsLoaded { .. }
        | Action::OpenProfilesPicker
        | Action::OpenModelsPicker { .. }
        | Action::CompletePicker { .. }) => crate::chat::reduce_picker::reduce(state, action),
        action @ (Action::SwitchChat { .. }
        | Action::NewChat
        | Action::RenameChat { .. }
        | Action::PushConfirmation(_)
        | Action::ConfirmYes
        | Action::ConfirmNo
        | Action::ClosePanel) => crate::chat::reduce_session::reduce(state, registry, action),
        Action::QueuePauseToggle => crate::chat::reduce_queue::toggle_pause(state),
        action @ (Action::Submit
        | Action::QueueMoveUp(_)
        | Action::QueueMoveDown(_)
        | Action::QueueRemove(_)
        | Action::QueueClear
        | Action::QueueFocus
        | Action::InspectPastes
        | Action::PasteBlockRemove(_)
        | Action::PasteBlockExpand(_)
        | Action::BrowsePrompt { .. }
        | Action::RecallLastPrompt
        | Action::RecoverFailedPrompt
        | Action::InspectRecall
        | Action::RecallUse
        | Action::Newline
        | Action::PlainPaste(_)
        | Action::OpenQueuePicker
        | Action::OpenQueueEdit(_)) => crate::chat::reduce_queue::reduce(state, action),
        Action::Status(action) => crate::chat::reduce_status::reduce(state, action),
        Action::Terminal(action) => crate::chat::reduce_terminal::reduce(state, action),
        Action::Trees(action) => crate::chat::reduce_worktrees::reduce(state, action),
        action @ (Action::OpenConnectionForm(_)
        | Action::OpenProfileForm(_)
        | Action::FormFieldEdit { .. }
        | Action::FormSubmit
        | Action::FormUseLocally
        | Action::ConnectionSaved(_)
        | Action::ProfileSaved(_)) => crate::chat::reduce_forms::reduce(state, action),
        action @ (Action::ScrollUp
        | Action::ScrollDown
        | Action::Scroll(_)
        | Action::JumpTop
        | Action::JumpBottom
        | Action::FocusReader
        | Action::LeaveReader
        | Action::SelectTarget { .. }
        | Action::ActivateTarget
        | Action::Click { .. }
        | Action::ExpandAll
        | Action::CollapseAll
        | Action::ToggleFormat
        | Action::ThinkingCycle) => crate::chat::reduce_reader::reduce(state, registry, action),
        action @ (Action::OpenPalette
        | Action::OpFailed(_)
        | Action::SetBinding(_)
        | Action::QueueToggle
        | Action::SetTheme(_)
        | Action::SetError(_)
        | Action::ClearError) => toggle(state, action),

        action @ (Action::TurnStarted { .. }
        | Action::WorkerEvent { .. }
        | Action::TurnCompleted { .. }
        | Action::TurnFailed { .. }
        | Action::CancelTurn) => crate::chat::reduce_turn::reduce(state, action),
    }
}

/// Transitions that need no module of their own.
fn toggle(state: &mut AppState, action: Action) -> Vec<Effect> {
    let chat = &mut state.chat;
    match action {
        Action::QueueToggle => chat.queue_open = !chat.queue_open,
        Action::SetError(message) => chat.error = Some(message),
        Action::ClearError => chat.error = None,
        Action::SetBinding(binding) => chat.binding = binding,
        Action::OpenPalette => {
            push_panel(chat, PanelKind::Palette);
            chat.palette_query.clear();
            chat.palette_selected = 0;
        }
        Action::OpFailed(message) => {
            chat.error = Some(message.clone());
            return vec![Effect::ShowError(message)];
        }
        Action::SetTheme(id) if !state.set_theme(&id) => {
            return vec![Effect::ShowError(format!("unknown theme {id}"))];
        }
        _ => {}
    }
    vec![]
}

pub fn push_panel(chat: &mut crate::chat::state::ChatState, kind: PanelKind) {
    let saved_focus = if chat.panel_stack.is_empty() {
        "composer".to_string()
    } else {
        format!(
            "{:?}",
            chat.panel_stack
                .last()
                .map(|p| &p.kind)
                .unwrap_or(&PanelKind::Palette)
        )
    };
    chat.panel_stack.push(PanelFrame {
        kind,
        saved_focus,
        saved_caret: chat.editor.caret,
        saved_selection: chat.picker.selected_id.clone(),
        saved_query: chat.palette_query.clone(),
        dirty: false,
    });
}

pub fn pop_panel(chat: &mut crate::chat::state::ChatState) -> Option<PanelFrame> {
    let frame = chat.panel_stack.pop()?;
    if matches!(&frame.kind, PanelKind::Picker(title) if title == "Authentication") {
        chat.device = super::device::Phase::Idle;
    }
    chat.editor.caret = frame.saved_caret;
    chat.picker.selected_id = frame.saved_selection.clone();
    chat.palette_query = frame.saved_query.clone();
    Some(frame)
}

pub fn palette_actions<'a>(
    registry: &'a Registry,
    query: &str,
) -> Vec<&'a crate::host::registry::ActionDef> {
    let q = query.to_lowercase();
    let mut matches = Vec::new();
    let mut related = Vec::new();
    for action in &registry.actions {
        if q.is_empty() || action.label.to_lowercase().contains(&q) {
            matches.push(action);
        } else if action.hint.to_lowercase().contains(&q)
            || action.group.to_lowercase().contains(&q)
        {
            related.push(action);
        }
    }
    // A description like "fresh session" must not outrank the Sessions command.
    matches.extend(related);
    matches
}

/// Capture-and-append helper for callers outside the reducer. The
/// item freezes the live binding at this moment.
pub fn enqueue(state: &mut AppState, text: String) -> QueuedItem {
    let binding = state.chat.binding.clone();
    let item = crate::chat::queue::capture(crate::chat::queue::Capture {
        next_id: state.chat.next_queue_id,
        expanded_prompt: text,
        session: state.chat.session_id.clone(),
        branch: state.chat.branch_id.clone(),
        binding,
        lineage: "After:running".to_string(),
        running: state.chat.running.is_some(),
        paused: state.chat.queue_paused,
        tools: state.chat.tools,
    })
    .expect("enqueue text fits the prompt cap");
    state.chat.next_queue_id += 1;
    state.chat.queue.push(item.clone());
    item
}
