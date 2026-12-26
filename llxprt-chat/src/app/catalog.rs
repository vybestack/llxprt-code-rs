//! Worker catalog reads and saves behind the pickers and forms.

use super::App;
use llxprt_chat::bridge;
use llxprt_chat::chat::controls::Row;
use llxprt_chat::chat::reducer::Action;
use llxprt_chat::chat::state::AppState;
use std::path::PathBuf;

#[derive(serde::Deserialize)]
struct Session {
    id: String,
    matches_workspace: bool,
    workspace_error: Option<String>,
    branch_heads: Vec<Head>,
}

#[derive(serde::Deserialize)]
struct Head {
    branch_id: String,
}

impl Session {
    fn row(self) -> Row {
        let hint = match self.workspace_error {
            Some(reason) => format!("Unavailable: {reason}"),
            None => format!(
                "{}|",
                self.branch_heads.first().map_or("", |h| &h.branch_id)
            ),
        };
        Row {
            label: self.id.clone(),
            id: self.id,
            hint,
            enabled: true,
        }
    }
}

impl App {
    pub(super) fn load_providers(&mut self, generation: u64) {
        match bridge::call_op(&self.launch.worker, "providers", "providers.list", None) {
            Ok(data) => match bridge::decode_connection_rows(&data) {
                Ok(rows) => {
                    self.reduce(Action::CompletePicker {
                        generation,
                        rows: rows.iter().map(|r| r.picker_row()).collect(),
                    });
                }
                Err(e) => {
                    self.reduce(Action::OpFailed(e.to_string()));
                }
            },
            Err(e) => {
                self.reduce(Action::OpFailed(e.to_string()));
            }
        }
    }

    pub(super) fn load_models(&mut self, generation: u64, connection: &str, revision: u64) {
        let data = serde_json::json!({"id": connection, "revision": revision, "limit": 50});
        match bridge::call_op(&self.launch.worker, "models", "models.list", Some(data)) {
            Ok(data) => match bridge::decode_model_rows(&data) {
                Ok(rows) => {
                    self.reduce(Action::CompletePicker {
                        generation,
                        rows: rows
                            .iter()
                            .map(|r| Row {
                                id: r.id.clone(),
                                label: r.name.clone(),
                                hint: "discovered".to_string(),
                                enabled: true,
                            })
                            .collect(),
                    });
                }
                Err(e) => {
                    self.reduce(Action::OpFailed(e.to_string()));
                }
            },
            Err(e) => {
                self.reduce(Action::OpFailed(e.to_string()));
            }
        }
    }

    pub(super) fn load_profiles(&mut self, generation: u64) {
        match bridge::call_op(&self.launch.worker, "profiles", "profiles.list", None) {
            Ok(data) => match bridge::decode_profile_rows(&data) {
                Ok(rows) => {
                    self.reduce(Action::CompletePicker {
                        generation,
                        rows: rows.iter().map(|r| r.picker_row()).collect(),
                    });
                }
                Err(e) => {
                    self.reduce(Action::OpFailed(e.to_string()));
                }
            },
            Err(e) => {
                self.reduce(Action::OpFailed(e.to_string()));
            }
        }
    }

    pub(super) fn save_connection(&mut self, data: serde_json::Value) {
        match bridge::call_op(
            &self.launch.worker,
            "save-conn",
            "providers.save",
            Some(data),
        ) {
            Ok(data) => {
                match serde_json::from_value::<llxprt_chat::chat::providers::ConnectionRow>(data) {
                    Ok(row) => {
                        self.reduce(Action::ConnectionSaved(row));
                    }
                    Err(e) => {
                        self.reduce(Action::OpFailed(format!("decode saved connection: {e}")));
                    }
                }
            }
            Err(e) => {
                self.reduce(Action::OpFailed(e.to_string()));
            }
        }
    }

    pub(super) fn save_profile(&mut self, patch: serde_json::Value, base_revision: u64) {
        let data = serde_json::json!({"patch": patch, "base_revision": base_revision});
        match bridge::call_op(
            &self.launch.worker,
            "save-profile",
            "profiles.save",
            Some(data),
        ) {
            Ok(data) => {
                match serde_json::from_value::<llxprt_chat::chat::providers::ProfileRow>(data) {
                    Ok(row) => {
                        self.reduce(Action::ProfileSaved(row));
                    }
                    Err(e) => {
                        self.reduce(Action::OpFailed(format!("decode saved profile: {e}")));
                    }
                }
            }
            Err(e) => {
                self.reduce(Action::OpFailed(e.to_string()));
            }
        }
    }

    fn sessions(&self, limit: usize) -> Result<Vec<Session>, String> {
        let request = serde_json::json!({"v":1, "id":"sessions", "op":"sessions.list",
            "cwd":self.launch.cwd, "limit":limit});
        let mut data =
            bridge::request_op(&self.launch.worker, &request).map_err(|e| e.to_string())?;
        serde_json::from_value(data["items"].take()).map_err(|e| format!("sessions.list: {e}"))
    }

    pub(super) fn latest_session(&self) -> Result<Option<String>, String> {
        // The worker checks directory identity and ranks before applying the limit.
        Ok(self
            .sessions(1)?
            .into_iter()
            .find(|s| s.matches_workspace)
            .map(|s| s.id))
    }

    pub(super) fn load_sessions(&mut self, generation: u64) {
        match self.sessions(50) {
            Ok(items) => {
                let rows = items.into_iter().map(Session::row).collect();
                self.reduce(Action::CompletePicker { generation, rows });
            }
            Err(e) => {
                self.reduce(Action::OpFailed(e));
            }
        }
    }

    pub(super) fn rename_chat(&mut self, session_id: &str, label: &str) {
        if label.is_empty() {
            return;
        }
        let save = prefs_store().and_then(|store| {
            let (mut prefs, revision) = store.read().map_err(|e| e.to_string())?;
            prefs.set_label(session_id, label);
            store.write(prefs, revision).map_err(|e| e.to_string())
        });
        match save {
            Ok(_) => {
                if self.state.chat.session_id.as_deref() == Some(session_id) {
                    self.state.chat.chat_label = Some(label.to_string());
                    self.state.chat.form = None;
                    self.state.chat.form_kind = None;
                    self.reduce(Action::ClosePanel);
                }
            }
            Err(e) => {
                self.reduce(Action::OpFailed(format!("rename chat: {e}")));
            }
        }
    }
}

/// Chat's private preferences live outside every workspace.
pub(super) fn prefs_store() -> Result<llxprt_chat::history::ChatStore, String> {
    let dir = std::env::var_os("LLXPRT_CHAT_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".llxprt-chat")))
        .ok_or("neither LLXPRT_CHAT_HOME nor HOME is set")?;
    Ok(llxprt_chat::history::ChatStore::new(dir))
}

pub(super) fn session_rows(state: &AppState) -> Vec<Row> {
    match (&state.chat.session_id, &state.chat.branch_id) {
        (Some(session), Some(branch)) => vec![Row {
            id: session.clone(),
            label: format!("{session} · {branch}"),
            hint: "current".to_string(),
            enabled: true,
        }],
        (Some(session), None) => vec![Row {
            id: session.clone(),
            label: session.clone(),
            hint: "current".to_string(),
            enabled: true,
        }],
        _ => Vec::new(),
    }
}
