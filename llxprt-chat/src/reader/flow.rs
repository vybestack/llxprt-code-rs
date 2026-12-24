//! Projects the document and the folding choices into an ordered list
//! of items. Items borrow text; rows are laid out only for those shown.

use super::doc::{BlockKey, Call, CallStatus, Field, Round, Text, TurnDoc};
use super::format::{Checkpoint, RegisteredFormat, Tone};
use super::view::{Fold, ThinkingDisplay, ViewState};

/// Largest span of source laid out as one unit.
pub const CHUNK: usize = 4096;

#[derive(Debug)]
pub enum Body<'a> {
    Header {
        label: String,
        fold: Option<Fold>,
    },
    Chunk {
        text: &'a str,
        checkpoint: Checkpoint,
        /// Render through the selected formatter rather than verbatim.
        formatted: bool,
        /// The chunk starts in the middle of a source line.
        continues: bool,
    },
}

#[derive(Debug)]
pub struct Item<'a> {
    pub key: BlockKey,
    /// Absolute source offset of the item's first byte.
    pub byte: u64,
    pub indent: u16,
    pub tone: Tone,
    pub body: Body<'a>,
}

struct Flow<'a, 'v> {
    items: Vec<Item<'a>>,
    view: &'v ViewState,
    branch: &'a str,
    formatter: Option<&'v RegisteredFormat>,
}

