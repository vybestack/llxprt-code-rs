//! The top panel of the stack, floating over the body.

use crate::chat::reducer::palette_actions;
use crate::chat::state::{AppState, PanelKind};
use crate::host::registry::Registry;
use crate::reader::links::Link;
use crate::ui::grid::{text_width, Flow, Grid, Rect};
use crate::ui::text::terminal_rows;

pub(super) fn paint(grid: &mut Grid, state: &mut AppState, registry: &Registry) {
    let Some(kind) = state.chat.panel_stack.last().map(|p| &p.kind) else {
        return;
    };
    let theme = &state.theme;
    let area = area(grid, kind);
    state.chat.picker.page_size = area.height.saturating_sub(2).max(1) as usize;
    // Clear first so nothing bleeds through.
    grid.fill(area, theme.background());
    match kind {
        PanelKind::Palette => palette(grid, area, state, registry),
        PanelKind::Picker(title) => picker(grid, area, state, title),
        PanelKind::Confirmation(message) => confirmation(grid, area, state, message),
        PanelKind::Form(title) => form(grid, area, state, title),
        PanelKind::Pastes => pastes(grid, area, state),
        PanelKind::Recall => recall(grid, area, state),
        PanelKind::StatusEditor => super::status::editor(grid, area, state),
        PanelKind::Worktrees => super::worktrees::list(grid, area, state),
        PanelKind::RemovalDryRun => super::worktrees::dry_run(grid, area, state),
        PanelKind::OpenLink { link, open_focused } => {
            open_link(grid, area, state, link, *open_focused)
        }
        PanelKind::SelectView { text, note, offset } => {
            select_view(grid, state, text, note, *offset)
        }
    }
}

fn palette(grid: &mut Grid, area: Rect, state: &mut AppState, registry: &Registry) {
    let theme = &state.theme;
    let query = &state.chat.palette_query;
    let actions = palette_actions(registry, query);
    let selected = state.chat.palette_selected;
    let count = actions.len();
    let pos = format!("{}/{}", (selected + 1).min(count), count);
    grid.draw_text(
        area.x,
        area.y,
        crate::i18n::text("search"),
        theme.accent(),
        area.width,
    );
    if area.width >= 16 + text_width(&pos) {
        grid.draw_text(
            area.right() - text_width(&pos),
            area.y,
            pos,
            theme.dim(),
            area.width,
        );
    }
    grid.draw_text(
        area.x,
        area.y + 1,
        format!("> {query}"),
        theme.text(),
        area.width,
    );
    grid.cursor = (
        (area.x + 2)
            .saturating_add(text_width(query))
            .min(area.right().saturating_sub(1)),
        area.y + 1,
    );
    grid.cursor_visible = true;
    let capacity = usize::from(area.height.saturating_sub(2));
    if count == 0 {
        grid.draw_text(
            area.x,
            area.y + 2,
            crate::i18n::text("empty"),
            theme.dim(),
            area.width,
        );
        return;
    }

    // Headings consume screen rows but never action indices. Search results stay flat.
    enum Row<'a> {
        Heading(&'a str),
        Command(usize),
    }
    let mut rows = Vec::new();
    let mut focus = 0;
    for (i, a) in actions.iter().enumerate() {
        if query.is_empty() && (i == 0 || actions[i - 1].group != a.group) {
            rows.push(Row::Heading(&a.group));
        }
        if i == selected {
            focus = rows.len();
        }
        rows.push(Row::Command(i));
    }
    // Keep every command visible when only headings would force scrolling.
    if rows.len() > capacity && count <= capacity {
        rows.retain(|r| matches!(r, Row::Command(_)));
        focus = selected;
    }
    let start = focus
        .saturating_sub(capacity / 2)
        .min(rows.len().saturating_sub(capacity));
    let window = &rows[start..(start + capacity).min(rows.len())];
    state.chat.palette_page = window
        .iter()
        .filter(|row| matches!(row, Row::Command(_)))
        .count();
    for (line, row) in window.iter().enumerate() {
        let y = area.y + 2 + line as u16;
        let i = match *row {
            Row::Heading(group) => {
                grid.draw_text(area.x, y, group.to_uppercase(), theme.accent(), area.width);
                continue;
            }
            Row::Command(i) => i,
        };
        let a = actions[i];
        let (marker, style) = if i == selected {
            ("> ", theme.selection_text())
        } else {
            ("  ", theme.text())
        };
        let label = if a.id == "emojis" {
            format!(
                "{marker}{}: {}",
                a.label,
                if state.hide_emoji { "OFF" } else { "ON" }
            )
        } else {
            format!("{marker}{}", a.label)
        };
        let detail = if a.available {
            state.bindings.keys(&a.id).unwrap_or_else(|| a.hint.clone())
        } else {
            a.unavailable_reason.clone().unwrap_or_default()
        };
        let col = (text_width(&label) + 1).max(if area.width >= 60 { 33 } else { 0 });
        grid.draw_text(area.x, y, label, style, area.width);
        if col < area.width {
            grid.draw_text(area.x + col, y, detail, style, area.width - col);
        }
    }
}

