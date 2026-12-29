//! Anthropic Claude model implementation.

use super::stream::AnthropicStreamParser;
use super::types::*;
use crate::error::ModelError;
use crate::history::{scan, RecordFeed, RecordSource, SharedHistory, SourceError};
use crate::model::{Model, ModelRequestParameters, StreamedResponse, ToolChoice};
use crate::profile::{anthropic_claude_profile, ModelProfile};
use crate::upload::{self, Upload};
use async_trait::async_trait;
use base64::Engine;
use reqwest::Client;
use serde::ser::Error as _;
use serde::ser::{Serialize, SerializeSeq, Serializer};
use serdes_ai_core::messages::{
    DocumentContent, ImageContent, RetryPromptPart, TextPart, ThinkingPart, ToolCallArgs,
    ToolCallPart, ToolReturnPart, UserContent, UserContentPart,
};
use serdes_ai_core::{
    FinishReason, ModelRequest, ModelRequestPart, ModelResponse, ModelResponsePart, ModelSettings,
    RequestUsage,
};
use serdes_ai_tools::ToolDefinition;
use std::collections::BTreeMap;
use std::time::Duration;
use std::{cell::RefCell, sync::Arc};

/// Anthropic Claude model.
#[derive(Clone)]
pub struct AnthropicModel {
    model_name: String,
    client: Client,
    api_key: String,
    base_url: String,
    profile: ModelProfile,
    default_timeout: Duration,
    /// Enable extended thinking.
    enable_thinking: bool,
    /// Thinking budget tokens.
    thinking_budget: Option<u64>,
    /// Enable prompt caching.
    enable_caching: bool,
    /// Anthropic API version.
    api_version: String,
    /// llxprt-code-rs local patch: unrecognized `modelParams` keys forwarded
    /// verbatim and flattened into the request body.
    extra: BTreeMap<String, serde_json::Value>,
}

impl std::fmt::Debug for AnthropicModel {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AnthropicModel")
            .field("model_name", &self.model_name)
            .field("api_key", &"[redacted]")
            .finish_non_exhaustive()
    }
}

impl AnthropicModel {
    /// Create a new Anthropic model.
    pub fn new(model_name: impl Into<String>, api_key: impl Into<String>) -> Self {
        let model_name = model_name.into();
        let profile = Self::profile_for_model(&model_name);

        Self {
            model_name,
            client: crate::no_redirect_client(),
            api_key: api_key.into(),
            base_url: "https://api.anthropic.com".to_string(),
            profile,
            default_timeout: Duration::from_secs(300), // Claude can be slow
            enable_thinking: false,
            thinking_budget: None,
            enable_caching: false,
            api_version: "2023-06-01".to_string(),
            extra: BTreeMap::new(),
        }
    }

    /// Create from environment variable `ANTHROPIC_API_KEY`.
    pub fn from_env(model_name: impl Into<String>) -> Result<Self, ModelError> {
        let api_key = std::env::var("ANTHROPIC_API_KEY")
            .map_err(|_| ModelError::configuration("ANTHROPIC_API_KEY not set"))?;
        Ok(Self::new(model_name, api_key))
    }

    /// Set the base URL.
    #[must_use]
    pub fn with_base_url(mut self, url: impl Into<String>) -> Self {
        self.base_url = url.into();
        self
    }

