//! Queue, paste and recall transitions, split out of `reducer.rs`.
//! Each handler takes the shared state and returns effects; the
//! caller (`reduce`) owns dispatch order only.

use super::controls::{LoadState, PickerData, Row};
use super::reducer::{push_panel, Action, QueueEdit};
use super::state::{AppState, Effect, PanelKind, QueueStatus};

/// Composer, queue, paste and recall transitions.
pub fn reduce(state: &mut AppState, action: Action) -> Vec<Effect> {
    match action {
        Action::Submit => submit(state),
        Action::QueueMoveUp(idx) => queue_move_up(state, idx),
        Action::QueueMoveDown(idx) => queue_move_down(state, idx),
        Action::QueueRemove(idx) => queue_remove(state, idx),
        Action::QueueClear => queue_clear(state),
        Action::QueueFocus => queue_focus(state),
        Action::OpenQueuePicker => open_queue_editor(state, QueueEdit::Remove),
        Action::OpenQueueEdit(edit) => open_queue_editor(state, edit),
        Action::InspectPastes => inspect_pastes(state),
        Action::PasteBlockRemove(id) => paste_block_remove(state, id),
        Action::PasteBlockExpand(id) => paste_block_expand(state, id),
        Action::BrowsePrompt { newer } => {
            state.chat.prompts.browse(&mut state.chat.editor, newer);
            vec![]
        }
        Action::RecallLastPrompt => recall_last_prompt(state),
        Action::RecoverFailedPrompt => recover_failed_prompt(state),
        Action::InspectRecall => inspect_recall(state),
        Action::RecallUse => recall_use(state),
        Action::Newline => newline(state),
        Action::PlainPaste(text) => plain_paste(state, text),
        _ => vec![],
    }
}

pub fn queue_move_up(state: &mut AppState, idx: usize) -> Vec<Effect> {
    if idx > 0 && idx < state.chat.queue.len() {
        state.chat.queue.swap(idx, idx - 1);
    }
    vec![]
}

pub fn queue_move_down(state: &mut AppState, idx: usize) -> Vec<Effect> {
    if idx + 1 < state.chat.queue.len() {
        state.chat.queue.swap(idx, idx + 1);
    }
    vec![]
}

pub fn queue_remove(state: &mut AppState, idx: usize) -> Vec<Effect> {
    if idx < state.chat.queue.len() {
        state.chat.queue.remove(idx);
    }
    vec![]
}

pub fn queue_clear(state: &mut AppState) -> Vec<Effect> {
    state.chat.queue.clear();
    vec![]
}

fn open_queue_editor(state: &mut AppState, edit: QueueEdit) -> Vec<Effect> {
    if state.chat.queue.is_empty() {
        return vec![];
    }
    let operation = match edit {
        QueueEdit::MoveUp => "move up",
        QueueEdit::MoveDown => "move down",
        QueueEdit::Remove => "remove",
    };
    let mut picker = PickerData::new(format!("Queue: {operation}"));
    picker.load = LoadState::Ready;
    picker.refresh(
        state
            .chat
            .queue
            .iter()
            .enumerate()
            .map(|(index, item)| Row {
                id: item.id.clone(),
                label: format!("{}  {}", index + 1, item.text.lines().next().unwrap_or("")),
                hint: super::queue_render::status_label(&item.status).into(),
                enabled: true,
            })
            .collect(),
    );
    state.chat.picker_generation += 1;
    state.chat.picker = picker;
    push_panel(
        &mut state.chat,
        PanelKind::Picker(format!("Queue: {operation}")),
    );
    vec![]
}

pub fn apply_queue_edit(state: &mut AppState, operation: &str) {
    let Some(index) = state
        .chat
        .picker
        .selected_id
        .as_ref()
        .and_then(|id| state.chat.queue.iter().position(|item| &item.id == id))
    else {
        return;
    };
    match operation {
        "move up" => {
            queue_move_up(state, index);
        }
        "move down" => {
            queue_move_down(state, index);
        }
        "remove" => {
            queue_remove(state, index);
        }
        _ => unreachable!("queue picker operation was created internally"),
    }
}

