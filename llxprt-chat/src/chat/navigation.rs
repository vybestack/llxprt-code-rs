//! The composer and the cursor share byte offsets, not screen columns.
use super::controls::TextEditor;
use crate::ui::text::{glyphs, text_width};
use unicode_segmentation::UnicodeSegmentation;

impl TextEditor {
    pub fn wrapped_lines(&self, width: u16) -> Vec<(String, usize)> {
        let mut rows = Vec::new();
        let mut base = 0;
        let width = width.max(1);
        for line in self.text.split('\n') {
            let (mut start, mut used) = (0, 0u16);
            for (offset, word) in line.split_word_bound_indices() {
                if used > 0 && !word.trim().is_empty() && text_width(word) > width - used.min(width)
                {
                    rows.push((line[start..offset].into(), base + start));
                    start = offset;
                    used = 0;
                }
                for g in glyphs(word) {
                    if used > 0 && used.saturating_add(g.width) > width {
                        let at = offset + g.offset;
                        rows.push((line[start..at].into(), base + start));
                        start = at;
                        used = 0;
                    }
                    used = used.saturating_add(g.width);
                }
            }
            rows.push((line[start..].into(), base + start));
            if used >= width {
                rows.push((String::new(), base + line.len()));
            }
            base += line.len() + 1;
        }
        rows
    }
    fn position(&self, lines: &[(String, usize)]) -> (u16, usize) {
        let caret = self.char_boundary_before(self.caret);
        let row = lines
            .partition_point(|(_, start)| *start <= caret)
            .saturating_sub(1);
        (text_width(&self.text[lines[row].1..caret]), row)
    }
    pub fn caret_position(&self, width: u16) -> (u16, u16) {
        let (col, row) = self.position(&self.wrapped_lines(width));
        (col, row.min(u16::MAX as usize) as u16)
    }
    pub fn vertical(&mut self, width: u16, down: bool) {
        self.selection = None;
        let lines = self.wrapped_lines(width);
        let (col, row) = self.position(&lines);
        let target = if down {
            row + 1
        } else if row > 0 {
            row - 1
        } else {
            return;
        };
        let Some((text, start)) = lines.get(target) else {
            return;
        };
        let desired = match self.goal {
            Some((w, c, goal)) if w == width && c == self.caret => goal,
            _ => col,
        };
        let mut used = 0u16;
        self.caret = *start;
        for g in glyphs(text) {
            used = used.saturating_add(g.width);
            let next = start + g.offset + g.source.len();
            if used > desired || lines.get(target + 1).is_some_and(|(_, s)| *s == next) {
                break;
            }
            self.caret = next;
        }
        self.goal = Some((width, self.caret, desired));
    }
}

#[derive(Debug, Default, Clone)]
pub(crate) struct History {
    entries: std::collections::VecDeque<String>,
    saved: Option<(usize, TextEditor)>,
}
impl History {
    pub fn record(&mut self, text: &str) {
        self.saved = None;
        if self.entries.len() == 32 {
            self.entries.pop_front();
        }
        self.entries.push_back(text.into());
    }
    pub fn browse(&mut self, editor: &mut TextEditor, newer: bool) {
        let len = self.entries.len();
        if len == 0 || (newer && self.saved.is_none()) {
            return;
        }
        let (index, _) = self
            .saved
            .get_or_insert_with(|| (len, std::mem::take(editor)));
        if newer {
            *index += 1;
        } else if *index > 0 {
            *index -= 1;
        } else {
            return;
        }
        if *index == len {
            if let Some((_, original)) = self.saved.take() {
                *editor = original;
            }
        } else {
            *editor = TextEditor::new();
            editor.insert(&self.entries[*index]);
        }
    }
}
