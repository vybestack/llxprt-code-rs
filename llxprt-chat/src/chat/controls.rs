use crate::ui::grid::Rect;
use crate::ui::layout::Viewport;
use crate::ui::node::Node;
use crate::ui::theme::Theme;
use crate::ui::view::{Slot, View};
use std::collections::HashSet;

/// One row of a picker. `id` is stable across refreshes; selection is
/// tracked by id, not by position.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub id: String,
    pub label: String,
    pub hint: String,
    pub enabled: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoadState {
    Ready,
    Loading,
    Failed,
}

#[derive(Debug, Clone)]
pub struct PickerData {
    pub title: String,
    pub rows: Vec<Row>,
    pub selected_id: Option<String>,
    pub show_other_sessions: bool,
    pub query: String,
    pub load: LoadState,
    pub error: Option<String>,
}

impl PickerData {
    pub fn new(title: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            rows: Vec::new(),
            selected_id: None,
            show_other_sessions: false,
            query: String::new(),
            load: LoadState::Ready,
            error: None,
        }
    }
    pub fn filtered(&self) -> Vec<&Row> {
        let q = self.query.to_lowercase();
        self.rows
            .iter()
            .filter(|r| {
                self.title != "Sessions"
                    || r.id == ":others"
                    || self.show_other_sessions == r.hint.starts_with("Unavailable:")
            })
            .filter(|r| {
                q.is_empty()
                    || (self.title == "Sessions" && r.id.to_lowercase().contains(&q))
                    || r.label.to_lowercase().contains(&q)
            })
            .collect()
    }
    pub fn selected_index(&self) -> Option<usize> {
        self.filtered()
            .iter()
            .position(|r| Some(&r.id) == self.selected_id.as_ref())
    }
    pub fn refresh(&mut self, rows: Vec<Row>) {
        self.rows = rows;
        self.sync_selection();
    }
    /// Keep the selected row if it is still visible after editing the
    /// filter or replacing the rows. Otherwise focus the first match.
    pub(super) fn sync_selection(&mut self) {
        let visible = self.filtered();
        if visible.is_empty() {
            self.selected_id = None;
            return;
        }
        if !visible
            .iter()
            .any(|r| Some(&r.id) == self.selected_id.as_ref())
        {
            self.selected_id = Some(visible.first().expect("non-empty").id.clone());
        }
    }
    pub fn move_down(&mut self) {
        let visible = self.filtered();
        if visible.is_empty() {
            return;
        }
        let next = self
            .selected_index()
            .map(|i| (i + 1).min(visible.len() - 1))
            .unwrap_or(0);
        self.selected_id = Some(visible[next].id.clone());
    }
    pub fn move_up(&mut self) {
        let visible = self.filtered();
        if visible.is_empty() {
            return;
        }
        let next = self
            .selected_index()
            .map(|i| i.saturating_sub(1))
            .unwrap_or(0);
        self.selected_id = Some(visible[next].id.clone());
    }
    pub fn page_down(&mut self, page_rows: usize) {
        let visible = self.filtered();
        if visible.is_empty() {
            return;
        }
        let next = self
            .selected_index()
            .map(|i| (i + page_rows).min(visible.len() - 1))
            .unwrap_or(0);
        self.selected_id = Some(visible[next].id.clone());
    }
    pub fn page_up(&mut self, page_rows: usize) {
        let visible = self.filtered();
        if visible.is_empty() {
            return;
        }
        let next = self
            .selected_index()
            .map(|i| i.saturating_sub(page_rows))
            .unwrap_or(0);
        self.selected_id = Some(visible[next].id.clone());
    }
    pub fn can_activate(&self) -> bool {
        self.load == LoadState::Ready
            && self
                .filtered()
                .iter()
                .any(|row| row.enabled && Some(&row.id) == self.selected_id.as_ref())
    }
}

pub struct PickerView;

