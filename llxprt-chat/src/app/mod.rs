//! Executes the reducer's effects against worker processes and the
//! platform. State changes still go through `reduce`.

mod args;
mod authentication;
mod catalog;
pub(crate) fn initialize_language() {
    if let Ok(store) = catalog::prefs_store() {
        if let Ok((prefs, _)) = store.read() {
            llxprt_chat::i18n::initialize(&prefs.language);
        }
    }
}
mod device;
mod history;
mod probes;
mod turns;

pub use args::{parse_args, LaunchArgs};
pub use probes::Probes;

use history::History;
use llxprt_chat::bridge::{self, BridgeMsg, OpError};
use llxprt_chat::chat::reduce_terminal::TerminalAction;
use llxprt_chat::chat::reducer::{reduce, Action};
use llxprt_chat::chat::state::{AppState, Effect};
use llxprt_chat::host::registry::Registry;
use llxprt_chat::reader::links::Link;
use llxprt_chat::reader::pager::PageRequest;
use llxprt_chat::terminal::{clipboard, CopyRoute};
use std::collections::BTreeMap;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};
use turns::DispatchCall;

/// Pages read ahead for one reading action.
const PREFETCH_PAGES: usize = 4;

/// What only the owner of the terminal can do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TerminalRequest {
    Write(Vec<u8>),
    SafePaste,
    Suspend,
    Redraw,
}

pub struct App {
    pub launch: LaunchArgs,
    pub registry: Registry,
    pub state: AppState,
    history: History,
    probes: Probes,
    login: Option<(u64, device::DeviceLogin)>,
    tx: Sender<BridgeMsg>,
    rx: Receiver<BridgeMsg>,
    handles: Arc<Mutex<BTreeMap<String, Arc<bridge::TurnHandle>>>>,
    terminal_requests: Vec<TerminalRequest>,
}

impl App {
    pub fn new(
        launch: LaunchArgs,
        mut registry: Registry,
        mut state: AppState,
        probes: Probes,
    ) -> Self {
        if let Ok(store) = catalog::prefs_store() {
            if let Ok((prefs, _)) = store.read() {
                state.hide_emoji = prefs.hide_emoji;
                llxprt_chat::i18n::select(&prefs.language, &mut registry);
            }
        }
        state.bindings = launch.bindings.clone();
        state.copy_route = launch.copy_route;
        state.chat.mouse_capture = launch.mouse;
        state.chat.localoauth = launch.localoauth;
        state.chat.tools = if launch.yolo {
            llxprt_chat::bridge::ToolsPolicy::Yolo
        } else {
            llxprt_chat::bridge::ToolsPolicy::None
        };
        let (tx, rx) = std::sync::mpsc::channel();
        Self {
            history: History::new(launch.worker.clone()),
            login: None,
            probes,
            launch,
            registry,
            state,
            tx,
            rx,
            handles: Arc::default(),
            terminal_requests: Vec::new(),
        }
    }

    pub fn take_terminal_requests(&mut self) -> Vec<TerminalRequest> {
        std::mem::take(&mut self.terminal_requests)
    }

    pub fn reduce(&mut self, action: Action) -> Vec<Effect> {
        reduce(&mut self.state, &self.registry, action)
    }

    /// Resolve the ID once, before the first prompt or queued turn.
    pub fn open_launch_session(&mut self) -> Result<(), String> {
        // A project-only launch resumes its coordinator, not a new anonymous
        // conversation. Explicit session selection still takes precedence.
        if self.launch.project.is_some() && self.launch.session.is_none() && !self.launch.resume {
            return self.open_project_home();
        }
        let selected = if self.launch.resume {
            self.latest_session()?
        } else {
            self.launch.session.clone()
        };
        if let Some(session) = selected {
            let prefs = catalog::prefs_store()?.read().map_err(|e| e.to_string())?.0;
            let session = if !self.launch.resume
                && (!llxprt_chat::bridge::valid_session_id(&session)
                    || prefs.labels.values().any(|label| label == &session))
            {
                let request = serde_json::json!({"v":1,"op":"sessions.resolve","id":"resolve","cwd":self.launch.cwd,"session":session});
                let reply = llxprt_chat::bridge::request_op(&self.launch.worker, &request)
                    .map_err(|e| e.to_string())?;
                reply["id"]
                    .as_str()
                    .filter(|id| llxprt_chat::bridge::valid_session_id(id))
                    .ok_or(llxprt_chat::i18n::text("session.invalid"))?
                    .to_owned()
            } else {
                session
            };
            self.launch.session = Some(session.clone());
            self.state.chat.chat_label = prefs.label_for(&session).map(str::to_owned);
            self.state.chat.session_id = Some(session.clone());
            self.open_history(&session);
        } else {
            self.reduce(Action::NewChat);
            if self.launch.resume {
                self.state.chat.notice = Some(llxprt_chat::i18n::text("session.none").into());
            }
        }
        Ok(())
    }