pub fn queue_focus(state: &mut AppState) -> Vec<Effect> {
    state.chat.queue_open = true;
    vec![]
}

pub fn inspect_pastes(state: &mut AppState) -> Vec<Effect> {
    push_panel(&mut state.chat, PanelKind::Pastes);
    vec![]
}

pub fn paste_block_remove(state: &mut AppState, id: u32) -> Vec<Effect> {
    replace_marker(&mut state.chat.editor, id, |_| String::new())
}

pub fn paste_block_expand(state: &mut AppState, id: u32) -> Vec<Effect> {
    replace_marker(&mut state.chat.editor, id, |body| body.to_string())
}

/// Replace one marker through the editor, which moves the markers that
/// follow it.
fn replace_marker(
    editor: &mut crate::chat::controls::TextEditor,
    id: u32,
    with: impl Fn(&str) -> String,
) -> Vec<Effect> {
    if let Some(block) = editor.paste_blocks.iter().find(|b| b.id == id) {
        let replacement = with(&block.body);
        editor.selection = Some((block.marker_start, block.marker_start + block.marker_len()));
        editor.insert(&replacement);
    }
    vec![]
}

pub fn recall_last_prompt(state: &mut AppState) -> Vec<Effect> {
    if let Some(prompt) = state.chat.last_prompt.clone() {
        state.chat.editor = crate::chat::controls::TextEditor::new();
        state.chat.editor.insert(&prompt);
    }
    vec![]
}

pub fn recover_failed_prompt(state: &mut AppState) -> Vec<Effect> {
    if let Some(prompt) = state.chat.failed_prompt.take() {
        if state.bench.enabled {
            state.chat.error = None;
        }
        if !state.chat.editor.text.is_empty() {
            state.chat.editor.insert("\n");
        }
        state.chat.editor.insert(&prompt);
    }
    vec![]
}

pub fn inspect_recall(state: &mut AppState) -> Vec<Effect> {
    push_panel(&mut state.chat, PanelKind::Recall);
    vec![]
}

pub fn recall_use(state: &mut AppState) -> Vec<Effect> {
    crate::chat::reducer::pop_panel(&mut state.chat);
    if let Some(prompt) = state.chat.last_prompt.clone() {
        state.chat.editor.insert(&prompt);
    }
    vec![Effect::RestoreFocus]
}

pub fn newline(state: &mut AppState) -> Vec<Effect> {
    state.chat.editor.insert_newline();
    vec![]
}

pub fn plain_paste(state: &mut AppState, text: String) -> Vec<Effect> {
    let mut next = state.chat.next_paste_id;
    let result = crate::chat::compose::insert_paste(&mut state.chat.editor, &mut next, &text, true);
    state.chat.next_paste_id = next;
    match result {
        Ok(_) => vec![],
        Err(e) => vec![Effect::ShowError(e.to_string())],
    }
}

