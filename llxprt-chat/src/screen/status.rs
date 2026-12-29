//! The status bar and its editor. Bar and preview wrap the same spans.

use crate::chat::reduce_status::LayoutEditor;
use crate::chat::state::AppState;
use crate::ui::grid::{text_width, Grid, Rect};
use crate::ui::text::wrap;

const SEPARATOR: &str = " · ";

/// Pack whole spans into at most `max_rows` rows, counting any that
/// do not fit.
pub(super) fn pack(spans: &[String], width: u16, max_rows: usize) -> Vec<String> {
    let mut rows: Vec<Vec<&str>> = Vec::new();
    let fits = |row: &[&str]| text_width(&row.join(SEPARATOR)) <= width;
    for (i, span) in spans.iter().enumerate() {
        if let Some(row) = rows.last_mut() {
            row.push(span);
            if fits(row) {
                continue;
            }
            row.pop();
        }
        if rows.len() < max_rows.max(1) {
            rows.push(vec![span]);
            continue;
        }
        let mut hidden = spans.len() - i;
        if let Some(row) = rows.last_mut() {
            let mut more = crate::i18n::render("status.more", &[&hidden.to_string()]);
            while !row.is_empty() && !fits(&[&row[..], &[more.as_str()]].concat()) {
                row.pop();
                hidden += 1;
                more = crate::i18n::render("status.more", &[&hidden.to_string()]);
            }
            let mut text = row.join(SEPARATOR);
            if !text.is_empty() {
                text.push_str(SEPARATOR);
            }
            text.push_str(&more);
            *row = Vec::new();
            return finish(rows, text);
        }
    }
    rows.iter().map(|row| row.join(SEPARATOR)).collect()
}

fn finish(rows: Vec<Vec<&str>>, last: String) -> Vec<String> {
    let kept = rows.len().saturating_sub(1);
    let mut out: Vec<String> = rows[..kept].iter().map(|r| r.join(SEPARATOR)).collect();
    out.push(last);
    out
}

fn spans(state: &AppState, order: &[String]) -> Vec<String> {
    order
        .iter()
        .map(|id| match state.status.cells.get(id) {
            Some(cell) => cell.text.clone(),
            None => format!("{id} …"),
        })
        .collect()
}

/// Rows below the composer. Bounded so the composer is never pushed
/// off screen.
pub(super) fn bar(state: &AppState, width: u16, height: u16) -> Vec<String> {
    if state.chat.reader.view.focused {
        return vec![crate::i18n::text("reader.guide").into()];
    }
    let mut spans = spans(state, &state.status.layout);
    if state.chat.reader.view.anchor.is_some() {
        spans.insert(0, crate::i18n::text("reader.last").into());
    }
    let rows = pack(&spans, width, usize::from(height / 4));
    if rows.is_empty() {
        vec![String::new()]
    } else {
        rows
    }
}

fn list(grid: &mut Grid, area: Rect, state: &AppState, editor: &LayoutEditor) {
    let theme = &state.theme;
    let page = usize::from(area.height.max(1));
    let first = editor.selected.saturating_sub(page - 1);
    for (offset, (i, (id, shown))) in editor
        .rows
        .iter()
        .enumerate()
        .skip(first)
        .take(usize::from(area.height))
        .enumerate()
    {
        let selected = i == editor.selected;
        let style = if selected {
            theme.selection_text()
        } else {
            theme.text()
        };
        let text = format!(
            "{} [{}] {}",
            if selected { ">" } else { " " },
            if *shown { "x" } else { " " },
            crate::i18n::label(&format!("status.{id}"), &state.status.label(id))
        );
        grid.draw_text(area.x, area.y + offset as u16, text, style, area.width);
    }
}

/// Details of the highlighted field and the draft as the bar would
/// wrap it.
fn footer(state: &AppState, editor: &LayoutEditor, width: u16, room: u16) -> Vec<String> {
    let selected = editor.rows.get(editor.selected);
    let detail = selected
        .and_then(|row| state.status.cells.get(&row.0))
        .map(|cell| cell.detail.as_str())
        .unwrap_or(crate::i18n::text("status.empty"));
    let preview = pack(&spans(state, &editor.order()), width, usize::from(room / 4));
    let mut lines = wrap(detail, width);
    lines.truncate(usize::from(room / 6).max(1));
    if let Some(error) = &editor.error {
        lines.extend(wrap(&crate::i18n::render("notice.error", &[error]), width));
    }
    lines.push(crate::i18n::text("status.preview").into());
    lines.extend(preview);
    lines
}

pub(super) fn editor(grid: &mut Grid, area: Rect, state: &AppState) {
    let Some(editor) = &state.status.editor else {
        return;
    };
    let theme = &state.theme;
    let title = crate::i18n::text("status.title");
    grid.draw_text(area.x, area.y, title, theme.accent(), area.width);
    let mut y = area.y + 1;
    for line in wrap(crate::i18n::text("status.help"), area.width) {
        grid.draw_text(area.x, y, line, theme.dim(), area.width);
        y += 1;
    }
    let footer = footer(state, editor, area.width, area.height);
    let below = (footer.len() as u16).min(area.bottom().saturating_sub(y + 1));
    let body = Rect::new(area.x, y, area.width, area.bottom() - y - below);
    list(grid, body, state, editor);
    for (i, line) in footer.iter().take(usize::from(below)).enumerate() {
        let y = body.bottom() + i as u16;
        grid.draw_text(area.x, y, line, theme.text(), area.width);
    }
    grid.cursor_visible = false;
}
