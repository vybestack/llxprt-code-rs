//! The only agent-to-provider dispatch boundary, for every transport attempt.
use super::history::{Audit, Shape};
use super::*;
use crate::context_gateway::{self as gateway, Capability, RenderPublication, TurnKind};

use crate::session::log_file::records::SendIntent;

impl Turn<'_> {
    pub(super) fn gateway_round(
        &self,
        requests: &SendView<'_>,
        tools: &[crate::tools::ToolSpec],
        reattempt: bool,
        context: (&SessionStore, &ReservedRequest),
        epoch: u64,
    ) -> Result<LlmResult, RoundFailure> {
        let (store, reserved) = context;
        let publication = self.render_publication(tools)?;
        let resumed = self.resumed_call(store, reserved, &publication.contract_hash)?;
        let mut audit = Audit::new(&publication.contract_hash, epoch, resumed);
        let (feed, frame, projected);
        let requests = match (requests, self.backend.replay_target()) {
            (SendView::Saved(raw), Some(target)) => {
                let scope = gateway::digest(
                    format!(
                        "{}:{}:{}:{}:{}:{}",
                        store.session_id,
                        store.journal_id(),
                        store.generation(),
                        reserved.branch_id,
                        epoch,
                        target.binding()
                    )
                    .as_bytes(),
                );
                self.backend.set_continuation_scope(&scope);
                feed = raw
                    .project(target, context, &publication.contract_hash, &mut audit)
                    .map_err(RoundFailure::RetryStore)?;
                projected = if self.backend.needs_resident_frame() {
                    frame = feed.frame().map_err(RoundFailure::RetryStore)?;
                    SendView::Resident(&frame)
                } else {
                    SendView::Saved(&feed)
                };
                &projected
            }
            _ => {
                requests
                    .audit(&mut audit)
                    .map_err(RoundFailure::RetryStore)?;
                requests
            }
        };
        self.dispatch_projection(requests, tools, reattempt, context, publication, &audit)
    }

    fn dispatch_projection(
        &self,
        requests: &SendView<'_>,
        tools: &[crate::tools::ToolSpec],
        reattempt: bool,
        context: (&SessionStore, &ReservedRequest),
        publication: RenderPublication,
        audit: &Audit,
    ) -> Result<LlmResult, RoundFailure> {
        let (store, reserved) = context;
        let epoch = audit.epoch();
        let shape = requests.shape();
        self.check_projection(audit, &shape, tools)?;
        self.publish_checked_render(context, &publication, &shape, tools)?;
        let basis = request_budget::baseline::SendBasis {
            branch_id: &reserved.branch_id,
            epoch,
            contract_hash: &publication.contract_hash,
        };
        self.restore_baseline(audit, &shape, &basis)?;
        let admission = self.admission(&shape, tools, &basis);
        let intent = SendIntent {
            nudge_ids: Vec::new(),
            identity: String::new(),
            branch: reserved.branch_id.clone(),
            attempt: reserved.attempt,
            // The protocol uses a nonzero fence. Projection and cache coordinates
            // continue to use the generation-local, zero-based context version.
            epoch: epoch
                .checked_add(1)
                .ok_or_else(|| RoundFailure::Model("epoch overflow".into()))?,
            size: admission.neutral_bytes as u64,
            estimated_input: admission.estimate.tokens,
            retry: 0,
            prefix: None,
            context_version: epoch,
            request_hash: audit
                .request_hash()
                .map_err(|e| RoundFailure::Model(e.to_string()))?,
            contract_hash: publication.contract_hash.clone(),
            class: self.backend.provider_class(),
            kind: TurnKind::Conversation,
            allowance: crate::limits::MAX_TURN_ASSISTANT_BYTES
                .saturating_add(crate::limits::MAX_TURN_ARGS_BYTES)
                .saturating_mul(6),
        };
        super::isolated::verify().map_err(|e| RoundFailure::Model(e.into()))?;
        let permit = store
            .provider_intent(reserved, intent)
            .map_err(RoundFailure::RetryStore)?;
        let admitted = permit.consume();
        crate::jsonl::intent(&admitted.nudge_ids);
        let mut reply = match self.round_once(store, requests, tools, reattempt, &basis) {
            Ok(reply) => reply,
            Err(error) => {
                self.reject_failure(store, reserved, &admitted, &error)?;
                return Err(error);
            }
        };
        // The caller still classifies these refusals, but none may become
        // an admitted reply or authorize tool starts.
        // A blank summary trigger belongs in the sealed history but costs no round.
        if is_output_truncation(&reply)
            || (self.telemetry_round.get() > self.max_rounds && reply.has_round_content())
            || malformed_tool_call::classify(&reply.text, reply.calls.len(), self.allow_shell)
                .is_some()
        {
            Self::reject_send(store, reserved, admitted.identity)?;
            return Ok(reply);
        }
        // Complete structural validation precedes durable execution admission.
        finish_check(&reply).map_err(RoundFailure::FinishReason)?;
        validate_calls(&mut std::collections::HashSet::new(), &reply)
            .map_err(RoundFailure::InvalidToolCall)?;
        // Refused missions have no execution intent. Let the mission handler
        // render its typed refusal without publishing a reply or tool starts.
        if let Ok(Some(command)) = one_command::command(&reserved.prompt) {
            if one_command::validate_mission_reply(command, &reply).is_err() {
                Self::reject_send(store, reserved, admitted.identity)?;
                return Ok(reply);
            }
        }
        self.admit_reply(store, reserved, &admitted, &mut reply, requests.len())?;
        self.accept_reply(&basis, requests.len());
        Ok(reply)
    }

    fn publish_checked_render(
        &self,
        (store, reserved): (&SessionStore, &ReservedRequest),
        publication: &RenderPublication,
        shape: &Shape,
        tools: &[crate::tools::ToolSpec],
    ) -> Result<(), RoundFailure> {
        let changed = store
            .publish_render_contract(reserved, publication.clone())
            .map_err(RoundFailure::RetryStore)?;
        if changed {
            self.check_request_bound(shape, tools)?;
        }
        Ok(())
    }

    fn reject_failure(
        &self,
        store: &SessionStore,
        reserved: &ReservedRequest,
        admitted: &SendIntent,
        error: &RoundFailure,
    ) -> Result<(), RoundFailure> {
        // A scheduled SSE retry records its own rejection with the schedule.
        if !matches!(error, RoundFailure::StreamInterrupted(_)) {
            let retryable = match error {
                RoundFailure::ModelTransport(failure) => {
                    failure.permits_replay()
                        || (self.backend.buckets().is_some()
                            && crate::adapter::buckets::Rejection::classify(failure).is_some())
                }
                _ => false,
            };
            store
                .reject_send(reserved, &admitted.identity, retryable)
                .map_err(RoundFailure::RetryStore)?;
        }
        Ok(())
    }

    fn reject_send(
        store: &SessionStore,
        reserved: &ReservedRequest,
        identity: String,
    ) -> Result<(), RoundFailure> {
        store
            .reject_send(reserved, &identity, false)
            .map_err(RoundFailure::RetryStore)
    }
    fn check_projection(
        &self,
        audit: &Audit,
        shape: &Shape,
        tools: &[crate::tools::ToolSpec],
    ) -> Result<(), RoundFailure> {
        audit
            .quotes()
            .map_err(|e| RoundFailure::Model(e.to_string()))?;
        if shape.has_tool_returns() {
            self.check_request_bound(shape, tools)?;
        }
        audit
            .calls()
            .map_err(|e| RoundFailure::Model(e.to_string()))
    }
    fn check_request_bound(
        &self,
        shape: &Shape,
        tools: &[crate::tools::ToolSpec],
    ) -> Result<(), RoundFailure> {
        if shape.total_bytes(tools) > materialization_budget(self.context_limit) {
            return Err(RoundFailure::RequestBound {
                limit: self.context_limit.unwrap_or(0),
            });
        }
        Ok(())
    }
    fn admit_reply(
        &self,
        store: &SessionStore,
        reserved: &ReservedRequest,
        send: &SendIntent,
        reply: &mut LlmResult,
        ordinal: usize,
    ) -> Result<(), RoundFailure> {
        let executions = reply
            .calls
            .iter()
            .map(|call| gateway::ExecutionIntent {
                id: call.id.clone(),
                tool: call.name.clone(),
                args: call.args_json.clone(),
                read_only: crate::context_kernel::branch::ToolContract {
                    name: call.name.clone(),
                    read_only: true,
                    reads: Default::default(),
                    writes: Default::default(),
                }
                .permits_branch(),
                completion: None,
            })
            .collect();
        // One timestamp for every build, so the resident message equals the saved one.
        let empty = serdes_ai::core::messages::ModelResponse::new();
        // Taken here because the message holds the reply's text while it is built.
        let answers = reply.calls.is_empty() && !reply.text.trim().is_empty();
        let project = |reply: &LlmResult, text: String| {
            let mut message =
                crate::session::conversation::assistant_request_in(empty.clone(), reply, text);
            if self.backend.streams_history() {
                if answers {
                    send_projection::tag_parent(&mut message, &send.contract_hash);
                } else if let Some(target) = self.backend.replay_target() {
                    send_projection::Origin::new(target, reserved).tag_batch(&mut message, ordinal);
                }
            }
            message
        };
        store
            .admit_provider_response(
                reserved,
                &send.identity,
                reply,
                executions,
                self.latest_usage.get().input,
                (&project, self.backend.buckets().map(|b| b.serving())),
            )
            .map_err(RoundFailure::RetryStore)?;
        crate::jsonl::sent(&send.nudge_ids);
        if !answers {
            let message = reply.with_request(&project, Clone::clone);
            self.admitted_message.replace(Some(message));
        }
        Ok(())
    }
    pub(super) fn render_publication(
        &self,
        tools: &[crate::tools::ToolSpec],
    ) -> Result<RenderPublication, RoundFailure> {
        publication(
            self.backend.request_contract(),
            self.context_limit,
            self.backend.max_output_tokens(),
            self.backend.supports_context_handles(),
            tools,
        )
        .map_err(RoundFailure::Model)
    }
}

pub(super) fn publication(
    contract: Option<crate::telemetry::bounds::RequestContract>,
    context_limit: Option<u64>,
    max_output_tokens: Option<u64>,
    placeholders: bool,
    tools: &[crate::tools::ToolSpec],
) -> Result<RenderPublication, String> {
    let capability = Capability {
        version: contract.as_ref().map_or(1, |c| c.render_version),
        serializer_version: contract.as_ref().map_or(1, |c| c.serializer_version),
        margin_version: contract.as_ref().map_or(1, |c| c.margin_version),
        tokenizer_version: contract.as_ref().and_then(|c| c.tokenizer_version.clone()),
        placeholders,
        provider_instructions_hash: contract
            .as_ref()
            .map_or_else(|| gateway::digest(b"unspecified"), |c| c.identity.clone()),
        profile_hash: gateway::digest(
            &serde_json::to_vec(&(contract, context_limit)).map_err(|e| e.to_string())?,
        ),
        max_output_tokens,
    };
    let declarations: Vec<_> = tools.iter().map(crate::adapter::schema_for).collect();
    let bytes = serde_json::to_vec(&declarations).map_err(|e| e.to_string())?;
    RenderPublication::new(capability, &bytes).map_err(|e| e.to_string())
}
