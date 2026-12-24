//! Reading transitions. Page needs and link activations leave as
//! effects; everything else is view state.

use super::reducer::{push_panel, Action};
use super::state::{AppState, Effect, PanelKind};
use crate::reader::view::Target;

pub fn reduce(
    state: &mut AppState,
    registry: &crate::host::registry::Registry,
    action: Action,
) -> Vec<Effect> {
    let reader = &mut state.chat.reader;
    let request = match action {
        Action::ScrollUp => {
            reader.page_up();
            reader.wanted()
        }
        Action::ScrollDown => {
            reader.page_down();
            reader.wanted()
        }
        Action::Scroll(rows) => {
            reader.scroll(rows);
            reader.wanted()
        }
        Action::JumpTop => reader.jump_top(),
        Action::JumpBottom => reader.jump_tail(),
        Action::FocusReader => {
            reader.view.focused = true;
            None
        }
        Action::LeaveReader => {
            reader.view.focused = false;
            reader.view.selected = None;
            None
        }
        Action::SelectTarget { forward } => {
            reader.select(forward);
            reader.wanted()
        }
        Action::ActivateTarget => {
            let selected = reader.view.selected.clone();
            return activate(state, selected);
        }
        Action::Click { x, y } => {
            let hit = reader.hits.iter().find(|h| h.area.contains(x, y));
            let target = hit.map(|h| h.target.clone());
            return activate(state, target);
        }
        Action::ExpandAll => {
            reader.set_all(true);
            None
        }
        Action::CollapseAll => {
            reader.set_all(false);
            None
        }
        Action::ToggleFormat => {
            reader.view.format = (reader.view.format + 1) % registry.formatters.len();
            reader.formatter = registry.formatters.get(reader.view.format).cloned();
            None
        }
        Action::ThinkingCycle => {
            reader.cycle_thinking();
            None
        }
        _ => None,
    };
    request.map(Effect::LoadPage).into_iter().collect()
}

fn activate(state: &mut AppState, target: Option<Target>) -> Vec<Effect> {
    let link = target.and_then(|t| state.chat.reader.activate(t));
    if let Some(link) = link {
        push_panel(
            &mut state.chat,
            PanelKind::OpenLink {
                link,
                open_focused: false,
            },
        );
    }
    vec![]
}