impl View<PickerData> for PickerView {
    fn render(&self, data: &PickerData, area: Rect, theme: &Theme) -> Node {
        let mut nodes = Vec::new();
        nodes.push(Node::text(
            area.x,
            area.y,
            data.title.clone(),
            theme.accent(),
            area.width,
        ));
        let qy = area.y.saturating_add(1);
        if qy < area.bottom() {
            nodes.push(Node::text(
                area.x,
                qy,
                format!("> {}", data.query),
                theme.text(),
                area.width,
            ));
        }
        let body_y = area.y.saturating_add(2);
        let body_h = area.bottom().saturating_sub(body_y);
        let vp = Viewport::new(data.filtered().len(), body_h.saturating_add(1));
        let first = data
            .selected_index()
            .map(|i| i.saturating_sub(vp.page_rows.saturating_sub(1)))
            .unwrap_or(0);
        let mut row_idx = 0usize;
        for (i, row) in data.filtered().iter().enumerate() {
            if i < first {
                continue;
            }
            let y = body_y.saturating_add(row_idx as u16);
            if y >= area.bottom() {
                break;
            }
            let selected = data.selected_id.as_deref() == Some(row.id.as_str());
            let style = if selected {
                theme.selection_text()
            } else if row.enabled {
                theme.text()
            } else {
                theme.dim()
            };
            let marker = if selected { "> " } else { "  " };
            nodes.push(Node::text(
                area.x,
                y,
                format!("{}{} {}", marker, row.label, row.hint),
                style,
                area.width,
            ));
            row_idx += 1;
        }
        if let Some(err) = &data.error {
            let y = area.bottom().saturating_sub(1);
            nodes.push(Node::text(
                area.x,
                y,
                format!("Error: {err}"),
                theme.error(),
                area.width,
            ));
        }
        if data.load == LoadState::Loading {
            let y = area.bottom().saturating_sub(1);
            nodes.push(Node::text(area.x, y, "Loading...", theme.dim(), area.width));
        }
        Node::children(nodes)
    }

    fn measured_rows(&self, data: &PickerData, _area: Rect, _theme: &Theme) -> Vec<String> {
        data.filtered().iter().map(|r| r.label.clone()).collect()
    }
}

/// Multiline text editor state. Caret is a byte offset into the text;
/// movement is by char, wrapping handled at render. `paste_blocks`
/// records the inline markers in `text`; see `chat::compose`.
#[derive(Debug, Clone)]
pub struct TextEditor {
    pub text: String,
    pub caret: usize,
    pub selection: Option<(usize, usize)>,
    pub paste_blocks: Vec<crate::chat::compose::PasteBlock>,
}

