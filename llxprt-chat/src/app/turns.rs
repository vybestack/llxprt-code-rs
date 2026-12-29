//! Turn processes: dispatch one worker per turn and confirm its end.

use super::App;
use llxprt_chat::bridge::{self, ProcessOutcome};
use llxprt_chat::chat::reducer::Action;

pub(super) struct DispatchCall<'a> {
    pub request_id: &'a str,
    pub prompt: &'a str,
    pub binding: &'a llxprt_chat::chat::state::FrozenBinding,
    pub session: Option<&'a str>,
    pub branch: Option<&'a str>,
    pub tools: llxprt_chat::bridge::ToolsPolicy,
}

impl App {
    pub(super) fn handle_done(&mut self, request_id: &str, outcome: ProcessOutcome) {
        let expected_session = self.state.chat.running_session.clone();
        match bridge::confirm_turn(request_id, expected_session.as_deref(), &outcome) {
            bridge::TurnOutcome::Completed(result) => {
                let effects = self.reduce(Action::TurnCompleted {
                    request_id: request_id.to_string(),
                    summary: result.summary,
                    session_id: result.session_id,
                    branch_id: result.branch_id,
                    turn: result.turn,
                    attempt: result.attempt,
                    replayed: result.replayed,
                });
                // TurnCompleted may dispatch the queued head.
                self.handle_effects(effects);
            }
            bridge::TurnOutcome::Rejected {
                code,
                message,
                exit,
                ..
            } => {
                self.reduce(Action::TurnFailed {
                    request_id: request_id.to_string(),
                    code,
                    message,
                    exit,
                });
            }
            bridge::TurnOutcome::Uncertain {
                code,
                message,
                exit,
            } => {
                self.reduce(Action::TurnFailed {
                    request_id: request_id.to_string(),
                    code,
                    message: format!("completion uncertain: {message}"),
                    exit,
                });
            }
        }
    }

    pub(super) fn spawn_dispatch(&mut self, call: DispatchCall<'_>) {
        let request_id = call.request_id;
        let prompt = call.prompt;
        let binding = call.binding;
        // State first: if the spawn fails the turn is marked failed and
        // the prompt is restored by the reducer.
        let session = call
            .session
            .map(str::to_string)
            .or_else(|| self.launch.session.clone());
        let effects = self.reduce(Action::TurnStarted {
            request_id: request_id.to_string(),
            prompt: prompt.to_string(),
        });
        if let Some(turn) = &mut self.state.chat.running {
            turn.tools = call.tools;
        }
        self.handle_effects(effects);
        if let Err(e) = self.probes.verify_workspace() {
            self.reduce(Action::TurnFailed {
                request_id: request_id.to_string(),
                code: "workspace".to_string(),
                message: e.to_string(),
                exit: 2,
            });
            return;
        }
        // The captured session/branch win over the foreground chat's
        // current values: a queued item never follows a chat switch.
        let mut request = bridge::TurnRequest::bound(
            bridge::TurnLaunch {
                id: request_id.to_string(),
                profile: binding.profile.clone(),
                cwd: self.launch.cwd.clone(),
                prompt: prompt.to_string(),
                session,
                branch: call.branch.map(str::to_string),
                localoauth: self.launch.localoauth,
            },
            binding.clone(),
        );
        request.promptset.clone_from(&self.launch.promptset);
        request.avoid_emoji = self.state.hide_emoji;
        request.tools = call.tools;
        if let Err(e) = bridge::spawn_turn(
            self.launch.worker.clone(),
            request,
            self.tx.clone(),
            self.handles.clone(),
        ) {
            self.reduce(Action::TurnFailed {
                request_id: request_id.to_string(),
                code: "spawn".to_string(),
                message: e.to_string(),
                exit: 2,
            });
        }
    }
}
