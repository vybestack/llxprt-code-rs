//! The only agent-to-provider dispatch boundary, for every transport attempt.
use super::*;
use crate::context_gateway::{
    self as gateway, Capability, Command, RenderPublication, SendIntent, TurnKind,
};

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
                    .project(target, context, &publication.contract_hash)
                    .map_err(RoundFailure::RetryStore)?;
                projected = if self.backend.needs_resident_frame() {
                    frame = feed.frame().map_err(RoundFailure::RetryStore)?;
                    SendView::Resident(&frame)
                } else {
                    SendView::Saved(&feed)
                };
                &projected
            }
            _ => requests,
        };
        self.dispatch_projection(requests, tools, reattempt, context, epoch, publication)
    }

    fn dispatch_projection(
        &self,
        requests: &SendView<'_>,
        tools: &[crate::tools::ToolSpec],
        reattempt: bool,
        context: (&SessionStore, &ReservedRequest),
        epoch: u64,
        publication: RenderPublication,
    ) -> Result<LlmResult, RoundFailure> {
        let (store, reserved) = context;
        self.check_environment_projection(requests, tools)?;
        gateway::legal_requests_from(&mut *requests.source())
            .map_err(|e| RoundFailure::Model(e.to_string()))?;
        let changed = store
            .publish_render_contract(reserved, publication.clone())
            .map_err(RoundFailure::RetryStore)?;
        if changed {
            self.check_quoted_request(requests, tools)?;
        }
        let basis = request_budget::baseline::SendBasis {
            branch_id: &reserved.branch_id,
            epoch,
            contract_hash: &publication.contract_hash,
        };
        self.restore_baseline(store, reserved, requests, &basis)?;
        store
            .record_provider_boundary()
            .map_err(RoundFailure::RetryStore)?;
        let intent = SendIntent {
            identity: String::new(),
            branch: reserved.branch_id.clone(),
            owner: reserved.owner.clone(),
            epoch,
            context_version: epoch,
            request_hash: publication
                .request_hash_from(&mut *requests.source(), epoch)
                .map_err(|e| RoundFailure::Model(e.to_string()))?,
            contract_hash: publication.contract_hash.clone(),
            class: self.backend.provider_class(),
            kind: TurnKind::Conversation,
            allowance: crate::limits::MAX_TURN_ASSISTANT_BYTES
                .saturating_add(crate::limits::MAX_TURN_ARGS_BYTES)
                .saturating_mul(6),
        };
        let permit = store
            .provider_intent(reserved, intent)
            .map_err(RoundFailure::RetryStore)?;
        let admitted = store
            .admit_send(reserved, permit)
            .map_err(RoundFailure::RetryStore)?;
        crate::context_kernel::security::legal_quotes_from(&mut *requests.source())
            .map_err(|e| RoundFailure::Model(e.to_string()))?;
        let reply = match self.round_once(requests, tools, reattempt, &basis) {
            Ok(reply) => reply,
            Err(error) => {
                Self::reject_send(store, reserved, admitted.identity)?;
                return Err(error);
            }
        };
        if is_output_truncation(&reply) {
            Self::reject_send(store, reserved, admitted.identity)?;
            return Ok(reply);
        }
        // Complete structural validation precedes durable execution admission.
        finish_check(&reply).map_err(RoundFailure::FinishReason)?;
        validate_calls(&mut std::collections::HashSet::new(), &reply)
            .map_err(RoundFailure::InvalidToolCall)?;
        // This live lease check suppresses a response from an old owner before any
        // response bytes, execution intent, transcript, or world effect are released.
        self.admit_reply(store, reserved, &admitted.identity, &reply)?;
        self.accept_reply(&basis, requests.len());
        Ok(reply)
    }
    fn reject_send(
        store: &SessionStore,
        reserved: &ReservedRequest,
        identity: String,
    ) -> Result<(), RoundFailure> {
        store
            .provider_command(reserved, Command::Reject { identity })
            .map_err(RoundFailure::RetryStore)
    }
    fn check_environment_projection(
        &self,
        requests: &SendView<'_>,
        tools: &[crate::tools::ToolSpec],
    ) -> Result<(), RoundFailure> {
        crate::context_kernel::security::legal_quotes_from(&mut *requests.source())
            .map_err(|e| RoundFailure::Model(e.to_string()))?;
        if requests.shape().has_tool_returns() {
            self.check_quoted_request(requests, tools)?;
        }
        Ok(())
    }
    fn check_quoted_request(
        &self,
        requests: &SendView<'_>,
        tools: &[crate::tools::ToolSpec],
    ) -> Result<(), RoundFailure> {
        crate::context_kernel::security::legal_quotes_from(&mut *requests.source())
            .map_err(|e| RoundFailure::Model(e.to_string()))?;
        if requests.shape().total_bytes(tools) > materialization_budget(self.context_limit) {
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
        identity: &str,
        reply: &LlmResult,
    ) -> Result<(), RoundFailure> {
        let bytes = serde_json::to_vec(&reply).map_err(|e| RoundFailure::Model(e.to_string()))?;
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
        store
            .admit_provider_response(reserved, identity, bytes, executions)
            .map_err(RoundFailure::RetryStore)?;
        Ok(())
    }
    fn render_publication(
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
