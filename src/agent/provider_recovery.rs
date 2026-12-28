//! Resume only committed replies and completions. An unresolved provider intent
//! terminates indeterminate; no transport retry can be synthesized by replay.
use super::*;
impl Turn<'_> {
    pub(super) fn resume_or_begin(
        &self,
        store: &SessionStore,
        reserved: &ReservedRequest,
        requests: History,
        tools: &[crate::tools::ToolSpec],
    ) -> Result<AttemptState, AgentError> {
        let mut recovered = match store.recover_provider_turns(reserved) {
            Ok(recovered) => recovered,
            Err(error) => {
                let rounds = archived_rounds(store, reserved, reserved.round_count)?;
                return Err(self.dead_coded(
                    store,
                    reserved,
                    crate::envelope::Code::Session,
                    "provider-indeterminate",
                    &error.to_string(),
                    &rounds,
                ));
            }
        };
        let carried = store.seed_progress(reserved).map_or(0, |p| p.0);
        if carried == 0 && recovered.rounds.is_empty() && recovered.replies.is_empty() {
            return self.begin_attempt(store, reserved, requests, tools);
        }
        let final_reply = restore_responses(&mut recovered)?;
        let mut rounds = archived_rounds(store, reserved, carried)?;
        rounds.extend(recovered.rounds);
        let ids = rounds
            .iter()
            .flat_map(|r| r.calls.iter().map(|c| c.id.clone()))
            .collect();
        let mut usage = recovered_usage(&rounds);
        rounds.iter_mut().for_each(RoundRecord::release_reply);
        if let Some(reply) = &final_reply {
            self.check_finish(store, reserved, reply, &rounds)?;
            usage.assistant_bytes = usage
                .assistant_bytes
                .saturating_add(reply.assistant_bytes());
            self.enforce_usage(store, reserved, &rounds, &usage)?;
            self.emit_response(store, reserved, &rounds, reply)?;
        }
        let mut attempt = AttemptState {
            requests,
            rounds,
            current: final_reply,
            ids,
            usage,
            budget_exhausted: false,
        };
        if attempt.current.is_none() {
            self.request_next_round(store, reserved, tools, &mut attempt)?;
        }
        Ok(attempt)
    }
}

fn archived_rounds(
    store: &SessionStore,
    reserved: &ReservedRequest,
    count: usize,
) -> Result<Vec<RoundRecord>, AgentError> {
    if count == 0 {
        return Ok(Vec::new());
    }
    let mut rounds = store.rounds(reserved).map_err(AgentError::from_store)?;
    if rounds.len() < count {
        return Err(AgentError::from_store(crate::session::StoreError::Stale));
    }
    rounds.truncate(count);
    Ok(rounds)
}

fn recovered_usage(rounds: &[RoundRecord]) -> TurnUsage {
    TurnUsage {
        assistant_bytes: rounds
            .iter()
            .map(|r| r.assistant.len().saturating_add(r.thinking.len()))
            .sum(),
        args_bytes: rounds
            .iter()
            .flat_map(|r| &r.calls)
            .map(|c| c.args.len())
            .sum(),
        output_bytes: rounds
            .iter()
            .flat_map(|r| &r.calls)
            .map(|c| c.result.len())
            .sum(),
        total_calls: rounds.iter().map(|r| r.calls.len()).sum(),
    }
}

fn restore_responses(
    recovered: &mut crate::session::log_file::Recovery,
) -> Result<Option<LlmResult>, AgentError> {
    let mut final_reply = None;
    for bytes in &recovered.replies {
        let reply: LlmResult = serde_json::from_slice(bytes).map_err(|_| {
            AgentError::new(
                crate::envelope::Code::Session,
                "provider-recovery",
                "admitted reply corrupt",
            )
        })?;
        if reply.calls.is_empty() {
            final_reply = Some(reply);
        } else {
            final_reply = None;
            if let Some(round) = recovered
                .rounds
                .iter_mut()
                .find(|r| r.calls.first().map(|c| &c.id) == reply.calls.first().map(|c| &c.id))
            {
                round.assistant = reply.text;
                round.thinking = reply.thinking;
                round.continuation = reply.continuation;
            }
        }
    }
    Ok(final_reply)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fresh_agent_finishes_admitted_reply_without_another_provider_request() {
        let root = tempfile::tempdir().unwrap();
        let store =
            SessionStore::load_at(&crate::session::SessionId::fresh(), root.path()).unwrap();
        let reserved = store.start_request(None, None, "P", root.path()).unwrap();
        let mut reply = super::super::naming_recovery_tests::reply(vec![]);
        use crate::log_fixture::Fixture;
        store.admit(&reserved, &mut reply).unwrap();
        let state = store.snapshot().unwrap();
        drop(store);
        let fresh = SessionStore::load_at(
            &crate::session::SessionId::parse(&state.session_id).unwrap(),
            root.path(),
        )
        .unwrap();
        let new = fresh.start_request(None, None, "P", root.path()).unwrap();
        let agent = CodingAgent::with_backend(
            Box::new(super::super::tests::MockBackend::new(vec![])),
            root.path().into(),
            false,
        );
        assert_eq!(agent.run(&fresh, &new).unwrap().summary, "done");
        assert_eq!(agent.model_calls(), 0);
        assert_eq!(
            fresh.snapshot().unwrap().branches[0].lifecycle,
            crate::session::Lifecycle::Completed
        );
    }
    #[test]
    fn unattended_unknown_backend_refuses_before_intent_or_send() {
        let root = tempfile::tempdir().unwrap();
        let store =
            SessionStore::load_at(&crate::session::SessionId::fresh(), root.path()).unwrap();
        let reserved = store.start_request(None, None, "P", root.path()).unwrap();
        let agent = CodingAgent::with_backend(
            Box::new(super::super::tests::MockBackend::new(vec![])),
            root.path().into(),
            false,
        )
        .with_unattended(true);
        assert_eq!(
            agent.run(&store, &reserved).unwrap_err().key,
            "provider-class"
        );
        assert_eq!(agent.model_calls(), 0);
        assert!(store.log().unwrap().inspect().unwrap().is_empty());
    }
}