    /// Set the default timeout.
    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.default_timeout = timeout;
        self
    }

    /// Set a custom profile.
    #[must_use]
    pub fn with_profile(mut self, profile: ModelProfile) -> Self {
        self.profile = profile;
        self
    }

    /// Enable extended thinking.
    #[must_use]
    pub fn with_thinking(mut self, budget: Option<u64>) -> Self {
        self.enable_thinking = true;
        self.thinking_budget = budget;
        // Update profile
        self.profile.supports_reasoning = true;
        self
    }

    /// Enable prompt caching.
    #[must_use]
    pub fn with_caching(mut self) -> Self {
        self.enable_caching = true;
        self.profile.supports_caching = true;
        self
    }

    /// Set the API version.
    #[must_use]
    pub fn with_api_version(mut self, version: impl Into<String>) -> Self {
        self.api_version = version.into();
        self
    }

    /// Forward unrecognized `modelParams` keys verbatim on every request.
    #[must_use]
    pub fn with_extra(mut self, extra: BTreeMap<String, serde_json::Value>) -> Self {
        self.extra = extra;
        self
    }

    /// Get the appropriate profile for a model name.
    fn profile_for_model(model: &str) -> ModelProfile {
        let mut profile = anthropic_claude_profile();

        // Adjust based on model
        if model.contains("sonnet") || model.contains("opus") {
            profile.supports_documents = true;
        }

        // Claude 3.5 Sonnet and newer support more features
        if model.contains("3-5") || model.contains("3.5") {
            profile.max_tokens = Some(8192);
            profile.context_window = Some(200000);
        }

        profile
    }

    /// Convert our messages to Anthropic format.
    /// Returns (system_content, messages).
    #[cfg(test)]
    fn convert_messages(
        &self,
        requests: &[ModelRequest],
    ) -> (Option<SystemContent>, Vec<AnthropicMessage>) {
        let mut api_messages: Vec<AnthropicMessage> = Vec::new();

        for req in requests {
            for part in &req.parts {
                match part {
                    ModelRequestPart::SystemPrompt(_) => {}
                    ModelRequestPart::UserPrompt(user) => {
                        let content = self.convert_user_content(&user.content);
                        // Anthropic requires alternating messages, merge if last was user
                        if let Some(last) = api_messages.last_mut() {
                            if last.role == "user" {
                                // Merge with previous user message
                                Self::merge_content(&mut last.content, content);
                                continue;
                            }
                        }
                        api_messages.push(AnthropicMessage {
                            role: "user".to_string(),
                            content,
                        });
                    }
                    ModelRequestPart::ToolReturn(ret) => {
                        let block = self.convert_tool_return(ret);
                        // Tool results go in user messages
                        if let Some(last) = api_messages.last_mut() {
                            if last.role == "user" {
                                Self::add_block_to_content(&mut last.content, block);
                                continue;
                            }
                        }
                        api_messages.push(AnthropicMessage {
                            role: "user".to_string(),
                            content: AnthropicContent::Blocks(vec![block]),
                        });
                    }
                    ModelRequestPart::RetryPrompt(retry) => {
                        let block = self.convert_retry_prompt(retry);
                        if let Some(last) = api_messages.last_mut() {
                            if last.role == "user" {
                                Self::add_block_to_content(&mut last.content, block);
                                continue;
                            }
                        }
                        api_messages.push(AnthropicMessage {
                            role: "user".to_string(),
                            content: AnthropicContent::Blocks(vec![block]),
                        });
                    }
                    ModelRequestPart::BuiltinToolReturn(builtin) => {
                        // Convert builtin tool return to a tool result block
                        let block = Self::builtin_tool_result(builtin);
                        if let Some(last) = api_messages.last_mut() {
                            if last.role == "user" {
                                Self::add_block_to_content(&mut last.content, block);
                                continue;
                            }
                        }
                        api_messages.push(AnthropicMessage {
                            role: "user".to_string(),
                            content: AnthropicContent::Blocks(vec![block]),
                        });
                    }
                    ModelRequestPart::ModelResponse(response) => {
                        // Add the assistant response to messages for proper alternation
                        self.add_response_to_messages(&mut api_messages, response);
                    }
                }
            }
        }

        (self.system_content(requests), api_messages)
    }

    #[cfg(test)]
    fn system_content(&self, requests: &[ModelRequest]) -> Option<SystemContent> {
        let mut system_parts = Vec::new();
        let mut checkpoint = false;
        for system in requests.iter().flat_map(ModelRequest::system_prompts) {
            system_parts.push(system.content.as_str());
            checkpoint |= system.dynamic_ref.as_deref() == Some("context-checkpoint");
        }
        if system_parts.is_empty() {
            None
        } else if self.enable_caching && (system_parts.len() == 1 || checkpoint) {
            Some(SystemContent::cached(system_parts.join("\n\n")))
        } else {
            Some(SystemContent::text(system_parts.join("\n\n")))
        }
    }

    fn builtin_tool_result(
        builtin: &serdes_ai_core::messages::BuiltinToolReturnPart,
    ) -> ContentBlock {
        let content = serde_json::to_string(&builtin.content)
            .unwrap_or_else(|_| builtin.content_type().to_string());
        ContentBlock::ToolResult {
            tool_use_id: builtin.tool_call_id.clone(),
            content: Some(ToolResultContent::Text(content)),
            is_error: None,
        }
    }

    /// Add an assistant response to messages (for multi-turn).
    pub fn add_response_to_messages(
        &self,
        messages: &mut Vec<AnthropicMessage>,
        response: &ModelResponse,
    ) {
        let blocks: Vec<_> = response
            .parts
            .iter()
            .filter_map(Self::response_block)
            .collect();
        if !blocks.is_empty() {
            messages.push(AnthropicMessage::assistant_blocks(blocks));
        }
    }

    fn response_block(part: &ModelResponsePart) -> Option<ContentBlock> {
        match part {
            ModelResponsePart::Text(text) => Some(ContentBlock::text(&text.content)),
            ModelResponsePart::ToolCall(call) => Some(ContentBlock::ToolUse {
                id: call.tool_call_id.clone().unwrap_or_default(),
                name: call.tool_name.clone(),
                input: call.args.to_json(),
            }),
            ModelResponsePart::Thinking(think) if think.is_redacted() => think
                .signature
                .as_ref()
                .map(|sig| ContentBlock::RedactedThinking { data: sig.clone() }),
            ModelResponsePart::Thinking(think) => Some(ContentBlock::Thinking {
                thinking: think.content.clone(),
                signature: think.signature.clone(),
            }),
            ModelResponsePart::File(_) | ModelResponsePart::BuiltinToolCall(_) => None,
        }
    }

    #[cfg(test)]
    fn convert_user_content(&self, content: &UserContent) -> AnthropicContent {
        match content {
            UserContent::Text(text) => AnthropicContent::Text(text.clone()),
            UserContent::Parts(parts) => {
                let blocks: Vec<_> = parts
                    .iter()
                    .filter_map(|p| self.convert_content_part(p))
                    .collect();
                AnthropicContent::Blocks(blocks)
            }
        }
    }

    fn convert_content_part(&self, part: &UserContentPart) -> Option<ContentBlock> {
        match part {
            UserContentPart::Text { text } => Some(ContentBlock::text(text)),
            UserContentPart::Image { image } => Some(self.convert_image(image)),
            UserContentPart::Document { document } => self.convert_document(document),
            _ => None,
        }
    }

    fn convert_image(&self, img: &ImageContent) -> ContentBlock {
        let source = match img {
            ImageContent::Url(u) => ImageSource::url(&u.url),
            ImageContent::Binary(b) => ImageSource::base64(
                b.media_type.mime_type(),
                base64::engine::general_purpose::STANDARD.encode(&b.data),
            ),
        };
        ContentBlock::Image {
            source,
            cache_control: None,
        }
    }

    fn convert_document(&self, doc: &DocumentContent) -> Option<ContentBlock> {
        match doc {
            DocumentContent::Binary(b) => {
                let source = DocumentSource::base64(
                    b.media_type.mime_type(),
                    base64::engine::general_purpose::STANDARD.encode(&b.data),
                );
                Some(ContentBlock::Document {
                    source,
                    cache_control: if self.enable_caching {
                        Some(CacheControl::ephemeral())
                    } else {
                        None
                    },
                })
            }
            _ => None,
        }
    }

    fn convert_tool_return(&self, ret: &ToolReturnPart) -> ContentBlock {
        let content_str = ret.content.to_string_content();
        let is_error = ret.content.is_error();

        ContentBlock::ToolResult {
            tool_use_id: ret.tool_call_id.clone().unwrap_or_default(),
            content: Some(ToolResultContent::Text(content_str)),
            is_error: if is_error { Some(true) } else { None },
        }
    }

    fn convert_retry_prompt(&self, retry: &RetryPromptPart) -> ContentBlock {
        let content_str = retry.content.message().to_string();

        if let Some(tool_call_id) = &retry.tool_call_id {
            ContentBlock::ToolResult {
                tool_use_id: tool_call_id.clone(),
                content: Some(ToolResultContent::Text(content_str)),
                is_error: Some(true),
            }
        } else {
            ContentBlock::text(content_str)
        }
    }

    /// Merge content into existing content.
    #[cfg(test)]
    fn merge_content(existing: &mut AnthropicContent, new: AnthropicContent) {
        match (&mut *existing, new) {
            (AnthropicContent::Text(ref mut s), AnthropicContent::Text(t)) => {
                s.push_str("\n\n");
                s.push_str(&t);
            }
            (AnthropicContent::Blocks(ref mut blocks), AnthropicContent::Blocks(new_blocks)) => {
                blocks.extend(new_blocks);
            }
            (AnthropicContent::Text(s), AnthropicContent::Blocks(new_blocks)) => {
                let mut blocks = vec![ContentBlock::text(s.clone())];
                blocks.extend(new_blocks);
                *existing = AnthropicContent::Blocks(blocks);
            }
            (AnthropicContent::Blocks(ref mut blocks), AnthropicContent::Text(t)) => {
                blocks.push(ContentBlock::text(t));
            }
        }
    }

    /// Add a block to content.
    #[cfg(test)]
    fn add_block_to_content(content: &mut AnthropicContent, block: ContentBlock) {
        match content {
            AnthropicContent::Text(s) => {
                *content = AnthropicContent::Blocks(vec![ContentBlock::text(s.clone()), block]);
            }
            AnthropicContent::Blocks(blocks) => {
                blocks.push(block);
            }
        }
    }

    /// Convert tool definitions to Anthropic format.
    fn convert_tools(&self, tools: &[ToolDefinition]) -> Vec<AnthropicTool> {
        tools
            .iter()
            .enumerate()
            .map(|(i, t)| {
                let schema = serde_json::to_value(&t.parameters_json_schema)
                    .unwrap_or(serde_json::json!({}));
                let mut tool = AnthropicTool::new(&t.name, &t.description, schema);

                // Cache the last tool definition for efficiency
                if self.enable_caching && i == tools.len() - 1 {
                    tool = tool.with_cache();
                }

                tool
            })
            .collect()
    }

    /// Convert tool choice.
    fn convert_tool_choice(&self, choice: &ToolChoice) -> Option<AnthropicToolChoice> {
        match choice {
            ToolChoice::Auto => Some(AnthropicToolChoice::Auto),
            ToolChoice::Required => Some(AnthropicToolChoice::Any),
            ToolChoice::None => None, // Anthropic doesn't have "none", just omit tools
            ToolChoice::Specific(name) => Some(AnthropicToolChoice::tool(name)),
        }
    }

    /// Build the request body.
    #[cfg(test)]
    fn build_request<'a>(
        &'a self,
        messages: &'a [ModelRequest],
        settings: &ModelSettings,
        params: &ModelRequestParameters,
        stream: bool,
    ) -> MessagesRequest<AnthropicMessages<'a>> {
        let lease = SharedHistory::copied_from(messages).lease();
        self.fields(
            AnthropicMessages::open(self, &lease, Outline::of(&lease).unwrap()).unwrap(),
            self.system_content(messages),
            settings,
            params,
            stream,
        )
    }

    fn fields<M, S>(
        &self,
        messages: M,
        system: Option<S>,
        settings: &ModelSettings,
        params: &ModelRequestParameters,
        stream: bool,
    ) -> MessagesRequest<M, S> {
        let tools = if params.tools.is_empty() {
            None
        } else {
            Some(self.convert_tools(&params.tools))
        };

        let tool_choice = params
            .tool_choice
            .as_ref()
            .and_then(|c| self.convert_tool_choice(c));

        let thinking = if self.enable_thinking {
            Some(match self.thinking_budget {
                Some(budget) => ThinkingConfig::with_budget(budget),
                None => ThinkingConfig::enabled(),
            })
        } else {
            None
        };

        MessagesRequest {
            model: self.model_name.clone(),
            messages,
            // Use profile max_tokens as default, or 16384 if not set
            max_tokens: settings
                .max_tokens
                .or(self.profile.max_tokens)
                .unwrap_or(16384),
            system,
            temperature: settings.temperature,
            top_p: settings.top_p,
            top_k: settings.top_k,
            stop_sequences: settings.stop.clone(),
            tools,
            tool_choice,
            metadata: None,
            stream: if stream { Some(true) } else { None },
            thinking,
            extra: self.extra.clone(),
        }
    }

    /// Parse Anthropic response to our format.
    fn parse_response(&self, resp: MessagesResponse) -> Result<ModelResponse, ModelError> {
        let mut parts = Vec::new();

        for block in resp.content {
            match block {
                ResponseContentBlock::Text { text } => {
                    parts.push(ModelResponsePart::Text(TextPart::new(text)));
                }
                ResponseContentBlock::ToolUse { id, name, input } => {
                    parts.push(ModelResponsePart::ToolCall(
                        ToolCallPart::new(name, ToolCallArgs::Json(input)).with_tool_call_id(id),
                    ));
                }
                ResponseContentBlock::Thinking {
                    thinking,
                    signature,
                } => {
                    let mut think = ThinkingPart::new(thinking);
                    if let Some(sig) = signature {
                        think = think.with_signature(sig);
                    }
                    parts.push(ModelResponsePart::Thinking(think));
                }
                ResponseContentBlock::RedactedThinking { data } => {
                    // Redacted thinking contains encrypted content - preserve the signature
                    parts.push(ModelResponsePart::Thinking(ThinkingPart::redacted(
                        data,
                        "anthropic",
                    )));
                }
            }
        }

        let finish_reason = resp.stop_reason.map(|r| {
            crate::map_terminal_reason(
                &r,
                &[
                    ("end_turn", FinishReason::Stop),
                    ("stop_sequence", FinishReason::Stop),
                    ("max_tokens", FinishReason::Length),
                    ("tool_use", FinishReason::ToolCall),
                ],
            )
        });

        let usage = RequestUsage {
            request_tokens: resp.usage.input_tokens,
            response_tokens: resp.usage.output_tokens,
            total_tokens: resp
                .usage
                .input_tokens
                .zip(resp.usage.output_tokens)
                .and_then(|(input, output)| input.checked_add(output)),
            cache_creation_tokens: resp.usage.cache_creation_input_tokens,
            cache_read_tokens: resp.usage.cache_read_input_tokens,
            details: None,
        };

        Ok(ModelResponse {
            parts,
            model_name: Some(resp.model),
            timestamp: chrono::Utc::now(),
            finish_reason,
            usage: Some(usage),
            vendor_id: Some(resp.id),
            vendor_details: None,
            kind: "response".to_string(),
        })
    }
}

