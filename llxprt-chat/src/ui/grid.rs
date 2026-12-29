use crate::reader::links::Link;
use crate::ui::text::glyphs;
pub use crate::ui::text::text_width;
use std::collections::BTreeMap;
use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
}

impl Rect {
    pub fn new(x: u16, y: u16, width: u16, height: u16) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }
    pub fn full(width: u16, height: u16) -> Self {
        Self::new(0, 0, width, height)
    }
    pub fn is_empty(&self) -> bool {
        self.width == 0 || self.height == 0
    }
    pub fn right(&self) -> u16 {
        self.x.saturating_add(self.width)
    }
    pub fn contains(&self, x: u16, y: u16) -> bool {
        x >= self.x && x < self.right() && y >= self.y && y < self.bottom()
    }
    pub fn bottom(&self) -> u16 {
        self.y.saturating_add(self.height)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Color {
    Black,
    MutedGreen,
    BrightGreen,
    White,
    Amber,
    BrightAmber,
    Gray,
}

impl Color {
    pub fn fg_ansi(self) -> &'static str {
        match self {
            Color::Black => "30",
            Color::MutedGreen => "32",
            Color::BrightGreen => "92",
            Color::White => "97",
            Color::Amber => "33",
            Color::BrightAmber => "93",
            Color::Gray => "90",
        }
    }
    pub fn bg_ansi(self) -> &'static str {
        match self {
            Color::Black => "40",
            Color::MutedGreen => "42",
            Color::BrightGreen => "102",
            Color::White => "107",
            Color::Amber => "43",
            Color::BrightAmber => "103",
            Color::Gray => "100",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Style {
    pub fg: Color,
    pub bg: Color,
    pub bold: bool,
    pub dim: bool,
    pub inverse: bool,
    pub underline: bool,
}

impl Style {
    pub fn new(fg: Color, bg: Color) -> Self {
        Self {
            fg,
            bg,
            bold: false,
            dim: false,
            inverse: false,
            underline: false,
        }
    }
    pub fn plain() -> Self {
        Self::new(Color::MutedGreen, Color::Black)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cell {
    pub ch: char,
    pub style: Style,
}

impl Cell {
    pub fn blank(style: Style) -> Self {
        Self { ch: ' ', style }
    }
}

/// Marks the second column of a wide glyph; never written out.
pub const CONTINUATION: char = '\0';

#[derive(Debug, Clone)]
pub struct Grid {
    pub width: u16,
    pub height: u16,
    pub cells: Vec<Cell>,
    pub cursor: (u16, u16),
    pub cursor_visible: bool,
    pub cursor_style: Option<Style>,
    pub frame_no: u64,
    /// Full grapheme cluster for cells holding more than one scalar.
    clusters: BTreeMap<usize, String>,
    links: BTreeMap<usize, Link>,
    /// Text to hand to the terminal unwrapped instead of the cells
    /// above the last row.
    pub flow: Option<Flow>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Flow {
    pub text: String,
    pub style: Style,
}

impl Grid {
    pub fn new(width: u16, height: u16, frame_no: u64) -> Self {
        let style = Style::plain();
        Self {
            width,
            height,
            cells: vec![Cell::blank(style); width as usize * height as usize],
            cursor: (0, 0),
            cursor_visible: false,
            cursor_style: None,
            frame_no,
            clusters: BTreeMap::new(),
            links: BTreeMap::new(),
            flow: None,
        }
    }

    fn index(&self, x: u16, y: u16) -> Option<usize> {
        if x < self.width && y < self.height {
            Some(y as usize * self.width as usize + x as usize)
        } else {
            None
        }
    }

    pub fn set(&mut self, x: u16, y: u16, ch: char, style: Style) {
        if let Some(i) = self.index(x, y) {
            self.cells[i] = Cell { ch, style };
            self.clusters.remove(&i);
            self.links.remove(&i);
        }
    }

    /// Mark drawn cells as pointing at a validated destination.
    pub fn set_link(&mut self, area: Rect, link: &Link) {
        for y in area.y..area.bottom() {
            for x in area.x..area.right() {
                if let Some(i) = self.index(x, y) {
                    self.links.insert(i, link.clone());
                }
            }
        }
    }

    pub fn link(&self, index: usize) -> Option<&Link> {
        self.links.get(&index)
    }

    pub fn fill(&mut self, area: Rect, style: Style) {
        for y in area.y..area.bottom() {
            for x in area.x..area.right() {
                self.set(x, y, ' ', style);
            }
        }
    }

    /// Draw text starting at (x, y), clipping to the grid and to `max_width`
    /// cells. Every string reaches cells through here, so controls are
    /// neutralized once. Returns the x just past the last drawn cell.
    pub fn draw_text(
        &mut self,
        mut x: u16,
        y: u16,
        text: impl AsRef<str>,
        style: Style,
        max_width: u16,
    ) -> u16 {
        let mut remaining = max_width.min(self.width.saturating_sub(x));
        for glyph in glyphs(text.as_ref()) {
            if glyph.width == 0 {
                continue;
            }
            if glyph.width > remaining || y >= self.height {
                break;
            }
            let mut chars = glyph.shown.chars();
            let first = chars.next().unwrap_or(' ');
            self.set(x, y, first, style);
            if chars.next().is_some() {
                if let Some(i) = self.index(x, y) {
                    self.clusters.insert(i, glyph.shown.to_string());
                }
            }
            if glyph.width == 2 {
                self.set(x.saturating_add(1), y, CONTINUATION, style);
            }
            x = x.saturating_add(glyph.width);
            remaining -= glyph.width;
        }
        x
    }

    /// Append the text shown by cell `index`; continuation cells add nothing.
    pub fn push_cell(&self, index: usize, out: &mut String) {
        match self.clusters.get(&index) {
            Some(cluster) => out.push_str(cluster),
            None if self.cells[index].ch == CONTINUATION => {}
            None => out.push(self.cells[index].ch),
        }
    }

    pub fn line(&mut self, y: u16, text: &str, style: Style) {
        let _ = self.draw_text(0, y, text, style, self.width);
    }

    pub fn text(&self) -> String {
        (0..self.height)
            .map(|y| self.row_text(y))
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub fn row_text(&self, y: u16) -> String {
        let mut row = String::new();
        for x in 0..self.width {
            if let Some(i) = self.index(x, y) {
                self.push_cell(i, &mut row);
            }
        }
        row.trim_end().to_string()
    }
}

impl fmt::Display for Grid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.text())
    }
}

impl Grid {
    /// Tiles already clip glyphs to their own width. Move metadata with cells.
    pub(crate) fn place(&mut self, area: Rect, tile: Grid, focused: bool) {
        if area.is_empty() {
            return;
        }
        assert_eq!((area.width, area.height), (tile.width, tile.height));
        let width = usize::from(area.width);
        let target = |i: usize| {
            (i / width + area.y as usize) * self.width as usize + area.x as usize + i % width
        };
        for (y, row) in tile.cells.chunks(width).enumerate() {
            let start = target(y * width);
            self.cells[start..start + width].copy_from_slice(row);
        }
        self.clusters
            .extend(tile.clusters.into_iter().map(|(i, v)| (target(i), v)));
        self.links
            .extend(tile.links.into_iter().map(|(i, v)| (target(i), v)));
        if focused
            && tile.cursor_visible
            && tile.cursor.0 < area.width
            && tile.cursor.1 < area.height
        {
            self.cursor_visible = true;
            self.cursor = (area.x + tile.cursor.0, area.y + tile.cursor.1);
            self.cursor_style = tile.cursor_style;
        }
    }
}