impl TextEditor {
    pub fn new() -> Self {
        Self {
            text: String::new(),
            caret: 0,
            selection: None,
            paste_blocks: Vec::new(),
        }
    }
    pub(crate) fn char_boundary_before(&self, pos: usize) -> usize {
        let mut i = pos.min(self.text.len());
        while i > 0 && !self.text.is_char_boundary(i) {
            i -= 1;
        }
        i
    }
    fn char_boundary_after(&self, pos: usize) -> usize {
        let mut i = pos.min(self.text.len());
        while i < self.text.len() && !self.text.is_char_boundary(i) {
            i += 1;
        }
        i
    }
    /// Drop blocks whose marker intersects the edited range and shift
    /// the rest. Deleting a marker deletes its body by construction:
    /// the body only lives in the block record.
    fn drop_intersecting(&mut self, lo: usize, hi: usize, inserted_len: usize) {
        let delta = inserted_len as isize - (hi - lo) as isize;
        self.paste_blocks.retain_mut(|b| {
            let m_end = b.marker_start + b.marker_len();
            if b.marker_start < hi && m_end > lo {
                return false;
            }
            if b.marker_start >= hi {
                b.marker_start = (b.marker_start as isize + delta).max(0) as usize;
            }
            true
        });
    }
    pub fn insert(&mut self, s: &str) {
        if let Some((a, b)) = self.selection.take() {
            let (lo, hi) = (a.min(b), a.max(b));
            self.drop_intersecting(lo, hi, s.len());
            self.text.replace_range(lo..hi, s);
            self.caret = lo + s.len();
        } else {
            let at = self.char_boundary_before(self.caret);
            self.text.insert_str(at, s);
            self.drop_intersecting(at, at, s.len());
            self.caret = at + s.len();
        }
    }
    /// Delete one char forward. A marker at the caret is removed
    /// whole, body included.
    pub fn delete(&mut self) {
        if let Some((a, b)) = self.selection.take() {
            let (lo, hi) = (a.min(b), a.max(b));
            self.drop_intersecting(lo, hi, 0);
            self.text.replace_range(lo..hi, "");
            self.caret = lo;
            return;
        }
        if self.caret >= self.text.len() {
            return;
        }
        if let Some(b) = self
            .paste_blocks
            .iter()
            .find(|b| b.marker_start == self.caret)
            .cloned()
        {
            let end = (b.marker_start + b.marker_len()).min(self.text.len());
            self.drop_intersecting(b.marker_start, end, 0);
            self.text.replace_range(b.marker_start..end, "");
            return;
        }
        let next = self.char_boundary_after(self.caret);
        self.drop_intersecting(self.caret, next, 0);
        self.text.replace_range(self.caret..next, "");
    }
    pub fn insert_newline(&mut self) {
        self.insert("\n");
    }
    pub fn backspace(&mut self) {
        if let Some((a, b)) = self.selection.take() {
            let (lo, hi) = (a.min(b), a.max(b));
            self.drop_intersecting(lo, hi, 0);
            self.text.replace_range(lo..hi, "");
            self.caret = lo;
            return;
        }
        if self.caret == 0 {
            return;
        }
        if let Some(b) = self
            .paste_blocks
            .iter()
            .find(|b| (b.marker_start + b.marker_len()) == self.caret)
            .cloned()
        {
            self.drop_intersecting(b.marker_start, self.caret, 0);
            self.text.replace_range(b.marker_start..self.caret, "");
            self.caret = b.marker_start;
            return;
        }
        let prev = self.char_boundary_before(self.caret.saturating_sub(1));
        let cur = self.char_boundary_before(self.caret);
        self.drop_intersecting(prev, cur, 0);
        self.text.replace_range(prev..cur, "");
        self.caret = prev;
    }
    pub fn left(&mut self) {
        self.caret = self.char_boundary_before(self.caret.saturating_sub(1));
        self.selection = None;
    }
    pub fn right(&mut self) {
        self.caret = self.char_boundary_after(self.caret);
        self.selection = None;
    }
    pub fn up(&mut self) {
        let before = &self.text[..self.char_boundary_before(self.caret)];
        if let Some(idx) = before.rfind('\n') {
            let col = self.caret - idx - 1;
            let prev_start = before[..idx].rfind('\n').map(|i| i + 1).unwrap_or(0);
            let target = (prev_start + col).min(idx);
            self.caret = self.char_boundary_before(target);
        }
    }
    pub fn down(&mut self) {
        let after = &self.text[self.char_boundary_before(self.caret)..];
        if let Some(idx) = after.find('\n') {
            let next_line = &after[idx + 1..];
            let line_len = next_line.find('\n').unwrap_or(next_line.len());
            let cur_col = self.caret
                - self.text[..self.caret]
                    .rfind('\n')
                    .map(|i| i + 1)
                    .unwrap_or(0);
            let target = self.caret - cur_col + idx + 1 + cur_col.min(line_len);
            self.caret = self.char_boundary_before(target.min(self.text.len()));
        }
    }
    pub fn home(&mut self) {
        self.caret = self.text[..self.caret]
            .rfind('\n')
            .map(|i| i + 1)
            .unwrap_or(0);
    }
    pub fn end(&mut self) {
        let rest = &self.text[self.caret..];
        self.caret += rest.find('\n').unwrap_or(rest.len());
    }
    pub fn select_all(&mut self) {
        self.selection = Some((0, self.text.len()));
        self.caret = self.text.len();
    }
    /// Visual lines after wrapping at `width`. Returns (line_text, byte_start).
    pub fn wrapped_lines(&self, width: u16) -> Vec<(String, usize)> {
        let mut out = Vec::new();
        for (seg_start, segment) in self.text.split_inclusive('\n').scan(0usize, |off, seg| {
            let start = *off;
            *off += seg.len();
            Some((start, seg.trim_end_matches('\n')))
        }) {
            if segment.is_empty() && seg_start == self.text.len() {
                out.push((String::new(), seg_start));
                continue;
            }
            let mut cur = String::new();
            let mut cur_start = seg_start;
            let mut cur_len: u16 = 0;
            for glyph in crate::ui::text::glyphs(segment) {
                let (bi, w) = (glyph.offset, glyph.width);
                if cur_len > 0 && cur_len + w > width {
                    out.push((std::mem::take(&mut cur), cur_start));
                    cur_start = seg_start + bi;
                    cur_len = 0;
                }
                cur.push_str(glyph.source);
                cur_len += w;
            }
            if !cur.is_empty() || out.is_empty() {
                out.push((cur, cur_start));
            }
        }
        if self.text.ends_with('\n') {
            out.push((String::new(), self.text.len()));
        }
        out
    }
    pub fn caret_position(&self, width: u16) -> (u16, u16) {
        let mut row: u16 = 0;
        let mut col: u16 = 0;
        for (line, start) in self.wrapped_lines(width) {
            let end = start + line.len();
            if self.caret <= end {
                col = crate::ui::grid::text_width(
                    &line[..self.caret.saturating_sub(start).min(line.len())],
                );
                return (col, row);
            }
            row += 1;
        }
        (col, row)
    }
}

