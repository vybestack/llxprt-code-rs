//! Chat-side history: private preferences, per-chat state, and
//! bounded field pages. Chat never reads worker stores directly;
//! pages come through `bridge` and preferences through the worker's
//! `prefs.*` ops. This module holds only the pure, file-backed
//! private store and the page types the reader consumes.

pub mod prefs;
pub mod store;

pub use store::{ChatStore, StoreError};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolStatus {
    Ok,
    Failed,
    Refused,
}

/// One bounded slice of a stored field, as returned by
/// `history.page`. Byte offsets are half-open UTF-8 ranges.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Slice {
    pub source: String,
    pub branch: String,
    pub turn: u32,
    pub attempt: u32,
    pub round: usize,
    #[serde(default)]
    pub call: Option<String>,
    pub tool: Option<String>,
    pub status: Option<ToolStatus>,
    pub field: String,
    pub start_byte: u64,
    pub end_byte: u64,
    pub total_bytes: u64,
    pub kind: String,
    pub text: String,
}

/// One `history.page` response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Page {
    pub slices: Vec<Slice>,
    pub next_cursor: String,
    pub prev_cursor: String,
    pub journal: String,
    pub generation: u64,
    #[serde(default)]
    pub truncated: bool,
    #[serde(default)]
    pub gap: bool,
    #[serde(default)]
    pub at_start: bool,
    #[serde(default)]
    pub at_end: bool,
}
