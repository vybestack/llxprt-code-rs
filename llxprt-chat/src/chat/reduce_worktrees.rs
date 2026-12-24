//! The Worktrees picker and its Cancel-first removal dry run.

use super::controls::{LoadState, PickerData, Row};
use super::reducer::{pop_panel, push_panel};
use super::state::{AppState, ChatState, Effect, PanelKind};
use crate::host::registry::Registry;
use crate::ui::keys::{Key, KeyKind};
use crate::worktrees::{Inventory, Outcome, Usage, WorktreeFacts};

#[derive(Debug, Clone, Default)]
pub struct TreeState {
    pub inventory: Option<Inventory>,
    pub preview: Option<Preview>,
}

#[derive(Debug, Clone)]
pub struct Preview {
    pub facts: WorktreeFacts,
    /// Cancel has focus until the user moves it.
    pub check_focused: bool,
    pub checking: bool,
    pub outcome: Option<Outcome>,
    pub scroll: usize,
}

/// Waiting and running work that will use a session, across chats.
pub fn usage(chat: &ChatState) -> Usage {
    let parked = chat
        .chats
        .iter()
        .filter(|(id, _)| Some(*id) != chat.session_id.as_ref())
        .flat_map(|(_, snapshot)| &snapshot.queue);
    Usage {
        queued: chat
            .queue
            .iter()
            .chain(parked)
            .map(|item| item.session.clone())
            .collect(),
        running: chat.running.as_ref().map(|_| chat.running_session.clone()),
    }
}

/// The highlighted row: the selection if the filter still shows it,
/// otherwise the first match.
pub fn highlighted(picker: &PickerData) -> Option<&Row> {
    let shown = picker.filtered();
    let at = picker.selected_index().unwrap_or(0);
    shown.get(at).copied()
}

fn loaded(state: &mut AppState, result: Result<Inventory, String>) {
    let picker = &mut state.chat.picker;
    match result {
        Ok(inventory) => {
            picker.load = LoadState::Ready;
            picker.refresh(
                inventory
                    .trees
                    .iter()
                    .enumerate()
                    .map(|(index, tree)| Row {
                        id: index.to_string(),
                        label: tree.label(),
                        hint: String::new(),
                        enabled: true,
                    })
                    .collect(),
            );
            state.trees.inventory = Some(inventory);
        }
        Err(why) => {
            picker.load = LoadState::Failed;
            picker.error = Some(why);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TreeAction {
    Open,
    Loaded {
        generation: u64,
        result: Result<Inventory, String>,
    },
    Checked {
        generation: u64,
        outcome: Outcome,
    },
}

pub fn reduce(state: &mut AppState, action: TreeAction) -> Vec<Effect> {
    match action {
        TreeAction::Open => {
            let chat = &mut state.chat;
            chat.picker_generation += 1;
            chat.picker = PickerData::new("Worktrees");
            chat.picker.load = LoadState::Loading;
            push_panel(chat, PanelKind::Worktrees);
            state.trees = TreeState::default();
            return vec![Effect::LoadWorktrees {
                generation: chat.picker_generation,
            }];
        }
        TreeAction::Loaded { generation, result } if generation == state.chat.picker_generation => {
            loaded(state, result);
        }
        TreeAction::Checked {
            generation,
            outcome,
        } if generation == state.chat.picker_generation => {
            if let Some(preview) = &mut state.trees.preview {
                preview.checking = false;
                preview.outcome = Some(outcome);
                preview.scroll = 0;
            }
        }
        _ => {}
    }
    vec![]
}

fn open_preview(state: &mut AppState) {
    let index = highlighted(&state.chat.picker).and_then(|row| row.id.parse::<usize>().ok());
    let facts = index.and_then(|i| state.trees.inventory.as_ref()?.trees.get(i));
    if let Some(facts) = facts.cloned() {
        state.trees.preview = Some(Preview {
            facts,
            check_focused: false,
            checking: false,
            outcome: None,
            scroll: 0,
        });
        push_panel(&mut state.chat, PanelKind::RemovalDryRun);
    }
}

pub fn list_key(state: &mut AppState, registry: &Registry, key: Key) -> Vec<Effect> {
    if key.is_plain(KeyKind::Enter) {
        open_preview(state);
        return vec![];
    }
    super::keys::picker_key(state, registry, key)
}

pub fn preview_key(state: &mut AppState, _: &Registry, key: Key) -> Vec<Effect> {
    let close = |state: &mut AppState| {
        state.trees.preview = None;
        pop_panel(&mut state.chat);
    };
    if key.is_plain(KeyKind::Escape) {
        close(state);
        return vec![];
    }
    let generation = state.chat.picker_generation;
    let Some(preview) = &mut state.trees.preview else {
        return vec![];
    };
    match key.kind {
        KeyKind::Tab | KeyKind::BackTab | KeyKind::Left | KeyKind::Right => {
            preview.check_focused = !preview.check_focused;
        }
        KeyKind::Up => preview.scroll = preview.scroll.saturating_sub(1),
        KeyKind::Down => preview.scroll += 1,
        KeyKind::Enter if !preview.check_focused => close(state),
        KeyKind::Enter if !preview.checking => {
            preview.checking = true;
            preview.outcome = None;
            return vec![Effect::RecheckWorktree {
                generation,
                preview: Box::new(preview.facts.clone()),
            }];
        }
        _ => {}
    }
    vec![]
}
