//! Copying, selection and the other actions that concern the terminal.

use super::reducer::{push_panel, Action};
use super::state::{AppState, Effect, PanelKind};
use crate::terminal::clipboard::{CopyError, CopyRoute, COPY_CAP};
use crate::ui::text::{plain_text, terminal_rows};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TerminalAction {
    /// Copy the selected item's source, or the reply being read.
    CopySource,
    /// Copy the transcript text on screen.
    CopyVisible,
    /// Show the source unwrapped for the terminal's own selection.
    ViewSource,
    /// Offer `text` for native selection, saying why.
    ViewText {
        text: String,
        note: String,
    },
    ScrollView(isize),
    SelectDraft,
    SafePaste,
    ToggleMouse,
    Suspend,
    Redraw,
    Notice(String),
}

pub fn reduce(state: &mut AppState, action: TerminalAction) -> Vec<Effect> {
    match action {
        TerminalAction::CopySource => {
            let source = state.chat.reader.source();
            let partial = source.as_ref().is_some_and(|s| s.partial);
            let text = source.map(|s| s.text).unwrap_or_default();
            copy(state, &text, partial)
        }
        TerminalAction::CopyVisible => {
            let text = state.chat.reader.visible_text();
            copy(state, &text, false)
        }
        TerminalAction::ViewSource => match state.chat.reader.source() {
            Some(source) => {
                let note = if source.partial {
                    crate::i18n::text("copy.partial")
                } else {
                    ""
                };
                view(state, plain_text(&source.text), note.to_string())
            }
            None => notice(state, crate::i18n::text("copy.empty")),
        },
        TerminalAction::ViewText { text, note } => view(state, text, note),
        TerminalAction::ScrollView(rows) => scroll_view(state, rows),
        TerminalAction::SelectDraft => {
            state.chat.reader.view.focused = false;
            state.chat.editor.select_all();
            vec![]
        }
        TerminalAction::SafePaste => {
            state.chat.reader.view.focused = false;
            vec![Effect::SafePaste]
        }
        TerminalAction::ToggleMouse => {
            state.chat.mouse_capture = !state.chat.mouse_capture;
            let said = if state.chat.mouse_capture {
                crate::i18n::text("mouse.captured")
            } else {
                crate::i18n::text("mouse.released")
            };
            notice(state, said)
        }
        TerminalAction::Suspend => vec![Effect::Suspend],
        TerminalAction::Redraw => vec![Effect::Redraw],
        TerminalAction::Notice(message) => notice(state, &message),
    }
}

fn notice(state: &mut AppState, message: &str) -> Vec<Effect> {
    state.chat.notice = Some(message.to_string());
    vec![]
}

fn view(state: &mut AppState, text: String, note: String) -> Vec<Effect> {
    let kind = PanelKind::SelectView {
        text,
        note,
        offset: 0,
    };
    push_panel(&mut state.chat, kind);
    vec![]
}

/// Without a clipboard route, or when the text is over its limit, the
/// text is shown for the terminal's own selection instead.
fn copy(state: &mut AppState, source: &str, partial: bool) -> Vec<Effect> {
    let text = plain_text(source);
    if text.is_empty() {
        return notice(state, crate::i18n::text("copy.none"));
    }
    let note = match state.copy_route {
        CopyRoute::Select => String::new(),
        _ if text.len() > COPY_CAP => CopyError::TooLarge(text.len()).to_string(),
        route => {
            return vec![Effect::Copy {
                route,
                text,
                partial,
            }]
        }
    };
    view(state, text, note)
}

fn scroll_view(state: &mut AppState, by: isize) -> Vec<Effect> {
    let width = state.chat.reader.width;
    if let Some(PanelKind::SelectView { text, offset, .. }) =
        state.chat.panel_stack.last_mut().map(|p| &mut p.kind)
    {
        let last = terminal_rows(text, width).len().saturating_sub(1);
        *offset = offset.saturating_add_signed(by).min(last);
    }
    vec![]
}

/// Keys in the selectable view.
pub(super) fn view_key(
    state: &mut AppState,
    registry: &crate::host::registry::Registry,
    key: crate::ui::keys::Key,
) -> Vec<Effect> {
    use crate::ui::keys::KeyKind;
    let page = isize::try_from(state.chat.reader.height.max(2)).unwrap_or(2) - 1;
    let by = match key.kind {
        KeyKind::Up => -1,
        KeyKind::Down => 1,
        KeyKind::PageUp => -page,
        KeyKind::PageDown => page,
        KeyKind::Escape | KeyKind::Enter => {
            return super::reducer::reduce(state, registry, Action::ClosePanel)
        }
        _ => return vec![],
    };
    scroll_view(state, by)
}