    pub fn drain_bridge(&mut self) {
        self.poll_login();
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                BridgeMsg::Event { request_id, event } => {
                    self.reduce(Action::WorkerEvent { request_id, event });
                }
                BridgeMsg::Done {
                    request_id,
                    outcome,
                } => self.handle_done(&request_id, outcome),
            }
        }
    }

    /// Cancel any running turn before the terminal is restored.
    pub fn shutdown(&mut self) {
        self.login = None;
        if let Ok(map) = self.handles.lock() {
            for handle in map.values() {
                handle.cancel();
            }
        }
    }

    pub fn handle_effects(&mut self, effects: Vec<Effect>) {
        for effect in effects {
            self.handle_effect(effect);
        }
        if self.state.bench.loaded {
            if let Err(e) = self.save_project() {
                self.state.chat.error = Some(e);
            }
        }
    }

    fn handle_effect(&mut self, effect: Effect) {
        match effect {
            Effect::RefreshProject => {
                if let Err(e) = self.refresh_project() {
                    self.state.bench.enabled = false;
                    self.state.surface.focus = None;
                    self.state.chat.error = Some(e);
                }
            }
            Effect::DispatchTurn {
                request_id,
                prompt,
                binding,
                session,
                branch,
                tools,
            } => self.spawn_dispatch(DispatchCall {
                request_id: &request_id,
                prompt: &prompt,
                binding: &binding,
                session: session.as_deref(),
                branch: branch.as_deref(),
                tools,
            }),
            Effect::CancelTurn { request_id } => {
                if let Ok(map) = self.handles.lock() {
                    if let Some(handle) = map.get(&request_id) {
                        handle.cancel();
                    }
                }
            }
            Effect::OpenPicker { generation, .. } => {
                // Backed by the confirmed session only.
                let rows = catalog::session_rows(&self.state);
                self.reduce(Action::CompletePicker { generation, rows });
            }
            Effect::ShowError(message) => {
                self.reduce(Action::SetError(message));
            }
            Effect::OpenHistory { session } => self.open_history(&session),
            Effect::LoadPage(request) => self.load_page(request),
            Effect::OpenLink(link) => self.open_link(&link),
            Effect::LoadSessions { generation } => self.load_sessions(generation),
            Effect::ToggleEmoji => {
                let hide = !self.state.hide_emoji;
                let result = catalog::prefs_store().and_then(|store| {
                    let (mut prefs, revision) = store.read().map_err(|e| e.to_string())?;
                    prefs.hide_emoji = hide;
                    store.write(prefs, revision).map_err(|e| e.to_string())
                });
                match result {
                    Ok(_) => self.state.hide_emoji = hide,
                    Err(e) => {
                        self.reduce(Action::SetError(e));
                    }
                }
            }
            Effect::Language(code) => {
                let result = catalog::prefs_store().and_then(|store| {
                    let (mut prefs, revision) = store.read().map_err(|e| e.to_string())?;
                    prefs.language.clone_from(&code);
                    store.write(prefs, revision).map_err(|e| e.to_string())
                });
                match result {
                    Ok(_) => llxprt_chat::i18n::select(&code, &mut self.registry),
                    Err(e) => {
                        self.reduce(Action::SetError(e));
                    }
                }
            }
            Effect::RenameChat { session_id, label } => self.rename_chat(&session_id, &label),
            Effect::LoadProviders { generation } => self.load_providers(generation),
            Effect::LoadAuthentication { generation } => self.load_authentication(generation),
            Effect::StartDeviceLogin { generation } => self.start_login(generation),
            Effect::CheckAuthentication {
                generation,
                id,
                revision,
                kind,
            } => self.check_authentication(generation, id, revision, kind),
            Effect::LoadAuthLoginInstructions {
                generation,
                id,
                revision,
            } => self.auth_login_instructions(generation, id, revision),
            Effect::LoadModels {
                generation,
                connection,
                revision,
            } => self.load_models(generation, &connection, revision),
            Effect::LoadProfiles { generation } => self.load_profiles(generation),
            Effect::SaveConnection {
                data,
                generation: _,
            } => self.save_connection(data),
            Effect::SaveProfile {
                patch,
                base_revision,
                apply_locally: _,
            } => self.save_profile(patch, base_revision),
            Effect::LoadLayout => self.load_layout(),
            Effect::SaveLayout { order, revision } => self.save_layout(order, revision),
            Effect::LoadWorktrees { generation } => self.load_worktrees(generation),
            Effect::RecheckWorktree {
                generation,
                preview,
            } => self.recheck_worktree(generation, preview),
            Effect::Copy {
                route,
                text,
                partial,
            } => self.copy(route, text, partial),
            Effect::SafePaste => self.terminal_requests.push(TerminalRequest::SafePaste),
            Effect::Suspend => self.terminal_requests.push(TerminalRequest::Suspend),
            Effect::Redraw => self.terminal_requests.push(TerminalRequest::Redraw),
            Effect::ClosePanel | Effect::RestoreFocus | Effect::Activate(_) => {}
        }
    }

    fn history_failed(&mut self, error: OpError) {
        let message = match &error {
            OpError::Rejected { code, .. } if code == "stale_cursor" => {
                llxprt_chat::i18n::text("session.changed").to_owned()
            }
            _ => format!("history: {error}"),
        };
        self.reduce(Action::OpFailed(message));
    }

    fn open_history(&mut self, session: &str) {
        match self.history.branches(session) {
            Ok(branches) => {
                if let Some(request) = self.state.chat.reader.set_index(&branches) {
                    self.load_page(request);
                }
            }
            Err(error) => self.history_failed(error),
        }
    }

    /// Load the wanted page and a bounded number of neighbours.
    fn load_page(&mut self, request: PageRequest) {
        let Some(session) = self.state.chat.session_id.clone() else {
            return;
        };
        let mut next = Some(request);
        for _ in 0..PREFETCH_PAGES {
            let Some(request) = next else {
                break;
            };
            match self.history.load(&session, &request) {
                Ok(page) => self.state.chat.reader.load(page, request.side),
                Err(error) => return self.history_failed(error),
            }
            next = self.state.chat.reader.wanted();
        }
    }

    fn open_link(&mut self, link: &Link) {
        let spawned = Command::new(&self.launch.opener)
            .arg(link.as_str())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            // Suspending the chat must not stop what it opened.
            .process_group(0)
            .spawn();
        match spawned {
            Ok(mut child) => {
                let report = self.probes.reporter();
                std::thread::spawn(move || {
                    let failure = match child.wait() {
                        Ok(status) if status.success() => return,
                        Ok(status) => status.to_string(),
                        Err(error) => error.to_string(),
                    };
                    // The loop has ended if nothing receives this.
                    let _ = report.send(Action::OpFailed(format!("open link: {failure}")));
                });
            }
            Err(error) => {
                self.reduce(Action::OpFailed(format!("open link: {error}")));
            }
        }
    }

    fn copy(&mut self, route: CopyRoute, text: String, partial: bool) {
        let bytes = text.len();
        let sent = match route {
            CopyRoute::Osc52 => clipboard::osc52(&text).map(|sequence| {
                self.terminal_requests
                    .push(TerminalRequest::Write(sequence));
                llxprt_chat::i18n::render("copy.done", &[&bytes.to_string()])
            }),
            CopyRoute::Tmux => clipboard::tmux_buffer(&text)
                .map(|()| llxprt_chat::i18n::render("copy.tmux", &[&bytes.to_string()])),
            // The reducer shows the text instead of asking for this.
            CopyRoute::Select => return,
        };
        let action = match sent {
            Ok(mut message) => {
                if partial {
                    message.push_str(" Loaded part only.");
                }
                TerminalAction::Notice(message)
            }
            Err(error) => TerminalAction::ViewText {
                text,
                note: error.to_string(),
            },
        };
        self.reduce(Action::Terminal(action));
    }
}
