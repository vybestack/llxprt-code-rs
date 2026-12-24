//! One worker operation per page. Only the reader's retained edges own cursors.

use llxprt_chat::bridge::{self, OpError, PAGE_CAP};
use llxprt_chat::history::Page;
use llxprt_chat::reader::doc::TurnDoc;
use llxprt_chat::reader::pager::{turn_from_page, BranchRef, PageRef, PageRequest};
use std::path::PathBuf;

fn decode<T: serde::de::DeserializeOwned>(
    what: &'static str,
    value: serde_json::Value,
) -> Result<T, OpError> {
    serde_json::from_value(value).map_err(|source| OpError::Decode { what, source })
}

pub struct History {
    worker: PathBuf,
}

impl History {
    pub fn new(worker: PathBuf) -> Self {
        Self { worker }
    }

    pub fn branches(&self, session: &str) -> Result<Vec<BranchRef>, OpError> {
        let request = serde_json::json!({
            "v": 1, "id": "session", "op": "sessions.get", "session": session
        });
        match bridge::request_op(&self.worker, &request) {
            Ok(mut data) => decode("session branches", data["branch_heads"].take()),
            Err(OpError::Rejected { code, .. }) if code == "session_not_found" => Ok(Vec::new()),
            Err(error) => Err(error),
        }
    }

    pub fn load(&self, session: &str, request: &PageRequest) -> Result<TurnDoc, OpError> {
        let (mode, cursor) = match &request.page {
            PageRef::First => ("after", None),
            PageRef::Last => ("tail", None),
            PageRef::Before(c) => ("before", Some(c)),
            PageRef::After(c) => ("after", Some(c)),
        };
        let mut wire = serde_json::json!({
            "v": 1, "id": "history", "op": "history.page", "session": session,
            "branch": request.branch.branch_id, "mode": mode, "byte_limit": PAGE_CAP
        });
        if let Some(cursor) = cursor {
            wire["cursor"] = cursor.clone().into();
        }
        let page: Page = decode("history page", bridge::request_op(&self.worker, &wire)?)?;
        turn_from_page(&request.branch, &page).map_err(OpError::History)
    }
}
