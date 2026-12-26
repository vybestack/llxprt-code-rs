//! Per-chat reading state. It holds positions and choices, never
//! transcript text, so inactive chats cost almost nothing.

use super::doc::BlockKey;
use super::links::Link;
use std::collections::HashSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ThinkingDisplay {
    #[default]
    Folded,
    Hidden,
    Expanded,
}

/// The first visible row, named by source rather than screen position.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Anchor {
    pub key: BlockKey,
    pub byte: u64,
    /// The row is the field's header rather than its content.
    pub header: bool,
    /// Worker cursor at the start of the slice containing this byte.
    pub cursor: Option<String>,
}

/// One independently foldable thing.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Fold {
    Thinking {
        branch: String,
        round: usize,
    },
    Group {
        branch: String,
        round: usize,
        first: String,
    },
    Call {
        branch: String,
        round: usize,
        id: String,
    },
}

impl Fold {
    fn branch_mut(&mut self) -> &mut String {
        match self {
            Fold::Thinking { branch, .. }
            | Fold::Group { branch, .. }
            | Fold::Call { branch, .. } => branch,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Fold(Fold),
    Link {
        key: BlockKey,
        byte: u64,
        link: Link,
    },
}

#[derive(Debug, Clone, Default)]
pub struct ViewState {
    pub thinking: ThinkingDisplay,
    /// Default for tool groups and calls; `flipped` holds exceptions.
    pub tools_open: bool,
    pub flipped: HashSet<Fold>,
    /// `None` follows the live tail.
    pub anchor: Option<Anchor>,
    pub new_output: bool,
    /// Keyboard input goes to the reader instead of the composer.
    pub focused: bool,
    pub selected: Option<Target>,
    pub format: usize,
}

impl ViewState {
    pub fn is_open(&self, fold: &Fold) -> bool {
        let default = match fold {
            Fold::Thinking { .. } => self.thinking == ThinkingDisplay::Expanded,
            Fold::Group { .. } | Fold::Call { .. } => self.tools_open,
        };
        default != self.flipped.contains(fold)
    }

    pub fn toggle(&mut self, fold: Fold) {
        if !self.flipped.remove(&fold) {
            self.flipped.insert(fold);
        }
    }

    pub fn set_all(&mut self, open: bool) {
        self.tools_open = open;
        self.thinking = if open {
            ThinkingDisplay::Expanded
        } else {
            ThinkingDisplay::Folded
        };
        self.flipped.clear();
    }

    pub fn follow(&mut self) {
        self.anchor = None;
        self.new_output = false;
    }

    /// The turn in flight has been saved under `branch`.
    pub fn rename_branch(&mut self, from: &str, branch: &str) {
        if let Some(anchor) = &mut self.anchor {
            if anchor.key.branch == from {
                anchor.key.branch = branch.to_string();
            }
        }
        self.flipped = self
            .flipped
            .drain()
            .map(|mut fold| {
                if fold.branch_mut() == from {
                    *fold.branch_mut() = branch.to_string();
                }
                fold
            })
            .collect();
    }
}
