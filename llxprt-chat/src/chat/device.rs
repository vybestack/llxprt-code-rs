//! A Codex sign-in lives only as long as its Authentication picker.
use super::controls::{LoadState, Row};
use super::reducer::pop_panel;
use super::state::{ChatState, Effect, PanelKind};

#[derive(Clone, PartialEq, Eq)]
pub struct DeviceCode(pub String);

impl std::fmt::Debug for DeviceCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DeviceCode(<private>)")
    }
}

#[derive(Clone, Debug, Default)]
pub enum Phase {
    #[default]
    Idle,
    Confirm(Option<(String, u64)>),
    Checking(String, u64),
    Waiting(Option<DeviceCode>),
}

pub fn active(chat: &ChatState, generation: u64) -> bool {
    generation == chat.picker_generation
        && matches!(chat.panel_stack.last().map(|p| &p.kind), Some(PanelKind::Picker(t)) if t == "Authentication")
        && matches!(chat.device, Phase::Waiting(_))
}

fn row(id: &str, label: &str, enabled: bool) -> Row {
    Row {
        id: id.into(),
        label: label.into(),
        hint: String::new(),
        enabled,
    }
}

pub(super) fn available(localoauth: bool) -> bool {
    localoauth || cfg!(target_os = "macos")
}

pub fn choice(id: &str) -> Row {
    row(
        &format!("device:start:{id}"),
        crate::i18n::text("device.start"),
        true,
    )
}

fn show(chat: &mut ChatState, rows: Vec<Row>) {
    chat.picker.query.clear();
    chat.picker.error = None;
    chat.picker.load = LoadState::Ready;
    chat.picker.refresh(rows);
}

pub fn confirm(chat: &mut ChatState, id: &str) -> Vec<Effect> {
    if !available(chat.localoauth) || !matches!(chat.device, Phase::Idle | Phase::Confirm(_)) {
        return vec![];
    }
    if let Some(name) = id.strip_prefix("device:start:") {
        let target = if name.is_empty() {
            None
        } else if !chat.localoauth {
            return vec![];
        } else {
            let Some(conn) = chat
                .authentication_connections
                .iter()
                .find(|c| c.id == name && c.auth_kind.as_deref() == Some("local-oauth"))
            else {
                return vec![];
            };
            Some((conn.id.clone(), conn.revision))
        };
        chat.device = Phase::Confirm(target);
        let warning = if chat.localoauth {
            crate::i18n::text("device.disk")
        } else {
            crate::i18n::text("device.key")
        };
        show(
            chat,
            vec![
                row("scope", warning, false),
                row("device:cancel", crate::i18n::text("device.cancel"), true),
                row(
                    "device:continue",
                    crate::i18n::text("device.continue"),
                    true,
                ),
            ],
        );
        chat.picker.selected_id = Some("device:cancel".into());
        return vec![];
    }
    let Phase::Confirm(target) = &chat.device else {
        return vec![];
    };
    match id {
        "device:cancel" => {
            pop_panel(chat);
            vec![Effect::RestoreFocus]
        }
        "device:continue" if chat.running.is_some() => {
            chat.picker.error = Some(crate::i18n::text("device.wait").into());
            vec![]
        }
        "device:continue" => match target.clone() {
            None => start(chat),
            Some((id, revision)) => {
                chat.device = Phase::Checking(id.clone(), revision);
                chat.picker.load = LoadState::Loading;
                vec![Effect::LoadAuthLoginInstructions {
                    generation: chat.picker_generation,
                    id,
                    revision,
                }]
            }
        },
        _ => vec![],
    }
}

pub fn start(chat: &mut ChatState) -> Vec<Effect> {
    chat.device = Phase::Waiting(None);
    show(
        chat,
        vec![row("pending", crate::i18n::text("device.pending"), false)],
    );
    vec![Effect::StartDeviceLogin {
        generation: chat.picker_generation,
    }]
}

pub fn failure(chat: &mut ChatState, message: &str) {
    chat.device = Phase::Idle;
    show(
        chat,
        vec![
            row("failed", message, false),
            row("dismiss", crate::i18n::text("device.back"), false),
        ],
    );
}

pub fn finish(
    chat: &mut ChatState,
    generation: u64,
    result: Result<(), &'static str>,
) -> Vec<Effect> {
    if !active(chat, generation) {
        return vec![];
    }
    match result {
        Ok(()) => {
            pop_panel(chat);
            chat.notice = Some(if chat.localoauth {
                crate::i18n::text("device.success_disk").into()
            } else {
                crate::i18n::text("device.success_key").into()
            });
            vec![Effect::RestoreFocus]
        }
        Err(message) => {
            failure(chat, message);
            vec![]
        }
    }
}
