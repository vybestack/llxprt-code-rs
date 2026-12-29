//! The worktree list and the removal dry run.

use crate::chat::controls::LoadState;
use crate::chat::reduce_worktrees::{highlighted, Preview};
use crate::chat::state::AppState;
use crate::ui::grid::{Grid, Rect};
use crate::ui::text::wrap;
use crate::worktrees::Outcome;

pub(super) fn list(grid: &mut Grid, area: Rect, state: &AppState) {
    let theme = &state.theme;
    let picker = &state.chat.picker;
    let shown = picker.filtered();
    let title = crate::i18n::render(
        "trees.count",
        &[&shown.len().to_string(), &picker.rows.len().to_string()],
    );
    grid.draw_text(area.x, area.y, title, theme.accent(), area.width);
    let query = format!("> {}", picker.query);
    let caret = grid.draw_text(area.x, area.y + 1, query, theme.text(), area.width);
    let body = area.y + 2;
    let page = usize::from(area.height.saturating_sub(3).max(1));
    let selected = highlighted(picker).map(|row| row.id.as_str());
    let at = shown.iter().position(|r| Some(r.id.as_str()) == selected);
    let first = at.unwrap_or(0).saturating_sub(page - 1);
    for (offset, row) in shown.iter().skip(first).take(page).enumerate() {
        let chosen = Some(row.id.as_str()) == selected;
        let (mark, style) = if chosen {
            (">", theme.selection_text())
        } else {
            (" ", theme.text())
        };
        let text = format!("{mark} {}", row.label);
        grid.draw_text(area.x, body + offset as u16, text, style, area.width);
    }
    if let Some(error) = &picker.error {
        for (i, line) in wrap(&crate::i18n::render("notice.error", &[error]), area.width)
            .iter()
            .take(page)
            .enumerate()
        {
            grid.draw_text(area.x, body + i as u16, line, theme.error(), area.width);
        }
    }
    let footer = if picker.load == LoadState::Loading {
        crate::i18n::text("trees.busy")
    } else {
        crate::i18n::text("trees.help")
    };
    grid.draw_text(area.x, area.bottom() - 1, footer, theme.dim(), area.width);
    grid.cursor = (caret, area.y + 1);
    grid.cursor_visible = true;
}

fn verdict(preview: &Preview) -> Vec<String> {
    if preview.checking {
        return vec![crate::i18n::text("trees.recheck").into()];
    }
    match &preview.outcome {
        Some(Outcome::Passed) => vec![
            crate::i18n::text("trees.ok").into(),
            crate::i18n::text("trees.safe").into(),
            crate::i18n::text("trees.explain").into(),
        ],
        Some(Outcome::Refused(reasons)) => [crate::i18n::text("trees.refused").to_string()]
            .into_iter()
            .chain(reasons.iter().map(|r| format!("· {r}")))
            .collect(),
        None => {
            let blockers = preview.facts.blockers();
            if blockers.is_empty() {
                vec![crate::i18n::text("trees.clear").into()]
            } else {
                blockers
                    .into_iter()
                    .map(|r| crate::i18n::render("trees.block", &[&r.to_string()]))
                    .collect()
            }
        }
    }
}

pub(super) fn dry_run(grid: &mut Grid, area: Rect, state: &AppState) {
    let Some(preview) = &state.trees.preview else {
        return;
    };
    let theme = &state.theme;
    let branch = preview
        .facts
        .branch
        .as_deref()
        .unwrap_or(crate::i18n::text("trees.detached"));
    let title = crate::i18n::render("trees.dry", &[branch]);
    grid.draw_text(area.x, area.y, title, theme.accent(), area.width);
    let repository = state.trees.inventory.as_ref().map(|i| &i.repository);
    let lines: Vec<String> = verdict(preview)
        .into_iter()
        .chain(repository.map(|path| format!("repository: {}", path.display())))
        .chain(preview.facts.details())
        .flat_map(|line| wrap(&line, area.width))
        .collect();
    let page = usize::from(area.height.saturating_sub(3));
    let first = preview.scroll.min(lines.len().saturating_sub(page));
    for (i, line) in lines.iter().skip(first).take(page).enumerate() {
        grid.draw_text(
            area.x,
            area.y + 1 + i as u16,
            line,
            theme.text(),
            area.width,
        );
    }
    let buttons = area.bottom().saturating_sub(2);
    let mut x = area.x;
    for (label, focused) in [
        (crate::i18n::text("trees.cancel"), !preview.check_focused),
        (crate::i18n::text("trees.check"), preview.check_focused),
    ] {
        let (label, style) = if focused {
            (format!("[{label}]"), theme.selection_text())
        } else {
            (format!(" {label} "), theme.text())
        };
        x = grid.draw_text(x, buttons, label, style, area.width) + 2;
    }
    let hint = if lines.len() > page {
        crate::i18n::text("trees.long")
    } else {
        crate::i18n::text("trees.keys")
    };
    grid.draw_text(area.x, area.bottom() - 1, hint, theme.dim(), area.width);
    grid.cursor_visible = false;
}
