//! The bounded document behind the reader: a window of turn pages plus
//! the turn in flight. Only this window holds transcript text.

use super::pager::BranchRef;
use std::collections::VecDeque;

/// Text retained in the window; the far edge is evicted beyond it.
pub const TEXT_BUDGET: usize = 1024 * 1024;
/// Text retained for the turn in flight.
pub const LIVE_BUDGET: usize = 384 * 1024;
/// Branch name of the turn that has no saved identity yet.
pub const LIVE_BRANCH: &str = "live";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Field {
    Prompt,
    Thinking,
    Assistant,
    Args,
    Result,
}

/// Stable logical identity of one stored field.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct BlockKey {
    pub branch: String,
    pub round: usize,
    pub field: Field,
    pub call: Option<String>,
}

/// A field's retained bytes; `base` counts bytes evicted before them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Text {
    pub base: u64,
    pub text: String,
    /// Full byte length when the worker supplied a stored field range.
    pub total: Option<u64>,
    /// More bytes exist that are not held here.
    pub cut: bool,
}

impl Text {
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            ..Self::default()
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallStatus {
    Pending,
    Ok,
    Failed,
    Refused,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Call {
    pub id: String,
    pub name: Option<String>,
    pub status: CallStatus,
    pub args: Text,
    pub result: Text,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Round {
    pub ordinal: usize,
    pub thinking: Text,
    pub assistant: Text,
    pub calls: Vec<Call>,
}

impl Round {
    pub fn call_mut(&mut self, id: &str) -> &mut Call {
        let calls = &mut self.calls;
        let at = match calls.iter().position(|c| c.id == id) {
            Some(at) => at,
            None => {
                calls.push(Call {
                    id: id.to_owned(),
                    name: None,
                    status: CallStatus::Pending,
                    args: Text::default(),
                    result: Text::default(),
                });
                calls.len() - 1
            }
        };
        &mut calls[at]
    }

    fn bytes(&self) -> usize {
        let calls: usize = self
            .calls
            .iter()
            .map(|c| c.args.text.len() + c.result.text.len())
            .sum();
        self.thinking.text.len() + self.assistant.text.len() + calls
    }
}

/// One history page of one turn, or a whole live turn.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TurnDoc {
    pub branch: String,
    pub turn: Option<u32>,
    pub attempt: Option<u32>,
    /// Opaque edge cursors, absent at a known boundary.
    pub before: Option<String>,
    pub after: Option<String>,

    pub replayed: bool,
    pub prompt: Text,
    pub rounds: Vec<Round>,
}

impl TurnDoc {
    pub fn bytes(&self) -> usize {
        self.prompt.text.len() + self.rounds.iter().map(Round::bytes).sum::<usize>()
    }

    pub fn incomplete(&self) -> bool {
        let missing = |t: &Text| t.cut || t.base > 0;
        missing(&self.prompt)
            || self.rounds.iter().any(|r| {
                missing(&r.assistant)
                    || missing(&r.thinking)
                    || r.calls
                        .iter()
                        .any(|c| missing(&c.args) || missing(&c.result))
            })
    }

    pub fn round_mut(&mut self, ordinal: usize) -> &mut Round {
        let at = match self.rounds.binary_search_by_key(&ordinal, |r| r.ordinal) {
            Ok(at) => at,
            Err(at) => {
                self.rounds.insert(
                    at,
                    Round {
                        ordinal,
                        ..Round::default()
                    },
                );
                at
            }
        };
        &mut self.rounds[at]
    }
}

/// Which edge of the window a loaded page joins.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Replace,
    Before,
    After,
}

#[derive(Debug, Clone, Default)]
pub struct Document {
    /// Metadata only: the branches of the selected lineage, oldest first.
    pub index: Vec<BranchRef>,
    pub window: VecDeque<TurnDoc>,
    pub live: Option<TurnDoc>,
}

impl Document {
    pub fn bytes(&self) -> usize {
        self.window.iter().map(TurnDoc::bytes).sum::<usize>()
            + self.live.as_ref().map_or(0, TurnDoc::bytes)
    }

    /// Keep the original edges independently evictable, even if both lie
    /// inside one field. Tiny pages must not grow metadata indefinitely.
    pub fn insert(&mut self, page: TurnDoc, side: Side) {
        if side == Side::Replace {
            self.window.clear();
        }
        if side == Side::Before {
            self.window.push_front(page);
        } else {
            self.window.push_back(page);
        }
        self.trim(side);
    }