impl<'a> Flow<'a, '_> {
    fn key(&self, round: usize, field: Field, call: Option<&str>) -> BlockKey {
        BlockKey {
            branch: self.branch.to_string(),
            round,
            field,
            call: call.map(str::to_string),
        }
    }

    fn header(
        &mut self,
        key: BlockKey,
        indent: u16,
        tone: Tone,
        label: String,
        fold: Option<Fold>,
    ) {
        self.items.push(Item {
            key,
            byte: 0,
            indent,
            tone,
            body: Body::Header { label, fold },
        });
    }

    fn content(&mut self, key: BlockKey, indent: u16, tone: Tone, text: &'a Text) {
        let formatted = key.field == Field::Assistant && text.base == 0;
        let mut checkpoint = Checkpoint::default();
        for (at, chunk) in chunks(&text.text) {
            self.items.push(Item {
                key: key.clone(),
                byte: text.base + at as u64,
                indent,
                tone,
                body: Body::Chunk {
                    text: chunk,
                    checkpoint,
                    formatted,
                    continues: at > 0 && !text.text[..at].ends_with('\n'),
                },
            });
            if let Some(formatter) = self.formatter.filter(|_| formatted) {
                for line in chunk.lines() {
                    formatter.formatter.advance(line, &mut checkpoint);
                }
            }
        }
        if text.cut {
            let label = "[truncated: the rest of this field is not loaded]".to_string();
            self.header(key, indent, Tone::Dim, label, None);
        }
    }

    fn thinking(&mut self, round: &'a Round) {
        if round.thinking.text.is_empty() || self.view.thinking == ThinkingDisplay::Hidden {
            return;
        }
        let fold = Fold::Thinking {
            branch: self.branch.to_string(),
            round: round.ordinal,
        };
        let open = self.view.is_open(&fold);
        let key = self.key(round.ordinal, Field::Thinking, None);
        let label = format!("{} thinking", marker(open));
        self.header(key.clone(), 0, Tone::Header, label, Some(fold));
        if open {
            self.content(key, 2, Tone::Dim, &round.thinking);
        }
    }

    /// One group for a run of adjacent calls.
    fn group(&mut self, calls: &[(usize, &'a Call)]) {
        let Some((round, first)) = calls.first().copied() else {
            return;
        };
        let fold = Fold::Group {
            branch: self.branch.to_string(),
            round,
            first: first.id.clone(),
        };
        let open = self.view.is_open(&fold);
        let key = self.key(round, Field::Args, Some(&first.id));
        let label = format!("{} {}", marker(open), group_label(calls));
        self.header(key, 0, Tone::Header, label, Some(fold));
        if open {
            for (round, call) in calls {
                self.call(*round, call);
            }
        }
    }

    fn call(&mut self, round: usize, call: &'a Call) {
        let fold = Fold::Call {
            branch: self.branch.to_string(),
            round,
            id: call.id.clone(),
        };
        let open = self.view.is_open(&fold);
        let name = call.name.as_deref().unwrap_or("tool");
        let status = match call.status {
            CallStatus::Pending => "pending",
            CallStatus::Ok => "ok",
            CallStatus::Failed => "failed",
            CallStatus::Refused => "refused",
        };
        let label = format!("{} {name} \u{b7} {} \u{b7} {status}", marker(open), call.id);
        let key = self.key(round, Field::Args, Some(&call.id));
        self.header(key.clone(), 2, Tone::Header, label, Some(fold));
        if !open {
            return;
        }
        let result = self.key(round, Field::Result, Some(&call.id));
        for (key, title, text) in [
            (key, "arguments", &call.args),
            (result, "result", &call.result),
        ] {
            self.header(key.clone(), 4, Tone::Dim, format!("{title}:"), None);
            self.content(key, 6, Tone::Text, text);
        }
    }

    fn turn(&mut self, turn: &'a TurnDoc) {
        self.branch = &turn.branch;
        let key = self.key(0, Field::Prompt, None);
        self.header(key.clone(), 0, Tone::Header, turn_label(turn), None);
        self.content(key, 2, Tone::Strong, &turn.prompt);
        let mut calls: Vec<(usize, &'a Call)> = Vec::new();
        for round in &turn.rounds {
            let speaks = !round.assistant.text.is_empty();
            let thinks =
                !round.thinking.text.is_empty() && self.view.thinking != ThinkingDisplay::Hidden;
            if speaks || thinks {
                self.group(&std::mem::take(&mut calls));
            }
            self.thinking(round);
            if speaks {
                let key = self.key(round.ordinal, Field::Assistant, None);
                self.content(key, 0, Tone::Text, &round.assistant);
            }
            calls.extend(round.calls.iter().map(|c| (round.ordinal, c)));
        }
        self.group(&calls);
    }
}

fn marker(open: bool) -> char {
    if open {
        '\u{25be}'
    } else {
        '\u{25b8}'
    }
}

fn turn_label(turn: &TurnDoc) -> String {
    let mut label = "you".to_string();
    if let Some(n) = turn.turn {
        label.push_str(&format!(" \u{b7} turn {n}"));
    }
    if let Some(n) = turn.attempt.filter(|n| *n > 1) {
        label.push_str(&format!(" \u{b7} attempt {n}"));
    }
    if turn.replayed {
        label.push_str(" \u{b7} replayed");
    }
    label
}

fn group_label(calls: &[(usize, &Call)]) -> String {
    let count = calls.len();
    let noun = if count == 1 { "call" } else { "calls" };
    let names: Vec<&str> = calls
        .iter()
        .map(|(_, c)| c.name.as_deref().unwrap_or(c.id.as_str()))
        .collect();
    let mut label = format!("{count} {noun} \u{b7} {}", names.join(", "));
    for (status, word) in [
        (CallStatus::Failed, "failed"),
        (CallStatus::Refused, "refused"),
    ] {
        let n = calls.iter().filter(|(_, c)| c.status == status).count();
        if n > 0 {
            label.push_str(&format!(" \u{b7} {n} {word}"));
        }
    }
    label
}

/// Split at line ends, or at a character when one line exceeds `CHUNK`.
fn chunks(text: &str) -> impl Iterator<Item = (usize, &str)> {
    let mut at = 0;
    std::iter::from_fn(move || {
        if at >= text.len() {
            return None;
        }
        let mut end = (at + CHUNK).min(text.len());
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        if end < text.len() {
            let part = &text[at..end];
            if let Some(space) = part.rfind('\n').or_else(|| part.rfind(' ')) {
                end = at + space + 1;
            } else {
                use unicode_segmentation::UnicodeSegmentation;
                if let Some((boundary, _)) = part
                    .grapheme_indices(true)
                    .next_back()
                    .filter(|(i, _)| *i > 0)
                {
                    end = at + boundary;
                }
            }
        }
        let start = at;
        at = end;
        Some((start, &text[start..end]))
    })
}

/// Items for the window and, once the window reaches it, the live turn.
pub fn build<'a>(
    turns: &'a [std::borrow::Cow<'_, TurnDoc>],
    view: &ViewState,
    formatter: Option<&RegisteredFormat>,
) -> Vec<Item<'a>> {
    let mut flow = Flow {
        items: Vec::new(),
        view,
        branch: "",
        formatter,
    };
    for turn in turns {
        flow.turn(turn);
    }
    flow.items
}
