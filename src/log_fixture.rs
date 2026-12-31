// Publish fixture rounds through the same checked transitions as a live turn.
use llxprt_code_rs::{
    adapter::{LlmResult, ToolCall},
    context_gateway::{ExecutionIntent, ProviderClass, TurnKind},
    session::log_file::records::SendIntent,
    session::{ReservedRequest, RoundRecord, SessionStore, StoreError},
};
use std::sync::atomic::{AtomicUsize, Ordering};

pub trait Fixture {
    fn send(&self, r: &ReservedRequest) -> Result<String, StoreError>;
    fn admit(&self, r: &ReservedRequest, reply: &mut LlmResult) -> Result<(), StoreError>;
    fn publish(&self, r: &ReservedRequest, rounds: &[RoundRecord]) -> Result<(), StoreError>;
    fn finish(
        &self,
        r: &ReservedRequest,
        summary: &str,
        rounds: &[RoundRecord],
    ) -> Result<(), StoreError>;
}
impl Fixture for SessionStore {
    fn send(&self, r: &ReservedRequest) -> Result<String, StoreError> {
        static NEXT: AtomicUsize = AtomicUsize::new(1);
        let intent = SendIntent {
            nudge_ids: Vec::new(),
            identity: format!("fixture-{}", NEXT.fetch_add(1, Ordering::Relaxed)),
            branch: r.branch_id.clone(),
            epoch: 1,
            context_version: 0,
            allowance: 16 * 1024 * 1024,
            class: ProviderClass::StatelessAttested,
            kind: TurnKind::Conversation,
            attempt: r.attempt,
            request_hash: "a".repeat(64),
            contract_hash: "b".repeat(64),
            size: 42,
            estimated_input: 0,
            retry: 0,
            prefix: None,
        };
        Ok(self.send_intent(r, intent)?.consume().identity)
    }
    fn admit(&self, r: &ReservedRequest, reply: &mut LlmResult) -> Result<(), StoreError> {
        let id = self.send(r)?;
        let calls = reply
            .calls
            .iter()
            .map(|c| ExecutionIntent {
                id: c.id.clone(),
                tool: c.name.clone(),
                args: c.args_json.clone(),
                read_only: c.name == "read_file",
                completion: None,
            })
            .collect();
        self.admit_reply(r, &id, reply, calls)
    }
    fn publish(&self, r: &ReservedRequest, rounds: &[RoundRecord]) -> Result<(), StoreError> {
        for round in rounds {
            let mut reply = LlmResult {
                thinking: round.thinking.clone(),
                continuation: round.continuation.clone(),
                text: round.assistant.clone(),
                calls: round
                    .calls
                    .iter()
                    .map(|c| ToolCall {
                        id: c.id.clone(),
                        name: c.name.clone(),
                        args_json: c.args.clone(),
                    })
                    .collect(),
                usage: Default::default(),
                finish_reason: None,
            };
            self.admit(r, &mut reply)?;
            for call in &round.calls {
                self.complete_provider_tool(r, call, None)?;
            }
        }
        Ok(())
    }
    fn finish(
        &self,
        r: &ReservedRequest,
        summary: &str,
        rounds: &[RoundRecord],
    ) -> Result<(), StoreError> {
        self.publish(r, rounds)?;
        self.finalize(r, summary, &Default::default())
    }
}
