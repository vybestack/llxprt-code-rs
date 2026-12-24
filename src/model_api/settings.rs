use serdes_ai_responses::types::ReasoningSettings;

const CODEX_RESPONSES_ENDPOINT: &str = "wss://chatgpt.com/backend-api/codex/responses";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CodexEndpointIdentity {
    Production,
}

impl CodexEndpointIdentity {
    /// The `wss` scheme selects the vendored client's WebSocket transport, which
    /// falls back to HTTP on the same path when a handshake fails for a reason
    /// other than authorization.
    pub(crate) fn responses_url(self) -> &'static str {
        match self {
            Self::Production => CODEX_RESPONSES_ENDPOINT,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PromptCaching {
    Off,
    Cached,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AnthropicSettingsDraft {
    pub(crate) prompt_caching: PromptCaching,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CodexResponsesSettingsDraft {
    model: String,
    endpoint: CodexEndpointIdentity,
    reasoning_effort: Option<String>,
}

impl CodexResponsesSettingsDraft {
    pub(crate) fn new(model: String, reasoning_effort: Option<String>) -> Self {
        Self {
            model,
            endpoint: CodexEndpointIdentity::Production,
            reasoning_effort,
        }
    }

    pub(crate) fn model(&self) -> &str {
        &self.model
    }

    pub(crate) fn endpoint(&self) -> CodexEndpointIdentity {
        self.endpoint
    }

    pub(crate) fn responses_reasoning(&self) -> Option<ReasoningSettings> {
        Some(ReasoningSettings {
            effort: self.reasoning_effort.clone(),
            summary: Some(serde_json::json!("auto")),
        })
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) struct OpenAiResponsesSettingsDraft {
    pub(crate) reasoning_effort: Option<serdes_ai::models::openai::ReasoningEffort>,
    pub(crate) reasoning_summary: Option<serdes_ai::models::openai::ReasoningSummary>,
    pub(crate) text_verbosity: Option<serdes_ai::models::openai::TextVerbosity>,
    pub(crate) prompt_caching: PromptCaching,
}

impl OpenAiResponsesSettingsDraft {
    pub(crate) fn finalize(
        &self,
        session_id: &crate::session::SessionId,
    ) -> serdes_ai::models::openai::OpenAIResponsesModelSettings {
        let cached = self.prompt_caching == PromptCaching::Cached;
        serdes_ai::models::openai::OpenAIResponsesModelSettings {
            reasoning_effort: self.reasoning_effort,
            reasoning_summary: self
                .reasoning_summary
                .or(Some(serdes_ai::models::openai::ReasoningSummary::Auto)),
            send_reasoning_ids: false,
            previous_response_id: None,
            text_verbosity: self.text_verbosity,
            prompt_cache_key: cached.then(|| session_id.id.clone()),
            prompt_cache_retention: cached
                .then_some(serdes_ai::models::openai::PromptCacheRetention::Hours24),
            ..Default::default()
        }
    }
}

#[cfg(test)]
mod tests;
