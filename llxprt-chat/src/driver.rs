use crate::chat::controls::Row;
use crate::chat::reducer::handle_event;
use crate::chat::state::{AppState, Effect};
use crate::host::registry::Registry;
use crate::terminal::MemoryTerminal;
use crate::ui::grid::Grid;
use crate::ui::keys::{InputEvent, Key, KeyKind, Mod};

/// Reproducible driver over the production reducer and renderer.
/// Normalised input, resize, clock (Tick) and completion events go
/// through the same `handle_event` / `reduce` path as the real
/// terminal. Frames carry frame numbers, cell text, styles and cursor.
pub struct Driver {
    pub state: AppState,
    pub registry: Registry,
    pub width: u16,
    pub height: u16,
    pub frame_no: u64,
    pub terminal: MemoryTerminal,
    pub effects: Vec<Effect>,
    pub last_frame: Grid,
}

impl Driver {
    pub fn new(registry: Registry, width: u16, height: u16) -> Self {
        let state = AppState::new(registry.themes.clone(), "fixture");
        Self {
            state,
            registry,
            width,
            height,
            frame_no: 0,
            terminal: MemoryTerminal::default(),
            effects: Vec::new(),
            last_frame: Grid::new(width, height, 0),
        }
    }

    fn render(&mut self) -> Grid {
        self.frame_no += 1;
        let grid = crate::screen::render(
            &mut self.state,
            &self.registry,
            self.width,
            self.height,
            self.frame_no,
        );
        self.terminal.draw(&grid);
        self.last_frame = grid.clone();
        grid
    }

    pub fn key(&mut self, key: Key) {
        let effects = handle_event(&mut self.state, &self.registry, InputEvent::Key(key));
        self.effects.extend(effects);
        let _ = self.render();
    }

    pub fn paste(&mut self, text: &str) {
        let _ = handle_event(
            &mut self.state,
            &self.registry,
            InputEvent::Paste(text.to_string()),
        );
        let _ = self.render();
    }

    pub fn resize(&mut self, w: u16, h: u16) {
        self.width = w;
        self.height = h;
        let _ = handle_event(&mut self.state, &self.registry, InputEvent::Resize(w, h));
        let _ = self.render();
    }

    pub fn tick(&mut self) {
        let _ = handle_event(&mut self.state, &self.registry, InputEvent::Tick);
        let _ = self.render();
    }

    pub fn complete(&mut self, generation: u64, rows: Vec<String>) {
        let typed: Vec<Row> = rows
            .into_iter()
            .map(|label| Row {
                id: label.clone(),
                label,
                hint: String::new(),
                enabled: true,
            })
            .collect();
        let _ = crate::chat::reducer::reduce(
            &mut self.state,
            &self.registry,
            crate::chat::reducer::Action::CompletePicker {
                generation,
                rows: typed,
            },
        );
        let _ = self.render();
    }

    pub fn last_ticket(&self) -> u64 {
        self.state.chat.picker_generation
    }

    pub fn frame(&mut self) -> Grid {
        self.render()
    }
    pub fn frame_text(&mut self) -> String {
        self.render().text()
    }
    pub fn cursor(&mut self) -> (u16, u16) {
        self.render().cursor
    }
    pub fn first_visible_line(&mut self) -> String {
        self.render().row_text(1)
    }
    pub fn focus_name(&self) -> &'static str {
        if self.state.chat.panel_stack.is_empty() {
            "composer"
        } else {
            "panel"
        }
    }
}

pub fn key_for_chord(chord: &str) -> Option<Key> {
    match chord {
        "Ctrl+K" => Some(Key::ctrl('k')),
        "Ctrl+C" => Some(Key::ctrl('c')),
        "Ctrl+T" => Some(Key::ctrl('t')),
        "Ctrl+Q" => Some(Key::ctrl('q')),
        "Ctrl+Alt+Q" => Some(Key::with_mods(KeyKind::Char('q'), Mod(1 | 2))),
        "Enter" => Some(Key::plain(KeyKind::Enter)),
        "Shift+Enter" => Some(Key::enter_with_shift()),
        "Escape" => Some(Key::plain(KeyKind::Escape)),
        "PageDown" => Some(Key::plain(KeyKind::PageDown)),
        "PageUp" => Some(Key::plain(KeyKind::PageUp)),
        "Tab" => Some(Key::plain(KeyKind::Tab)),
        "Shift+Tab" => Some(Key::plain(KeyKind::BackTab)),
        _ => None,
    }
}
