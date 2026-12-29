//! Serializes frames. Only rows that changed are rewritten, so a native
//! selection elsewhere on screen survives status updates.

use crate::ui::grid::{Grid, Style};

const LINK_END: &[u8] = b"\x1b]8;;\x1b\\";

#[derive(Debug, Default)]
pub struct Renderer {
    hyperlinks: bool,
    size: (u16, u16),
    rows: Vec<Vec<u8>>,
    cursor: Vec<u8>,
    flow: Option<Vec<u8>>,
}

impl Renderer {
    pub fn new(hyperlinks: bool) -> Self {
        Self {
            hyperlinks,
            ..Self::default()
        }
    }

    /// Forget what is on screen; the next frame is written in full.
    pub fn reset(&mut self) {
        *self = Self::new(self.hyperlinks);
    }

    /// The bytes that turn the previous frame into `grid`, empty when
    /// nothing changed.
    pub fn frame(&mut self, grid: &Grid) -> Vec<u8> {
        if grid.flow.is_some() {
            return self.flow_frame(grid);
        }
        let mut out = Vec::new();
        let size = (grid.width, grid.height);
        if self.size != size || self.flow.is_some() {
            self.reset();
            self.size = size;
            self.rows = vec![Vec::new(); usize::from(grid.height)];
            out.extend_from_slice(b"\x1b[0m\x1b[2J");
        }
        for y in 0..grid.height {
            let row = self.row(grid, y);
            if self.rows[usize::from(y)] != row {
                out.extend_from_slice(format!("\x1b[{};1H", y + 1).as_bytes());
                out.extend_from_slice(&row);
                self.rows[usize::from(y)] = row;
            }
        }
        let cursor = cursor(grid);
        if !out.is_empty() || cursor != self.cursor {
            out.extend_from_slice(&cursor);
            self.cursor = cursor;
        }
        out
    }

    fn row(&self, grid: &Grid, y: u16) -> Vec<u8> {
        let mut out = Vec::new();
        let mut style = None;
        let mut link = None;
        for x in 0..grid.width {
            let idx = usize::from(y) * usize::from(grid.width) + usize::from(x);
            let mut cell = grid.cells[idx];
            // Paint the block in-band. OSC 12 would change the user's terminal
            // preference and OSC 112 cannot restore a custom cursor color.
            if grid.cursor_visible && grid.cursor == (x, y) {
                if let Some(cursor_style) = grid.cursor_style {
                    cell.style = cursor_style;
                }
            }
            let target = grid.link(idx).filter(|_| self.hyperlinks);
            if target != link {
                match target {
                    Some(url) => {
                        out.extend_from_slice(b"\x1b]8;;");
                        out.extend_from_slice(url.as_str().as_bytes());
                        out.extend_from_slice(b"\x1b\\");
                    }
                    None => out.extend_from_slice(LINK_END),
                }
                link = target;
            }
            if style != Some(cell.style) {
                out.extend_from_slice(&sgr(&cell.style));
                style = Some(cell.style);
            }
            let mut shown = String::new();
            grid.push_cell(idx, &mut shown);
            out.extend_from_slice(shown.as_bytes());
        }
        if link.is_some() {
            out.extend_from_slice(LINK_END);
        }
        out.extend_from_slice(b"\x1b[0m");
        out
    }

    /// Source text written unbroken, so the terminal wraps it and a
    /// native copy has only the source's line breaks.
    fn flow_frame(&mut self, grid: &Grid) -> Vec<u8> {
        let Some(flow) = &grid.flow else {
            return Vec::new();
        };
        // Apply the theme before clearing so the background and soft-wrapped
        // text agree with the grid without inserting hard line breaks.
        let mut out = sgr(&flow.style);
        out.extend_from_slice(b"\x1b[2J\x1b[H\x1b[?25l");
        out.extend_from_slice(flow.text.replace('\n', "\r\n").as_bytes());
        out.extend_from_slice(format!("\x1b[{};1H", grid.height).as_bytes());
        out.extend_from_slice(&self.row(grid, grid.height.saturating_sub(1)));
        if self.flow.as_ref() == Some(&out) {
            return Vec::new();
        }
        self.flow = Some(out.clone());
        self.rows.clear();
        out
    }
}

fn cursor(grid: &Grid) -> Vec<u8> {
    if !grid.cursor_visible || grid.cursor_style.is_some() {
        return b"\x1b[?25l".to_vec();
    }
    format!("\x1b[{};{}H\x1b[?25h", grid.cursor.1 + 1, grid.cursor.0 + 1).into_bytes()
}

fn sgr(style: &Style) -> Vec<u8> {
    let mut parts = vec!["0"];
    for (on, code) in [
        (style.bold, "1"),
        (style.dim, "2"),
        (style.underline, "4"),
        (style.inverse, "7"),
    ] {
        if on {
            parts.push(code);
        }
    }
    parts.push(style.fg.fg_ansi());
    parts.push(style.bg.bg_ansi());
    format!("\x1b[{}m", parts.join(";")).into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::chat_registry;
    use crate::driver::Driver;
    use crate::ui::keys::{Key, KeyKind};

    #[test]
    fn shortcut_help_applies_the_active_theme_in_the_terminal() {
        for theme in [
            crate::ui::theme::greenscreen(),
            crate::ui::theme::monochrome(),
        ] {
            let mut driver = Driver::new(chat_registry().unwrap(), 40, 12);
            driver.state.theme = theme.clone();
            driver.key(Key::ctrl('k'));
            for c in "shortcuts".chars() {
                driver.key(Key::char(c));
            }
            driver.key(Key::plain(KeyKind::Enter));
            let bytes = Renderer::new(false).frame(&driver.last_frame);
            assert!(bytes.starts_with(&sgr(&theme.text())));
            assert!(String::from_utf8_lossy(&bytes).contains("Keyboard shortcuts"));
        }
    }
}
