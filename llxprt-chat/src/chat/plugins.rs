use crate::chat::controls::{PickerData, TextEditor};
use crate::chat::state::AppState;
use crate::host::registry::{ActionDef, Registry};
use crate::ui::theme::{greenscreen, monochrome};
use crate::ui::view::Slot;
use std::collections::BTreeMap;

pub fn queue_slot() -> Slot<Vec<crate::chat::state::QueuedItem>> {
    Slot::new("queue")
}
pub fn input_slot() -> Slot<TextEditor> {
    Slot::new("input")
}
pub fn status_slot() -> Slot<BTreeMap<String, String>> {
    Slot::new("status")
}
pub fn panel_slot() -> Slot<PickerData> {
    Slot::new("panel")
}

fn action(id: &str, label: &str, group: &str, hint: &str, chord: Option<&str>) -> ActionDef {
    ActionDef {
        id: id.to_string(),
        label: label.to_string(),
        group: group.to_string(),
        hint: hint.to_string(),
        chord: chord.map(str::to_string),
        available: true,
        unavailable_reason: None,
        contributor: "chat".to_string(),
        depends_on: vec![],
    }
}

/// Assemble the chat registry. Compiled contributions register
/// exactly like any replacement plugin; `main` calls this and may
/// add more before validation. Only implemented actions are
/// registered; follow-up issues add their own.
pub fn chat_registry() -> Result<Registry, String> {
    let mut registry = Registry::new();
    register_formatters_and_themes(&mut registry);
    register_slots(&mut registry);
    register_actions(&mut registry);
    crate::workbench::install(&mut registry.panels)?;
    validate_registry(registry)
}

fn register_formatters_and_themes(registry: &mut Registry) {
    registry.add_formatter(
        "markdown",
        "chat",
        std::sync::Arc::new(crate::reader::markdown::Markdown),
    );
    registry.add_formatter(
        "plain",
        "chat",
        std::sync::Arc::new(crate::reader::format::Plain),
    );
    registry.add_theme(greenscreen());
    registry.add_theme(monochrome());
}

fn register_slots(registry: &mut Registry) {
    for (slot, plugin) in [
        ("body", "reader"),
        ("body.inline", "inline"),
        ("queue", "queue-drawer"),
        ("input", "composer"),
        ("status", "status-bar"),
        ("panel", "dialog-stack"),
    ] {
        registry.bind_slot(slot, plugin, "chat");
    }
}

fn register_actions(registry: &mut Registry) {
    use crate::i18n::text;
    for id in [
        "new-chat",
        "sessions",
        "rename-chat",
        "cancel-turn",
        "profiles",
        "configure-model",
        "list-models",
        "new-connection",
        "authentication",
        "tools",
        "worktrees",
        "thinking",
        "expand-all",
        "collapse-all",
        "format-toggle",
        "configure-status",
        "jump-top",
        "jump-latest",
        "inspect-recall",
        "recall-last-prompt",
        "recover-failed-prompt",
        "queue-show",
        "queue-pause",
        "queue-move-up",
        "queue-move-down",
        "queue-remove",
        "queue-clear",
        "copy-reply",
        "copy-visible",
        "select-view",
        "select-draft",
        "inspect-pastes",
        "safe-paste",
        "emojis",
        "mouse",
        "suspend",
        "language",
        "projects",
        "bench-assign",
        "bench-default",
        "bench-lead-default",
        "bench-successor",
        "bench-hide",
        "bench-reader",
        "shortcuts",
    ] {
        let key = format!("action.{id}");
        registry.add_action(action(
            id,
            text(&key),
            text(&format!("{key}.group")),
            text(&format!("{key}.hint")),
            None,
        ));
    }
}

fn validate_registry(registry: Registry) -> Result<Registry, String> {
    registry
        .validate(
            &["body", "body.inline", "queue", "input", "status", "panel"],
            &[
                crate::ui::theme::Role::Background,
                crate::ui::theme::Role::Text,
                crate::ui::theme::Role::Accent,
                crate::ui::theme::Role::Selection,
                crate::ui::theme::Role::SelectionText,
                crate::ui::theme::Role::Error,
                crate::ui::theme::Role::Dim,
                crate::ui::theme::Role::Border,
                crate::ui::theme::Role::Cursor,
            ],
        )
        .map(|_| registry)
        .map_err(|e| e.to_string())
}

pub fn build_app_state(registry: &Registry, profile: impl Into<String>) -> AppState {
    AppState::new(registry.themes.clone(), profile)
}