impl Default for TextEditor {
    fn default() -> Self {
        Self::new()
    }
}

/// A typed field: a name, a value, and a validator. Forms own an
/// ordered list of fields; focus moves between them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Field {
    pub id: String,
    pub label: String,
    pub value: String,
    pub required: bool,
    pub max_len: usize,
}

impl Field {
    pub fn validate(&self) -> Result<(), String> {
        if self.required && self.value.trim().is_empty() {
            return Err(format!("{} is required", self.label));
        }
        if self.value.chars().count() > self.max_len {
            return Err(format!(
                "{} exceeds {} characters",
                self.label, self.max_len
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct Form {
    pub fields: Vec<Field>,
    pub focus: usize,
    pub errors: Vec<(String, String)>,
}

impl Form {
    pub fn new(fields: Vec<Field>) -> Self {
        Self {
            fields,
            focus: 0,
            errors: Vec::new(),
        }
    }
    pub fn current(&mut self) -> &mut Field {
        let idx = self.focus.min(self.fields.len().saturating_sub(1));
        &mut self.fields[idx]
    }
    pub fn next(&mut self) {
        if !self.fields.is_empty() {
            self.focus = (self.focus + 1).min(self.fields.len() - 1);
        }
    }
    pub fn prev(&mut self) {
        self.focus = self.focus.saturating_sub(1);
    }
    pub fn validate(&mut self) -> bool {
        self.errors.clear();
        for f in &self.fields {
            if let Err(e) = f.validate() {
                self.errors.push((f.id.clone(), e));
            }
        }
        if let Some((id, _)) = self.errors.first() {
            if let Some(idx) = self.fields.iter().position(|f| &f.id == id) {
                self.focus = idx;
            }
        }
        self.errors.is_empty()
    }
}

#[derive(Debug, Clone)]
pub struct Disclosure {
    pub label: String,
    pub body: Vec<String>,
    pub expanded: bool,
}

impl Disclosure {
    pub fn new(label: impl Into<String>, body: Vec<String>) -> Self {
        Self {
            label: label.into(),
            body,
            expanded: false,
        }
    }
    pub fn toggle(&mut self) {
        self.expanded = !self.expanded;
    }
    pub fn rows(&self) -> Vec<String> {
        if self.expanded {
            let mut rows = vec![format!("▾ {}", self.label)];
            rows.extend(self.body.iter().cloned());
            rows
        } else {
            vec![format!("▸ {}", self.label)]
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Button {
    pub label: String,
    pub enabled: bool,
    pub focused: bool,
}

#[derive(Debug, Clone)]
pub struct Confirmation {
    pub title: String,
    pub message: String,
    pub confirm_label: String,
    pub cancel_label: String,
    pub focus_confirm: bool,
}

impl Confirmation {
    pub fn new(title: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            message: message.into(),
            confirm_label: "Confirm".to_string(),
            cancel_label: "Cancel".to_string(),
            focus_confirm: false,
        }
    }
    pub fn toggle_focus(&mut self) {
        self.focus_confirm = !self.focus_confirm;
    }
}

pub fn render_buttons(buttons: &[Button], area: Rect, theme: &Theme) -> Node {
    let mut nodes = Vec::new();
    let mut x = area.x;
    for b in buttons {
        let style = if b.focused {
            theme.selection_text()
        } else if b.enabled {
            theme.accent()
        } else {
            theme.dim()
        };
        let label = if b.enabled {
            b.label.clone()
        } else {
            format!("[{}]", b.label)
        };
        let w = crate::ui::grid::text_width(&label);
        if x + w > area.right() {
            break;
        }
        nodes.push(Node::text(x, area.y, label, style, w));
        x += w + 2;
    }
    Node::children(nodes)
}

pub fn render_disclosure(d: &Disclosure, area: Rect, theme: &Theme) -> Node {
    let mut nodes = Vec::new();
    for (i, row) in d.rows().iter().enumerate() {
        let y = area.y + i as u16;
        if y >= area.bottom() {
            break;
        }
        nodes.push(Node::text(area.x, y, row.clone(), theme.text(), area.width));
    }
    Node::children(nodes)
}

pub struct TextEditorView;
pub struct DisclosureView;
pub struct ConfirmationView;

impl View<TextEditor> for TextEditorView {
    fn render(&self, data: &TextEditor, area: Rect, theme: &Theme) -> Node {
        let mut nodes = Vec::new();
        let lines = data.wrapped_lines(area.width);
        for (i, (line, _)) in lines.iter().enumerate() {
            let y = area.y + i as u16;
            if y >= area.bottom() {
                break;
            }
            nodes.push(Node::text(
                area.x,
                y,
                line.clone(),
                theme.text(),
                area.width,
            ));
        }
        Node::children(nodes)
    }
    fn measured_rows(&self, data: &TextEditor, area: Rect, _theme: &Theme) -> Vec<String> {
        data.wrapped_lines(area.width)
            .into_iter()
            .map(|(l, _)| l)
            .collect()
    }
}

impl View<Disclosure> for DisclosureView {
    fn render(&self, data: &Disclosure, area: Rect, theme: &Theme) -> Node {
        render_disclosure(data, area, theme)
    }
    fn measured_rows(&self, data: &Disclosure, _area: Rect, _theme: &Theme) -> Vec<String> {
        data.rows()
    }
}

impl View<Confirmation> for ConfirmationView {
    fn render(&self, data: &Confirmation, area: Rect, theme: &Theme) -> Node {
        let mut nodes = vec![
            Node::text(
                area.x,
                area.y,
                data.title.clone(),
                theme.accent(),
                area.width,
            ),
            Node::text(
                area.x,
                area.y + 1,
                data.message.clone(),
                theme.text(),
                area.width,
            ),
        ];
        let buttons = vec![
            Button {
                label: data.cancel_label.clone(),
                enabled: true,
                focused: !data.focus_confirm,
            },
            Button {
                label: data.confirm_label.clone(),
                enabled: true,
                focused: data.focus_confirm,
            },
        ];
        let btn_node = render_buttons(
            &buttons,
            Rect::new(area.x, area.y + 2, area.width, 1),
            theme,
        );
        nodes.push(btn_node);
        Node::children(nodes)
    }
    fn measured_rows(&self, data: &Confirmation, _area: Rect, _theme: &Theme) -> Vec<String> {
        vec![data.title.clone(), data.message.clone()]
    }
}

pub fn editor_slot() -> Slot<TextEditor> {
    Slot::new("editor")
}
pub fn picker_slot() -> Slot<PickerData> {
    Slot::new("picker")
}

pub fn unique_ids(rows: &[Row]) -> bool {
    let mut seen = HashSet::new();
    rows.iter().all(|r| seen.insert(r.id.clone()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picker_keeps_selection_on_refresh_and_clamps_when_removed() {
        let mut p = PickerData::new("Sessions");
        p.refresh(vec![
            Row {
                id: "a".into(),
                label: "A".into(),
                hint: String::new(),
                enabled: true,
            },
            Row {
                id: "b".into(),
                label: "B".into(),
                hint: String::new(),
                enabled: true,
            },
            Row {
                id: "c".into(),
                label: "C".into(),
                hint: String::new(),
                enabled: true,
            },
        ]);
        p.move_down();
        assert_eq!(p.selected_id.as_deref(), Some("b"));
        p.refresh(vec![
            Row {
                id: "a".into(),
                label: "A".into(),
                hint: String::new(),
                enabled: true,
            },
            Row {
                id: "b".into(),
                label: "B".into(),
                hint: String::new(),
                enabled: true,
            },
            Row {
                id: "c".into(),
                label: "C".into(),
                hint: String::new(),
                enabled: true,
            },
        ]);
        assert_eq!(p.selected_id.as_deref(), Some("b"));
        p.refresh(vec![Row {
            id: "a".into(),
            label: "A".into(),
            hint: String::new(),
            enabled: true,
        }]);
        assert_eq!(p.selected_id.as_deref(), Some("a"));
    }

    #[test]
    fn picker_activation_disabled_while_loading_and_retains_query_on_failure() {
        let mut p = PickerData::new("Sessions");
        p.query = "sess".to_string();
        p.load = LoadState::Loading;
        assert!(!p.can_activate());
        p.load = LoadState::Failed;
        p.error = Some("boom".to_string());
        assert_eq!(p.query, "sess");
        assert!(!p.can_activate());
    }

    #[test]
    fn editor_backspace_and_caret() {
        let mut e = TextEditor::new();
        e.insert("ab");
        e.left();
        assert_eq!(e.caret, 1);
        e.backspace();
        assert_eq!(e.text, "b");
    }
}