/// The shape of the messages array, learned before the body is written.
#[derive(Clone, Default)]
struct Outline {
    systems: usize,
    checkpoint: bool,
    runs: Vec<Run>,
}

/// One element of the messages array.
#[derive(Clone, Copy)]
enum Run {
    Assistant,
    /// Leading text prompts, then the parts from the first one that is not text. Any such
    /// part puts the entire run in array form.
    User {
        leading: usize,
        blocks: usize,
    },
}

impl Outline {
    fn of(feed: &dyn RecordFeed) -> Result<Arc<Self>, SourceError> {
        scan(feed, |outline: &mut Self, request| {
            request.parts.iter().for_each(|part| outline.push(part));
            Ok(())
        })
    }

    fn push(&mut self, part: &ModelRequestPart) {
        if let ModelRequestPart::SystemPrompt(system) = part {
            self.systems += 1;
            self.checkpoint |= system.dynamic_ref.as_deref() == Some("context-checkpoint");
        }
        if !emits_message(part) {
            return;
        }
        if matches!(part, ModelRequestPart::ModelResponse(_)) {
            self.runs.push(Run::Assistant);
            return;
        }
        let text = user_text(part).is_some();
        match self.runs.last_mut() {
            Some(Run::User { leading, blocks: 0 }) if text => *leading += 1,
            Some(Run::User { blocks, .. }) => *blocks += 1,
            _ => self.runs.push(Run::User {
                leading: usize::from(text),
                blocks: usize::from(!text),
            }),
        }
    }
}

