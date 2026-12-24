//! Recorded session use of workspaces, asked of the worker.

use crate::bridge;
use crate::probe::command::Cancel;
use serde::Deserialize;
use std::path::{Path, PathBuf};

const PAGE: usize = 200;
const PAGES: usize = 5;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionUse {
    pub id: String,
    pub active: bool,
}

#[derive(Deserialize)]
struct Head {
    lifecycle: String,
}

#[derive(Deserialize)]
struct Item {
    id: String,
    pinned_cwd: Option<String>,
    #[serde(default)]
    branch_heads: Vec<Head>,
}

#[derive(Deserialize)]
struct Page {
    items: Vec<Item>,
    states: Vec<serde_json::Value>,
    next_cursor: Option<String>,
}

#[derive(Default)]
pub(super) struct Records {
    pub uses: Vec<(PathBuf, SessionUse)>,
    /// Set when some sessions could not be read.
    pub unknown: Option<String>,
}

pub(super) fn read(worker: &Path, cancel: &Cancel) -> Records {
    let mut records = Records::default();
    let mut cursor = None::<String>;
    for _ in 0..PAGES {
        let mut request = serde_json::json!({
            "v": 1, "id": "sessions", "op": "sessions.list", "limit": PAGE
        });
        if let Some(cursor) = &cursor {
            request["cursor"] = cursor.clone().into();
        }
        let page = bridge::request_bounded(worker, &request, cancel)
            .map_err(|e| e.to_string())
            .and_then(|data| Page::deserialize(data).map_err(|e| e.to_string()));
        let page = match page {
            Ok(page) => page,
            Err(why) => {
                records.unknown = Some(format!("session list failed: {why}"));
                return records;
            }
        };
        if !page.states.is_empty() {
            records.unknown = Some(format!(
                "{} session store(s) are busy or unreadable",
                page.states.len()
            ));
        }
        for item in page.items {
            let Some(cwd) = item.pinned_cwd else { continue };
            let used = SessionUse {
                active: item.branch_heads.iter().any(|h| h.lifecycle == "pending"),
                id: item.id,
            };
            records.uses.push((PathBuf::from(cwd), used));
        }
        cursor = page.next_cursor;
        if cursor.is_none() {
            return records;
        }
    }
    records.unknown = Some("too many sessions to check".into());
    records
}