fn wrap_picker_row(text: &str, width: u16) -> Vec<String> {
    let words: Vec<&str> = text.split_whitespace().collect();
    let mut groups = Vec::new();
    let mut index = 0;
    while index < words.len() {
        let start = index;
        index += 1;
        if words[start].starts_with("--") {
            while index < words.len() && words[index].starts_with("--") {
                index += 1;
            }
        }
        groups.push(words[start..index].join(" "));
    }

    let mut lines = Vec::new();
    let mut line = String::new();
    let mut used = 0u16;
    for group in groups {
        let group_width = crate::ui::grid::text_width(&group);
        let separator = u16::from(!line.is_empty());
        if used.saturating_add(separator).saturating_add(group_width) > width && !line.is_empty() {
            lines.push(std::mem::take(&mut line));
            used = 0;
        }
        if !line.is_empty() {
            line.push(' ');
            used = used.saturating_add(1);
        }
        line.push_str(&group);
        used = used.saturating_add(group_width);
    }
    if !line.is_empty() || lines.is_empty() {
        lines.push(line);
    }
    lines
}

fn localized_title(title: &str) -> &str {
    use crate::i18n::text;
    match title {
        "Language" => text("action.language"),
        "Sessions" => text("action.sessions"),
        "Profiles" => text("action.profiles"),
        "Authentication" => text("action.authentication"),
        "Providers" => text("providers"),
        "Connection" => text("form.connection"),
        "Configure model" => text("form.configure"),
        "Queue: move up" => text("action.queue-move-up"),
        "Queue: move down" => text("action.queue-move-down"),
        "Queue: remove" => text("action.queue-remove"),
        "Rename chat" => text("action.rename-chat"),
        _ => title,
    }
}
fn picker_header(grid: &mut Grid, area: Rect, state: &AppState, title: &str) {
    let theme = &state.theme;
    let picker = &state.chat.picker;
    let (heading, prompt) = if title == "Tools" {
        (crate::i18n::text("tools"), crate::i18n::text("filter"))
    } else {
        (localized_title(title), "> ")
    };
    grid.draw_text(area.x, area.y, heading, theme.accent(), area.width);
    grid.draw_text(
        area.x,
        area.y + 1,
        format!("{prompt}{}", picker.query),
        theme.text(),
        area.width,
    );
    grid.cursor = (
        area.x
            + text_width(prompt)
                .saturating_add(text_width(&picker.query))
                .min(area.width.saturating_sub(1)),
        area.y + 1,
    );
    grid.cursor_visible = true;
}

