//! Maps input events to actions: global bindings, reader focus and
//! the panel on top of the stack.

use super::reduce_terminal::TerminalAction;
use super::reducer::{palette_actions, reduce, Action};
use super::state::{AppState, Effect, PanelKind};
use crate::chat::controls::TextEditor;
use crate::host::registry::Registry;
use crate::terminal::decoder::PASTE_CAP;
use crate::terminal::CopyRoute;
use crate::ui::keys::{InputEvent, Key, KeyKind, Mod};

pub fn handle_key(state: &mut AppState, registry: &Registry, key: Key) -> Vec<Effect> {
    let previous = state.draft_escape.take();
    state.chat.notice = None;
    if key.is_plain(KeyKind::Escape)
        && state.chat.running.is_none()
        && state.chat.panel_stack.is_empty()
        && !state.chat.reader.view.focused
        && !state.chat.editor.text.is_empty()
    {
        let now = std::time::Instant::now();
        if previous.is_some_and(|t| now.duration_since(t) <= std::time::Duration::from_millis(400))
        {
            state.chat.editor = TextEditor::new();
        } else {
            state.draft_escape = Some(now);
        }
        return vec![];
    }
    if let Some(top) = state.chat.panel_stack.last().map(|p| p.kind.clone()) {
        return handle_panel_key(state, registry, key, &top);
    }
    if state.chat.reader.view.focused {
        if let Some(effects) = reader_key(state, registry, key) {
            return effects;
        }
    }
    match state.bindings.action(key) {
        Some(action) => reduce(state, registry, action),
        None => composer_key(state, registry, key),
    }
}

fn composer_key(state: &mut AppState, registry: &Registry, key: Key) -> Vec<Effect> {
    let editor = &mut state.chat.editor;
    let action = match key.kind {
        KeyKind::Tab => Action::FocusReader,
        KeyKind::Enter if key.mods == Mod::NONE => Action::Submit,
        KeyKind::Up if editor.text.is_empty() => Action::RecallLastPrompt,
        KeyKind::Up | KeyKind::Down => {
            editor.vertical(
                state.chat.reader.width.saturating_sub(2),
                key.kind == KeyKind::Down,
            );
            return vec![];
        }
        KeyKind::PageUp => Action::ScrollUp,
        KeyKind::PageDown => Action::ScrollDown,
        _ => {
            edit(editor, key);
            return vec![];
        }
    };
    reduce(state, registry, action)
}

fn edit(editor: &mut TextEditor, key: Key) {
    editor.goal = None;
    // Moving the caret drops the selection.
    if matches!(
        key.kind,
        KeyKind::Up | KeyKind::Down | KeyKind::Home | KeyKind::End
    ) {
        editor.selection = None;
    }
    match key.kind {
        KeyKind::Char(c) if key.mods == Mod::NONE => editor.insert(&c.to_string()),
        KeyKind::Backspace => editor.backspace(),
        KeyKind::Delete => editor.delete(),
        KeyKind::Left => editor.left(),
        KeyKind::Right => editor.right(),
        KeyKind::Up => editor.up(),
        KeyKind::Down => editor.down(),
        KeyKind::Home => editor.home(),
        KeyKind::End => editor.end(),
        _ => {}
    }
}

fn link_key(state: &mut AppState, registry: &Registry, key: Key) -> Vec<Effect> {
    let close = |state: &mut AppState| reduce(state, registry, Action::ClosePanel);
    if key.is_plain(KeyKind::Escape) {
        return close(state);
    }
    if key.is_plain(KeyKind::Char('c')) {
        return copy_link(state, registry);
    }
    let Some(PanelKind::OpenLink { link, open_focused }) =
        state.chat.panel_stack.last_mut().map(|p| &mut p.kind)
    else {
        return vec![];
    };
    match key.kind {
        KeyKind::Tab | KeyKind::BackTab | KeyKind::Left | KeyKind::Right => {
            *open_focused = !*open_focused;
            vec![]
        }
        KeyKind::Enter => {
            let open = open_focused.then(|| link.clone());
            let mut effects = close(state);
            effects.extend(open.map(Effect::OpenLink));
            effects
        }
        _ => vec![],
    }
}

