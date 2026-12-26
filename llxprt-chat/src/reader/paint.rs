//! Paints the visible rows and reports where each target landed.

use super::format::Tone;
use super::view::Target;
use super::Reader;
use crate::ui::grid::{Grid, Rect, Style};
use crate::ui::theme::Theme;

/// A clickable run of cells.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hit {
    pub area: Rect,
    pub target: Target,
}

fn style(theme: &Theme, tone: Tone) -> Style {
    let mut style = theme.text();
    match tone {
        Tone::Text => {}
        Tone::Heading => {
            style = theme.accent();
            style.bold = true;
        }
        Tone::Strong => style.bold = true,
        Tone::Emphasis => style.underline = true,
        Tone::Code => style = theme.accent(),
        Tone::Quote | Tone::Dim | Tone::Gutter => style = theme.dim(),
        Tone::Link => {
            style = theme.accent();
            style.underline = true;
        }
        Tone::Header => style = theme.accent(),
    }
    style
}

pub fn paint(reader: &Reader, area: Rect, theme: &Theme, grid: &mut Grid) -> Vec<Hit> {
    let selected = reader
        .view
        .selected
        .as_ref()
        .filter(|_| reader.view.focused);
    let mut hits = Vec::new();
    for (i, row) in reader.visible().into_iter().enumerate() {
        let y = area.y + i as u16;
        if y >= area.bottom() {
            break;
        }
        let mut x = area.x + row.indent;
        for piece in &row.pieces {
            let target = match (&row.fold, &piece.link) {
                (Some(fold), _) => Some(Target::Fold(fold.clone())),
                (None, Some(link)) => Some(Target::Link {
                    key: row.key.clone(),
                    byte: piece.byte,
                    link: link.clone(),
                }),
                (None, None) => None,
            };
            let mut style = style(theme, piece.tone);
            if let Some(target) = target {
                if selected.is_some_and(|s| same_target(s, &target)) {
                    style = theme.selection_text();
                }
                hits.push(Hit {
                    area: Rect::new(x, y, piece.width, 1),
                    target,
                });
            }
            let start = x;
            x = grid.draw_text(x, y, &piece.text, style, area.right().saturating_sub(x));
            if let Some(link) = &piece.link {
                grid.set_link(Rect::new(start, y, x - start, 1), link);
            }
        }
    }
    hits
}

/// Every cell of a wrapped link belongs to the one selection.
fn same_target(selected: &Target, cell: &Target) -> bool {
    match (selected, cell) {
        (
            Target::Link { key, link, .. },
            Target::Link {
                key: other_key,
                link: other,
                ..
            },
        ) => key == other_key && link == other,
        _ => selected == cell,
    }
}
