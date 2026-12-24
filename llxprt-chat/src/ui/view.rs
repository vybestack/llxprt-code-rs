use crate::ui::grid::Rect;
use crate::ui::node::Node;
use crate::ui::theme::Theme;
use std::marker::PhantomData;

/// A named, typed slot in the shell. `Slot<T>` is bound to a `View<T>`
/// before any type erasure, so a view can only ever be given data of its
/// declared type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Slot<T> {
    pub name: &'static str,
    _marker: PhantomData<fn() -> T>,
}

impl<T> Slot<T> {
    pub const fn new(name: &'static str) -> Self {
        Slot {
            name,
            _marker: PhantomData,
        }
    }
}

pub trait View<T> {
    fn render(&self, data: &T, area: Rect, theme: &Theme) -> Node;
    /// Rows the renderer would produce for `data` in `area`. Measured
    /// paging uses this, not a second layout pass in the control.
    fn measured_rows(&self, data: &T, area: Rect, theme: &Theme) -> Vec<String>;
}

pub trait ViewExt<T>: View<T> {
    fn render_rows(&self, data: &T, area: Rect, theme: &Theme) -> Vec<String> {
        self.measured_rows(data, area, theme)
    }
}
impl<T, V: View<T>> ViewExt<T> for V {}