/// Close the confirmation and copy its destination.
fn copy_link(state: &mut AppState, registry: &Registry) -> Vec<Effect> {
    let Some(PanelKind::OpenLink { link, .. }) = state.chat.panel_stack.last().map(|p| &p.kind)
    else {
        return vec![];
    };
    let text = link.as_str().to_string();
    let mut effects = reduce(state, registry, Action::ClosePanel);
    let action = match state.copy_route {
        CopyRoute::Select => TerminalAction::ViewText {
            text,
            note: String::new(),
        },
        route => {
            effects.push(Effect::Copy {
                route,
                text,
                partial: false,
            });
            return effects;
        }
    };
    effects.extend(reduce(state, registry, Action::Terminal(action)));
    effects
}

/// Keys while the reader holds focus. `None` falls through to the
/// global bindings.
fn reader_key(state: &mut AppState, registry: &Registry, key: Key) -> Option<Vec<Effect>> {
    let global = key.mods.contains(Mod::CTRL) || key.mods.contains(Mod::ALT);
    if global || matches!(key.kind, KeyKind::F(_)) {
        return None;
    }
    let action = match key.kind {
        KeyKind::Escape => Action::LeaveReader,
        KeyKind::Tab => Action::SelectTarget { forward: true },
        KeyKind::BackTab => Action::SelectTarget { forward: false },
        KeyKind::Enter => Action::ActivateTarget,
        KeyKind::Up => Action::Scroll(-1),
        KeyKind::Down => Action::Scroll(1),
        KeyKind::PageUp => Action::ScrollUp,
        KeyKind::PageDown => Action::ScrollDown,
        KeyKind::Home => Action::JumpTop,
        KeyKind::End => Action::JumpBottom,
        KeyKind::Char('e') => Action::ExpandAll,
        KeyKind::Char('c') => Action::CollapseAll,
        KeyKind::Char('m') => Action::ToggleFormat,
        _ => return Some(vec![]),
    };
    Some(reduce(state, registry, action))
}

fn handle_panel_key(
    state: &mut AppState,
    registry: &Registry,
    key: Key,
    top: &PanelKind,
) -> Vec<Effect> {
    let handler = match top {
        PanelKind::OpenLink { .. } => link_key,
        PanelKind::Palette => palette_key,
        PanelKind::SelectView { .. } => super::reduce_terminal::view_key,
        PanelKind::Picker(_) => picker_key,
        PanelKind::Confirmation(_) => confirmation_key,
        PanelKind::Pastes => pastes_key,
        PanelKind::Recall => recall_key,
        PanelKind::Form(_) => form_key,
        PanelKind::StatusEditor => status_key,
        PanelKind::Worktrees => super::reduce_worktrees::list_key,
        PanelKind::RemovalDryRun => super::reduce_worktrees::preview_key,
    };
    // Ctrl+C dismisses a panel; it never reaches the chat behind it.
    let key = if key.is_ctrl('c') {
        Key::plain(KeyKind::Escape)
    } else {
        key
    };
    handler(state, registry, key)
}

fn status_key(state: &mut AppState, _: &Registry, key: Key) -> Vec<Effect> {
    super::reduce_status::editor_key(state, key)
}

fn palette_key(state: &mut AppState, registry: &Registry, key: Key) -> Vec<Effect> {
    if key.is_plain(KeyKind::Escape) {
        return reduce(state, registry, Action::ClosePanel);
    }
    if key.is_plain(KeyKind::Enter) {
        let idx = state.chat.palette_selected;
        return reduce(state, registry, Action::ActivatePalette(idx));
    }
    if key.mods == Mod::NONE
        && matches!(
            key.kind,
            KeyKind::Down
                | KeyKind::Up
                | KeyKind::Home
                | KeyKind::End
                | KeyKind::PageUp
                | KeyKind::PageDown
        )
    {
        let last = palette_actions(registry, &state.chat.palette_query)
            .len()
            .saturating_sub(1);
        let page = state.chat.palette_page.max(1);
        let selected = state.chat.palette_selected;
        state.chat.palette_selected = match key.kind {
            KeyKind::Home => 0,
            KeyKind::End => last,
            KeyKind::PageUp => selected.saturating_sub(page),
            KeyKind::PageDown => (selected + page).min(last),
            KeyKind::Up => selected.saturating_sub(1),
            _ => (selected + 1).min(last),
        };
        return vec![];
    }
    if key.is_plain(KeyKind::Backspace) {
        state.chat.palette_query.pop();
        state.chat.palette_selected = 0;
        return vec![];
    }
    if let KeyKind::Char(c) = key.kind {
        if key.mods == crate::ui::keys::Mod::NONE {
            state.chat.palette_query.push(c);
            state.chat.palette_selected = 0;
        }
    }
    vec![]
}