    pub fn trim(&mut self, side: Side) {
        // Split turns borrow a second text allocation during projection.
        const MAX_PAGES: usize = 8;
        while self.window.len() > 1 && (self.window.len() > MAX_PAGES || self.bytes() > TEXT_BUDGET)
        {
            if side == Side::Before {
                self.window.pop_back();
            } else {
                self.window.pop_front();
            }
        }
    }

    /// Only split turns need a contiguous scratch buffer. Drop it after
    /// measurement; no copy survives a page eviction.
    pub fn turns(&self) -> Vec<std::borrow::Cow<'_, TurnDoc>> {
        use std::borrow::Cow;
        let mut turns: Vec<Cow<'_, TurnDoc>> = Vec::new();
        for page in &self.window {
            match turns.last_mut() {
                Some(turn) if turn.branch == page.branch => turn.to_mut().extend(page),
                _ => turns.push(Cow::Borrowed(page)),
            }
        }
        if let Some(live) = self
            .live
            .as_ref()
            .filter(|_| self.window.is_empty() || self.has_tail())
        {
            turns.push(Cow::Borrowed(live));
        }
        turns
    }
}

impl Text {
    /// Adjacent pages overlap at repeated prompt heads. Append only bytes
    /// not already present, never allocate up to a wire offset.
    pub fn extend(&mut self, next: &Self) {
        if next.text.is_empty() {
            self.total = self.total.max(next.total);
            return;
        }
        if self.text.is_empty() {
            self.clone_from(next);
            return;
        }

        let self_end = self.base + self.text.len() as u64;
        let next_end = next.base + next.text.len() as u64;
        let start = self.base.min(next.base);
        let end = self_end.max(next_end);
        let gap = self_end < next.base || next_end < self.base;
        let mut joined = String::with_capacity(self.text.len() + next.text.len());
        if next.base < self.base {
            let prefix = (self.base - next.base).min(next.text.len() as u64) as usize;
            joined.push_str(&next.text[..prefix]);
            joined.push_str(&self.text);
            if next_end > self_end {
                let suffix = (self_end - next.base) as usize;
                joined.push_str(&next.text[suffix..]);
            }
        } else {
            joined.push_str(&self.text);
            if next_end > self_end {
                let suffix = self_end.saturating_sub(next.base) as usize;
                joined.push_str(&next.text[suffix..]);
            }
        }
        self.base = start;
        self.text = joined;
        self.total = self.total.max(next.total);
        self.cut = gap
            || self.base > 0
            || self.total.is_some_and(|total| end < total)
            || (self.total.is_none() && (self.cut || next.cut));
    }
}

impl TurnDoc {
    fn extend(&mut self, next: &Self) {
        self.prompt.extend(&next.prompt);
        for part in &next.rounds {
            let round = self.round_mut(part.ordinal);
            round.thinking.extend(&part.thinking);
            round.assistant.extend(&part.assistant);
            for call in &part.calls {
                if let Some(old) = round.calls.iter_mut().find(|c| c.id == call.id) {
                    old.args.extend(&call.args);
                    old.result.extend(&call.result);
                } else {
                    round.calls.push(call.clone());
                }
            }
        }
        self.after.clone_from(&next.after);
    }

    pub fn field(&self, key: &BlockKey) -> Option<&Text> {
        if self.branch != key.branch {
            return None;
        }
        if key.field == Field::Prompt {
            return Some(&self.prompt);
        }
        let round = self.rounds.iter().find(|r| r.ordinal == key.round)?;
        match key.field {
            Field::Thinking => Some(&round.thinking),
            Field::Assistant => Some(&round.assistant),
            Field::Args | Field::Result => {
                let id = key.call.as_ref()?;
                let call = round.calls.iter().find(|c| c.id == *id)?;
                Some(if key.field == Field::Args {
                    &call.args
                } else {
                    &call.result
                })
            }
            Field::Prompt => unreachable!(),
        }
    }
}

#[cfg(test)]
mod text_tests {
    use super::Text;

    #[test]
    fn extends_overlapping_ranges_in_either_order_without_dropping_suffixes() {
        let mut later = Text {
            base: 5,
            text: "567".into(),
            total: Some(10),
            cut: true,
        };
        later.extend(&Text {
            base: 0,
            text: "0123456789".into(),
            total: Some(10),
            cut: false,
        });
        assert_eq!(later.text, "0123456789");
        assert_eq!(later.base, 0);
        assert!(!later.cut);

        let mut earlier = Text {
            base: 0,
            text: "01234".into(),
            total: Some(10),
            cut: true,
        };
        earlier.extend(&Text {
            base: 3,
            text: "3456789".into(),
            total: Some(10),
            cut: false,
        });
        assert_eq!(earlier.text, "0123456789");
        assert!(!earlier.cut);
    }
}
