use super::*;

impl super::Turn<'_> {
    pub(super) fn execute_tool_round(
        &self,
        store: &SessionStore,
        reserved: &ReservedRequest,
        config: &crate::tools::ToolConfig,
        direct_executor: &crate::tools::DirectExecutor<'_>,
        attempt: &mut AttemptState,
    ) -> Result<bool, AgentError> {
        self.check_round_limit(store, reserved, &attempt.rounds)?;
        self.check_time_limit(store, reserved, &attempt.rounds)?;
        let current = attempt
            .current
            .take()
            .expect("tool round owns an unassembled reply");
        let mut calls = validate_calls(&mut attempt.ids, &current).map_err(|error| {
            self.dead(
                store,
                reserved,
                "invalid-tool-call",
                &error,
                &attempt.rounds,
            )
        })?;
        attempt
            .requests
            .push(self.admitted_message.take().expect("admitted tool reply"));
        // The calls can run for a long time, and the reply is already saved.
        drop(current);
        if self.tools_disabled {
            self.refuse_disabled_round(store, reserved, attempt, &calls)?;
            return Ok(false);
        }
        // Enforce the tool-call budget by executing only what fits: the model
        // gets explicit refusals for the rest, and the turn resolves through a
        // forced summary instead of dying mid-work.
        let skipped = split_over_budget(self.max_tool_calls, &attempt.usage, &mut calls);
        if crate::jsonl::host::enabled()
            && !self.receipts_fit(&attempt.usage, calls.len(), skipped.len())
        {
            return Err(self.dead_coded(
                store,
                reserved,
                crate::envelope::Code::Turn,
                "turn-budget",
                "insufficient tool output budget for delegation receipts",
                &attempt.rounds,
            ));
        }
        let truncated = !skipped.is_empty();
        if truncated {
            attempt.budget_exhausted = true;
        }
        let mut round = RoundRecord::saved_reply();
        let context = ToolExecutionContext {
            config,
            store,
            reserved,
            direct_executor,
        };
        self.execute_calls(&context, attempt, &mut round, &calls)?;
        for call in &skipped {
            self.observations
                .borrow_mut()
                .push_tool(crate::telemetry::ToolExecution {
                    round: attempt.rounds.len() as u64 + 1,
                    name: if known_tool(&call.name, self.allow_shell) {
                        call.name.clone()
                    } else {
                        "unregistered".into()
                    },
                    exit_class: "budget-refused".into(),
                    wall_ms: 0,
                    output_bytes: 0,
                    truncated: false,
                });
        }
        refuse_over_budget(self.max_tool_calls, attempt, &mut round, &skipped);
        self.seal_round(store, reserved, attempt, round, calls.len())?;
        Ok(truncated)
    }

    // Reserve the entire batch before the first host operation. The last
    // admitted call carries the notice; each forced refusal (smaller than
    // a receipt) also carries it. Prior rounds already charged live bytes.
    fn receipts_fit(&self, usage: &TurnUsage, calls: usize, skipped: usize) -> bool {
        let notice = budget_notice(self.max_tool_calls, usage.total_calls + calls);
        let suffix = if notice.is_empty() {
            0
        } else {
            notice.len() + 2
        };
        let slot = crate::jsonl::host::RECEIPT_BYTES;
        let needed = slot
            .saturating_mul(calls)
            .saturating_add(suffix)
            .saturating_add((slot + suffix).saturating_mul(skipped));
        slot + suffix <= self.output_caps.tool
            && needed <= self.output_caps.turn.saturating_sub(usage.output_bytes)
    }

    /// Records a round in which no call ran because tools are disabled.
    fn refuse_disabled_round(
        &self,
        store: &SessionStore,
        reserved: &ReservedRequest,
        attempt: &mut AttemptState,
        calls: &[ToolCall],
    ) -> Result<(), AgentError> {
        let mut round = RoundRecord::saved_reply();
        for call in calls {
            self.observations
                .borrow_mut()
                .push_tool(crate::telemetry::ToolExecution {
                    round: attempt.rounds.len() as u64 + 1,
                    name: call.name.clone(),
                    exit_class: "tools-disabled".into(),
                    wall_ms: 0,
                    output_bytes: 0,
                    truncated: false,
                });
            let text = super::helpers::tools_disabled_refusal().to_string();
            round
                .calls
                .push(super::helpers::refused_call_record(call, text));
        }
        self.seal_round(store, reserved, attempt, round, 0)?;
        attempt.budget_exhausted = true;
        Ok(())
    }

    /// Publishes the results not yet emitted and checkpoints the round.
    fn seal_round(
        &self,
        store: &SessionStore,
        reserved: &ReservedRequest,
        attempt: &mut AttemptState,
        round: RoundRecord,
        emitted: usize,
    ) -> Result<(), AgentError> {
        attempt.rounds.push(round);
        for call in &attempt.rounds.last().expect("recorded round").calls[emitted..] {
            let message = store
                .complete_tool_message(reserved, call, None)
                .map_err(AgentError::from_store)?;
            attempt.requests.push(message);
            self.emit_result(reserved.turn, attempt.rounds.len(), call)
                .map_err(|error| {
                    self.dead(store, reserved, "transcript", &error, &attempt.rounds)
                })?;
        }
        self.enforce_usage(store, reserved, &attempt.rounds, &attempt.usage)?;
        self.update_profile_usage(&attempt.usage);
        self.profile_store(store, "session_written", attempt.rounds.len(), None)
    }
    fn execute_calls(
        &self,
        context: &ToolExecutionContext<'_>,
        attempt: &mut AttemptState,
        round: &mut RoundRecord,
        calls: &[ToolCall],
    ) -> Result<(), AgentError> {
        for (index, call) in calls.iter().enumerate() {
            self.check_time_limit(context.store, context.reserved, &attempt.rounds)?;
            let position = (index, calls.len());
            self.update_profile_usage(&attempt.usage);
            let round_index = attempt.rounds.len() + 1;
            self.profile(
                "tool_exec_before",
                crate::memory_profile::EventData {
                    round_index: Some(round_index as u64),
                    round_count: Some(attempt.rounds.len() as u64),
                    ..Default::default()
                },
            )?;
            let outcome = self.execute_one_call(context, attempt, round, call, position);
            let admission = outcome.map_err(|failure| {
                self.tool_failure(context.store, context.reserved, failure, &attempt.rounds)
            })?;
            let message = context
                .store
                .complete_tool_message(
                    context.reserved,
                    round.calls.last().expect("admitted call record"),
                    admission,
                )
                .map_err(AgentError::from_store)?;
            attempt.requests.push(message);
            if let Err(error) = self.emit_result(
                context.reserved.turn,
                round_index,
                round.calls.last().expect("admitted call record"),
            ) {
                return Err(self.dead(
                    context.store,
                    context.reserved,
                    "transcript",
                    &error,
                    &attempt.rounds,
                ));
            }
            self.update_profile_usage(&attempt.usage);
            // `output_bytes` is charged in LIVE bytes (#66), so the persisted
            // telemetry reads the size of the record the round actually kept.
            let persisted_bytes = round
                .calls
                .last()
                .map(|call| call.result.len())
                .unwrap_or_default();
            self.profile(
                "tool_exec_after",
                crate::memory_profile::EventData {
                    round_index: Some(round_index as u64),
                    tool_result_persisted_bytes: Some(persisted_bytes as u64),
                    round_count: Some(attempt.rounds.len() as u64),
                    ..Default::default()
                },
            )?;
        }
        Ok(())
    }

    fn tool_failure(
        &self,
        store: &SessionStore,
        reserved: &ReservedRequest,
        failure: ToolCallFailure,
        rounds: &[RoundRecord],
    ) -> AgentError {
        match failure {
            ToolCallFailure::Session(error) => AgentError::from_store(error),
            ToolCallFailure::Invalid(error) => {
                self.dead(store, reserved, "invalid-tool-call", &error, rounds)
            }
            ToolCallFailure::OutputCap => self.dead_coded(
                store,
                reserved,
                crate::envelope::Code::Turn,
                "turn-budget",
                &format!(
                    "turn tool output would exceed the {} byte cap",
                    self.output_caps.turn
                ),
                rounds,
            ),
            ToolCallFailure::OutputExhausted => self.dead(
                store,
                reserved,
                "limit",
                &format!(
                    "turn tool output reached the {} byte cap",
                    self.output_caps.turn
                ),
                rounds,
            ),
            ToolCallFailure::TurnTime => self.time_exhausted(store, reserved, rounds),
            ToolCallFailure::Interrupted(message) => self.dead_coded(
                store,
                reserved,
                crate::envelope::Code::Turn,
                "container-interrupted",
                &message,
                rounds,
            ),
        }
    }
}