pub(super) fn picker_key(state: &mut AppState, registry: &Registry, key: Key) -> Vec<Effect> {
    if key.is_plain(KeyKind::Escape) {
        return reduce(state, registry, Action::ClosePanel);
    }
    if key.is_plain(KeyKind::Enter) {
        return reduce(state, registry, Action::PickerConfirm);
    }
    if key.is_plain(KeyKind::Down) {
        return reduce(state, registry, Action::PickerNext);
    }
    if key.is_plain(KeyKind::Up) {
        return reduce(state, registry, Action::PickerPrev);
    }
    if key.is_plain(KeyKind::PageDown) {
        return reduce(state, registry, Action::PickerPageDown);
    }
    if key.is_plain(KeyKind::PageUp) {
        return reduce(state, registry, Action::PickerPageUp);
    }
    if !matches!(state.chat.device, super::device::Phase::Idle) {
        return vec![];
    }
    if key.is_plain(KeyKind::Backspace) {
        state.chat.picker.query.pop();
        state.chat.picker.sync_selection();
        return vec![];
    }
    if key.is_plain(KeyKind::Tab) || key.is_plain(KeyKind::BackTab) {
        return vec![];
    }
    if let KeyKind::Char(c) = key.kind {
        if key.mods == crate::ui::keys::Mod::NONE {
            state.chat.picker.query.push(c);
            state.chat.picker.sync_selection();
        }
    }
    vec![]
}

fn confirmation_key(state: &mut AppState, registry: &Registry, key: Key) -> Vec<Effect> {
    if key.is_plain(KeyKind::Escape) {
        return reduce(state, registry, Action::ConfirmNo);
    }
    if key.is_plain(KeyKind::Tab) || key.is_plain(KeyKind::BackTab) {
        return vec![];
    }
    if key.is_plain(KeyKind::Enter) {
        return reduce(state, registry, Action::ConfirmYes);
    }
    vec![]
}

fn pastes_key(state: &mut AppState, registry: &Registry, key: Key) -> Vec<Effect> {
    if key.is_plain(KeyKind::Escape) {
        return reduce(state, registry, Action::ClosePanel);
    }
    if key.is_plain(KeyKind::Enter) {
        return reduce(state, registry, Action::ClosePanel);
    }
    if let KeyKind::Char('d') = key.kind {
        if let Some(block) = state.chat.editor.paste_blocks.first().cloned() {
            return reduce(state, registry, Action::PasteBlockRemove(block.id));
        }
    }
    if let KeyKind::Char('e') = key.kind {
        if let Some(block) = state.chat.editor.paste_blocks.first().cloned() {
            return reduce(state, registry, Action::PasteBlockExpand(block.id));
        }
    }
    vec![]
}

fn recall_key(state: &mut AppState, registry: &Registry, key: Key) -> Vec<Effect> {
    if key.is_plain(KeyKind::Escape) {
        return reduce(state, registry, Action::ClosePanel);
    }
    if key.is_plain(KeyKind::Enter) {
        return reduce(state, registry, Action::RecallUse);
    }
    vec![]
}

fn form_key(state: &mut AppState, registry: &Registry, key: Key) -> Vec<Effect> {
    if key.is_plain(KeyKind::Escape) {
        return reduce(state, registry, Action::ClosePanel);
    }
    if key.is_ctrl('m') {
        return reduce(state, registry, Action::FormSubmit);
    }
    if key.is_ctrl('t') {
        return reduce(state, registry, Action::FormUseLocally);
    }
    if key.is_plain(KeyKind::Enter) {
        if key.mods == crate::ui::keys::Mod::SHIFT {
            if let Some(form) = &mut state.chat.form {
                form.next();
            }
            return vec![];
        }
        return reduce(state, registry, Action::FormSubmit);
    }
    if key.kind == KeyKind::BackTab
        || (key.kind == KeyKind::Tab && key.mods == crate::ui::keys::Mod::SHIFT)
    {
        if let Some(form) = &mut state.chat.form {
            form.prev();
        }
        return vec![];
    }
    if key.is_plain(KeyKind::Tab) {
        if let Some(form) = &mut state.chat.form {
            form.next();
        }
        return vec![];
    }
    if key.is_plain(KeyKind::Backspace) {
        if let Some(form) = &mut state.chat.form {
            form.current().value.pop();
        }
        return vec![];
    }
    if let KeyKind::Char(c) = key.kind {
        if key.mods == crate::ui::keys::Mod::NONE {
            if let Some(form) = &mut state.chat.form {
                let field = form.current();
                if field.value.chars().count() < field.max_len {
                    field.value.push(c);
                }
            }
        }
    }
    vec![]
}

