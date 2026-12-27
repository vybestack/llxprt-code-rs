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
    let mut group = |name: &str, entries: &[(&str, &str, &str)]| {
        for &(id, label, hint) in entries {
            registry.add_action(action(id, label, name, hint, None));
        }
    };
    group(
        "Chat",
        &[
            ("new-chat", "New chat", "fresh session"),
            ("sessions", "Sessions", "switch chat"),
            ("rename-chat", "Rename chat", "display label"),
            ("cancel-turn", "Cancel turn", ""),
        ],
    );
    group(
        "Models & providers",
        &[
            ("profiles", "Profiles", "switch profile"),
            ("configure-model", "Configure model", "edit profile"),
            (
                "list-models",
                "List models by provider",
                "saved connections",
            ),
            ("new-connection", "New connection", "add provider"),
            (
                "authentication",
                "Authentication",
                "saved connection status",
            ),
        ],
    );
    group(
        "Workspace",
        &[
            ("tools", "Tools", "file and shell access"),
            ("worktrees", "Worktrees", "inspect, removal dry run"),
        ],
    );
    group(
        "View",
        &[
            ("thinking", "Thinking display", ""),
            ("expand-all", "Expand all details", "e"),
            ("collapse-all", "Collapse all details", "c"),
            ("format-toggle", "Markdown or plain text", "m"),
            (
                "configure-status",
                "Configure status bar",
                "fields and order",
            ),
        ],
    );
    group(
        "History & navigation",
        &[
            ("jump-top", "Jump to top", ""),
            ("jump-latest", "Jump to latest", ""),
            ("inspect-recall", "Inspect last prompt", ""),
            ("recall-last-prompt", "Recall last prompt", "Up on empty"),
            ("recover-failed-prompt", "Recover failed prompt", ""),
        ],
    );
    group(
        "Queue",
        &[
            ("queue-show", "Show queue", ""),
            ("queue-pause", "Pause queue", ""),
            ("queue-move-up", "Move queue item up", ""),
            ("queue-move-down", "Move queue item down", ""),
            ("queue-remove", "Remove queue item", ""),
            ("queue-clear", "Clear queue", ""),
        ],
    );
    group(
        "Clipboard & terminal",
        &[
            ("copy-reply", "Copy reply or selected source", ""),
            ("copy-visible", "Copy visible text", "no gutters"),
            ("select-view", "Plain text view", "for native selection"),
            ("select-draft", "Select whole draft", ""),
            ("inspect-pastes", "Inspect pastes", ""),
            ("safe-paste", "Safe paste", "unframed text"),
            ("mouse", "Mouse capture on or off", ""),
            ("suspend", "Suspend", "fg returns"),
        ],
    );
    group("Help", &[("shortcuts", "Keyboard shortcuts", "")]);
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
