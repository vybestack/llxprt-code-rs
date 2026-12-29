//! Composes one frame from state. The real terminal and the memory
//! driver both paint through here.

mod panels;
mod status;
mod worktrees;

use crate::chat::queue_render::QueueDrawerView;
use crate::chat::state::AppState;
use crate::host::registry::Registry;
use crate::terminal::Collecting;
use crate::ui::grid::{Grid, Rect, Style};
use crate::ui::layout::shell_split;
use crate::ui::view::View;

const COMPOSER_ROWS: u16 = 3;
const PROMPT_COLUMNS: u16 = 2;

/// Paint a frame and record the body size and click targets the reader
/// navigates against.
pub fn render(
    state: &mut AppState,
    registry: &Registry,
    width: u16,
    height: u16,
    frame_no: u64,
) -> Grid {
    let mut grid = Grid::new(width, height, frame_no);
    let area = Rect::full(width, height);
    grid.fill(area, state.theme.background());
    state.chat.reader.formatter = registry
        .formatters
        .get(state.chat.reader.view.format)
        .cloned();
    if state.bench.enabled {
        let mut surface = std::mem::take(&mut state.surface);
        registry.panels.layout(state, &mut surface, area);
        let theme = state.theme.clone();
        registry.panels.paint(state, &surface, &theme, &mut grid);
        state.surface = surface;
    } else {
        paint_chat(state, "", &state.theme.clone(), true, &mut grid);
    }
    let composer = Rect::new(
        0,
        height.saturating_sub(COMPOSER_ROWS),
        width,
        COMPOSER_ROWS,
    );

    if !state.chat.panel_stack.is_empty() {
        panels::paint(&mut grid, state, registry);
        // The panel may cover the row the notice was painted on.
        if let (None, Some(notice)) = (&grid.flow, &state.chat.notice) {
            let row = Rect::new(0, composer.y.saturating_sub(1), width, 1);
            grid.fill(row, state.theme.background());
            grid.draw_text(0, row.y, notice, state.theme.selection_text(), width);
        }
    }
    if grid.cursor_visible && grid.cursor.0 < width && grid.cursor.1 < height && grid.flow.is_none()
    {
        let mut style = state.theme.role(crate::ui::theme::Role::Cursor);
        if style.bg == state.theme.background().bg {
            std::mem::swap(&mut style.fg, &mut style.bg);
        }
        grid.cursor_style = Some(style);
    }
    grid
}

pub(crate) fn paint_chat(
    state: &mut AppState,
    _id: &str,
    _theme: &crate::ui::Theme,
    focused: bool,
    grid: &mut Grid,
) {
    let (width, height) = (grid.width, grid.height);
    let area = Rect::full(width, height);
    let bar = status::bar(state, width, height);
    let (_, composer, status) = shell_split(area, COMPOSER_ROWS, bar.len() as u16);
    let hint = if state.bench.enabled && focused {
        crate::i18n::text("bench.return")
    } else {
        ""
    };
    let end = width.saturating_sub(crate::ui::grid::text_width(hint));
    grid.draw_text(
        0,
        0,
        title(state),
        state.theme.accent(),
        end.saturating_sub(u16::from(!hint.is_empty())),
    );
    grid.draw_text(end, 0, hint, state.theme.selection_text(), width);

    let notices = notices(state, width, composer.y);
    let queue_rows = queue_rows(state);
    let footer = queue_rows + notices.len() as u16;
    let bottom = composer.y.saturating_sub(footer);
    let body = Rect::new(0, 1, width, bottom.saturating_sub(1));
    let reader = &mut state.chat.reader;

    reader.hide_emoji = state.hide_emoji;
    reader.width = body.width;
    reader.height = body.height;
    reader.hits.clear();
    if state.chat.panel_stack.is_empty() {
        let hits = crate::reader::paint::paint(reader, body, &state.theme, grid);
        state.chat.reader.hits = hits;
    }
    if queue_rows > 0 {
        let queue = Rect::new(0, bottom, width, queue_rows);
        QueueDrawerView
            .render(&state.chat, queue, &state.theme)
            .paint(grid, &state.theme);
    }
    for (i, (text, style)) in notices.iter().enumerate() {
        let y = bottom + queue_rows + i as u16;
        grid.draw_text(0, y, text, *style, width);
    }
    paint_composer(grid, state, composer);
    for (i, row) in bar.iter().take(usize::from(status.height)).enumerate() {
        grid.draw_text(0, status.y + i as u16, row, state.theme.dim(), width);
    }
}
fn title(state: &AppState) -> String {
    let mut title = if state.bench.enabled {
        format!(
            "{} · {}",
            state.bench.name,
            state.bench.destination(&state.chat)
        )
    } else {
        "llxprt".to_owned()
    };
    if let Some(turn) = &state.chat.running {
        if turn.tools != state.chat.tools {
            title.push_str(&crate::i18n::render(
                "title.next",
                &[turn.tools.status(), state.chat.tools.status()],
            ));
        } else {
            title.push_str(&format!(" · {}", turn.tools.status()));
        }
    } else if state.chat.tools != crate::bridge::ToolsPolicy::None {
        title.push_str(&format!(" · {}", state.chat.tools.status()));
    }
    if state.bench.enabled {
        let binding = &state.chat.binding;
        let name = if binding.profile.is_empty() {
            crate::i18n::text("bench.unbound")
        } else {
            &binding.profile
        };
        title.push_str(&format!(" · {name}"));
        let cached = state
            .bench
            .models
            .get(&binding.profile)
            .filter(|(rev, _)| {
                binding.profile_revision == Some(*rev) && binding.overrides.is_null()
            })
            .map(|(_, name)| name);
        if let Some(model) = binding.model.as_ref().or(cached) {
            title.push_str(&format!(" / {model}"));
        }
    } else {
        title.push_str(&format!(
            "  {} · {}",
            state.chat.binding.profile, state.theme.id
        ));
    }
    if let Some(session) = &state.chat.session_id {
        if !state.bench.enabled {
            let name = crate::chat::state::display_name(session, state.chat.chat_label.as_deref());
            title.push_str(&format!(" · {name}"));
        }
    }
    if state.chat.mouse_capture {
        title.push_str(crate::i18n::text("title.mouse"));
    }
    if state.chat.running.is_some() {
        let cancel = state.bindings.keys("cancel-turn").unwrap_or_default();
        title.push_str(&crate::i18n::render("title.run", &[&cancel.to_string()]));
    } else {
        let palette = state.bindings.keys("palette").unwrap_or_default();
        if state.bench.enabled {
            title.push_str(" · ");
            title.push_str(&crate::i18n::render("bench.actions", &[&palette]));
        } else {
            title.push_str(&crate::i18n::render("title.quit", &[&palette.to_string()]));
        }
    }
    title
}