/// Parse a tool call's argument JSON strictly: it must be a JSON object. A malformed raw
/// argument (which the vendored transport preserves verbatim) fails here, so it can never become a
/// successful `{}` round.
pub fn parse_object_args(call: &ToolCall) -> Result<JsonValue, String> {
    match serde_json::from_str::<JsonValue>(&call.args_json) {
        Ok(v) if v.is_object() => Ok(v),
        Ok(_) => Err(format!(
            "tool call {}: arguments must be a JSON object",
            call.name
        )),
        Err(e) => Err(format!(
            "tool call {}: invalid argument JSON: {e}",
            call.name
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn later_invalid_call_preserves_executed_prefix() {
        let _home = crate::agent::tests::shared_config_home();
        let cwd = tempfile::tempdir().unwrap();
        let store =
            SessionStore::load(&crate::session::SessionId::parse("later-invalid-prefix").unwrap())
                .unwrap();
        let reserved = store.start_request(None, None, "P", cwd.path()).unwrap();
        let agent = CodingAgent::with_backend(
            Box::new(crate::agent::tests::MockBackend::new(vec![])),
            cwd.path().to_path_buf(),
            false,
        );
        let turn = Turn::new(&agent).unwrap();
        let config = turn.tools_config(false).unwrap();
        let write = ToolCall {
            id: "write-prefix".into(),
            name: "write_file".into(),
            args_json: r#"{"path":"written.txt","content":"evidence"}"#.into(),
        };
        // Exercise the executor's Invalid failure arm directly: normal provider
        // validation rejects malformed batches before any tool is executed.
        let invalid = ToolCall {
            id: "invalid".into(),
            name: "write_file".into(),
            args_json: "[".into(),
        };
        admit_fixture(&store, &reserved, &write);
        let mut attempt = fixture_attempt();
        let mut round = RoundRecord {
            thinking: String::new(),
            continuation: None,
            assistant: "working".into(),
            calls: Vec::new(),
        };
        let direct_executor = crate::tools::DirectExecutor::new(&config);
        let context = ToolExecutionContext {
            config: &config,
            store: &store,
            reserved: &reserved,
            direct_executor: &direct_executor,
        };
        let error = turn
            .execute_calls(
                &context,
                &mut attempt,
                &mut round,
                &[write.clone(), invalid, write.clone()],
            )
            .unwrap_err();
        // The driver owns the terminal append, including failure telemetry.
        let error = agent
            .close_run(
                &store,
                &reserved,
                Err(error),
                turn.snapshot_observations(&store),
                None,
            )
            .unwrap_err();
        assert_eq!(error.key, "invalid-tool-call");
        assert_eq!(
            std::fs::read(cwd.path().join("written.txt")).unwrap(),
            b"evidence"
        );
        assert_eq!(attempt.usage.total_calls, 1);
        let snapshot = store.snapshot().unwrap();
        let branch = snapshot
            .branches
            .iter()
            .find(|b| b.branch_id == reserved.branch_id)
            .unwrap();
        assert_written_prefix(&store, branch, &write);
        drop(store);
        let reopened =
            SessionStore::load(&crate::session::SessionId::parse("later-invalid-prefix").unwrap())
                .unwrap();
        assert_eq!(
            serde_json::to_value(reopened.snapshot().unwrap().branches).unwrap(),
            serde_json::to_value(snapshot.branches).unwrap()
        );
    }

    fn admit_fixture(store: &SessionStore, reserved: &ReservedRequest, write: &ToolCall) {
        use crate::log_fixture::Fixture;
        let mut reply = fixture_reply();
        reply.calls = vec![write.clone()];
        store.admit(reserved, &mut reply).unwrap();
    }
    fn fixture_attempt() -> AttemptState {
        AttemptState {
            requests: crate::agent::history::History::resident(Vec::new()),
            rounds: Vec::new(),
            current: Some(fixture_reply()),
            ids: Default::default(),
            usage: TurnUsage {
                assistant_bytes: 0,
                args_bytes: 0,
                output_bytes: 0,
                total_calls: 0,
            },
            budget_exhausted: false,
        }
    }

    fn fixture_reply() -> LlmResult {
        LlmResult {
            continuation: None,
            thinking: String::new(),
            text: "working".into(),
            calls: vec![],
            finish_reason: None,
            usage: Default::default(),
        }
    }

    fn assert_written_prefix(
        store: &SessionStore,
        branch: &crate::session::BranchRecord,
        write: &ToolCall,
    ) {
        assert_eq!(branch.lifecycle, crate::session::Lifecycle::Failed);
        assert_eq!(branch.round_count, 1);
        let round = store.read_archived_round(&branch.branch_id, 0).unwrap();
        assert_eq!(round.calls.len(), 1);
        let record = &round.calls[0];
        assert_eq!(record.id, write.id);
        assert_eq!(record.args, write.args_json);
        assert_eq!(record.name, write.name);
        assert!(record.ok);
        assert!(!record.refused);
        assert_eq!(record.result, "wrote 8 bytes to written.txt");
        assert!(record.result_live.is_empty());
    }
}
