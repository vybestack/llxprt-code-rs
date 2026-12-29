//! Bounded transcript reader: document window, folding, formatting and
//! navigation. It performs no I/O; page needs and link activations are
//! returned to the caller.

pub mod doc;
pub mod flow;
pub mod format;
pub mod layout;
pub mod links;
pub mod live;
pub mod markdown;
pub mod nav;
pub mod pager;
pub mod paint;
pub mod source;
pub mod view;

use self::doc::{Document, Side, TurnDoc, LIVE_BRANCH, TEXT_BUDGET};
use self::flow::Item;
use self::layout::Row;
use self::nav::{Pos, Rows};
use self::pager::{BranchRef, PageRequest};
use self::view::{Target, ViewState};
use crate::bridge::WorkerEvent;

enum Move {
    To(view::Anchor),
    Follow,
    Stay,
}

/// The confirmed identity of a finished turn.
#[derive(Debug, Clone)]
pub struct Saved {
    pub branch: String,
    pub turn: Option<u32>,
    pub attempt: Option<u32>,
    pub replayed: bool,
    pub summary: String,
}

#[derive(Debug, Clone)]
pub struct Reader {
    pub hide_emoji: bool,
    pub doc: Document,
    pub view: ViewState,
    pub formatter: Option<format::RegisteredFormat>,
    /// Body area of the last frame; navigation measures against it.
    pub width: u16,
    pub height: u16,
    /// Clickable cells of the last frame.
    pub hits: Vec<paint::Hit>,
}

impl Default for Reader {
    fn default() -> Self {
        Self::new(ViewState::default())
    }
}

impl Reader {
    pub fn new(view: ViewState) -> Self {
        Self {
            doc: Document::default(),
            view,
            hide_emoji: false,
            formatter: None,
            width: 80,
            height: 19,
            hits: Vec::new(),
        }
    }

