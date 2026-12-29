//! Global key bindings. Each can be moved to another key at launch for
//! the chords a desktop, terminal or multiplexer takes for itself.

use super::reduce_terminal::TerminalAction;
use super::reducer::Action;
use crate::ui::keys::{Key, KeyKind, Mod};

#[derive(Debug, Clone)]
pub struct Binding {
    pub id: &'static str,
    pub label: &'static str,
    pub keys: Vec<Key>,
    pub action: Action,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BindError {
    #[error("`{0}` is not ID=KEY")]
    Syntax(String),
    #[error("{0}")]
    Key(String),
    #[error("no binding is named `{0}`")]
    Unknown(String),
    #[error("{0} would stop that key from typing; use Ctrl, Alt or a function key")]
    Plain(Key),
    #[error("Ctrl+C is reserved for quitting")]
    Reserved,
    #[error("{0} cannot be told apart from {1}: terminals send the same byte")]
    Unsendable(Key, &'static str),
    #[error("{key} is bound to both `{first}` and `{second}`")]
    Conflict {
        key: Key,
        first: &'static str,
        second: &'static str,
    },
}

#[derive(Debug, Clone)]
pub struct Bindings(Vec<Binding>);

fn entry(id: &'static str, label: &'static str, keys: &[Key], action: Action) -> Binding {
    Binding {
        id,
        label,
        keys: keys.to_vec(),
        action,
    }
}

/// Keys for composing and reading.
fn chat_bindings() -> Vec<Binding> {
    let ctrl = Key::ctrl;
    let with = Key::with_mods;
    let enter = |mods| with(KeyKind::Enter, mods);
    let pause = with(KeyKind::Char('q'), Mod(Mod::CTRL.0 | Mod::ALT.0));
    vec![
        entry(
            "cancel-turn",
            "Cancel turn",
            &[Key::plain(KeyKind::Escape)],
            Action::CancelTurn,
        ),
        entry("projects", "Projects", &[ctrl('b')], Action::Projects),
        entry(
            "palette",
            "Find an action",
            &[ctrl('k')],
            Action::OpenPalette,
        ),
        entry(
            "newline",
            "New line",
            &[
                ctrl('j'),
                Key::enter_with_shift(),
                enter(Mod::ALT),
                enter(Mod::CTRL),
            ],
            Action::Newline,
        ),
        entry(
            "thinking",
            "Thinking display",
            &[ctrl('t')],
            Action::ThinkingCycle,
        ),
        entry(
            "queue-show",
            "Toggle queue",
            &[ctrl('q')],
            Action::QueueToggle,
        ),
        entry(
            "queue-pause",
            "Pause queue",
            &[pause],
            Action::QueuePauseToggle,
        ),
        entry(
            "inspect-pastes",
            "Inspect pastes",
            &[ctrl('p')],
            Action::InspectPastes,
        ),
        entry(
            "previous-prompt",
            "Previous prompt",
            &[with(KeyKind::Char('p'), Mod::ALT)],
            Action::BrowsePrompt { newer: false },
        ),
        entry(
            "next-prompt",
            "Next prompt / restore draft",
            &[with(KeyKind::Char('n'), Mod::ALT)],
            Action::BrowsePrompt { newer: true },
        ),
        entry(
            "inspect-recall",
            "Inspect last prompt",
            &[
                with(KeyKind::Up, Mod::CTRL),
                with(KeyKind::Up, Mod::ALT),
                ctrl('r'),
            ],
            Action::InspectRecall,
        ),
        entry(
            "jump-top",
            "Jump to top",
            &[
                with(KeyKind::Home, Mod::CTRL),
                with(KeyKind::Home, Mod::ALT),
            ],
            Action::JumpTop,
        ),
        entry(
            "jump-latest",
            "Jump to latest",
            &[
                with(KeyKind::End, Mod::CTRL),
                with(KeyKind::Down, Mod::CTRL),
                with(KeyKind::End, Mod::ALT),
                with(KeyKind::Down, Mod::ALT),
            ],
            Action::JumpBottom,
        ),
    ]
}

/// Keys that concern the terminal itself.
fn terminal_bindings() -> Vec<Binding> {
    use TerminalAction as T;
    let ctrl = Key::ctrl;
    let function = |n| Key::plain(KeyKind::F(n));
    vec![
        entry(
            "safe-paste",
            "Safe paste",
            &[ctrl('v')],
            Action::Terminal(T::SafePaste),
        ),
        entry(
            "mouse",
            "Mouse capture",
            &[function(2)],
            Action::Terminal(T::ToggleMouse),
        ),
        entry(
            "copy-reply",
            "Copy reply",
            &[function(3)],
            Action::Terminal(T::CopySource),
        ),
        entry(
            "suspend",
            "Suspend",
            &[ctrl('z')],
            Action::Terminal(T::Suspend),
        ),
        entry(
            "redraw",
            "Redraw",
            &[ctrl('l')],
            Action::Terminal(T::Redraw),
        ),
    ]
}

impl Default for Bindings {
    fn default() -> Self {
        let mut bindings = chat_bindings();
        bindings.extend(terminal_bindings());
        Self(bindings)
    }
}

impl Bindings {
    pub fn action(&self, key: Key) -> Option<Action> {
        let found = self.0.iter().find(|b| b.keys.contains(&key))?;
        Some(found.action.clone())
    }

    /// The keys bound to `id`, for hints and help.
    pub fn keys(&self, id: &str) -> Option<String> {
        let found = self.0.iter().find(|b| b.id == id)?;
        let keys: Vec<String> = found.keys.iter().map(Key::describe).collect();
        Some(keys.join(", "))
    }

    /// Every binding, with the fixed keys of the composer.
    pub fn help(&self) -> String {
        let fixed = [
            crate::i18n::text("help.title"),
            crate::i18n::text("help.submit"),
            crate::i18n::text("help.quit"),
            crate::i18n::text("help.recall"),
            crate::i18n::text("help.read"),
            crate::i18n::text("help.close"),
        ];
        let bound = self.0.iter().map(|b| {
            let keys = self.keys(b.id).unwrap_or_default();
            format!(
                "{keys}  {}",
                crate::i18n::label(&format!("help.{}", b.id), b.label)
            )
        });
        let rows = fixed.iter().map(ToString::to_string).chain(bound);
        rows.collect::<Vec<_>>().join("\n")
    }

    /// Apply `ID=KEY` overrides, then check that no key has two uses.
    pub fn remap(&mut self, overrides: &[String]) -> Result<(), BindError> {
        for spec in overrides {
            let (id, chord) = spec
                .split_once('=')
                .ok_or_else(|| BindError::Syntax(spec.clone()))?;
            let key: Key = chord.parse().map_err(BindError::Key)?;
            let modified = key.mods.contains(Mod::CTRL) || key.mods.contains(Mod::ALT);
            if !modified && !matches!(key.kind, KeyKind::F(_)) {
                return Err(BindError::Plain(key));
            }
            if key.is_ctrl('c') {
                return Err(BindError::Reserved);
            }
            for (letter, twin) in [('h', "Backspace"), ('i', "Tab"), ('m', "Enter")] {
                if key.is_ctrl(letter) {
                    return Err(BindError::Unsendable(key, twin));
                }
            }
            let binding = self
                .0
                .iter_mut()
                .find(|b| b.id == id)
                .ok_or_else(|| BindError::Unknown(id.to_string()))?;
            binding.keys = vec![key];
        }
        for (i, first) in self.0.iter().enumerate() {
            for second in &self.0[i + 1..] {
                if let Some(key) = first.keys.iter().find(|k| second.keys.contains(k)) {
                    return Err(BindError::Conflict {
                        key: *key,
                        first: first.id,
                        second: second.id,
                    });
                }
            }
        }
        Ok(())
    }
}
