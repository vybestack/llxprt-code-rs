use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Mod(pub u8);
impl Mod {
    pub const NONE: Mod = Mod(0);
    pub const CTRL: Mod = Mod(1);
    pub const ALT: Mod = Mod(2);
    pub const SHIFT: Mod = Mod(4);
    pub fn contains(self, other: Mod) -> bool {
        self.0 & other.0 != 0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyKind {
    Char(char),
    Enter,
    Backspace,
    Delete,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    PageUp,
    PageDown,
    Tab,
    BackTab,
    Escape,
    Insert,
    F(u8),
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Key {
    pub kind: KeyKind,
    pub mods: Mod,
}

impl Key {
    pub fn char(c: char) -> Self {
        Self {
            kind: KeyKind::Char(c),
            mods: Mod::NONE,
        }
    }
    pub fn ctrl(c: char) -> Self {
        Self {
            kind: KeyKind::Char(c),
            mods: Mod::CTRL,
        }
    }
    pub fn plain(kind: KeyKind) -> Self {
        Self {
            kind,
            mods: Mod::NONE,
        }
    }
    pub fn with_mods(kind: KeyKind, mods: Mod) -> Self {
        Self { kind, mods }
    }
    pub fn is_ctrl(&self, c: char) -> bool {
        self.mods.contains(Mod::CTRL) && self.kind == KeyKind::Char(c)
    }
    pub fn is_plain(&self, kind: KeyKind) -> bool {
        self.mods == Mod::NONE && self.kind == kind
    }
    pub fn describe(&self) -> String {
        let mut s = String::new();
        if self.mods.contains(Mod::CTRL) {
            s.push_str("Ctrl+");
        }
        if self.mods.contains(Mod::ALT) {
            s.push_str("Alt+");
        }
        if self.mods.contains(Mod::SHIFT) {
            s.push_str("Shift+");
        }
        match self.kind {
            KeyKind::Char(' ') => s.push_str("Space"),
            // Chords are conventionally written with a capital.
            KeyKind::Char(c) if self.mods != Mod::NONE => s.push(c.to_ascii_uppercase()),
            KeyKind::Char(c) => s.push(c),
            KeyKind::Enter => s.push_str("Enter"),
            KeyKind::Backspace => s.push_str("Backspace"),
            KeyKind::Delete => s.push_str("Delete"),
            KeyKind::Up => s.push_str("Up"),
            KeyKind::Down => s.push_str("Down"),
            KeyKind::Left => s.push_str("Left"),
            KeyKind::Right => s.push_str("Right"),
            KeyKind::Home => s.push_str("Home"),
            KeyKind::End => s.push_str("End"),
            KeyKind::PageUp => s.push_str("PageUp"),
            KeyKind::PageDown => s.push_str("PageDown"),
            KeyKind::Tab => s.push_str("Tab"),
            KeyKind::BackTab => s.push_str("Shift+Tab"),
            KeyKind::Escape => s.push_str("Esc"),
            KeyKind::Insert => s.push_str("Insert"),
            KeyKind::F(n) => {
                s.push('F');
                s.push_str(&n.to_string());
            }
            KeyKind::Unknown => s.push_str("Unknown"),
        }
        s
    }
}

/// A chord as written in bindings, such as `Ctrl+Alt+Q` or `F4`.
impl std::str::FromStr for Key {
    type Err = String;

    fn from_str(chord: &str) -> Result<Self, String> {
        let bad = || format!("unknown key `{chord}`");
        let mut parts: Vec<&str> = chord.split('+').collect();
        let name = parts.pop().ok_or_else(bad)?;
        let mut mods = Mod::NONE;
        for part in parts {
            let value = match part {
                "Ctrl" => Mod::CTRL,
                "Alt" => Mod::ALT,
                "Shift" => Mod::SHIFT,
                _ => return Err(bad()),
            };
            mods = Mod(mods.0 | value.0);
        }
        let kind = match name {
            "Enter" => KeyKind::Enter,
            "Backspace" => KeyKind::Backspace,
            "Delete" => KeyKind::Delete,
            "Up" => KeyKind::Up,
            "Down" => KeyKind::Down,
            "Left" => KeyKind::Left,
            "Right" => KeyKind::Right,
            "Home" => KeyKind::Home,
            "End" => KeyKind::End,
            "PageUp" => KeyKind::PageUp,
            "PageDown" => KeyKind::PageDown,
            "Tab" => KeyKind::Tab,
            "Esc" => KeyKind::Escape,
            "Insert" => KeyKind::Insert,
            "Space" => KeyKind::Char(' '),
            _ => {
                let number = name.strip_prefix('F').and_then(|n| n.parse::<u8>().ok());
                match number {
                    Some(n @ 1..=12) => KeyKind::F(n),
                    _ => {
                        let mut chars = name.chars();
                        match (chars.next(), chars.next()) {
                            (Some(c), None) => KeyKind::Char(c.to_ascii_lowercase()),
                            _ => return Err(bad()),
                        }
                    }
                }
            }
        };
        Ok(Self { kind, mods })
    }
}

impl fmt::Display for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.describe())
    }
}

/// Shift+Enter: terminals that fold Shift+Enter into Enter are handled by
/// the host binding an explicit newline action; this distinct key is what
/// the parser produces when the terminal reports it.
impl Key {
    pub fn enter_with_shift() -> Self {
        Self {
            kind: KeyKind::Enter,
            mods: Mod::SHIFT,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputEvent {
    Key(Key),
    Paste(String),
    /// A paste over the size limit, discarded whole.
    PasteRejected {
        bytes: usize,
    },
    Resize(u16, u16),
    Tick,
    Wheel {
        up: bool,
    },
    Pointer {
        x: u16,
        y: u16,
        pressed: bool,
    },
}
