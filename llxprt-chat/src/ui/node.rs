use crate::ui::grid::{Rect, Style};
use crate::ui::theme::Theme;

/// A render tree node. Views produce nodes; the host paints them. Nodes
/// carry no I/O and no state beyond the frame.
#[derive(Debug, Clone)]
pub enum Node {
    Text {
        x: u16,
        y: u16,
        text: String,
        style: Style,
        max_width: u16,
    },
    Box {
        area: Rect,
        style: Style,
    },
    Children(Vec<Node>),
}

impl Node {
    pub fn paint(&self, grid: &mut crate::ui::grid::Grid, theme: &Theme) {
        match self {
            Node::Text {
                x,
                y,
                text,
                style,
                max_width,
            } => {
                grid.draw_text(*x, *y, text, *style, *max_width);
            }
            Node::Box { area, style } => grid.fill(*area, *style),
            Node::Children(nodes) => {
                for n in nodes {
                    n.paint(grid, theme);
                }
            }
        }
        let _ = theme;
    }

    pub fn text(x: u16, y: u16, text: impl Into<String>, style: Style, max_width: u16) -> Self {
        Node::Text {
            x,
            y,
            text: text.into(),
            style,
            max_width,
        }
    }
    pub fn children(nodes: Vec<Node>) -> Self {
        Node::Children(nodes)
    }
}