fn paste_progress(paste: Collecting) -> String {
    // The instruction comes first: a narrow screen cuts the count.
    let lead = match (paste.safe, paste.discarding) {
        (true, false) => crate::i18n::text("paste.safe"),
        (true, true) => crate::i18n::text("paste.large"),
        (false, false) => crate::i18n::text("paste.receiving"),
        (false, true) => crate::i18n::text("paste.discard"),
    };
    format!("{lead} ({} B)", paste.bytes)
}

fn notices(state: &AppState, width: u16, rows: u16) -> Vec<(String, Style)> {
    let mut notices = Vec::new();
    let view = &state.chat.reader.view;
    if view.new_output && view.anchor.is_some() {
        notices.push((
            crate::i18n::text("reader.new").to_owned(),
            state.theme.selection_text(),
        ));
    }
    let waiting = state.chat.running.is_some()
        && state
            .chat
            .reader
            .doc
            .live
            .as_ref()
            .is_some_and(|live| live.rounds.is_empty());
    if waiting {
        notices.push((crate::i18n::text("waiting").to_string(), state.theme.dim()));
    }
    if let Some(warning) = state.chat.live_warnings.last() {
        notices.push((
            crate::i18n::render("notice.warning", &[&warning.to_string()]),
            state.theme.error(),
        ));
    }
    if let Some(error) = &state.chat.error {
        let lines = crate::ui::text::wrap(
            &crate::i18n::render("notice.error", &[&error.to_string()]),
            width.max(1),
        );
        notices.extend(
            lines
                .into_iter()
                .take(usize::from((rows / 2).max(1)))
                .map(|line| (line, state.theme.error())),
        );
    }
    if state.bench.enabled && state.chat.error.is_none() && state.bench.stale(&state.chat.binding) {
        notices.push((crate::i18n::text("bench.stale").into(), state.theme.error()));
    }
    if state.chat.binding.profile.is_empty() {
        let palette = state.bindings.keys("palette").unwrap_or_default();
        notices.push((
            crate::i18n::text("load").replace("{palette}", &palette),
            state.theme.accent(),
        ));
    }
    if let Some(notice) = &state.chat.notice {
        notices.push((notice.clone(), state.theme.accent()));
    }
    if let Some(paste) = state.chat.collecting {
        notices.push((paste_progress(paste), state.theme.selection_text()));
    }
    notices
}

/// A paused queue stays indicated even when folded.
fn queue_rows(state: &AppState) -> u16 {
    let chat = &state.chat;
    if chat.queue.is_empty() && (!chat.queue_paused || state.bench.enabled) {
        0
    } else if chat.queue_open {
        (chat.queue.len() + 1).min(4) as u16
    } else {
        1
    }
}

fn paint_composer(grid: &mut Grid, state: &AppState, composer: Rect) {
    let editor = &state.chat.editor;
    let width = composer.width.saturating_sub(PROMPT_COLUMNS);
    let (col, row) = editor.caret_position(width);
    let first = row.saturating_sub(composer.height.saturating_sub(1));
    let lines = editor.wrapped_lines(width);
    let text = if editor.selection.is_some() {
        state.theme.selection_text()
    } else {
        state.theme.text()
    };
    for (i, (line, _)) in lines.iter().skip(usize::from(first)).enumerate() {
        let y = composer.y + i as u16;
        if y >= composer.bottom() {
            break;
        }
        grid.draw_text(PROMPT_COLUMNS, y, line, text, width);
    }
    let marker = if state.chat.reader.view.focused {
        state.theme.dim()
    } else {
        state.theme.accent()
    };
    grid.draw_text(0, composer.y, ">", marker, 1);
    grid.cursor = (PROMPT_COLUMNS + col, composer.y + row - first);
    grid.cursor_visible = !state.chat.reader.view.focused;
}
