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
    register_primary_actions(registry);
    register_navigation_actions(registry);
    register_queue_actions(registry);
}

fn register_primary_actions(registry: &mut Registry) {
    for (id, label, hint) in [
        ("providers", "Providers", "saved connections"),
        ("profiles", "Profiles", "saved profiles"),
        ("configure-model", "Configure model", "edit profile"),
        ("new-connection", "New connection", "add provider"),
        ("list-models", "List models by provider", "discover models"),
        (
            "authentication",
            "Authentication",
            "saved connection status",
        ),
        ("tools", "Tools", "file and shell access"),
        ("sessions", "Sessions", "switch chat"),
        ("new-chat", "New chat", "fresh session"),
        ("rename-chat", "Rename chat", "display label"),
        ("inspect-last-prompt", "Inspect last prompt", "Ctrl+Up"),
    ] {
        registry.add_action(action(id, label, "Actions", hint, None));
    }
    add_inspection_actions(registry);
    registry.add_action(action(
        "cancel-turn",
        "Cancel turn",
        "Actions",
        "Ctrl+C",
        None,
    ));
    registry.add_action(action(
        "shortcuts",
        "Keyboard shortcuts",
        "Actions",
        "",
        None,
    ));
}

fn register_navigation_actions(registry: &mut Registry) {
    registry.add_action(action("jump-top", "Jump to top", "History", "Home", None));
    registry.add_action(action(
        "jump-latest",
        "Jump to latest",
        "History",
        "End",
        None,
    ));
    registry.add_action(action(
        "thinking",
        "Thinking display",
        "View",
        "Ctrl+T",
        None,
    ));
    register_reader_actions(registry);
    register_terminal_actions(registry);
}

fn register_queue_actions(registry: &mut Registry) {
    for (id, label, hint) in [
        ("queue-show", "Show queue", "Ctrl+Q"),
        ("queue-pause", "Pause queue", "Ctrl+Alt+Q"),
        ("queue-move-up", "Move queue item up", ""),
        ("queue-move-down", "Move queue item down", ""),
        ("queue-remove", "Remove queue item", ""),
        ("queue-clear", "Clear queue", ""),
        ("inspect-pastes", "Inspect pastes", "Ctrl+P"),
        ("inspect-recall", "Inspect last prompt", "Ctrl+Up"),
        ("recall-last-prompt", "Recall last prompt", "Up on empty"),
        ("recover-failed-prompt", "Recover failed prompt", ""),
    ] {
        let category = if id == "inspect-recall" || id == "recall-last-prompt" {
            "History"
        } else {
            "Queue"
        };
        registry.add_action(action(id, label, category, hint, None));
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

fn register_reader_actions(registry: &mut Registry) {
    registry.add_action(action(
        "expand-all",
        "Expand all details",
        "View",
        "e",
        None,
    ));
    registry.add_action(action(
        "collapse-all",
        "Collapse all details",
        "View",
        "c",
        None,
    ));
    registry.add_action(action(
        "format-toggle",
        "Markdown or plain text",
        "View",
        "m",
        None,
    ));
}

fn register_terminal_actions(registry: &mut Registry) {
    for (id, label, hint) in [
        ("copy-reply", "Copy reply or selected source", ""),
        ("copy-visible", "Copy visible text", "no gutters"),
        ("select-view", "Plain text view", "for native selection"),
        ("select-draft", "Select whole draft", ""),
        ("safe-paste", "Safe paste", "unframed text"),
        ("mouse", "Mouse capture on or off", ""),
        ("suspend", "Suspend", "fg returns"),
    ] {
        registry.add_action(action(id, label, "Terminal", hint, None));
    }
}

fn add_inspection_actions(registry: &mut Registry) {
    for (id, label, hint) in [
        (
            "configure-status",
            "Configure status bar",
            "fields and order",
        ),
        ("worktrees", "Worktrees", "inspect, removal dry run"),
    ] {
        registry.add_action(action(id, label, "Actions", hint, None));
    }
}