struct AnthropicMessages<'a> {
    model: &'a AnthropicModel,
    outline: Arc<Outline>,
    output: RefCell<Parts>,
    failure: RefCell<Option<SourceError>>,
}

impl<'a> AnthropicMessages<'a> {
    fn open(
        model: &'a AnthropicModel,
        feed: &dyn RecordFeed,
        outline: Arc<Outline>,
    ) -> Result<Self, SourceError> {
        Ok(Self {
            model,
            outline,
            output: Parts::open(feed)?,
            failure: RefCell::default(),
        })
    }
}

/// An independent read head. Skips non-emitting parts without keeping a run in memory.
struct Parts {
    source: Box<dyn RecordSource>,
    next: Option<usize>,
    ended: bool,
}

impl Parts {
    fn open(feed: &dyn RecordFeed) -> Result<RefCell<Self>, SourceError> {
        Ok(RefCell::new(Self {
            source: feed.open()?,
            next: None,
            ended: false,
        }))
    }

    fn next(&mut self, system: bool) -> Result<Option<&ModelRequestPart>, SourceError> {
        while !self.ended {
            if let Some(index) = self.next {
                if let Some(part) = self.source.current().parts.get(index) {
                    self.next = Some(index + 1);
                    let selected = if system {
                        matches!(part, ModelRequestPart::SystemPrompt(_))
                    } else {
                        emits_message(part)
                    };
                    if selected {
                        return Ok(Some(&self.source.current().parts[index]));
                    }
                    continue;
                }
            }
            self.ended = !self.source.advance()?;
            self.next = Some(0);
        }
        Ok(None)
    }
}