fn picker(grid: &mut Grid, area: Rect, state: &AppState, title: &str) {
    picker_header(grid, area, state, title);
    let theme = &state.theme;
    let picker = &state.chat.picker;
    let body_y = area.y.saturating_add(2);
    let body_height = area.bottom().saturating_sub(body_y);
    let visible = picker.filtered();
    let wrapped: Vec<Vec<String>> = visible
        .iter()
        .map(|row| match &state.chat.device {
            crate::chat::device::Phase::Waiting(Some(code)) => [
                "https://auth.openai.com/codex/device",
                &crate::i18n::render("auth.enter", &[&code.0]),
                crate::i18n::text("timer"),
            ]
            .iter()
            .flat_map(|line| wrap_picker_row(line, area.width))
            .collect(),
            _ if title == "Sessions" => {
                if picker.selected_id.as_ref() == Some(&row.id)
                    && picker.secondary.contains(&row.id)
                {
                    crate::ui::text::wrap(&format!("{} {}", row.label, row.hint), area.width)
                } else {
                    vec![row.label.clone()]
                }
            }
            _ if title == "Tools" && picker.selected_id.as_ref() == Some(&row.id) => {
                wrap_picker_row(&format!("> {} {}", row.label, row.hint), area.width)
            }
            _ => wrap_picker_row(&format!("{} {}", row.label, row.hint), area.width),
        })
        .collect();
    let selected_index = picker.selected_index().unwrap_or(0);
    let mut start = selected_index;
    let mut preceding_height = wrapped
        .get(selected_index)
        .map_or(0, |lines| lines.len().min(u16::MAX as usize) as u16);
    while start > 0 {
        let height = wrapped[start - 1].len().min(u16::MAX as usize) as u16;
        if preceding_height.saturating_add(height) > body_height {
            break;
        }
        preceding_height = preceding_height.saturating_add(height);
        start -= 1;
    }
    let mut row_offset = 0u16;
    for (index, lines) in wrapped.iter().enumerate().skip(start) {
        let row = visible[index];
        let selected = picker.selected_id.as_deref() == Some(row.id.as_str());
        let style = if selected {
            theme.selection_text()
        } else if row.enabled {
            theme.text()
        } else {
            theme.dim()
        };
        for line in lines {
            let y = body_y.saturating_add(row_offset);
            if y >= area.bottom() {
                break;
            }
            grid.draw_text(area.x, y, line, style, area.width);
            row_offset = row_offset.saturating_add(1);
        }
        if body_y.saturating_add(row_offset) >= area.bottom() {
            break;
        }
    }
    if visible.is_empty()
        && picker.load == crate::chat::controls::LoadState::Ready
        && picker.error.is_none()
    {
        let message = if !picker.query.is_empty() {
            crate::i18n::text("empty")
        } else {
            match title {
                "Providers" => crate::i18n::text("connections"),
                "Sessions" => crate::i18n::text("sessions"),
                "Profiles" => crate::i18n::text("profiles"),
                _ => crate::i18n::text("none"),
            }
        };
        grid.draw_text(area.x, body_y, message, theme.dim(), area.width);
    }
    if let Some(err) = &picker.error {
        grid.draw_text(
            area.x,
            area.bottom() - 1,
            crate::i18n::render("notice.error", &[err]),
            theme.error(),
            area.width,
        );
    }
    if picker.load == crate::chat::controls::LoadState::Loading {
        grid.draw_text(
            area.x,
            area.bottom() - 1,
            crate::i18n::text("wait"),
            theme.dim(),
            area.width,
        );
    }
}

fn confirmation(grid: &mut Grid, area: Rect, state: &AppState, message: &str) {
    let theme = &state.theme;
    grid.draw_text(area.x, area.y, message, theme.accent(), area.width);
    grid.draw_text(
        area.x,
        area.y + 1,
        crate::i18n::text("confirm"),
        theme.dim(),
        area.width,
    );
    grid.cursor = (area.x, area.y + 1);
    grid.cursor_visible = true;
}

fn form(grid: &mut Grid, area: Rect, state: &AppState, title: &str) {
    let theme = &state.theme;
    grid.draw_text(
        area.x,
        area.y,
        localized_title(title),
        theme.accent(),
        area.width,
    );
    if let Some(form) = &state.chat.form {
        for (i, f) in form.fields.iter().enumerate() {
            let y = area.y + 1 + i as u16;
            if y >= area.bottom() {
                break;
            }
            grid.draw_text(
                area.x,
                y,
                format!(
                    "{}: {}",
                    crate::i18n::label(
                        &format!(
                            "form.{}",
                            if f.id == "name" && title == "Configure model" {
                                "profile"
                            } else {
                                &f.id
                            }
                        ),
                        &f.label
                    ),
                    f.value
                ),
                theme.text(),
                area.width,
            );
        }
    }
    let hint_y = area.bottom().saturating_sub(1);
    grid.draw_text(
        area.x,
        hint_y,
        crate::i18n::text(if state.chat.form_kind.as_deref() == Some("project") {
            "bench.createhint"
        } else {
            "save"
        }),
        theme.dim(),
        area.width,
    );
}

