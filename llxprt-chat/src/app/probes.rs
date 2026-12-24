//! Background status readings, worktree inspection and the saved layout.

use super::{catalog, App};
use llxprt_chat::chat::reduce_status::{scope, StatusAction};
use llxprt_chat::chat::reduce_worktrees::{usage, TreeAction};
use llxprt_chat::chat::reducer::Action;
use llxprt_chat::chat::state::PanelKind;
use llxprt_chat::history::ChatStore;
use llxprt_chat::probe::command::Cancel;
use llxprt_chat::status::{default_layout, Monitor, Scope};
use llxprt_chat::worktrees::{recheck, Inspector, WorktreeFacts};
use std::sync::mpsc::{Receiver, Sender};
use std::time::Instant;

pub struct Probes {
    monitor: Monitor,
    /// The verified workspace; chat facts are added per reading.
    workspace: Scope,
    tx: Sender<Action>,
    rx: Receiver<Action>,
    inspection: Cancel,
}

impl Probes {
    pub fn new(monitor: Monitor, mut workspace: Scope) -> Self {
        workspace.pin_identity();
        let (tx, rx) = std::sync::mpsc::channel();
        Self {
            monitor,
            workspace,
            tx,
            rx,
            inspection: Cancel::default(),
        }
    }

    /// For work whose outcome arrives later.
    pub fn reporter(&self) -> Sender<Action> {
        self.tx.clone()
    }

    pub fn verify_workspace(&self) -> std::io::Result<()> {
        self.workspace.verify_workspace()
    }
}

impl App {
    /// Register the fields and show the saved layout.
    pub fn open_status(&mut self) {
        self.state.status.fields = self.probes.monitor.fields();
        self.state.status.layout = default_layout();
        self.load_layout();
    }

    /// Deliver finished inspections and advance visible sources.
    pub fn refresh_status(&mut self) {
        while let Ok(action) = self.probes.rx.try_recv() {
            let effects = self.reduce(action);
            self.handle_effects(effects);
        }
        let stack = &self.state.chat.panel_stack;
        if !stack.iter().any(|p| p.kind == PanelKind::Worktrees) {
            self.probes.inspection.cancel();
        }
        let reading = scope(&self.state, &self.probes.workspace);
        let wanted = self.state.status.wanted();
        self.state.status.cells =
            self.probes
                .monitor
                .poll(Instant::now(), &reading, &wanted, &self.state);
    }

    /// Run one inspection off the UI thread, replacing any earlier one.
    fn inspect(
        &mut self,
        finish: impl FnOnce(Result<llxprt_chat::worktrees::Inventory, String>) -> Action
            + Send
            + 'static,
    ) {
        self.probes.inspection.cancel();
        self.probes.inspection = Cancel::default();
        let cancel = self.probes.inspection.clone();
        let tx = self.probes.tx.clone();
        let cwd = self.probes.workspace.cwd.clone();
        let inspector = Inspector::new(self.launch.worker.clone());
        let usage = usage(&self.state.chat);
        let verified = self.probes.verify_workspace().map_err(|e| e.to_string());
        std::thread::spawn(move || {
            let result = verified.and_then(|()| inspector.inspect(&cwd, &usage, &cancel));
            // The receiver lives as long as the event loop.
            let _ = tx.send(finish(result));
        });
    }

    pub(super) fn load_worktrees(&mut self, generation: u64) {
        self.inspect(move |result| Action::Trees(TreeAction::Loaded { generation, result }));
    }

    pub(super) fn recheck_worktree(&mut self, generation: u64, preview: Box<WorktreeFacts>) {
        self.inspect(move |result| {
            Action::Trees(TreeAction::Checked {
                generation,
                outcome: recheck(&preview, &result),
            })
        });
    }

    pub(super) fn load_layout(&mut self) {
        let read = catalog::prefs_store().and_then(|store| store.read().map_err(|e| e.to_string()));
        let action = match read {
            Ok((prefs, revision)) => StatusAction::Loaded {
                order: if prefs.field_order.is_empty() {
                    default_layout()
                } else {
                    prefs.field_order
                },
                revision,
            },
            Err(why) => StatusAction::Failed(format!("status layout: {why}")),
        };
        self.reduce(Action::Status(action));
    }

    pub(super) fn save_layout(&mut self, order: Vec<String>, revision: u64) {
        let write = |store: ChatStore| -> Result<(), String> {
            let (mut prefs, _) = store.read().map_err(|e| e.to_string())?;
            prefs.field_order = order.clone();
            store.write(prefs, revision).map_err(|e| e.to_string())?;
            Ok(())
        };
        let action = match catalog::prefs_store().and_then(write) {
            Ok(()) => StatusAction::Saved { order },
            Err(why) => StatusAction::Failed(format!("not saved: {why}; reopen to reload")),
        };
        self.reduce(Action::Status(action));
    }
}
