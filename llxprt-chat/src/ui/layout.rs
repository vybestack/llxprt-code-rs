use crate::ui::grid::Rect;

/// Measured viewport: one page of rows for a given height, shared by every
/// list-like control. Paging always moves by the number of rows the
/// renderer actually laid out, never by a fixed constant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Viewport {
    pub first: usize,
    pub page_rows: usize,
    pub total: usize,
}

impl Viewport {
    pub fn new(total: usize, height: u16) -> Self {
        let page_rows = height.saturating_sub(1).max(1) as usize;
        Self {
            first: 0,
            page_rows,
            total,
        }
    }
    pub fn with_total(mut self, total: usize) -> Self {
        self.total = total;
        self.clamp();
        self
    }
    pub fn max_first(&self) -> usize {
        self.total
            .saturating_sub(self.page_rows.min(self.total.max(1)))
    }
    pub fn clamp(&mut self) {
        let max = self.total.saturating_sub(1.min(self.total));
        if self.first > max {
            self.first = max;
        }
        if self.total == 0 {
            self.first = 0;
        }
    }
    pub fn page_down(&mut self) {
        self.first = (self.first + self.page_rows).min(self.total.saturating_sub(1));
        if self.total > 0 && self.first >= self.total {
            self.first = self.total - 1;
        }
        self.clamp();
    }
    pub fn page_up(&mut self) {
        self.first = self.first.saturating_sub(self.page_rows);
    }
    pub fn down(&mut self) {
        if self.first + 1 < self.total {
            self.first += 1;
        }
    }
    pub fn up(&mut self) {
        self.first = self.first.saturating_sub(1);
    }
    pub fn visible_end(&self) -> usize {
        (self.first + self.page_rows).min(self.total)
    }
    pub fn visible(&self) -> std::ops::Range<usize> {
        self.first..self.visible_end()
    }
    pub fn ensure_visible(&mut self, index: usize) {
        if index < self.first {
            self.first = index;
        } else if index >= self.visible_end() {
            self.first = index.saturating_sub(self.page_rows.saturating_sub(1));
        }
        self.clamp();
    }
}

/// Vertical split: reserves `fixed` rows from the bottom (status) and the
/// top (title), leaving the body in between. Degenerate heights reserve
/// only the title, then the composer, so the prompt is never lost.
pub fn shell_split(area: Rect, composer_rows: u16, status_rows: u16) -> (Rect, Rect, Rect) {
    let h = area.height;
    let title = Rect::new(area.x, area.y, area.width, 1.min(h));
    let rest_h = h.saturating_sub(title.height);
    let composer_h = composer_rows.min(rest_h);
    let status_h = status_rows.min(rest_h.saturating_sub(composer_h));
    let body_h = rest_h.saturating_sub(composer_h).saturating_sub(status_h);
    let body = Rect::new(area.x, title.bottom(), area.width, body_h);
    let composer = Rect::new(area.x, body.bottom(), area.width, composer_h);
    let status = Rect::new(area.x, composer.bottom(), area.width, status_h);
    (body, composer, status)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_down_moves_by_measured_rows() {
        let mut vp = Viewport::new(10, 5);
        assert_eq!(vp.page_rows, 4);
        vp.page_down();
        assert_eq!(vp.first, 4);
        vp.page_down();
        assert_eq!(vp.first, 8);
        vp.page_up();
        assert_eq!(vp.first, 4);
    }

    #[test]
    fn tiny_height_keeps_composer() {
        let (body, composer, status) = shell_split(Rect::full(40, 3), 3, 1);
        assert!(composer.height >= 1);
        assert_eq!(body.bottom() + composer.height + status.height, 3);
    }
}
