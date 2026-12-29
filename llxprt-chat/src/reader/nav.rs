//! Row positions within the item list. Every movement lays out only
//! the items it crosses.

use super::flow::{Body, Item};
use super::format::RegisteredFormat;
use super::layout::{layout, Row};
use super::view::Anchor;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Pos {
    pub item: usize,
    pub row: usize,
}

pub struct Rows<'f, 'a> {
    pub items: &'f [Item<'a>],
    pub hide_emoji: bool,
    pub width: u16,
    pub format: Option<&'f RegisteredFormat>,
}

impl Rows<'_, '_> {
    fn of(&self, item: usize) -> Vec<Row> {
        layout(&self.items[item], self.width, self.format, self.hide_emoji)
    }

    pub fn end(&self) -> Pos {
        Pos {
            item: self.items.len(),
            row: 0,
        }
    }

    pub fn back(&self, mut pos: Pos, mut n: usize) -> Pos {
        while n > 0 {
            if pos.item == self.items.len() {
                if pos.item == 0 {
                    return Pos { item: 0, row: 0 };
                }
                pos.item -= 1;
                pos.row = self.of(pos.item).len().saturating_sub(1);
            } else if pos.row > 0 {
                pos.row -= 1;
            } else if pos.item > 0 {
                pos.item -= 1;
                pos.row = self.of(pos.item).len().saturating_sub(1);
            } else {
                return Pos { item: 0, row: 0 };
            }
            n -= 1;
        }
        pos
    }

    pub fn forward(&self, mut pos: Pos, mut n: usize) -> Pos {
        while pos.item < self.items.len() {
            let len = self.of(pos.item).len();
            if pos.row + n < len {
                pos.row += n;
                return pos;
            }
            n -= len - pos.row;
            pos = Pos {
                item: pos.item + 1,
                row: 0,
            };
        }
        pos
    }

    pub fn take(&self, pos: Pos, n: usize) -> Vec<Row> {
        let mut out = Vec::new();
        let mut skip = pos.row;
        for item in pos.item..self.items.len() {
            if out.len() >= n {
                break;
            }
            out.extend(self.of(item).into_iter().skip(skip).take(n - out.len()));
            skip = 0;
        }
        out
    }

    /// The first visible row for a remembered position. A position
    /// hidden by folding resolves to the nearest earlier row of its
    /// turn; `None` follows the tail.
    pub fn locate(&self, anchor: Option<&Anchor>, height: usize) -> Pos {
        let Some(anchor) = anchor else {
            return self.back(self.end(), height);
        };
        let Some(item) = self.item_for(anchor) else {
            return Pos { item: 0, row: 0 };
        };
        let rows = self.of(item);
        let row = if self.items[item].key == anchor.key {
            rows.iter()
                .rposition(|r| r.byte <= anchor.byte)
                .unwrap_or(0)
        } else {
            0
        };
        Pos { item, row }
    }

    fn item_for(&self, anchor: &Anchor) -> Option<usize> {
        let exact = self
            .items
            .iter()
            .enumerate()
            .filter(|(_, i)| {
                i.key == anchor.key && matches!(i.body, Body::Header { .. }) == anchor.header
            })
            .take_while(|(_, i)| i.byte <= anchor.byte)
            .last()
            .map(|(at, _)| at);
        exact.or_else(|| {
            let earlier =
                |i: &Item<'_>| i.key.branch == anchor.key.branch && i.key.round <= anchor.key.round;
            self.items
                .iter()
                .rposition(|i| earlier(i) && matches!(i.body, Body::Header { .. }))
        })
    }
}