fn user_text(part: &ModelRequestPart) -> Option<&str> {
    match part {
        ModelRequestPart::UserPrompt(user) => match &user.content {
            UserContent::Text(text) => Some(text),
            UserContent::Parts(_) => None,
        },
        _ => None,
    }
}

fn emits_message(part: &ModelRequestPart) -> bool {
    match part {
        ModelRequestPart::SystemPrompt(_) => false,
        ModelRequestPart::ModelResponse(response) => response.parts.iter().any(|part| match part {
            ModelResponsePart::Text(_) | ModelResponsePart::ToolCall(_) => true,
            ModelResponsePart::Thinking(think) => !think.is_redacted() || think.signature.is_some(),
            ModelResponsePart::BuiltinToolCall(_) | ModelResponsePart::File(_) => false,
        }),
        _ => true,
    }
}

impl Serialize for AnthropicMessages<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(None)?;
        let failed = |error| {
            self.failure.replace(Some(error));
            S::Error::custom("history read failed")
        };
        let mut output = self.output.borrow_mut();
        for run in &self.outline.runs {
            match *run {
                Run::Assistant => {
                    let Some(ModelRequestPart::ModelResponse(response)) =
                        output.next(false).map_err(failed)?
                    else {
                        return Err(S::Error::custom("inconsistent assistant history"));
                    };
                    seq.serialize_element(&AnthropicMessage {
                        role: "assistant".into(),
                        content: AssistantBlocks(response),
                    })?;
                }
                Run::User { leading, blocks } => seq.serialize_element(&AnthropicMessage {
                    role: "user".into(),
                    content: UserRun {
                        model: self.model,
                        leading,
                        blocks,
                        output: RefCell::new(&mut *output),
                        failure: &self.failure,
                    },
                })?,
            }
        }
        if output.next(false).map_err(failed)?.is_some() {
            return Err(S::Error::custom("inconsistent history length"));
        }
        seq.end()
    }
}

struct AssistantBlocks<'a>(&'a ModelResponse);

impl Serialize for AssistantBlocks<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(None)?;
        for block in self
            .0
            .parts
            .iter()
            .filter_map(AnthropicModel::response_block)
        {
            seq.serialize_element(&block)?;
        }
        seq.end()
    }
}

/// serde_json's collect_str escapes each write directly into the bounded upload.
/// A read error is reported after formatting, never as a formatting or EOF error.
struct JoinedText<'a> {
    output: RefCell<&'a mut Parts>,
    count: usize,
    system: bool,
    failure: &'a RefCell<Option<SourceError>>,
}

impl std::fmt::Display for JoinedText<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut output = self.output.borrow_mut();
        for index in 0..self.count {
            let text = output.next(self.system).and_then(|part| match part {
                Some(ModelRequestPart::SystemPrompt(system)) => Ok(system.content.as_str()),
                part => part
                    .and_then(user_text)
                    .ok_or_else(|| SourceError("inconsistent text history".into())),
            });
            match text {
                Ok(text) => {
                    if index > 0 {
                        f.write_str("\n\n")?;
                    }
                    f.write_str(text)?;
                }
                Err(error) => {
                    self.failure.replace(Some(error));
                    break;
                }
            }
        }
        Ok(())
    }
}

impl Serialize for JoinedText<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let result = serializer.collect_str(self)?;
        if self.failure.borrow().is_some() {
            return Err(S::Error::custom("history read failed"));
        }
        Ok(result)
    }
}

#[derive(serde::Serialize)]
#[serde(untagged)]
enum SystemRun<'a> {
    Text(JoinedText<'a>),
    Cached([ContentBlock<JoinedText<'a>>; 1]),
}

struct UserRun<'a> {
    model: &'a AnthropicModel,
    leading: usize,
    blocks: usize,
    output: RefCell<&'a mut Parts>,
    failure: &'a RefCell<Option<SourceError>>,
}

impl Serialize for UserRun<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut output = self.output.borrow_mut();
        let text = JoinedText {
            output: RefCell::new(&mut *output),
            count: self.leading,
            system: false,
            failure: self.failure,
        };
        if self.blocks == 0 {
            return text.serialize(serializer);
        }
        let mut seq = serializer.serialize_seq(None)?;
        if self.leading > 0 {
            seq.serialize_element(&ContentBlock::Text {
                text,
                cache_control: None,
            })?;
        }
        for _ in 0..self.blocks {
            let part = output
                .next(false)
                .map_err(|error| {
                    self.failure.replace(Some(error));
                    S::Error::custom("history read failed")
                })?
                .ok_or_else(|| S::Error::custom("inconsistent user history"))?;
            match part {
                ModelRequestPart::UserPrompt(user) => match &user.content {
                    UserContent::Text(text) => seq.serialize_element(&ContentBlock::Text {
                        text,
                        cache_control: None,
                    })?,
                    UserContent::Parts(parts) => {
                        for block in parts
                            .iter()
                            .filter_map(|part| self.model.convert_content_part(part))
                        {
                            seq.serialize_element(&block)?;
                        }
                    }
                },
                ModelRequestPart::ToolReturn(ret) => {
                    seq.serialize_element(&self.model.convert_tool_return(ret))?
                }
                ModelRequestPart::RetryPrompt(retry) => {
                    seq.serialize_element(&self.model.convert_retry_prompt(retry))?
                }
                ModelRequestPart::BuiltinToolReturn(builtin) => {
                    seq.serialize_element(&AnthropicModel::builtin_tool_result(builtin))?
                }
                ModelRequestPart::ModelResponse(_) | ModelRequestPart::SystemPrompt(_) => {
                    return Err(S::Error::custom("inconsistent user history"))
                }
            }
        }
        seq.end()
    }
}

