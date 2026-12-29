pub mod collection;
pub mod grid;
pub mod keys;
pub mod layout;
pub mod node;
pub mod text;
pub mod theme;
pub mod view;

pub use grid::{Cell, Color, Grid, Rect, Style};
pub use keys::{InputEvent, Key, KeyKind, Mod};
pub use layout::{shell_split, Viewport};
pub use node::Node;
pub use theme::{greenscreen, monochrome, Role, Theme};
pub use view::{Slot, View};

#[derive(Debug, thiserror::Error)]
pub enum UiError {
    #[error("duplicate registration id `{0}`")]
    DuplicateId(String),
    #[error("missing slot `{0}`")]
    MissingSlot(String),
    #[error("missing role `{0}`")]
    MissingRole(String),
}