pub fn handle_event(state: &mut AppState, registry: &Registry, event: InputEvent) -> Vec<Effect> {
    if !matches!(event, InputEvent::Tick | InputEvent::Key(_)) {
        state.draft_escape = None;
    }
    match event {
        InputEvent::Key(k) => handle_key(state, registry, k),
        InputEvent::Paste(text) => paste(state, text),
        InputEvent::PasteRejected { bytes } => {
            state.chat.notice = Some(format!(
                "Paste discarded: {bytes} bytes is over the {} MiB limit. Nothing was inserted.",
                PASTE_CAP / (1024 * 1024)
            ));
            vec![]
        }
        InputEvent::Resize(_, _) => vec![],
        InputEvent::Tick => vec![],
        InputEvent::Wheel { up } if state.chat.panel_stack.is_empty() => {
            reduce(state, registry, Action::Scroll(if up { -3 } else { 3 }))
        }
        InputEvent::Pointer {
            x,
            y,
            pressed: true,
        } if state.chat.panel_stack.is_empty() => reduce(state, registry, Action::Click { x, y }),
        InputEvent::Wheel { .. } | InputEvent::Pointer { .. } => vec![],
    }
}

/// A paste is one edit of whatever takes text now. It never runs a
/// binding or activates anything.
fn paste(state: &mut AppState, text: String) -> Vec<Effect> {
    state.chat.notice = None;
    let Some(top) = state.chat.panel_stack.last().map(|p| p.kind.clone()) else {
        state.chat.reader.view.focused = false;
        return crate::chat::reduce_queue::handle_paste(state, text);
    };
    let chat = &mut state.chat;
    let field = match top {
        PanelKind::Palette => {
            chat.palette_selected = 0;
            Some(&mut chat.palette_query)
        }
        PanelKind::Picker(_) if matches!(chat.device, super::device::Phase::Idle) => {
            Some(&mut chat.picker.query)
        }
        PanelKind::Form(_) => chat
            .form
            .as_mut()
            .and_then(|f| f.fields.first_mut())
            .map(|f| &mut f.value),
        _ => None,
    };
    let text = crate::chat::compose::normalize(&text);
    let line = text.strip_suffix('\n').unwrap_or(&text);
    let refused = match field {
        None => Some("Paste ignored: this panel takes no text."),
        Some(_) if line.contains('\n') => Some("Paste ignored: this field takes one line."),
        Some(field) => {
            field.extend(line.chars().filter(|c| !c.is_control()));
            if matches!(top, PanelKind::Picker(_)) {
                chat.picker.sync_selection();
            }
            None
        }
    };
    chat.notice = refused.map(str::to_string);
    vec![]
}

#[cfg(test)]
mod link_tests {
    use super::*;
    use crate::chat::state::{PanelFrame, PanelKind};
    use crate::ui::keys::{Key, KeyKind, Mod};

    fn link_panel() -> AppState {
        let mut state = AppState::new(Vec::new(), "test");
        state.chat.panel_stack.push(PanelFrame {
            kind: PanelKind::OpenLink {
                link: crate::reader::links::Link::parse("https://example.invalid/issue459")
                    .unwrap(),
                open_focused: false,
            },
            saved_focus: String::new(),
            saved_caret: 0,
            saved_selection: None,
            saved_query: String::new(),
            dirty: false,
        });
        state
    }

    fn key(kind: KeyKind) -> Key {
        Key {
            kind,
            mods: Mod::NONE,
        }
    }

    #[test]
    fn cancelling_link_confirmation_never_opens_and_confirm_opens_exactly_once() {
        let registry = Registry::new();
        let mut cancelled = link_panel();
        let effects = handle_key(&mut cancelled, &registry, key(KeyKind::Escape));
        assert!(effects
            .iter()
            .all(|effect| !matches!(effect, Effect::OpenLink(_))));
        assert!(cancelled.chat.panel_stack.is_empty());

        let mut opened = link_panel();
        assert!(handle_key(&mut opened, &registry, key(KeyKind::Tab)).is_empty());
        let effects = handle_key(&mut opened, &registry, key(KeyKind::Enter));
        let opens: Vec<_> = effects
            .iter()
            .filter(|effect| matches!(effect, Effect::OpenLink(_)))
            .collect();
        assert_eq!(
            opens,
            vec![&Effect::OpenLink(
                crate::reader::links::Link::parse("https://example.invalid/issue459").unwrap()
            )]
        );
        assert!(opened.chat.panel_stack.is_empty());
    }
}