/// Submit one draft. The text is expanded once here; an oversized
/// expansion keeps the draft editable instead of dropping it.
pub fn submit(state: &mut AppState) -> Vec<Effect> {
    if state.chat.binding.profile.is_empty() {
        if state.bench.loaded || state.bench.enabled {
            return vec![Effect::ShowError("Choose a profile before sending".into())];
        }
        return vec![];
    }
    let Ok(text) = state.chat.editor.expand() else {
        let err = crate::i18n::text("queue.limit").to_string();
        state.chat.error = Some(err.clone());
        return vec![Effect::ShowError(err)];
    };
    // Whitespace is part of the prompt; a draft of nothing else is not one.
    if text.trim().is_empty() {
        return vec![];
    }
    if state.bench.stale(&state.chat.binding) {
        return vec![Effect::ShowError(crate::i18n::text("bench.stale").into())];
    }
    let binding = state.chat.binding.clone();
    if state.chat.running.is_some() {
        let lineage = if state.chat.queue.is_empty() {
            "After:running".to_string()
        } else {
            format!(
                "After:{}",
                state
                    .chat
                    .queue
                    .last()
                    .map(|i| i.id.clone())
                    .unwrap_or_default()
            )
        };
        let item = crate::chat::queue::capture(crate::chat::queue::Capture {
            next_id: state.chat.next_queue_id,
            expanded_prompt: text.clone(),
            session: state.chat.session_id.clone(),
            branch: state.chat.branch_id.clone(),
            binding,
            lineage,
            running: true,
            paused: state.chat.queue_paused,
            tools: state.chat.tools,
        });
        match item {
            Ok(item) => {
                state.chat.next_queue_id += 1;
                if let Err(e) = crate::chat::queue::append(&mut state.chat.queue, item) {
                    state.chat.error = Some(e.to_string());
                    return vec![Effect::ShowError(e.to_string())];
                }
                state.chat.prompts.record(&text);
                state.chat.last_prompt = Some(text);
                state.chat.editor = crate::chat::controls::TextEditor::new();
                vec![]
            }
            Err(e) => {
                state.chat.error = Some(e.to_string());
                vec![Effect::ShowError(e.to_string())]
            }
        }
    } else {
        state.chat.prompts.record(&text);
        state.chat.last_prompt = Some(text.clone());
        state.chat.editor = crate::chat::controls::TextEditor::new();
        let request_id = format!("r{}", state.chat.next_request);
        state.chat.next_request += 1;
        vec![Effect::DispatchTurn {
            request_id,
            prompt: text,
            binding,
            session: state.chat.session_id.clone(),
            branch: state.chat.branch_id.clone(),
            tools: state.chat.tools,
        }]
    }
}

/// Resume dispatches immediately when the foreground chat is idle.
pub fn toggle_pause(state: &mut AppState) -> Vec<Effect> {
    state.chat.queue_paused = !state.chat.queue_paused;
    if state.chat.queue_paused || state.chat.running.is_some() {
        return vec![];
    }
    drain_after_completion(state)
}

/// Drain the head only when it was captured for the foreground session.
pub fn drain_after_completion(state: &mut AppState) -> Vec<Effect> {
    if state.chat.running.is_some() || state.chat.queue_paused {
        return vec![];
    }
    if state
        .chat
        .queue
        .first()
        .is_some_and(|head| state.bench.stale(&head.binding))
    {
        pause_queue_on_failure(&mut state.chat);
        return vec![Effect::ShowError(
            crate::i18n::text("bench.stalequeue").into(),
        )];
    }
    let Some(item) = crate::chat::queue::take_head(&mut state.chat.queue, state.chat.queue_paused)
    else {
        return vec![];
    };
    if item.session != state.chat.session_id || item.branch != state.chat.branch_id {
        // Never silently switch a pending chain to a different branch.
        state.chat.queue_paused = true;
        state.chat.queue.insert(0, item);
        return vec![];
    }
    let request_id = format!("r{}", state.chat.next_request);
    state.chat.next_request += 1;
    vec![Effect::DispatchTurn {
        request_id,
        prompt: item.text,
        binding: item.binding,
        session: item.session,
        branch: item.branch,
        tools: item.tools.min(state.chat.tools),
    }]
}

/// A failure pauses the queue and keeps the prompt editable.
pub fn pause_queue_on_failure(chat: &mut crate::chat::state::ChatState) {
    chat.queue_paused = true;
    for item in &mut chat.queue {
        item.status = QueueStatus::Paused;
    }
}

pub fn handle_paste(state: &mut AppState, text: String) -> Vec<Effect> {
    // An empty paste must not replace a selection with nothing.
    if !state.chat.panel_stack.is_empty() || text.is_empty() {
        return vec![];
    }
    let mut next = state.chat.next_paste_id;
    let result =
        crate::chat::compose::insert_paste(&mut state.chat.editor, &mut next, &text, false);
    state.chat.next_paste_id = next;
    match result {
        Ok(_) => vec![],
        Err(e) => vec![Effect::ShowError(e.to_string())],
    }
}