    /// Lay out against the current items.
    fn with_rows<T>(&self, f: impl FnOnce(&Rows<'_, '_>, &[Item<'_>]) -> T) -> T {
        let turns = self.doc.turns();
        let items = flow::build(&turns, &self.view, self.formatter.as_ref());
        let rows = Rows {
            hide_emoji: self.hide_emoji,
            items: &items,
            width: self.width,
            format: self.formatter.as_ref(),
        };
        f(&rows, &items)
    }

    fn page_rows(&self) -> usize {
        usize::from(self.height).max(1)
    }

    fn top(&self, rows: &Rows<'_, '_>) -> Pos {
        rows.locate(self.view.anchor.as_ref(), self.page_rows())
    }

    /// The rows on screen.
    pub fn visible(&self) -> Vec<Row> {
        self.with_rows(|rows, _| rows.take(self.top(rows), self.page_rows()))
    }

    /// Move the first visible row. Reaching the end resumes following.
    pub fn scroll(&mut self, delta: isize) {
        let height = self.page_rows();
        let steps = delta.unsigned_abs();
        let has_oldest = self.doc.has_oldest();
        let moved = self.with_rows(|rows, _| {
            let top = self.top(rows);
            let pos = if delta < 0 {
                rows.back(top, steps)
            } else {
                rows.forward(top, steps)
            };
            if pos == rows.end() && !self.doc.has_tail() {
                return Move::Stay;
            }
            let tail = self.doc.has_tail() && rows.take(pos, height + 1).len() <= height;
            // Nothing older exists anywhere: stay where we are.
            let stuck = delta < 0 && pos == top && has_oldest;
            if delta > 0 && tail {
                Move::Follow
            } else if stuck {
                Move::Stay
            } else {
                rows.take(pos, 1)
                    .first()
                    .map_or(Move::Stay, |row| Move::To(self.anchor(row)))
            }
        });
        match moved {
            Move::To(anchor) => self.view.anchor = Some(anchor),
            Move::Follow => self.view.follow(),
            Move::Stay => {}
        }
        self.view.selected = None;
    }

    pub fn page_up(&mut self) {
        self.scroll(-(self.page_rows().saturating_sub(1).max(1) as isize));
    }

    pub fn page_down(&mut self) {
        self.scroll(self.page_rows().saturating_sub(1).max(1) as isize);
    }

    fn anchor(&self, row: &Row) -> view::Anchor {
        let mut anchor = row.anchor();
        let page = self.doc.window.iter().find(|page| {
            page.field(&row.key).is_some_and(|field| {
                row.header || (field.base..field.base + field.text.len() as u64).contains(&row.byte)
            })
        });
        anchor.cursor = page.and_then(|page| page.before.clone());
        anchor
    }

    /// Stop following so that folding or reflow keeps the top row.
    fn pin(&mut self) {
        if self.view.anchor.is_none() {
            self.view.anchor = self.visible().first().map(|row| self.anchor(row));
        }
    }

    /// The oldest text, or the page that must be loaded to show it.
    pub fn jump_top(&mut self) -> Option<PageRequest> {
        self.view.selected = None;
        let request = (!self.doc.has_oldest())
            .then(|| self.doc.oldest_request())
            .flatten();
        self.view.anchor = match self.doc.index.first() {
            // Names the first row before its page is loaded.
            Some(first) => Some(view::Anchor {
                key: doc::BlockKey {
                    branch: first.branch_id.clone(),
                    round: 0,
                    field: doc::Field::Prompt,
                    call: None,
                },
                byte: 0,
                header: true,
                cursor: None,
            }),
            None => self.with_rows(|rows, _| {
                let first = rows.take(Pos { item: 0, row: 0 }, 1);
                first.first().map(Row::anchor)
            }),
        };
        request
    }

    /// The live tail, or the page that must be loaded to show it.
    pub fn jump_tail(&mut self) -> Option<PageRequest> {
        self.view.selected = None;
        self.view.follow();
        (!self.doc.has_tail())
            .then(|| self.doc.tail_request())
            .flatten()
    }

    /// The next page worth loading around the current position.
    pub fn wanted(&self) -> Option<PageRequest> {
        let height = self.page_rows();
        let following = self.view.anchor.is_none();
        let (above, below) = self.with_rows(|rows, _| {
            let top = self.top(rows);
            let near_start = rows.back(top, height) == (Pos { item: 0, row: 0 });
            (near_start, rows.take(top, height * 2).len())
        });
        if following {
            let short = above && below < height && self.doc.bytes() < TEXT_BUDGET / 2;
            return short.then(|| self.doc.before_request()).flatten();
        }
        if above {
            if let Some(request) = self.doc.before_request() {
                return Some(request);
            }
        }
        (below < height * 2)
            .then(|| self.doc.after_request())
            .flatten()
    }

    /// Accept a loaded page.
    pub fn load(&mut self, page: TurnDoc, side: Side) {
        self.doc.insert(page, side);
    }

    /// Replace the lineage after opening a chat.
    pub fn set_index(&mut self, heads: &[BranchRef]) -> Option<PageRequest> {
        self.doc.index = pager::lineage(heads);
        self.doc.window.clear();
        let remembered = self
            .view
            .anchor
            .as_ref()
            .and_then(|a| self.doc.page_request(&a.key.branch, a.cursor.clone()));
        remembered.or_else(|| {
            self.view.follow();
            self.doc.tail_request()
        })
    }

    pub fn begin_turn(&mut self, prompt: &str) {
        self.view.follow();
        self.doc.live = Some(live::begin(prompt));
        self.doc.trim(Side::After);
    }

    pub fn event(&mut self, event: WorkerEvent) {
        let following = self.view.anchor.is_none();
        if let Some(doc) = &mut self.doc.live {
            live::apply(doc, event, following);
            self.view.new_output |= !following;
            self.doc.trim(Side::After);
        }
    }

    /// Drop the provisional turn of a failed request.
    pub fn abandon_turn(&mut self) {
        self.doc.live = None;
    }

    /// The turn in flight is saved: give it its durable identity.
    pub fn finish_turn(&mut self, saved: Saved) -> Option<PageRequest> {
        let mut turn = self.doc.live.take()?;
        let at_tail = self.doc.window.is_empty() || self.doc.has_tail();
        turn.turn = saved.turn.or(turn.turn);
        turn.attempt = saved.attempt;
        turn.replayed = saved.replayed;
        if turn.rounds.iter().all(|r| r.assistant.text.is_empty()) && !saved.summary.is_empty() {
            let last = turn.rounds.last().map_or(0, |r| r.ordinal);
            turn.round_mut(last).assistant = doc::Text::new(saved.summary);
        }
        turn.branch.clone_from(&saved.branch);
        self.view.rename_branch(LIVE_BRANCH, &saved.branch);
        if self.doc.index.iter().all(|b| b.branch_id != saved.branch) {
            self.doc.index.push(BranchRef {
                branch_id: saved.branch,
                turn: turn.turn.unwrap_or(0),
                attempt: turn.attempt.unwrap_or(1),
                lifecycle: "completed".to_string(),
            });
        }
        let reload = turn.bytes() > doc::LIVE_BUDGET || turn.incomplete();
        if at_tail && reload {
            return match self.view.anchor.as_ref() {
                None => self.doc.tail_request(),
                Some(a) if a.key.branch == turn.branch => {
                    // A clipped live field retained either the head or tail. Start
                    // at that edge instead of replaying from the branch origin.
                    if turn.field(&a.key).is_some_and(|text| text.base > 0) {
                        self.doc.tail_request()
                    } else {
                        self.doc.page_request(&turn.branch, None)
                    }
                }
                _ => self.doc.after_request(),
            };
        }
        if at_tail {
            let side = if self.doc.window.is_empty() {
                Side::Replace
            } else {
                Side::After
            };
            self.doc.insert(turn, side);
        }
        None
    }

    /// Fold targets and links on screen, in reading order.
    fn targets(&self) -> Vec<Target> {
        let mut targets: Vec<Target> = Vec::new();
        for row in self.visible() {
            if let Some(fold) = row.fold {
                targets.push(Target::Fold(fold));
            }
            for piece in row.pieces {
                let Some(link) = piece.link else { continue };
                let same = matches!(targets.last(), Some(Target::Link { key, link: last, .. })
                    if *key == row.key && *last == link);
                if !same {
                    targets.push(Target::Link {
                        key: row.key.clone(),
                        byte: piece.byte,
                        link,
                    });
                }
            }
        }
        targets
    }

    /// Move keyboard selection; past the last target scrolls a page.
    pub fn select(&mut self, forward: bool) {
        let targets = self.targets();
        let current = self
            .view
            .selected
            .as_ref()
            .and_then(|s| targets.iter().position(|t| t == s));
        let next = match (current, forward) {
            (None, true) => Some(0),
            (None, false) => targets.len().checked_sub(1),
            (Some(at), true) => Some(at + 1),
            (Some(at), false) => at.checked_sub(1),
        };
        match next.and_then(|at| targets.get(at)) {
            Some(target) => self.view.selected = Some(target.clone()),
            None => {
                if forward {
                    self.page_down();
                } else {
                    self.page_up();
                }
                let targets = self.targets();
                self.view.selected = if forward {
                    targets.first().cloned()
                } else {
                    targets.last().cloned()
                };
            }
        }
    }

    /// Toggle a fold in place. Links are returned for confirmation.
    pub fn activate(&mut self, target: Target) -> Option<links::Link> {
        self.view.selected = Some(target.clone());
        match target {
            Target::Fold(fold) => {
                self.pin();
                self.view.toggle(fold);
                None
            }
            Target::Link { link, .. } => Some(link),
        }
    }

    pub fn set_all(&mut self, open: bool) {
        self.pin();
        self.view.set_all(open);
    }

    pub fn cycle_thinking(&mut self) {
        use view::ThinkingDisplay::{Expanded, Folded, Hidden};
        self.view.thinking = match self.view.thinking {
            Folded => Hidden,
            Hidden => Expanded,
            Expanded => Folded,
        };
        self.view
            .flipped
            .retain(|f| !matches!(f, view::Fold::Thinking { .. }));
    }
}
