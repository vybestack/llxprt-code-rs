//! The lifecycle of the turn in flight: start, streamed events,
//! completion, failure and cancellation.

use super::reducer::Action;
use super::state::{AppState, ChatState, Effect, RunningTurn};
use crate::bridge::WorkerEvent;
use crate::reader::Saved;

/// Warnings kept for the notice line.
const WARNING_CAP: usize = 8;

pub fn reduce(state: &mut AppState, action: Action) -> Vec<Effect> {
    let chat = &mut state.chat;
    match action {
        Action::TurnStarted { request_id, prompt } => {
            let session = chat.session_id.clone();
            chat.running_session = session.clone();
            chat.reader.begin_turn(&prompt);
            chat.running = Some(RunningTurn {
                tools: chat.tools,
                request_id,
                prompt,
                session,
                turn: None,
                attempt: None,
                cancelling: false,
            });
            chat.live_warnings.clear();
            // The new turn belongs after the newest saved one.
            chat.reader
                .jump_tail()
                .map(Effect::LoadPage)
                .into_iter()
                .collect()
        }
        Action::WorkerEvent { request_id, event } => {
            worker_event(chat, &request_id, event);
            vec![]
        }
        done @ Action::TurnCompleted { .. } => completed(state, done),
        Action::TurnFailed {
            request_id,
            code,
            message,
            exit,
        } => {
            let login_hint = if chat.localoauth {
                "--localoauth --oauth-login"
            } else {
                "run --oauth-login"
            };
            let error = if message.contains("provider_code=model_not_found")
                && !message.contains("completion uncertain")
            {
                crate::i18n::render(
                    "bench.model",
                    &[&state.bindings.keys("palette").unwrap_or_default()],
                )
            } else if super::device::available(chat.localoauth) && message.contains(login_hint) {
                crate::i18n::text("auth.retry").into()
            } else if code == "auth_required" {
                crate::i18n::text("auth.check").into()
            } else {
                crate::i18n::render(
                    "turn.failure",
                    &[&code.to_string(), &exit.to_string(), &message.to_string()],
                )
            };
            failed(chat, &request_id, error)
        }
        Action::CancelTurn => match &mut chat.running {
            Some(running) if !running.cancelling => {
                running.cancelling = true;
                vec![Effect::CancelTurn {
                    request_id: running.request_id.clone(),
                }]
            }
            _ => vec![],
        },
        _ => vec![],
    }
}

/// A stale event must not touch a newer turn.
fn current(chat: &ChatState, request_id: &str) -> bool {
    chat.running
        .as_ref()
        .is_some_and(|r| r.request_id == request_id)
}

fn worker_event(chat: &mut ChatState, request_id: &str, event: WorkerEvent) {
    if !current(chat, request_id) {
        return;
    }
    match event {
        WorkerEvent::Warning(text) => {
            if chat.live_warnings.len() == WARNING_CAP {
                chat.live_warnings.remove(0);
            }
            chat.live_warnings.push(text);
        }
        event => chat.reader.event(event),
    }
}

fn completed(state: &mut AppState, action: Action) -> Vec<Effect> {
    let Action::TurnCompleted {
        request_id,
        summary,
        session_id,
        branch_id,
        turn,
        attempt,
        replayed,
    } = action
    else {
        return vec![];
    };
    let chat = &mut state.chat;
    if !current(chat, &request_id) {
        return vec![];
    }
    // Move the pending chain only when its own predecessor succeeds.
    // A journal rollover can retire the old tip before the queue drains.
    if let (Some(session), Some(branch)) = (&session_id, &branch_id) {
        for item in &mut chat.queue {
            if item.session == chat.running_session
                && item.branch == chat.branch_id
                && chat.running_session.as_ref().is_none_or(|id| id == session)
            {
                item.session = Some(session.clone());
                item.branch = Some(branch.clone());
            }
        }
    }
    chat.running = None;
    if let Some(id) = session_id {
        chat.session_id = Some(id);
    }
    if let Some(id) = &branch_id {
        chat.branch_id = Some(id.clone());
    }
    let reload = chat.reader.finish_turn(Saved {
        // Confirmed replies always name a branch; the request id is
        // an equally unique identity otherwise.
        branch: branch_id.unwrap_or(request_id),
        turn,
        attempt,
        replayed,
        summary,
    });
    chat.live_warnings.clear();
    chat.running_session = None;
    reload
        .map(Effect::LoadPage)
        .into_iter()
        .chain(crate::chat::reduce_queue::drain_after_completion(state))
        .collect()
}

fn failed(chat: &mut ChatState, request_id: &str, error: String) -> Vec<Effect> {
    if !current(chat, request_id) {
        return vec![];
    }
    let Some(running) = chat.running.take() else {
        return vec![];
    };
    chat.reader.abandon_turn();
    chat.live_warnings.clear();
    chat.running_session = None;
    crate::chat::reduce_queue::pause_queue_on_failure(chat);
    chat.error = Some(error.clone());
    chat.failed_prompt = Some(running.prompt);
    vec![Effect::ShowError(error)]
}
