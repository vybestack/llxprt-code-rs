//! Classic inline paste blocks for the composer.
//!
//! A large paste is stored once in a per-draft [`PasteBlock`] and shown
//! in the editor as an inline marker such as `[4 lines pasted #1]`.
//! The editor text itself is the display text, so rendering, wrapping
//! and the caret never need to know about bodies. Expansion happens
//! exactly once, at submit or queue time, in marker position. Typed
//! text that merely looks like a marker is never substituted: only
//! blocks recorded by a real paste expand.

use crate::chat::controls::TextEditor;
use crate::ui::grid::Rect;
use crate::ui::node::Node;
use crate::ui::theme::Theme;
use crate::ui::view::View;

/// Expanded prompt cap, matching the worker's 512 KiB prompt limit.
pub const PROMPT_CAP: usize = 512 * 1024;
/// Collapse a paste at this many LF-separated lines.
pub const LINE_THRESHOLD: usize = 4;
/// Collapse a paste at this many Unicode scalar values.
pub const CHAR_THRESHOLD: usize = 1000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PasteBlock {
    pub id: u32,
    pub body: String,
    /// Byte offset of the marker in the editor's display text.
    pub marker_start: usize,
}

impl PasteBlock {
    pub fn marker(&self) -> String {
        let lines = self.body.split('\n').count();
        if lines >= LINE_THRESHOLD {
            format!("[{lines} lines pasted #{}]", self.id)
        } else {
            format!(
                "[{} characters pasted #{}]",
                self.body.chars().count(),
                self.id
            )
        }
    }
    pub fn marker_len(&self) -> usize {
        self.marker().len()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ComposerError {
    #[error("expanded prompt is {bytes} bytes, over the {cap} byte cap")]
    Oversized { bytes: usize, cap: usize },
}

/// Normalize line endings the way classic pastes do: CRLF and lone CR
/// become LF, whitespace is preserved.
pub fn normalize(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

/// Insert a paste at the caret or selection. Large pastes collapse to
/// an inline marker backed by one block; smaller pastes stay literal.
/// `plain` inserts the text literally even when it would collapse
/// (the explicit safe-paste mode). Returns the block id when a block
/// was created, or `None` for a literal insert.
pub fn insert_paste(
    editor: &mut TextEditor,
    next_id: &mut u32,
    text: &str,
    plain: bool,
) -> Result<Option<u32>, ComposerError> {
    let body = normalize(text);
    // Oversize is judged on expansion, not on the paste itself: a
    // large paste stays editable and only fails when submitted.
    let lines = body.split('\n').count();
    let chars = body.chars().count();
    if plain || (lines < LINE_THRESHOLD && chars < CHAR_THRESHOLD) {
        editor.insert(&body);
        return Ok(None);
    }
    let id = *next_id;
    *next_id += 1;
    let block = PasteBlock {
        id,
        body,
        marker_start: 0,
    };
    let marker = block.marker();
    editor.insert(&marker);
    editor.paste_blocks.push(PasteBlock {
        id,
        body: block.body,
        marker_start: editor.caret.saturating_sub(marker.len()),
    });
    Ok(Some(id))
}

impl TextEditor {
    /// The text exactly as shown, markers included.
    pub fn display_text(&self) -> String {
        self.text.clone()
    }

    /// Expand every recorded block once, in position. Literal marker
    /// text without a recorded block is left untouched. The expanded
    /// result must fit the worker prompt cap.
    pub fn expand(&self) -> Result<String, ComposerError> {
        let mut blocks: Vec<&PasteBlock> = self.paste_blocks.iter().collect();
        blocks.sort_by_key(|b| b.marker_start);
        let mut out = String::new();
        let mut pos = 0usize;
        for block in blocks {
            let start = block.marker_start.min(self.text.len());
            let end = (start + block.marker_len()).min(self.text.len());
            if start < pos {
                continue;
            }
            out.push_str(&self.text[pos..start]);
            out.push_str(&block.body);
            pos = end;
        }
        out.push_str(&self.text[pos..]);
        if out.len() > PROMPT_CAP {
            return Err(ComposerError::Oversized {
                bytes: out.len(),
                cap: PROMPT_CAP,
            });
        }
        Ok(out)
    }
}

/// Paste inspector: one row per recorded block, in draft order.
pub struct PasteInspectorView;

impl View<Vec<PasteBlock>> for PasteInspectorView {
    fn render(&self, data: &Vec<PasteBlock>, area: Rect, theme: &Theme) -> Node {
        let mut nodes = Vec::new();
        for (i, block) in data.iter().enumerate() {
            let y = area.y + i as u16;
            if y >= area.bottom() {
                break;
            }
            nodes.push(Node::text(
                area.x,
                y,
                format!(
                    "#{} {} ({} chars, {} lines)",
                    block.id,
                    block.marker(),
                    block.body.chars().count(),
                    block.body.split('\n').count()
                ),
                theme.text(),
                area.width,
            ));
        }
        Node::children(nodes)
    }
    fn measured_rows(&self, data: &Vec<PasteBlock>, _area: Rect, _theme: &Theme) -> Vec<String> {
        data.iter().map(|b| b.marker()).collect()
    }
}
