//! Decides which history page to ask for next and turns a page into a
//! [`TurnDoc`]. Pure: the composition root performs the I/O.

use super::doc::{CallStatus, Document, Side, Text, TurnDoc};
use crate::history::{Page, Slice, ToolStatus};

/// Branch metadata from `sessions.get`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct BranchRef {
    pub branch_id: String,
    pub turn: u32,
    pub attempt: u32,
    #[serde(default)]
    pub lifecycle: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PageRef {
    First,
    Before(String),
    After(String),
    Last,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageRequest {
    pub branch: BranchRef,
    pub page: PageRef,
    pub side: Side,
}

/// The chain of turns leading to the newest completed branch. The
/// worker does not serve parent links, so the parent of a turn is taken
/// to be the latest completed branch of the previous turn created
/// before it.
pub fn lineage(heads: &[BranchRef]) -> Vec<BranchRef> {
    let mut chain: Vec<BranchRef> = Vec::new();
    for head in heads.iter().rev().filter(|h| h.lifecycle == "completed") {
        if chain.last().is_none_or(|child| head.turn + 1 == child.turn) {
            chain.push(head.clone());
        }
    }
    chain.reverse();
    chain
}

impl Document {
    fn request(&self, at: usize, page: PageRef, side: Side) -> Option<PageRequest> {
        self.index.get(at).map(|branch| PageRequest {
            branch: branch.clone(),
            page,
            side,
        })
    }

    fn position(&self, branch: &str) -> Option<usize> {
        self.index.iter().position(|b| b.branch_id == branch)
    }

    pub fn oldest_request(&self) -> Option<PageRequest> {
        self.request(0, PageRef::First, Side::Replace)
    }

    pub fn tail_request(&self) -> Option<PageRequest> {
        let last = self.index.len().checked_sub(1)?;
        self.request(last, PageRef::Last, Side::Replace)
    }

    /// The page holding a remembered reading position.
    pub fn page_request(&self, branch: &str, cursor: Option<String>) -> Option<PageRequest> {
        self.request(
            self.position(branch)?,
            cursor.map_or(PageRef::First, PageRef::After),
            Side::Replace,
        )
    }

    pub fn has_oldest(&self) -> bool {
        self.window.front().map_or(self.index.is_empty(), |first| {
            first.before.is_none() && self.position(&first.branch) == Some(0)
        })
    }

    pub fn has_tail(&self) -> bool {
        self.window.back().map_or(self.index.is_empty(), |last| {
            last.after.is_none() && self.position(&last.branch) == self.index.len().checked_sub(1)
        })
    }

    pub fn before_request(&self) -> Option<PageRequest> {
        let first = self.window.front()?;
        let at = self.position(&first.branch)?;
        if let Some(cursor) = &first.before {
            return self.request(at, PageRef::Before(cursor.clone()), Side::Before);
        }
        self.request(at.checked_sub(1)?, PageRef::Last, Side::Before)
    }

    pub fn after_request(&self) -> Option<PageRequest> {
        let last = self.window.back()?;
        let at = self.position(&last.branch)?;
        if let Some(cursor) = &last.after {
            return self.request(at, PageRef::After(cursor.clone()), Side::After);
        }
        self.request(at + 1, PageRef::First, Side::After)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum PageError {
    #[error("history page exceeds negotiated limits")]
    Limit,
    #[error("invalid history source or byte range")]
    Range,
    #[error("invalid history field or tool metadata")]
    Field,
}

pub fn turn_from_page(branch: &BranchRef, page: &Page) -> Result<TurnDoc, PageError> {
    if page.slices.len() > 512
        || page.slices.iter().map(|s| s.text.len()).sum::<usize>() > crate::bridge::PAGE_CAP
    {
        return Err(PageError::Limit);
    }
    let mut doc = TurnDoc {
        branch: branch.branch_id.clone(),
        turn: Some(branch.turn),
        attempt: Some(branch.attempt),
        before: (!page.at_start).then(|| page.prev_cursor.clone()),
        after: (!page.at_end).then(|| page.next_cursor.clone()),
        ..TurnDoc::default()
    };
    for slice in &page.slices {
        if slice.branch != branch.branch_id
            || slice.turn != branch.turn
            || slice.attempt != branch.attempt
            || slice.end_byte.checked_sub(slice.start_byte) != Some(slice.text.len() as u64)
            || slice.end_byte > slice.total_bytes
        {
            return Err(PageError::Range);
        }
        field_of(&mut doc, slice)?.extend(&Text {
            base: slice.start_byte,
            text: slice.text.clone(),
            total: Some(slice.total_bytes),
            cut: slice.start_byte > 0 || slice.end_byte < slice.total_bytes,
        });
    }
    Ok(doc)
}

fn field_of<'a>(doc: &'a mut TurnDoc, slice: &Slice) -> Result<&'a mut Text, PageError> {
    if slice.field == "prompt" {
        return Ok(&mut doc.prompt);
    }
    let round = doc.round_mut(slice.round);
    match (slice.field.as_str(), &slice.call) {
        ("thinking", None) => Ok(&mut round.thinking),
        ("assistant", None) => Ok(&mut round.assistant),
        (field @ ("call" | "result"), Some(id)) => {
            let status = match slice.status.ok_or(PageError::Field)? {
                ToolStatus::Ok => CallStatus::Ok,
                ToolStatus::Failed => CallStatus::Failed,
                ToolStatus::Refused => CallStatus::Refused,
            };
            let name = slice.tool.as_ref().ok_or(PageError::Field)?;
            let call = round.call_mut(id);
            call.name = Some(name.clone());
            call.status = status;
            Ok(if field == "call" {
                &mut call.args
            } else {
                &mut call.result
            })
        }
        _ => Err(PageError::Field),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn head(id: &str, turn: u32, lifecycle: &str) -> BranchRef {
        BranchRef {
            branch_id: id.into(),
            turn,
            attempt: 1,
            lifecycle: lifecycle.into(),
        }
    }

    #[test]
    fn a_cut_prompt_repeat_does_not_replace_the_full_prompt() {
        let slice = |round, text: &str| Slice {
            source: format!("b1:{round}"),
            branch: "b1".into(),
            turn: 1,
            attempt: 1,
            round,
            call: None,
            tool: None,
            status: None,
            total_bytes: text.len() as u64,
            field: "prompt".into(),
            start_byte: 0,
            end_byte: text.len() as u64,
            kind: "prompt".into(),
            text: text.into(),
        };
        let page = Page {
            slices: vec![slice(0, "whole prompt"), slice(1, "who")],
            next_cursor: String::new(),
            prev_cursor: String::new(),
            journal: "j".into(),
            generation: 0,
            truncated: true,
            gap: true,
            at_start: true,
            at_end: false,
        };
        let doc = turn_from_page(&head("b1", 1, "completed"), &page).unwrap();
        assert_eq!(doc.prompt.text, "whole prompt");
    }

    #[test]
    fn a_full_page_of_complete_fields_is_not_truncated() {
        let slice = |round, text: String| Slice {
            source: format!("b1:{round}"),
            branch: "b1".into(),
            turn: 1,
            attempt: 1,
            round,
            call: None,
            tool: None,
            status: None,
            total_bytes: text.len() as u64,
            field: "assistant".into(),
            start_byte: 0,
            end_byte: text.len() as u64,
            kind: "assistant".into(),
            text,
        };
        let page = Page {
            slices: vec![slice(0, "a".repeat(10)), slice(1, "b".repeat(54))],
            next_cursor: "n".into(),
            prev_cursor: String::new(),
            journal: "j".into(),
            generation: 0,
            truncated: true,
            gap: true,
            at_start: true,
            at_end: false,
        };
        let doc = turn_from_page(&head("b1", 1, "completed"), &page).unwrap();
        assert!(!doc.rounds[1].assistant.cut);
        assert!(!doc.rounds[0].assistant.cut);
    }

    #[test]
    fn lineage_skips_failed_and_superseded_attempts() {
        let heads = [
            head("b1", 1, "completed"),
            head("b2", 2, "failed"),
            head("b3", 2, "completed"),
            head("b4", 2, "completed"),
            head("b5", 3, "completed"),
        ];
        let ids: Vec<_> = lineage(&heads).into_iter().map(|b| b.branch_id).collect();
        assert_eq!(ids, ["b1", "b4", "b5"]);
    }
}
