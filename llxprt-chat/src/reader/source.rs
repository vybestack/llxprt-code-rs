//! The text behind what is on screen, for copying.

use super::doc::{Call, TurnDoc};
use super::format::Tone;
use super::view::{Fold, Target};
use super::Reader;

/// Loaded source text; `partial` when the reader holds only part of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source {
    pub text: String,
    pub partial: bool,
}

fn joined<'a>(fields: impl Iterator<Item = &'a super::doc::Text>) -> Option<Source> {
    let mut source = Source {
        text: String::new(),
        partial: false,
    };
    for field in fields.filter(|f| !f.text.is_empty()) {
        if !source.text.is_empty() && !source.text.ends_with('\n') {
            source.text.push('\n');
        }
        source.text.push_str(&field.text);
        source.partial |= field.cut || field.base > 0;
    }
    (!source.text.is_empty()).then_some(source)
}

fn of_fold(turn: &TurnDoc, fold: &Fold) -> Option<Source> {
    let (round, call) = match fold {
        Fold::Thinking { round, .. } => (*round, None),
        Fold::Group { round, first, .. } => (*round, Some(first)),
        Fold::Call { round, id, .. } => (*round, Some(id)),
    };
    let rounds = turn.rounds.iter().filter(|r| r.ordinal >= round);
    match fold {
        Fold::Thinking { .. } => joined(rounds.take(1).map(|r| &r.thinking)),
        // A group runs over the calls of adjacent rounds, from its first.
        Fold::Group { .. } => {
            let calls = rounds.flat_map(|r| &r.calls);
            let from: Vec<&Call> = calls.skip_while(|c| Some(&c.id) != call).collect();
            joined(from.into_iter().flat_map(|c| [&c.args, &c.result]))
        }
        Fold::Call { .. } => {
            let found = rounds
                .take(1)
                .flat_map(|r| &r.calls)
                .find(|c| Some(&c.id) == call)?;
            joined([&found.args, &found.result].into_iter())
        }
    }
}

impl Reader {
    /// The source of the selected item, or else of the reply being
    /// read.
    pub fn source(&self) -> Option<Source> {
        let turns = self.doc.turns();
        match self.view.selected.as_ref().filter(|_| self.view.focused) {
            Some(Target::Link { link, .. }) => Some(Source {
                text: link.as_str().to_string(),
                partial: false,
            }),
            Some(Target::Fold(fold)) => {
                let branch = match fold {
                    Fold::Thinking { branch, .. }
                    | Fold::Group { branch, .. }
                    | Fold::Call { branch, .. } => branch,
                };
                of_fold(turns.iter().find(|t| t.branch == *branch)?, fold)
            }
            None => {
                let reading = self.view.anchor.as_ref().map(|a| &a.key.branch);
                let turn = turns
                    .iter()
                    .find(|t| Some(&t.branch) == reading)
                    .or_else(|| turns.last())?;
                joined(turn.rounds.iter().map(|r| &r.assistant))
            }
        }
    }

    /// The transcript text on screen without headers, indents, quote
    /// bars or wrap breaks.
    pub fn visible_text(&self) -> String {
        let mut text = String::new();
        let mut started = false;
        for row in self.visible().into_iter().filter(|row| !row.header) {
            if started && !row.continues {
                text.push('\n');
            }
            started = true;
            for piece in row.pieces.iter().filter(|p| p.tone != Tone::Gutter) {
                text.push_str(&piece.text);
            }
        }
        text
    }
}
