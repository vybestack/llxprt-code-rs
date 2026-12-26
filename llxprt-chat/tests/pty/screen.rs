//! Decodes the byte stream a terminal would receive into rows of text,
//! keeping the soft-wrap flag a terminal uses when copying.

use unicode_width::UnicodeWidthChar;

#[derive(Debug, Default)]
pub struct Screen {
    width: usize,
    cells: Vec<Vec<String>>,
    wrapped: Vec<bool>,
    x: usize,
    y: usize,
    pending_wrap: bool,
}

impl Screen {
    pub fn decode(bytes: &[u8], width: u16, height: u16) -> Self {
        let mut screen = Screen {
            width: usize::from(width),
            ..Screen::default()
        };
        screen.cells = vec![vec![" ".to_string(); screen.width]; usize::from(height)];
        screen.wrapped = vec![false; usize::from(height)];
        let text = String::from_utf8_lossy(bytes);
        let mut chars = text.chars();
        while let Some(ch) = chars.next() {
            match ch {
                '\u{1b}' => screen.escape(&mut chars),
                '\r' => (screen.x, screen.pending_wrap) = (0, false),
                '\n' => screen.line_feed(false),
                '\t' => screen.x = ((screen.x / 8 + 1) * 8).min(screen.width.saturating_sub(1)),
                c => screen.put(c),
            }
        }
        screen
    }

    fn line_feed(&mut self, wrapped: bool) {
        if self.y < self.cells.len() {
            self.wrapped[self.y] = wrapped;
        }
        if self.y + 1 < self.cells.len() {
            self.y += 1;
        } else if !self.cells.is_empty() {
            // The last line feed scrolls, as a terminal does.
            self.cells.remove(0);
            self.cells.push(vec![" ".to_string(); self.width]);
            self.wrapped.remove(0);
            self.wrapped.push(false);
        }
        self.pending_wrap = false;
    }

    fn put(&mut self, c: char) {
        let width = c.width().unwrap_or(0);
        if width == 0 {
            if let Some(cell) = self.cells[self.y][..self.x.min(self.width)]
                .iter_mut()
                .rev()
                .find(|cell| !cell.is_empty())
            {
                cell.push(c);
            }
            return;
        }
        if self.pending_wrap || self.x + width > self.width {
            self.line_feed(true);
            self.x = 0;
        }
        self.cells[self.y][self.x] = c.to_string();
        if width == 2 {
            self.cells[self.y][self.x + 1] = String::new();
        }
        self.x += width;
        self.pending_wrap = self.x >= self.width;
    }

    fn escape(&mut self, chars: &mut std::str::Chars<'_>) {
        match chars.next() {
            Some('[') => {
                let mut params = String::new();
                for c in chars.by_ref() {
                    if ('@'..='~').contains(&c) {
                        self.control(&params, c);
                        return;
                    }
                    params.push(c);
                }
            }
            // OSC ends with BEL or ESC backslash.
            Some(']') => {
                while let Some(c) = chars.next() {
                    if c == '\u{7}' {
                        return;
                    }
                    if c == '\u{1b}' {
                        chars.next();
                        return;
                    }
                }
            }
            _ => {}
        }
    }

    fn control(&mut self, params: &str, last: char) {
        let mut numbers = params.split(';').map(|n| n.parse::<usize>().unwrap_or(1));
        match last {
            'H' => {
                let row = numbers.next().unwrap_or(1);
                let column = numbers.next().unwrap_or(1);
                self.y = (row - 1).min(self.cells.len().saturating_sub(1));
                self.x = column - 1;
                self.pending_wrap = false;
            }
            'J' => self.clear(),
            'h' if params == "?1049" => self.clear(),
            _ => {}
        }
    }

    fn clear(&mut self) {
        for row in &mut self.cells {
            row.fill(" ".to_string());
        }
        self.wrapped.fill(false);
    }

    pub fn row(&self, y: usize) -> String {
        self.cells[y].concat().trim_end().to_string()
    }

    /// Rows as displayed.
    pub fn text(&self) -> String {
        (0..self.cells.len())
            .map(|y| self.row(y))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Lines as a terminal would copy them: soft wraps are joined.
    pub fn logical_text(&self) -> String {
        let mut text = String::new();
        for (y, row) in self.cells.iter().enumerate() {
            let row = row.concat();
            if self.wrapped[y] {
                text.push_str(&row);
            } else {
                text.push_str(row.trim_end());
                text.push('\n');
            }
        }
        text
    }
}