#[async_trait]
impl Model for AnthropicModel {
    fn name(&self) -> &str {
        &self.model_name
    }

    fn system(&self) -> &str {
        "anthropic"
    }

    fn profile(&self) -> &ModelProfile {
        &self.profile
    }

    async fn request(
        &self,
        messages: &[ModelRequest],
        settings: &ModelSettings,
        params: &ModelRequestParameters,
    ) -> Result<ModelResponse, ModelError> {
        self.request_shared(&SharedHistory::copied_from(messages), settings, params)
            .await
    }

    async fn request_shared(
        &self,
        history: &SharedHistory,
        settings: &ModelSettings,
        params: &ModelRequestParameters,
    ) -> Result<ModelResponse, ModelError> {
        self.request_records(Arc::new(history.lease()), settings, params)
            .await
    }

    async fn request_records(
        &self,
        feed: Arc<dyn RecordFeed>,
        settings: &ModelSettings,
        params: &ModelRequestParameters,
    ) -> Result<ModelResponse, ModelError> {
        let response = self.post_body(feed, settings, params, false).await?;

        if !response.status().is_success() {
            let detail = crate::response::transport_detail(response).await?;
            return Err(crate::response::status_transport_error(detail));
        }

        let resp: MessagesResponse = crate::response::json(response).await?;

        self.parse_response(resp)
    }

    async fn request_stream(
        &self,
        messages: &[ModelRequest],
        settings: &ModelSettings,
        params: &ModelRequestParameters,
    ) -> Result<StreamedResponse, ModelError> {
        self.request_stream_shared(&SharedHistory::copied_from(messages), settings, params)
            .await
    }

    async fn request_stream_shared(
        &self,
        history: &SharedHistory,
        settings: &ModelSettings,
        params: &ModelRequestParameters,
    ) -> Result<StreamedResponse, ModelError> {
        let response = self
            .post_body(Arc::new(history.lease()), settings, params, true)
            .await?;

        if !response.status().is_success() {
            let detail = crate::response::transport_detail(response).await?;
            return Err(crate::response::status_transport_error(detail));
        }

        let byte_stream = crate::response::stream(response);
        let parser = AnthropicStreamParser::new(byte_stream);

        Ok(Box::pin(parser))
    }
}

