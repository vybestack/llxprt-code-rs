//! Picker transitions. A completion is accepted only by the picker
//! generation that asked for it.

use super::controls::{LoadState, PickerData};
use super::device::{self, Phase};
use super::reducer::{push_panel, Action};
use super::state::{AppState, ChatState, Effect, FrozenBinding, PanelKind};

/// Open a loading picker and return its generation.
fn open(chat: &mut ChatState, title: String) -> u64 {
    chat.device = Phase::Idle;
    chat.picker_generation += 1;
    chat.picker = PickerData::new(title.clone());
    chat.picker.load = LoadState::Loading;
    push_panel(chat, PanelKind::Picker(title));
    chat.picker_generation
}

fn authentication_picker_is_active(chat: &ChatState) -> bool {
    matches!(
        chat.panel_stack.last().map(|frame| &frame.kind),
        Some(PanelKind::Picker(title)) if title == "Authentication"
    )
}

fn instruction_lines(message: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let mut line = String::new();
    for word in message.split_whitespace() {
        let separator = usize::from(!line.is_empty());
        if line.len() + separator + word.len() > 28 && !line.is_empty() {
            lines.push(std::mem::take(&mut line));
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(word);
    }
    if !line.is_empty() {
        lines.push(line);
    }
    lines
}

pub fn reduce(state: &mut AppState, action: Action) -> Vec<Effect> {
    let chat = &mut state.chat;
    match action {
        Action::OpenTools => {
            open(chat, super::tools::TITLE.into());
            super::tools::choices(chat);
        }
        Action::OpenPicker(title) => {
            open(chat, title);
        }
        Action::PickerNext => chat.picker.move_down(),
        Action::PickerPrev => chat.picker.move_up(),
        Action::PickerPageDown => chat.picker.page_down(chat.picker.page_size),
        Action::PickerPageUp => chat.picker.page_up(chat.picker.page_size),
        Action::PickerConfirm => return confirm(state),
        Action::CompletePicker { generation, rows } => {
            if generation == chat.picker_generation {
                chat.picker.load = LoadState::Ready;
                chat.picker.refresh(rows);
            }
        }
        Action::OpenSessionsPicker => {
            let generation = open(chat, "Sessions".to_string());
            chat.picker.search_ids = true;
            chat.picker.always_visible.insert(":others".into());
            return vec![Effect::LoadSessions { generation }];
        }
        Action::OpenProvidersPicker => {
            let generation = open(chat, "Providers".to_string());
            return vec![Effect::LoadProviders { generation }];
        }
        Action::OpenAuthenticationPicker => {
            let generation = open(chat, "Authentication".to_string());
            return vec![Effect::LoadAuthentication { generation }];
        }
        action @ (Action::AuthenticationConnectionsLoaded { .. }
        | Action::AuthenticationStatusLoaded { .. }
        | Action::AuthLoginInstructionsLoaded { .. }) => return authentication(chat, action),
        Action::OpenProfilesPicker => {
            let generation = open(chat, "Profiles".to_string());
            return vec![Effect::LoadProfiles { generation }];
        }
        Action::OpenModelsPicker {
            connection,
            revision,
        } => {
            let generation = open(chat, format!("Models: {connection}"));
            return vec![Effect::LoadModels {
                generation,
                connection,
                revision,
            }];
        }
        _ => {}
    }
    vec![]
}

fn connections(chat: &mut ChatState, result: Result<Vec<super::providers::ConnectionRow>, String>) {
    chat.picker.load = LoadState::Ready;
    match result {
        Ok(rows) => {
            let mut choices: Vec<_> = rows
                .iter()
                .map(|row| crate::chat::controls::Row {
                    id: row.id.clone(),
                    label: row.name.clone(),
                    hint: format!(
                        "{} · auth {} · revision {}",
                        row.implementation,
                        row.auth_kind.as_deref().unwrap_or("unknown"),
                        row.revision
                    ),
                    enabled: true,
                })
                .collect();
            chat.authentication_connections = rows;
            if device::available(chat.localoauth) {
                choices.push(device::choice(""));
            }
            chat.picker.refresh(choices);
            if chat.picker.rows.is_empty() {
                chat.picker.error = Some(crate::i18n::text("auth.no_connections").into());
            }
        }
        Err(error) => chat.picker.error = Some(error),
    }
}

fn authentication(chat: &mut ChatState, action: Action) -> Vec<Effect> {
    if !authentication_picker_is_active(chat) || chat.picker.load != LoadState::Loading {
        return vec![];
    }
    match action {
        Action::AuthenticationConnectionsLoaded { generation, result }
            if generation == chat.picker_generation && chat.picker.rows.is_empty() =>
        {
            connections(chat, result);
        }
        Action::AuthenticationStatusLoaded {
            generation,
            id,
            revision,
            result,
        } => {
            let target = chat
                .authentication_connections
                .iter()
                .find(|row| row.id == id && row.revision == revision);
            if generation == chat.picker_generation
                && matches!(chat.device, Phase::Idle)
                && chat.picker.selected_id.as_ref() == Some(&id)
                && target.is_some()
            {
                chat.picker.load = LoadState::Ready;
                match result {
                    Ok(status)
                        if target.and_then(|row| row.auth_kind.as_deref())
                            == Some(status.kind.as_str()) =>
                    {
                        chat.picker.query.clear();
                        chat.picker.error = None;
                        chat.picker.refresh(vec![crate::chat::controls::Row {
                            id: id.clone(),
                            label: status.label(),
                            hint: String::new(),
                            enabled: false,
                        }]);
                        if status.kind == "local-oauth" {
                            chat.picker.rows.push(crate::chat::controls::Row {
                                id: format!("login:{id}"),
                                label: crate::i18n::text("auth.instructions").into(),
                                hint: "worker CLI".into(),
                                enabled: true,
                            });
                            if chat.localoauth {
                                chat.picker.rows.push(device::choice(&id));
                            }
                        }
                    }
                    Ok(_) => chat.picker.error = Some(crate::i18n::text("auth.mismatch").into()),
                    Err(message) => chat.picker.error = Some(message),
                }
            }
        }
        Action::AuthLoginInstructionsLoaded {
            generation,
            id,
            revision,
            result,
        } => return instructions(chat, generation, id, revision, result),
        _ => {}
    }
    vec![]
}

fn instructions(
    chat: &mut ChatState,
    generation: u64,
    id: String,
    revision: u64,
    result: Result<String, String>,
) -> Vec<Effect> {
    let target = chat.authentication_connections.iter().any(|row| {
        row.id == id && row.revision == revision && row.auth_kind.as_deref() == Some("local-oauth")
    });
    if generation == chat.picker_generation
        && authentication_picker_is_active(chat)
        && target
        && matches!(&chat.device, Phase::Checking(name,rev) if name == &id && *rev == revision)
    {
        return match result {
            Ok(_) => device::start(chat),
            Err(_) => {
                device::failure(chat, crate::i18n::text("auth.failed"));
                vec![]
            }
        };
    }
    if generation == chat.picker_generation
        && authentication_picker_is_active(chat)
        && target
        && chat
            .picker
            .rows
            .iter()
            .any(|row| row.id == format!("login:{id}"))
    {
        chat.picker.load = LoadState::Ready;
        match result {
            Ok(message) => {
                chat.picker.error = None;
                chat.picker.refresh(
                    instruction_lines(&message)
                        .into_iter()
                        .enumerate()
                        .map(|(index, label)| crate::chat::controls::Row {
                            id: format!("instruction:{index}"),
                            label,
                            hint: String::new(),
                            enabled: false,
                        })
                        .collect(),
                );
            }
            Err(message) => chat.picker.error = Some(message),
        }
    }
    vec![]
}

fn confirm(state: &mut AppState) -> Vec<Effect> {
    let chat = &mut state.chat;
    if !chat.picker.can_activate() {
        return vec![];
    }
    let Some(row) = chat
        .picker
        .rows
        .iter()
        .find(|row| Some(&row.id) == chat.picker.selected_id.as_ref())
        .cloned()
    else {
        return vec![];
    };
    let title = chat.picker.title.clone();
    if title == "Language" {
        crate::chat::reducer::pop_panel(chat);
        crate::chat::reducer::pop_panel(chat);
        return vec![Effect::Language(row.id)];
    }
    if let Some(operation) = title.strip_prefix("Queue: ") {
        crate::chat::reduce_queue::apply_queue_edit(state, operation);
        crate::chat::reducer::pop_panel(&mut state.chat);
        if matches!(
            state.chat.panel_stack.last().map(|frame| &frame.kind),
            Some(PanelKind::Palette)
        ) {
            crate::chat::reducer::pop_panel(&mut state.chat);
        }
        return vec![Effect::RestoreFocus];
    }
    if title == super::tools::TITLE {
        return super::tools::confirm(chat, &row.id);
    }
    if title == "Authentication" {
        return confirm_authentication(chat, row);
    } else if title == "Sessions" {
        if row.id == ":others" {
            let picker = &mut chat.picker;
            picker.show_secondary = !picker.show_secondary;
            if let Some(toggle) = picker.rows.iter_mut().find(|r| r.id == ":others") {
                toggle.label = if picker.show_secondary {
                    crate::i18n::text("sessions.back")
                } else {
                    crate::i18n::text("sessions.others")
                }
                .into();
            }
            picker.query.clear();
            picker.error = None;
            picker.selected_id = None;
            picker.sync_selection();
            return vec![];
        }
        if chat.picker.secondary.contains(&row.id) {
            chat.picker.error = Some(crate::i18n::text("session.unavailable").into());
            return vec![];
        }
        chat.pending_switch = Some(row.id.clone());
        push_panel(
            chat,
            PanelKind::Confirmation(format!(
                "Switch to {}?",
                super::state::display_name(
                    &row.id,
                    row.hint.split_once('|').map(|(_, label)| label)
                )
            )),
        );
    } else if title == "Providers" {
        let revision = row
            .hint
            .strip_prefix("revision ")
            .and_then(|value| value.split(' ').next())
            .and_then(|value| value.parse().ok())
            .unwrap_or(0);
        let generation = open(chat, format!("Models: {}", row.id));
        return vec![Effect::LoadModels {
            generation,
            connection: row.id,
            revision,
        }];
    } else if title.starts_with("Models: ") {
        let connection = title.trim_start_matches("Models: ").to_string();
        state.chat.binding = FrozenBinding {
            profile: state.chat.binding.profile.clone(),
            profile_revision: None,
            connection: Some(connection),
            model: Some(row.id),
            overrides: serde_json::Value::Null,
        };
        crate::chat::reducer::pop_panel(&mut state.chat);
        return vec![Effect::RestoreFocus];
    } else if title == "Profiles" {
        let (revision, connection) = row
            .hint
            .split_once(" · ")
            .and_then(|(rev, connection)| {
                Some((rev.strip_prefix("rev ")?.parse().ok()?, connection))
            })
            .unwrap_or((0, ""));
        let model = row.label.rsplit(" · ").next().unwrap_or("").to_string();
        state.chat.binding = FrozenBinding {
            profile: row.id,
            profile_revision: Some(revision),
            connection: (!connection.is_empty()).then(|| connection.to_string()),
            model: Some(model),
            overrides: serde_json::Value::Null,
        };
        crate::chat::reducer::pop_panel(&mut state.chat);
        return vec![Effect::RestoreFocus];
    }
    vec![]
}

fn confirm_authentication(chat: &mut ChatState, row: crate::chat::controls::Row) -> Vec<Effect> {
    if row.id.starts_with("device:") {
        return device::confirm(chat, &row.id);
    }
    if let Some(id) = row.id.strip_prefix("login:") {
        let Some(connection) = chat
            .authentication_connections
            .iter()
            .find(|row| row.id == id)
        else {
            return vec![];
        };
        chat.picker.load = LoadState::Loading;
        return vec![Effect::LoadAuthLoginInstructions {
            generation: chat.picker_generation,
            id: id.to_string(),
            revision: connection.revision,
        }];
    }
    let Some(connection) = chat
        .authentication_connections
        .iter()
        .find(|connection| connection.id == row.id)
    else {
        return vec![Effect::ShowError(crate::i18n::text("auth.gone").into())];
    };
    let Some(kind) = connection.auth_kind.clone() else {
        return vec![Effect::ShowError(crate::i18n::text("auth.method").into())];
    };
    chat.picker.load = LoadState::Loading;
    vec![Effect::CheckAuthentication {
        generation: chat.picker_generation,
        id: row.id,
        revision: connection.revision,
        kind,
    }]
}
