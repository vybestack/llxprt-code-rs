//! Worker catalog reads and saves behind the pickers and forms.

use super::App;
use llxprt_chat::bridge;
use llxprt_chat::chat::controls::Row;
use llxprt_chat::chat::reducer::Action;
use llxprt_chat::chat::state::AppState;

#[derive(serde::Deserialize)]
struct Session {
    id: String,
    #[serde(default)]
    last_activity: u64,
    matches_workspace: bool,
    workspace_error: Option<String>,
    branch_heads: Vec<Head>,
}

#[derive(serde::Deserialize)]
struct Head {
    branch_id: String,
}

#[derive(serde::Deserialize)]
struct SessionState {
    id: String,
    status: String,
    reason: Option<String>,
}

#[derive(serde::Deserialize)]
struct SessionPage {
    next_cursor: Option<String>,
    items: Vec<Session>,
    states: Vec<SessionState>,
}

impl Session {
    fn row(self) -> Row {
        let hint = match self.workspace_error {
            Some(reason) => format!("Unavailable: {reason}"),
            None if !self.matches_workspace => {
                "Unavailable: No matching workspace. Choose New chat.".into()
            }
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

    fn sessions(&self, limit: usize) -> Result<SessionPage, String> {
        let mut request = serde_json::json!({"v":1, "id":"sessions", "op":"sessions.list",
            "cwd":self.launch.cwd, "limit":limit});
        collect_pages(limit, |cursor| {
            if let Some(c) = cursor {
                request["cursor"] = c.into();
            }
            let data =
                bridge::request_op(&self.launch.worker, &request).map_err(|e| e.to_string())?;
            serde_json::from_value(data).map_err(|e| format!("sessions.list: {e}"))
        })
    }

    pub(super) fn latest_session(&self) -> Result<Option<String>, String> {
        latest_session(self.sessions(1)?)
    }

    pub(super) fn load_sessions(&mut self, generation: u64) {
        match self.sessions(50) {
            Ok(page) => {
                let labels = prefs_store()
                    .ok()
                    .and_then(|store| store.read().ok())
                    .map(|(prefs, _)| prefs)
                    .unwrap_or_default();
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs();
                let mut secondary: std::collections::BTreeSet<_> = page
                    .items
                    .iter()
                    .filter(|s| !s.matches_workspace || s.workspace_error.is_some())
                    .map(|s| s.id.clone())
                    .collect();
                secondary.extend(page.states.iter().map(|s| format!("unavailable:{}", s.id)));
                let mut rows: Vec<_> = page
                    .items
                    .into_iter()
                    .map(|session| {
                        let age = now.saturating_sub(session.last_activity / 1_000_000_000);
                        let session_time = session.last_activity;
                        let mut row = session.row();
                        let name = llxprt_chat::chat::state::display_name(
                            &row.id,
                            labels.label_for(&row.id),
                        );
                        if secondary.contains(&row.id) {
                            row.label = format!("Other · {name}");
                        } else {
                            let marker = if self.state.chat.session_id.as_ref() == Some(&row.id) {
                                "* "
                            } else {
                                ""
                            };
                            let when = match age {
                                _ if session_time == 0 => "—".into(),
                                0..60 => "now".into(),
                                60..3600 => format!("{}m", age / 60),
                                3600..86400 => format!("{}h", age / 3600),
                                _ => format!("{}d", age / 86400),
                            };
                            row.label = format!("{marker}{when} · {name}");
                            if name != row.id {
                                row.label.push_str(&format!(" ({})", row.id));
                            }
                            if let Some(label) = labels.label_for(&row.id) {
                                row.hint.push_str(label);
                            }
                        }
                        row
                    })
                    .collect();
                rows.extend(page.states.into_iter().map(|state| Row {
                    id: format!("unavailable:{}", state.id),
                    label: format!("{} ({})", state.id, state.status),
                    hint: format!(
                        "Unavailable: {}",
                        state.reason.unwrap_or_else(|| {
                            llxprt_chat::i18n::text("sessions.unreadable").into()
                        })
                    ),
                    enabled: true,
                }));
                if !secondary.is_empty() {
                    let label = if rows.len() == secondary.len() {
                        llxprt_chat::i18n::text("sessions.none")
                    } else {
                        llxprt_chat::i18n::text("sessions.others")
                    };
                    rows.push(Row {
                        id: ":others".into(),
                        label: label.into(),
                        hint: String::new(),
                        enabled: true,
                    });
                }
                if self.state.chat.picker_generation == generation {
                    self.state.chat.picker.secondary = secondary;
                }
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
                    if self.state.bench.loaded {
                        self.state
                            .bench
                            .labels
                            .insert(session_id.into(), label.into());
                        for id in self.registry.panels.instances("sessions") {
                            self.state.bench.sessions(id);
                        }
                    }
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
    let dir = llxprt_chat::app_paths::chat_dir()?;
    Ok(llxprt_chat::history::ChatStore::new(dir))
}

fn collect_pages(
    limit: usize,
    mut read: impl FnMut(Option<String>) -> Result<SessionPage, String>,
) -> Result<SessionPage, String> {
    let mut page = read(None)?;
    // The worker ranks before slicing and repeats all unavailable states on every page.
    if limit > 1 {
        let mut offset = 0;
        while let Some(cursor) = page.next_cursor.take() {
            let next = cursor
                .parse::<usize>()
                .map_err(|_| "Invalid session cursor")?;
            if next <= offset {
                return Err("Session cursor did not advance".into());
            }
            offset = next;
            let more = read(Some(cursor))?;
            page.items.extend(more.items);
            page.next_cursor = more.next_cursor;
        }
    }
    Ok(page)
}

fn latest_session(page: SessionPage) -> Result<Option<String>, String> {
    if let Some(state) = page.states.first() {
        return Err(format!(
            "Cannot determine the latest session: {} is {}. Retry or choose --session ID.",
            state.id, state.status
        ));
    }
    Ok(page
        .items
        .into_iter()
        .find(|session| session.matches_workspace)
        .map(|session| session.id))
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

use llxprt_chat::history::store::PrivateStore;
use llxprt_chat::workbench::Catalog;
impl App {
    fn project_store(&self) -> Result<PrivateStore<Catalog>, String> {
        use std::os::unix::fs::MetadataExt;
        self.probes.verify_workspace().map_err(|e| e.to_string())?;
        let meta = self.launch.cwd.metadata().map_err(|e| e.to_string())?;
        let dir = llxprt_chat::app_paths::chat_dir()?
            .join("projects")
            .join(format!("{}-{}", meta.dev(), meta.ino()));
        Ok(PrivateStore::new(dir))
    }
    pub(super) fn open_project_home(&mut self) -> Result<(), String> {
        self.refresh_project()?;
        let b = &self.state.bench;
        if let Some(id) = b.project.coordinator.clone() {
            if !bridge::valid_session_id(&id)
                || b.unavailable.contains(&id)
                || !b.project.members.contains_key(&id)
            {
                return Err(llxprt_chat::i18n::text("bench.unavailable").into());
            }
            let chat = &mut self.state.chat;
            chat.session_id = Some(id.clone());
            chat.branch_id = b.available.get(&id).cloned().flatten();
            chat.chat_label = b.labels.get(&id).cloned();
            let profile = &b.project.members[&id];
            if !profile.name.is_empty() {
                chat.binding = profile.binding();
            }
            if b.available.contains_key(&id) {
                self.open_history(&id);
            }
        } else {
            let tools = self.state.chat.tools;
            self.reduce(Action::NewChat);
            let b = &mut self.state.bench;
            b.project.coordinator = self.state.chat.session_id.clone();
            if let Some(p) = &b.project.lead {
                self.state.chat.binding = p.binding();
            }
            self.state.chat.tools = tools;
        }
        Ok(())
    }
    pub(super) fn refresh_project(&mut self) -> Result<(), String> {
        let page = self.sessions(50)?;
        let labels = prefs_store()?.read().map_err(|e| e.to_string())?.0.labels;
        if !self.state.bench.loaded {
            let (project, revision) = self.project_store()?.read().map_err(|e| e.to_string())?;
            let cwd = self.launch.cwd.canonicalize().map_err(|e| e.to_string())?;
            let b = &mut self.state.bench;
            // Older workers may not list profiles. Don't prevent browsing local chats.
            if let Ok(data) = bridge::call_op(
                &self.launch.worker,
                "project-profiles",
                "profiles.list",
                None,
            ) {
                if let Ok(rows) = bridge::decode_profile_rows(&data) {
                    b.models = rows
                        .into_iter()
                        .filter(|row| row.invalid.is_none())
                        .map(|row| (row.name, (row.revision, row.model)))
                        .collect();
                }
            }
            let fallback = self
                .launch
                .project
                .clone()
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| {
                    cwd.file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned()
                });
            b.restore(
                project,
                fallback,
                self.state.chat.session_id.as_deref().unwrap_or_default(),
            );
            b.revision = revision;
            b.loaded = true;
            let chat = &mut self.state.chat;
            if let Some(p) = chat
                .session_id
                .as_ref()
                .and_then(|id| b.project.members.get(id))
            {
                if !p.name.is_empty() && chat.binding.overrides.is_null() {
                    chat.binding = p.binding();
                }
            }
            b.remember(chat);
        }
        let b = &mut self.state.bench;
        b.labels = labels;
        b.available.clear();
        b.unavailable.clear();
        for session in page.items {
            if session.matches_workspace && session.workspace_error.is_none() {
                b.available.insert(
                    session.id,
                    session.branch_heads.first().map(|h| h.branch_id.clone()),
                );
            } else {
                b.unavailable.insert(session.id);
            }
        }
        b.unavailable.extend(page.states.into_iter().map(|s| s.id));
        for id in self.registry.panels.instances("sessions") {
            b.sessions(id);
        }
        Ok(())
    }
    pub(super) fn save_project(&mut self) -> Result<(), String> {
        let b = &mut self.state.bench;
        let binding = &mut self.state.chat.binding;
        if binding.profile_revision.is_none()
            && binding.overrides.is_null()
            && binding.model.is_none()
        {
            if let Some((revision, _)) = b.models.get(&binding.profile) {
                binding.profile_revision = Some(*revision);
            }
        }
        b.remember(&self.state.chat);
        if !b.changed() {
            return Ok(());
        }
        let store = self.project_store()?;
        let b = &mut self.state.bench;
        let catalog = b.catalog();
        b.revision = store
            .write(catalog.clone(), b.revision)
            .map_err(|e| format!("Project not saved: {e}"))?;
        b.persisted = catalog;
        for id in self.registry.panels.instances("sessions") {
            b.sessions(id);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(id: &str) -> Session {
        Session {
            id: id.into(),
            last_activity: 0,
            matches_workspace: true,
            workspace_error: None,
            branch_heads: Vec::new(),
        }
    }

    #[test]
    fn continue_refuses_to_guess_when_any_session_store_is_unavailable() {
        let result = latest_session(SessionPage {
            next_cursor: None,
            items: vec![session("older-known-session")],
            states: vec![SessionState {
                id: "newer-busy-session".into(),
                status: "busy".into(),
                reason: Some("session is in use".into()),
            }],
        });
        assert!(result
            .unwrap_err()
            .contains("Cannot determine the latest session"));
    }

    #[test]
    fn continue_uses_the_most_recent_available_matching_session() {
        let selected = latest_session(SessionPage {
            next_cursor: None,
            items: vec![session("latest"), session("older")],
            states: Vec::new(),
        });
        assert_eq!(selected.unwrap().as_deref(), Some("latest"));
    }

    #[test]
    fn session_picker_names_foreign_workspace_and_recovery_action() {
        let mut foreign = session("other-workspace-session");
        foreign.matches_workspace = false;
        foreign.workspace_error =
            Some("Session is pinned to /different/workspace. Choose New chat.".into());
        let row = foreign.row();

        assert_eq!(row.id, "other-workspace-session");
        assert!(row.label.contains("other-workspace-session"));
        assert!(row.hint.contains("Choose New chat"));
        assert!(row.enabled);
    }

    #[test]
    fn second_page_and_busy_state_are_available_once() {
        let page = collect_pages(50, |cursor| {
            let first = cursor.is_none();
            Ok(SessionPage {
                items: (0..if first { 50 } else { 3 })
                    .map(|i| session(&format!("{first}-{i}")))
                    .collect(),
                next_cursor: first.then(|| "50".into()),
                states: vec![SessionState {
                    id: "busy".into(),
                    status: "busy".into(),
                    reason: None,
                }],
            })
        })
        .unwrap();
        assert_eq!(page.items.len(), 53);
        assert_eq!(page.states.len(), 1);
    }
}
