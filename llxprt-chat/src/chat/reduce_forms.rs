//! Connection and profile form transitions.

use super::providers::{ConnectionDraft, ProfileDraft};
use super::reducer::{pop_panel, push_panel, Action};
use super::state::{AppState, ChatState, Effect, FrozenBinding, PanelKind};

pub fn reduce(state: &mut AppState, action: Action) -> Vec<Effect> {
    let chat = &mut state.chat;
    match action {
        Action::OpenConnectionForm(existing) => {
            chat.form = Some(crate::chat::providers::connection_form(existing.as_ref()));
            chat.form_kind = Some("connection".to_string());
            chat.form_base_revision = existing.as_ref().map(|c| c.revision).unwrap_or(0);
            push_panel(chat, PanelKind::Form("Connection".to_string()));
            vec![]
        }
        Action::OpenProfileForm(existing) => {
            chat.form = Some(crate::chat::providers::profile_form(existing.as_ref()));
            chat.form_kind = Some("profile".to_string());
            chat.form_base_revision = existing.as_ref().map(|p| p.revision).unwrap_or(0);
            push_panel(chat, PanelKind::Form("Configure model".to_string()));
            vec![]
        }
        Action::FormFieldEdit { field, value } => {
            if let Some(form) = &mut chat.form {
                if let Some(f) = form.fields.iter_mut().find(|f| f.id == field) {
                    f.value = value;
                }
            }
            vec![]
        }
        Action::FormSubmit => submit(chat),
        Action::FormUseLocally => use_locally(state),
        Action::ConnectionSaved(_row) => {
            chat.form = None;
            chat.form_kind = None;
            pop_panel(chat);
            vec![Effect::RestoreFocus]
        }
        Action::ProfileSaved(row) => {
            if state.bench.loaded {
                state
                    .bench
                    .models
                    .insert(row.name.clone(), (row.revision, row.model.clone()));
            }
            chat.binding = FrozenBinding {
                profile: row.name.clone(),
                profile_revision: Some(row.revision),
                connection: row.connection.clone(),
                model: Some(row.model.clone()),
                overrides: serde_json::Value::Null,
            };
            chat.form = None;
            chat.form_kind = None;
            pop_panel(chat);
            vec![Effect::RestoreFocus]
        }
        _ => vec![],
    }
}

fn rejected(chat: &mut ChatState, field: impl std::fmt::Display, message: String) -> Vec<Effect> {
    let error = format!("{field}: {message}");
    chat.error = Some(error.clone());
    vec![Effect::ShowError(error)]
}

fn submit(chat: &mut ChatState) -> Vec<Effect> {
    let Some(form) = chat.form.clone() else {
        return vec![];
    };
    match chat.form_kind.as_deref() {
        Some("connection") => match ConnectionDraft::from_form(&form, None) {
            Ok(draft) => vec![Effect::SaveConnection {
                data: draft.to_data(),
                generation: chat.picker_generation,
            }],
            Err((field, message)) => rejected(chat, field, message),
        },
        Some("profile") => match ProfileDraft::from_form(&form, chat.form_base_revision) {
            Ok(draft) => vec![Effect::SaveProfile {
                patch: draft.to_patch(),
                base_revision: draft.base_revision,
                apply_locally: false,
            }],
            Err((field, message)) => rejected(chat, field, message),
        },
        Some("rename") => {
            let Some(session_id) = chat.session_id.clone() else {
                return rejected(chat, "session", crate::i18n::text("form.no_chat").into());
            };
            let label = form
                .fields
                .first()
                .map(|field| field.value.trim().to_string())
                .unwrap_or_default();
            if label.is_empty() {
                return rejected(chat, "label", crate::i18n::text("form.no_name").into());
            }
            vec![Effect::RenameChat { session_id, label }]
        }
        _ => vec![],
    }
}

fn use_locally(state: &mut AppState) -> Vec<Effect> {
    let chat = &mut state.chat;
    if chat.form_kind.as_deref() != Some("profile") {
        return vec![];
    }
    let Some(form) = chat.form.clone() else {
        return vec![];
    };
    match ProfileDraft::from_form(&form, chat.form_base_revision) {
        Ok(draft) => {
            chat.binding = FrozenBinding {
                profile: state.profile.clone(),
                profile_revision: Some(draft.base_revision),
                connection: Some(draft.connection.clone()),
                model: Some(draft.model.clone()),
                overrides: draft.to_patch(),
            };
            pop_panel(chat);
            vec![Effect::RestoreFocus]
        }
        Err((field, message)) => rejected(chat, field, message),
    }
}