/// The text as the terminal will show it when written unwrapped, with
/// one hint row below.
fn select_view(grid: &mut Grid, state: &AppState, text: &str, note: &str, offset: usize) {
    let theme = &state.theme;
    let rows = terminal_rows(text, grid.width);
    let body = usize::from(grid.height.saturating_sub(1));
    let first = offset.min(rows.len().saturating_sub(1));
    let shown = &rows[first..rows.len().min(first + body)];
    for (y, row) in shown.iter().enumerate() {
        grid.draw_text(0, y as u16, &text[row.clone()], theme.text(), grid.width);
    }
    let mut hint = crate::i18n::text("panel.close").to_string();
    if !note.is_empty() {
        hint = format!("{note} \u{b7} {hint}");
    }
    grid.draw_text(0, grid.height - 1, hint, theme.dim(), grid.width);
    grid.flow = shown.first().zip(shown.last()).map(|(start, end)| Flow {
        text: text[start.start..end.end].to_string(),
        style: theme.text(),
    });
    grid.cursor_visible = false;
}

fn pastes(grid: &mut Grid, area: Rect, state: &AppState) {
    let theme = &state.theme;
    grid.draw_text(
        area.x,
        area.y,
        crate::i18n::text("pastes"),
        theme.accent(),
        area.width,
    );
    for (i, block) in state.chat.editor.paste_blocks.iter().enumerate() {
        let y = area.y + 1 + i as u16;
        if y >= area.bottom() {
            break;
        }
        grid.draw_text(
            area.x,
            y,
            format!(
                "#{} {} ({} chars, {} lines)  d: remove  e: expand",
                block.id,
                block.marker(),
                block.body.chars().count(),
                block.body.split('\n').count()
            ),
            theme.text(),
            area.width,
        );
    }
    if state.chat.editor.paste_blocks.is_empty() {
        grid.draw_text(
            area.x,
            area.y + 1,
            crate::i18n::text("no-paste"),
            theme.dim(),
            area.width,
        );
    }
}

fn recall(grid: &mut Grid, area: Rect, state: &AppState) {
    let theme = &state.theme;
    grid.draw_text(
        area.x,
        area.y,
        crate::i18n::text("last"),
        theme.accent(),
        area.width,
    );
    match &state.chat.last_prompt {
        Some(prompt) => {
            grid.draw_text(
                area.x,
                area.y + 1,
                prompt.lines().next().unwrap_or(prompt),
                theme.text(),
                area.width,
            );
            grid.draw_text(
                area.x,
                area.y + 2,
                crate::i18n::text("insert"),
                theme.dim(),
                area.width,
            );
        }
        None => {
            grid.draw_text(
                area.x,
                area.y + 1,
                crate::i18n::text("no-last"),
                theme.dim(),
                area.width,
            );
        }
    }
}

fn open_link(grid: &mut Grid, area: Rect, state: &AppState, link: &Link, open_focused: bool) {
    let theme = &state.theme;
    grid.draw_text(
        area.x,
        area.y,
        crate::i18n::text("link"),
        theme.accent(),
        area.width,
    );
    let url = link.as_str();
    let columns = usize::from(area.width.max(1));
    let mut y = area.y + 1;
    for start in (0..url.len()).step_by(columns) {
        // Links are ASCII, so every offset is a boundary.
        let part = &url[start..url.len().min(start + columns)];
        grid.draw_text(area.x, y, part, theme.text(), area.width);
        y += 1;
    }
    let mut x = area.x;
    for (label, focused) in [
        (crate::i18n::text("cancel"), !open_focused),
        (crate::i18n::text("open"), open_focused),
    ] {
        let (label, style) = if focused {
            (format!("[{label}]"), theme.selection_text())
        } else {
            (format!(" {label} "), theme.text())
        };
        x = grid.draw_text(x, y + 1, label, style, area.width) + 2;
    }
    let hint = crate::i18n::text("panel.link");
    grid.draw_text(area.x, y + 2, hint, theme.dim(), area.width);
    grid.cursor_visible = false;
}