impl AnthropicModel {
    async fn post_body(
        &self,
        feed: Arc<dyn RecordFeed>,
        settings: &ModelSettings,
        params: &ModelRequestParameters,
        stream: bool,
    ) -> Result<reqwest::Response, ModelError> {
        let timeout = settings.timeout.unwrap_or(self.default_timeout);

        let mut request = self
            .client
            .post(format!("{}/v1/messages", self.base_url))
            .header("x-api-key", &self.api_key)
            .header("anthropic-version", &self.api_version)
            .header("Content-Type", "application/json")
            .timeout(timeout);

        // Add beta header for extended thinking
        if self.enable_thinking {
            request = request.header("anthropic-beta", "interleaved-thinking-2025-05-14");
        }

        // Add beta header for prompt caching
        if self.enable_caching {
            request = request.header("anthropic-beta", "prompt-caching-2024-07-31");
        }

        let upload = {
            let model = self.clone();
            let settings = settings.clone();
            let params = params.clone();
            Upload::start(move |writer| {
                let feed = writer.records(feed);
                let outline = Outline::of(&feed)?;
                let messages = AnthropicMessages::open(&model, &feed, Arc::clone(&outline))?;
                let failure = RefCell::default();
                let mut parts;
                let system = if outline.systems == 0 {
                    None
                } else {
                    parts = Parts::open(&feed)?.into_inner();
                    let text = JoinedText {
                        output: RefCell::new(&mut parts),
                        count: outline.systems,
                        system: true,
                        failure: &failure,
                    };
                    let one_block = outline.systems == 1 || outline.checkpoint;
                    Some(if model.enable_caching && one_block {
                        SystemRun::Cached([ContentBlock::Text {
                            text,
                            cache_control: Some(CacheControl::ephemeral()),
                        }])
                    } else {
                        SystemRun::Text(text)
                    })
                };
                let body = model.fields(messages, system, &settings, &params, stream);
                writer.ready();
                writer.json(&body).map_err(|error| {
                    failure
                        .take()
                        .or_else(|| body.messages.failure.take())
                        .map_or(error, ModelError::from)
                })
            })
        };
        let response = upload::post(request, upload).await?;
        crate::telemetry::headers();
        Ok(response)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_anthropic_model_new() {
        let model = AnthropicModel::new("claude-3-5-sonnet-20241022", "sk-test-key");
        assert_eq!(model.name(), "claude-3-5-sonnet-20241022");
        assert_eq!(model.system(), "anthropic");
    }

    #[test]
    fn test_anthropic_model_builder() {
        let model = AnthropicModel::new("claude-3-5-sonnet-20241022", "sk-test-key")
            .with_base_url("https://custom.api.com")
            .with_thinking(Some(10000))
            .with_caching()
            .with_timeout(Duration::from_secs(60));

        assert_eq!(model.base_url, "https://custom.api.com");
        assert!(model.enable_thinking);
        assert_eq!(model.thinking_budget, Some(10000));
        assert!(model.enable_caching);
        assert_eq!(model.default_timeout, Duration::from_secs(60));
    }

    #[test]
    fn test_convert_user_message() {
        let model = AnthropicModel::new("claude-3-5-sonnet-20241022", "key");
        let content = UserContent::text("Hello!");
        let converted = model.convert_user_content(&content);

        assert!(matches!(converted, AnthropicContent::Text(ref t) if t == "Hello!"));
    }

    #[test]
    fn test_convert_tools() {
        use serdes_ai_tools::ObjectJsonSchema;

        let model = AnthropicModel::new("claude-3-5-sonnet-20241022", "key");
        let tools = vec![ToolDefinition::new("search", "Search the web")
            .with_parameters(ObjectJsonSchema::new())];

        let converted = model.convert_tools(&tools);
        assert_eq!(converted.len(), 1);
        assert_eq!(converted[0].name, "search");
    }

    #[test]
    fn test_convert_tool_choice() {
        let model = AnthropicModel::new("claude-3-5-sonnet-20241022", "key");

        let auto = model.convert_tool_choice(&ToolChoice::Auto);
        assert!(matches!(auto, Some(AnthropicToolChoice::Auto)));

        let required = model.convert_tool_choice(&ToolChoice::Required);
        assert!(matches!(required, Some(AnthropicToolChoice::Any)));

        let specific = model.convert_tool_choice(&ToolChoice::Specific("search".to_string()));
        assert!(matches!(specific, Some(AnthropicToolChoice::Tool { name }) if name == "search"));

        let none = model.convert_tool_choice(&ToolChoice::None);
        assert!(none.is_none());
    }

    fn with_buffered_messages(
        request: MessagesRequest<AnthropicMessages<'_>>,
        messages: Vec<AnthropicMessage>,
    ) -> MessagesRequest {
        MessagesRequest {
            model: request.model,
            messages,
            max_tokens: request.max_tokens,
            system: request.system,
            temperature: request.temperature,
            top_p: request.top_p,
            top_k: request.top_k,
            stop_sequences: request.stop_sequences,
            tools: request.tools,
            tool_choice: request.tool_choice,
            metadata: request.metadata,
            stream: request.stream,
            thinking: request.thinking,
            extra: request.extra,
        }
    }

    #[test]
    fn test_build_request() {
        let model = AnthropicModel::new("claude-3-5-sonnet-20241022", "key");
        let mut req = ModelRequest::new();
        req.add_system_prompt("You are helpful.");
        req.add_user_prompt("Hello!");
        let messages = vec![req];

        let settings = ModelSettings::new().temperature(0.7);
        let params = ModelRequestParameters::new();

        let request = model.build_request(&messages, &settings, &params, false);

        let request = with_buffered_messages(request, model.convert_messages(&messages).1);

        assert_eq!(request.model, "claude-3-5-sonnet-20241022");
        assert!(request.system.is_some());
        assert_eq!(request.messages.len(), 1);
        assert_eq!(request.temperature, Some(0.7));
        assert!(request.stream.is_none());
        // A default model forwards nothing; the flattened key stays absent.
        assert!(request.extra.is_empty());
        let wire = serde_json::to_value(&request).unwrap();
        assert!(wire.get("extra").is_none());
    }

    #[test]
    fn test_build_request_forwards_extra_flattened() {
        let model =
            AnthropicModel::new("claude-3-5-sonnet-20241022", "key").with_extra(BTreeMap::from([
                ("custom_param".to_string(), serde_json::json!({"x": 1})),
            ]));
        let mut req = ModelRequest::new();
        req.add_user_prompt("Hello!");
        let messages = [req];
        let request = model.build_request(
            &messages,
            &ModelSettings::default(),
            &Default::default(),
            false,
        );
        let wire = serde_json::to_value(&request).unwrap();
        assert_eq!(wire["custom_param"], serde_json::json!({"x": 1}));
        assert!(wire.get("extra").is_none());
    }

    #[test]
    fn test_build_request_with_thinking() {
        let model =
            AnthropicModel::new("claude-3-5-sonnet-20241022", "key").with_thinking(Some(5000));

        let mut req = ModelRequest::new();
        req.add_user_prompt("Think about this.");
        let messages = vec![req];

        let settings = ModelSettings::new();
        let params = ModelRequestParameters::new();

        let request = model.build_request(&messages, &settings, &params, false);

        assert!(request.thinking.is_some());
        let thinking = request.thinking.unwrap();
        assert_eq!(thinking.thinking_type, "enabled");
        assert_eq!(thinking.budget_tokens, Some(5000));
    }

    #[test]
    fn incremental_request_matches_buffered_user_runs_and_cache_breakpoint() {
        let model = AnthropicModel::new("claude-test", "key")
            .with_caching()
            .with_extra(BTreeMap::from([(
                "vendor_option".into(),
                serde_json::json!(1),
            )]));
        let mut history = ModelRequest::new();
        history.add_system_prompt("first");
        let mut checkpoint = serdes_ai_core::messages::SystemPromptPart::new("second");
        checkpoint.dynamic_ref = Some("context-checkpoint".into());
        history
            .parts
            .push(ModelRequestPart::SystemPrompt(checkpoint));
        history.add_user_prompt("a\"b");
        history.add_user_prompt("界\n\r\t");
        history.add_user_prompt(UserContent::Parts(vec![]));
        history.add_user_prompt("");
        history.add_user_prompt("after blocks");
        let messages = [history];
        let settings = ModelSettings::new().temperature(0.7);
        let request = model.build_request(&messages, &settings, &Default::default(), true);
        let incremental = serde_json::to_vec(&request).unwrap();
        let (system, messages) = model.convert_messages(&messages);
        let mut buffered = with_buffered_messages(request, messages);
        buffered.system = system;
        assert_eq!(incremental, serde_json::to_vec(&buffered).unwrap());
    }

    #[test]
    fn test_merge_consecutive_user_messages() {
        let model = AnthropicModel::new("claude-3-5-sonnet-20241022", "key");

        let mut req1 = ModelRequest::new();
        req1.add_user_prompt("First message.");

        let mut req2 = ModelRequest::new();
        req2.add_user_prompt("Second message.");

        let messages = vec![req1, req2];
        let (_, api_messages) = model.convert_messages(&messages);

        // Should be merged into one message
        assert_eq!(api_messages.len(), 1);
        assert_eq!(api_messages[0].role, "user");
    }

    #[test]
    fn test_parse_response() {
        let model = AnthropicModel::new("claude-3-5-sonnet-20241022", "key");

        let resp = MessagesResponse {
            id: "msg_123".to_string(),
            response_type: "message".to_string(),
            role: "assistant".to_string(),
            content: vec![ResponseContentBlock::Text {
                text: "Hello!".to_string(),
            }],
            model: "claude-3-5-sonnet-20241022".to_string(),
            stop_reason: Some("end_turn".to_string()),
            stop_sequence: None,
            usage: AnthropicUsage {
                input_tokens: Some(10),
                output_tokens: Some(5),
                cache_creation_input_tokens: None,
                cache_read_input_tokens: None,
            },
        };

        let result = model.parse_response(resp).unwrap();

        assert_eq!(result.parts.len(), 1);
        assert!(matches!(&result.parts[0], ModelResponsePart::Text(t) if t.content == "Hello!"));
        assert!(matches!(result.finish_reason, Some(FinishReason::Stop)));
        assert_eq!(result.usage.as_ref().unwrap().request_tokens, Some(10));
    }

    #[test]
    fn test_parse_tool_use_response() {
        let model = AnthropicModel::new("claude-3-5-sonnet-20241022", "key");

        let resp = MessagesResponse {
            id: "msg_123".to_string(),
            response_type: "message".to_string(),
            role: "assistant".to_string(),
            content: vec![
                ResponseContentBlock::Text {
                    text: "Let me search.".to_string(),
                },
                ResponseContentBlock::ToolUse {
                    id: "tool_1".to_string(),
                    name: "search".to_string(),
                    input: serde_json::json!({"query": "rust"}),
                },
            ],
            model: "claude-3-5-sonnet-20241022".to_string(),
            stop_reason: Some("tool_use".to_string()),
            stop_sequence: None,
            usage: AnthropicUsage::default(),
        };

        let result = model.parse_response(resp).unwrap();

        assert_eq!(result.parts.len(), 2);
        assert!(matches!(&result.parts[0], ModelResponsePart::Text(_)));
        assert!(matches!(&result.parts[1], ModelResponsePart::ToolCall(_)));
        assert!(matches!(result.finish_reason, Some(FinishReason::ToolCall)));
    }
    #[test]
    fn checkpoint_system_prefix_has_one_cache_breakpoint_and_off_has_none() {
        let requests = vec![ModelRequest::with_parts(vec![
            ModelRequestPart::SystemPrompt(serdes_ai_core::messages::SystemPromptPart::new(
                "tools and shell",
            )),
            ModelRequestPart::SystemPrompt(
                serdes_ai_core::messages::SystemPromptPart::new("checkpoint summary")
                    .with_dynamic_ref("context-checkpoint"),
            ),
        ])];
        for enabled in [false, true] {
            let mut model = AnthropicModel::new("claude", "key");
            if enabled {
                model = model.with_caching();
            }
            let (system, _) = model.convert_messages(&requests);
            let wire = serde_json::to_value(system).unwrap();
            if enabled {
                assert_eq!(wire[0]["cache_control"]["type"], "ephemeral");
                assert_eq!(wire[0]["text"], "tools and shell\n\ncheckpoint summary");
                assert_eq!(wire.as_array().unwrap().len(), 1);
            } else {
                assert_eq!(wire, "tools and shell\n\ncheckpoint summary");
            }
        }
    }
}
