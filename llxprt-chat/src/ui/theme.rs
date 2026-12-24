use crate::ui::grid::{Color, Style};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Role {
    Background,
    Text,
    Accent,
    Selection,
    SelectionText,
    Error,
    Dim,
    Border,
    Cursor,
}

#[derive(Debug, Clone)]
pub struct Theme {
    pub id: String,
    pub name: String,
    pub roles: BTreeMap<Role, Style>,
}

impl Theme {
    pub fn role(&self, role: Role) -> Style {
        *self
            .roles
            .get(&role)
            .expect("theme missing registered role")
    }
    pub fn text(&self) -> Style {
        self.role(Role::Text)
    }
    pub fn accent(&self) -> Style {
        self.role(Role::Accent)
    }
    pub fn error(&self) -> Style {
        self.role(Role::Error)
    }
    pub fn selection(&self) -> Style {
        self.role(Role::Selection)
    }
    pub fn selection_text(&self) -> Style {
        self.role(Role::SelectionText)
    }
    pub fn dim(&self) -> Style {
        self.role(Role::Dim)
    }
    pub fn background(&self) -> Style {
        self.role(Role::Background)
    }
}

pub fn greenscreen() -> Theme {
    let mut roles = BTreeMap::new();
    roles.insert(
        Role::Background,
        Style::new(Color::MutedGreen, Color::Black),
    );
    roles.insert(Role::Text, Style::new(Color::MutedGreen, Color::Black));
    roles.insert(Role::Accent, Style::new(Color::BrightGreen, Color::Black));
    roles.insert(
        Role::Selection,
        Style::new(Color::BrightGreen, Color::Black),
    );
    roles.insert(
        Role::SelectionText,
        Style::new(Color::Black, Color::BrightGreen),
    );
    roles.insert(Role::Error, Style::new(Color::BrightGreen, Color::Black));
    roles.insert(Role::Dim, Style::new(Color::MutedGreen, Color::Black));
    roles.insert(Role::Border, Style::new(Color::MutedGreen, Color::Black));
    roles.insert(Role::Cursor, Style::new(Color::Black, Color::BrightGreen));
    // Error uses bright green on black in the greenscreen mockup, with bold
    // so failure text remains distinguishable without a second hue.
    roles.get_mut(&Role::Error).expect("error role").bold = true;
    roles.get_mut(&Role::Dim).expect("dim role").dim = true;
    Theme {
        id: "greenscreen".to_string(),
        name: "Green Screen".to_string(),
        roles,
    }
}

pub fn monochrome() -> Theme {
    let mut roles = BTreeMap::new();
    for role in [
        Role::Background,
        Role::Text,
        Role::Accent,
        Role::Selection,
        Role::Error,
        Role::Dim,
        Role::Border,
        Role::Cursor,
    ] {
        roles.insert(role, Style::new(Color::White, Color::Black));
    }
    roles.insert(Role::SelectionText, Style::new(Color::Black, Color::White));
    roles.get_mut(&Role::Error).expect("error role").bold = true;
    roles.get_mut(&Role::Dim).expect("dim role").dim = true;
    Theme {
        id: "mono".to_string(),
        name: "Monochrome".to_string(),
        roles,
    }
}