fn area(grid: &Grid, kind: &PanelKind) -> Rect {
    if matches!(kind, PanelKind::SelectView { .. } | PanelKind::Palette) {
        return Rect::full(grid.width, grid.height);
    }
    // Lists and workspace views use everything below the title.
    if matches!(
        kind,
        PanelKind::Picker(_)
            | PanelKind::Worktrees
            | PanelKind::RemovalDryRun
            | PanelKind::StatusEditor
    ) {
        return Rect::new(0, 1, grid.width, grid.height.saturating_sub(1));
    }
    let rows = grid.height.saturating_sub(2);
    if grid.width < 60 {
        return Rect::new(0, 1, grid.width, rows);
    }
    // A destination is shown whole whenever the screen allows.
    let cap = match kind {
        PanelKind::OpenLink { .. } => grid.width,
        _ => 60,
    };
    Rect::new(2, 1, (grid.width - 4).min(cap), rows.min(18))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::controls::Row;

    #[test]
    fn picker_wraps_long_rows_and_keeps_the_enabled_selection_visible() {
        let theme = crate::ui::theme::greenscreen();
        let mut state = AppState::new(vec![theme.clone()], "test");
        state.chat.picker.refresh(vec![
            Row {
                id: "enabled".into(),
                label: "Connection".into(),
                hint: "ready".into(),
                enabled: true,
            },
            Row {
                id: "information".into(),
                label: "Sign-in instructions".into(),
                hint:
                    "Run llxprt-code-rs --localoauth --oauth-login to continue with this connection"
                        .into(),
                enabled: false,
            },
        ]);
        let mut grid = Grid::new(40, 12, 0);

        picker(&mut grid, Rect::new(0, 1, 40, 10), &state, "Authentication");

        let text = grid.text();
        assert!(text.contains("Connection ready"), "{text}");
        assert!(text.contains("--localoauth --oauth-login"), "{text}");
        assert!(text
            .lines()
            .all(|line| crate::ui::grid::text_width(line) <= 40));
        assert_eq!(
            grid.cells[3 * grid.width as usize].style,
            theme.selection_text()
        );
    }

    #[test]
    fn sessions_picker_wraps_workspace_path_and_keeps_recovery_visible_at_80x24() {
        let theme = crate::ui::theme::greenscreen();
        let mut state = AppState::new(vec![theme], "test");
        state.chat.picker.show_secondary = true;
        state.chat.picker.secondary.insert("foreign-session".into());
        let pinned = format!("/workspace/{}", "nested/".repeat(12));
        state.chat.picker.refresh(vec![Row {
            id: "foreign-session".into(),
            label: "foreign-session".into(),
            hint: format!(
                "Unavailable: Session is pinned to {pinned:?}. Choose New chat or relaunch with --cwd {pinned:?}."
            ),
            enabled: true,
        }]);
        let mut grid = Grid::new(80, 24, 0);
        let area = area(&grid, &PanelKind::Picker("Sessions".into()));
        picker(&mut grid, area, &state, "Sessions");
        let text = grid.text();
        assert!(text.contains("Choose New chat"), "{text}");
        assert!(text.contains("--cwd"), "{text}");
        assert!(text
            .lines()
            .all(|line| crate::ui::grid::text_width(line) <= 80));
    }

    #[test]
    fn sessions_hide_foreign_rows_and_branch_encoding_on_narrow_screen() {
        let mut state = AppState::new(vec![crate::ui::theme::greenscreen()], "demo");
        state.chat.picker.title = "Sessions".into();
        state
            .chat
            .picker
            .secondary
            .extend((0..60).map(|i| i.to_string()));
        let mut rows: Vec<_> = (0..60)
            .map(|i| Row {
                id: i.to_string(),
                label: "Foreign".into(),
                hint: "Unavailable: pinned elsewhere".into(),
                enabled: true,
            })
            .collect();
        rows.push(Row {
            id: "here".into(),
            label: "* now · Mine".into(),
            hint: "b1|Mine".into(),
            enabled: true,
        });
        state.chat.picker.refresh(rows);
        assert_eq!(state.chat.picker.filtered().len(), 1);
        let mut grid = Grid::new(32, 10, 0);
        let rect = area(&grid, &PanelKind::Picker("Sessions".into()));
        picker(&mut grid, rect, &state, "Sessions");
        let text = grid.text();
        assert!(text.contains("Mine") && !text.contains("b1|") && !text.contains("Foreign"));
        state.chat.picker.show_secondary = true;
        assert_eq!(state.chat.picker.filtered().len(), 60);
    }
}
