//! Wraps one item into screen rows by grapheme width, keeping the
//! source offset of every row.

use super::doc::BlockKey;
use super::flow::{Body, Item};
use super::format::{Checkpoint, RegisteredFormat, Span, Tone};
use super::links::Link;
use super::view::{Anchor, Fold};
use crate::ui::text::{glyphs, TAB_STOP};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Piece {
    pub text: String,
    pub width: u16,
    pub tone: Tone,
    pub link: Option<Link>,
    /// Absolute source offset.
    pub byte: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub key: BlockKey,
    pub byte: u64,
    pub header: bool,
    pub indent: u16,
    pub pieces: Vec<Piece>,
    pub fold: Option<Fold>,
    /// The row continues the previous source line after a wrap.
    pub continues: bool,
}

impl Row {
    pub fn anchor(&self) -> Anchor {
        Anchor {
            key: self.key.clone(),
            byte: self.byte,
            header: self.header,
            cursor: None,
        }
    }
}

struct Wrap {
    rows: Vec<Row>,
    row: Row,
    width: u16,
    used: u16,
}

impl Wrap {
    fn new(item: &Item<'_>, header: bool, width: u16) -> Self {
        let indent = item.indent.min(width / 2);
        Self {
            rows: Vec::new(),
            row: Row {
                key: item.key.clone(),
                byte: item.byte,
                header,
                indent,
                pieces: Vec::new(),
                fold: None,
                continues: false,
            },
            width: width.saturating_sub(indent).max(2),
            used: 0,
        }
    }

    /// Finish the row and start one at `byte`, carrying `carry` over.
    fn break_row(&mut self, byte: u64, carry: Vec<Piece>, continues: bool) {
        let mut next = self.row.clone();
        next.continues = continues;
        next.byte = carry.first().map_or(byte, |p| p.byte);
        self.used = carry.iter().map(|p| p.width).sum();
        next.pieces = carry;
        self.rows.push(std::mem::replace(&mut self.row, next));
    }

    /// Break at the last space when the row has one, else mid-word.
    fn overflow(&mut self, byte: u64) {
        let space = self
            .row
            .pieces
            .iter()
            .rposition(|p| p.text == " ")
            .filter(|at| *at > 0);
        let carry = match space {
            Some(at) => self.row.pieces.split_off(at + 1),
            None => Vec::new(),
        };
        self.break_row(byte, carry, true);
    }

    fn push(&mut self, span: &Span, base: u64) {
        for glyph in glyphs(&span.text) {
            let byte = base + (span.offset + glyph.offset) as u64;
            let (text, width) = if glyph.source == "\t" {
                let width = TAB_STOP - self.used % TAB_STOP;
                (" ".repeat(usize::from(width)), width)
            } else {
                (glyph.shown.to_string(), glyph.width)
            };
            if self.used + width > self.width && self.used > 0 {
                self.overflow(byte);
            }
            if self.row.pieces.is_empty() && self.rows.is_empty() {
                self.row.byte = byte.min(self.row.byte);
            }
            self.used += width;
            self.row.pieces.push(Piece {
                text,
                width,
                tone: span.tone,
                link: span.link.clone(),
                byte,
            });
        }
    }

    /// End a source line; the next row starts at `byte`.
    fn end_line(&mut self, byte: u64) {
        self.break_row(byte, Vec::new(), false);
    }
}

pub fn layout(item: &Item<'_>, width: u16, format: Option<&RegisteredFormat>) -> Vec<Row> {
    match &item.body {
        Body::Header { label, fold } => {
            let mut wrap = Wrap::new(item, true, width);
            wrap.row.fold = fold.clone();
            wrap.push(&Span::new(0, label.as_str(), item.tone), item.byte);
            wrap.rows.push(wrap.row);
            wrap.rows
        }
        Body::Chunk {
            text,
            checkpoint,
            formatted,
            continues,
        } => layout_chunk(
            item,
            text,
            (*checkpoint, *continues),
            format.filter(|_| *formatted),
            width,
        ),
    }
}

fn layout_chunk(
    item: &Item<'_>,
    text: &str,
    (mut checkpoint, continues): (Checkpoint, bool),
    format: Option<&RegisteredFormat>,
    width: u16,
) -> Vec<Row> {
    let mut wrap = Wrap::new(item, false, width);
    wrap.row.continues = continues;
    let mut offset = 0u64;
    for raw in text.split_inclusive('\n') {
        let line = raw.strip_suffix('\n').unwrap_or(raw);
        let spans = match format {
            Some(format) => format.line(line, &mut checkpoint),
            None => vec![Span::new(0, line, item.tone)],
        };
        wrap.row.byte = item.byte + offset;
        for mut span in spans {
            if span.tone == Tone::Text {
                span.tone = item.tone;
            }
            wrap.push(&span, item.byte + offset);
        }
        offset += raw.len() as u64;
        wrap.end_line(item.byte + offset);
    }
    wrap.rows
}
