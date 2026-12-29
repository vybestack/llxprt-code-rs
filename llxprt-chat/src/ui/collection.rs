use super::{Key, KeyKind, Mod};
use crate::ui::grid::Rect;
use crate::ui::layout::Viewport;
use crate::ui::node::Node;
use crate::ui::theme::Theme;
use crate::ui::view::View;
use std::collections::BTreeSet;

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
    pub show_secondary: bool,
    pub secondary: BTreeSet<String>,
    pub always_visible: BTreeSet<String>,
    pub search_ids: bool,
    pub page_size: usize,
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
            show_secondary: false,
            secondary: BTreeSet::new(),
            always_visible: BTreeSet::new(),
            search_ids: false,
            page_size: 8,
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
                self.always_visible.contains(&r.id)
                    || self.show_secondary == self.secondary.contains(&r.id)
            })
            .filter(|r| {
                q.is_empty()
                    || (self.search_ids && r.id.to_lowercase().contains(&q))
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
    pub fn sync_selection(&mut self) {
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

impl PickerData {
    pub fn first_row(&self) -> usize {
        self.selected_index()
            .unwrap_or(0)
            .saturating_sub(self.page_size.saturating_sub(1))
    }
    pub fn point(&mut self, offset: usize) -> bool {
        let Some(row) = self.filtered().get(self.first_row() + offset).copied() else {
            return false;
        };
        self.selected_id = Some(row.id.clone());
        self.can_activate()
    }
    pub fn navigate(&mut self, key: Key) {
        if key.mods != Mod::NONE {
            return;
        }
        match key.kind {
            KeyKind::Down => self.move_down(),
            KeyKind::Up => self.move_up(),
            KeyKind::PageDown => self.page_down(self.page_size),
            KeyKind::PageUp => self.page_up(self.page_size),
            KeyKind::Home => self.page_up(usize::MAX),
            KeyKind::End => self.page_down(self.rows.len()),
            KeyKind::Char(c) if !c.is_control() && self.query.len() < 256 => {
                self.query.push(c);
                self.sync_selection();
            }
            KeyKind::Backspace => {
                self.query.pop();
                self.sync_selection();
            }
            _ => {}
        }
    }
}
