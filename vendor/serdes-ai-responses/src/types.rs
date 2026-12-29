//! Open Responses wire types.
//!
//! These types model the subset of the OpenAI Responses API defined by the
//! Open Responses specification (openresponses.org): request objects for
//! `POST /v1/responses` (HTTP and websocket `response.create` frames),
//! response objects, input/output items, content parts, function tools, and
//! the streaming event model used by SSE and websocket transports.

use serde::{Deserialize, Serialize};
use serde_json::Value;

// ============================================================================
// Requests
// ============================================================================

// The records serializer fills this field as it writes the preceding input.
// Check presence at field emission, not when constructing the request.
pub(crate) trait InstructionsField: Serialize {
    fn absent(&self) -> bool;
}

impl InstructionsField for Option<String> {
    fn absent(&self) -> bool {
        self.is_none()
    }
}

impl InstructionsField for &std::cell::RefCell<Option<String>> {
    fn absent(&self) -> bool {
        self.borrow().is_none()
    }
}

/// A `POST /v1/responses` request body (also carried by websocket
/// `response.create` frames, minus the HTTP-specific fields).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateResponseRequest<Input = ResponseInput, Instructions = Option<String>> {
    /// Model name requested by the client.
    ///
    /// The server serves the model it was configured with; the requested name
    /// is echoed back in the response object rather than being used for
    /// routing.
    pub model: String,

    /// Session identity for prompt-cache routing on stateless HTTP.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_cache_key: Option<String>,

    /// Conversation input: a plain string or a list of input items.
    #[serde(default)]
    pub input: Input,

    /// System/developer instructions, prepended to the history.
    #[serde(
        default,
        skip_serializing_if = "InstructionsField::absent",
        bound(serialize = "Instructions: InstructionsField")
    )]
    pub instructions: Instructions,

    /// Tools the model may call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<ResponsesTool>>,

    /// Tool selection strategy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<ResponsesToolChoice>,

    /// Sampling temperature.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,

    /// Nucleus sampling parameter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f64>,

    /// Maximum number of output tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u64>,

    /// Whether to stream events (HTTP only; must be absent on websockets).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream: Option<bool>,

    /// Background mode (unsupported; rejected when `true` so clients do not
    /// silently wait on a job that will never be queued).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background: Option<bool>,

    /// Whether to persist the response for later retrieval and chaining.
    /// Defaults to `true`, matching the OpenAI API.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store: Option<bool>,

    /// Chain this turn onto a previously stored response.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_response_id: Option<String>,

    /// Reasoning configuration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<ReasoningSettings>,

    /// Whether tool calls may run in parallel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parallel_tool_calls: Option<bool>,

    /// Client metadata echoed back on the response object.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<serde_json::Map<String, Value>>,

    /// Client user identifier, accepted and ignored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,

    /// Truncation strategy (accepted for compatibility, not interpreted).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncation: Option<String>,
    /// Include directives for extra output payloads (not interpreted).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include: Option<Vec<String>>,
    /// Text formatting options (not interpreted).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<Value>,
    /// Requested service tier (not interpreted).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_tier: Option<String>,
}

/// Request input: either a plain string or a list of structured items.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ResponseInput {
    /// Plain text input, equivalent to a single user message.
    Text(String),
    /// Structured input items.
    Items(Vec<InputItem>),
}

impl Default for ResponseInput {
    fn default() -> Self {
        Self::Items(Vec::new())
    }
}

/// A single conversation input item.
///
/// Accepts both fully-typed items (`{"type": "message", ...}`) and OpenAI's
/// "easy" message shape (`{"role": "user", "content": "..."}` without a
/// `type` field).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum InputItem {
    /// A fully-typed input item.
    Typed(TypedInputItem),
    /// An "easy input message" without a `type` field.
    Easy(EasyInputMessage),
}

/// A typed input item.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TypedInputItem {
    /// A message in the conversation.
    Message {
        /// Message role.
        role: InputRole,
        /// Provider assistant phase, when returned.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        phase: Option<String>,
        /// Message content: plain string or structured parts.
        #[serde(default)]
        content: Option<InputMessageContent>,
    },
    /// A function call previously produced by the model.
    FunctionCall {
        /// Client-visible call identifier.
        call_id: String,
        /// Tool name.
        name: String,
        /// JSON-encoded arguments.
        arguments: String,
    },
    /// The result of a function call, supplied by the client.
    FunctionCallOutput {
        /// The call this output belongs to.
        call_id: String,
        /// Tool output as a string (often JSON-encoded).
        output: String,
    },
    /// Reasoning content replayed back to the model.
    Reasoning {
        /// Server-assigned reasoning item ID.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        /// Reasoning summary parts.
        #[serde(default)]
        summary: Vec<SummaryTextItem>,
        /// Encrypted reasoning content (Responses-native models).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        encrypted_content: Option<String>,
        /// Additional original provider reasoning metadata.
        #[serde(flatten)]
        extra: serde_json::Map<String, serde_json::Value>,
    },
    /// A reference to a stored item (not resolvable by this server).
    ItemReference {
        /// Referenced item ID.
        id: String,
    },
}

/// An "easy input message": `{"role": ..., "content": ...}` without `type`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EasyInputMessage {
    /// Message role.
    pub role: InputRole,
    /// Message content.
    #[serde(default)]
    pub content: Option<InputMessageContent>,
}

/// Message role on the input side.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InputRole {
    /// System instructions.
    System,
    /// Developer instructions.
    Developer,
    /// User turn.
    User,
    /// Assistant turn.
    Assistant,
}

/// Message content: plain string or structured parts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum InputMessageContent {
    /// Plain text content.
    Text(String),
    /// Structured content parts.
    Parts(Vec<InputContentPart>),
}

/// A structured input content part.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum InputContentPart {
    /// Text supplied by the user.
    InputText {
        /// The text.
        text: String,
    },
    /// Text previously produced by the model, replayed as input.
    OutputText {
        /// The text.
        text: String,
    },
    /// An image supplied by the user.
    InputImage {
        /// Image URL (http/https or data URL) or an `{"url": ...}` object.
        image_url: InputImageUrl,
        /// Optional detail hint.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
    /// An audio input part (accepted; models without audio support ignore it).
    InputAudio {
        /// Base64-encoded audio.
        data: String,
        /// Audio format, e.g. "wav".
        format: String,
    },
}

/// Image URL: either a plain string or `{"url": ...}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum InputImageUrl {
    /// A bare URL string.
    Url(String),
    /// A URL object.
    Object {
        /// The image URL.
        url: String,
    },
}

impl InputImageUrl {
    /// Extract the URL string.
    #[must_use]
    pub fn url(&self) -> &str {
        match self {
            Self::Url(url) => url,
            Self::Object { url } => url,
        }
    }
}

// ============================================================================
// Tools
// ============================================================================

/// A tool definition in a request.
///
/// Function tools are fully modeled. Any other `type` (for example OpenAI's
/// hosted `web_search_preview` or `code_interpreter`) is captured as
/// [`ResponsesTool::Builtin`]; this server cannot execute hosted tools and
/// rejects them with a clear error.
#[derive(Debug, Clone, PartialEq)]
pub enum ResponsesTool {
    /// A client-side function the model may call.
    Function {
        /// Function name.
        name: String,
        /// What the function does.
        description: String,
        /// JSON Schema for the parameters.
        parameters: Value,
        /// OpenAI strict schema mode.
        strict: Option<bool>,
    },
    /// A hosted/built-in tool type this server cannot execute.
    Builtin {
        /// The tool `type` as sent by the client (e.g. "web_search_preview").
        tool_type: String,
    },
}

fn default_parameters_schema() -> Value {
    serde_json::json!({"type": "object", "properties": {}})
}

impl ResponsesTool {
    /// Build a function tool from name, description, and schema.
    #[must_use]
    pub fn function(
        name: impl Into<String>,
        description: impl Into<String>,
        parameters: Value,
    ) -> Self {
        Self::Function {
            name: name.into(),
            description: description.into(),
            parameters,
            strict: None,
        }
    }
}

#[derive(Serialize, Deserialize)]
struct FunctionToolFields {
    /// Always `"function"`; without it the serialized tool is not valid
    /// Responses wire form and does not round-trip.
    #[serde(rename = "type")]
    kind: FunctionToolTag,
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default = "default_parameters_schema")]
    parameters: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    strict: Option<bool>,
}

/// Marker type that only serializes from/to the string `"function"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FunctionToolTag;

impl Serialize for FunctionToolTag {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str("function")
    }
}

impl<'de> Deserialize<'de> for FunctionToolTag {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct V;
        impl serde::de::Visitor<'_> for V {
            type Value = FunctionToolTag;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("the string `function`")
            }
            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                if v == "function" {
                    Ok(FunctionToolTag)
                } else {
                    Err(serde::de::Error::custom("expected the string `function`"))
                }
            }
        }
        deserializer.deserialize_str(V)
    }
}

impl<'de> Deserialize<'de> for ResponsesTool {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = Value::deserialize(deserializer)?;
        let kind = value
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(|| serde::de::Error::missing_field("type"))?;
        if kind == "function" {
            let fields: FunctionToolFields =
                serde_json::from_value(value).map_err(serde::de::Error::custom)?;
            Ok(Self::Function {
                name: fields.name,
                description: fields.description,
                parameters: fields.parameters,
                strict: fields.strict,
            })
        } else {
            Ok(Self::Builtin {
                tool_type: kind.to_string(),
            })
        }
    }
}

impl Serialize for ResponsesTool {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self {
            Self::Function {
                name,
                description,
                parameters,
                strict,
            } => FunctionToolFields {
                kind: FunctionToolTag,
                name: name.clone(),
                description: description.clone(),
                parameters: parameters.clone(),
                strict: *strict,
            }
            .serialize(serializer),
            Self::Builtin { tool_type } => {
                let mut map = serde_json::Map::new();
                map.insert("type".into(), Value::String(tool_type.clone()));
                map.serialize(serializer)
            }
        }
    }
}

/// Tool choice selection.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ResponsesToolChoice {
    /// `"auto"`, `"none"`, or `"required"`.
    Mode(ToolChoiceMode),
    /// A specific function: `{"type": "function", "function": {"name": ...}}`.
    Function {
        /// Always `"function"`.
        #[serde(rename = "type")]
        kind: ToolChoiceFunctionTag,
        /// The named tool to force.
        function: ToolChoiceFunction,
    },
}

/// Marker type that only deserializes from the string `"function"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolChoiceFunctionTag;

impl<'de> Deserialize<'de> for ToolChoiceFunctionTag {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct V;
        impl serde::de::Visitor<'_> for V {
            type Value = ToolChoiceFunctionTag;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("\"function\"")
            }
            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                if v == "function" {
                    Ok(ToolChoiceFunctionTag)
                } else {
                    Err(serde::de::Error::custom("expected \"function\""))
                }
            }
        }
        deserializer.deserialize_str(V)
    }
}

impl Serialize for ToolChoiceFunctionTag {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str("function")
    }
}

/// The function targeted by a specific tool choice.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolChoiceFunction {
    /// Function name.
    pub name: String,
}

/// Simple tool choice modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ToolChoiceMode {
    /// Model decides.
    Auto,
    /// Model must not call tools.
    None,
    /// Model must call a tool.
    Required,
}

// ============================================================================
// Reasoning
// ============================================================================

/// Reasoning request settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReasoningSettings {
    /// Reasoning effort.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// Reasoning summary preference.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<Value>,
}

// ============================================================================
// Response objects
// ============================================================================

/// The lifecycle status of a response.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResponseStatus {
    /// Turn accepted, not started.
    Queued,
    /// Turn is running.
    InProgress,
    /// Turn finished successfully.
    Completed,
    /// Turn finished with an error.
    Failed,
    /// Turn stopped early (e.g. output token limit).
    Incomplete,
}

/// Lifecycle status of a single output item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputItemStatus {
    /// Item is being produced.
    InProgress,
    /// Item is finished.
    Completed,
}

/// A response object, the top-level resource of the Responses API.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResponseObject {
    /// Response ID, `resp_`-prefixed.
    pub id: String,
    /// Always `"response"`.
    pub object: String,
    /// Creation time (Unix seconds).
    pub created_at: i64,
    /// Lifecycle status.
    pub status: ResponseStatus,
    /// Model name echoed from the request.
    pub model: String,
    /// Output items produced by the model.
    pub output: Vec<OutputItem>,
    /// Token usage, when reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<ResponseUsage>,
    /// Error details when `status` is `failed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorBodyRef>,
    /// Why the response is `incomplete`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub incomplete_details: Option<IncompleteDetails>,
    /// The response this turn was chained onto.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_response_id: Option<String>,
    /// Instructions from the request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    /// Client metadata from the request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<serde_json::Map<String, Value>>,
    /// Tools from the request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<ResponsesTool>>,
    /// Tool choice from the request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<ResponsesToolChoice>,
    /// Temperature from the request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    /// Top-p from the request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f64>,
    /// Parallel tool calls setting from the request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parallel_tool_calls: Option<bool>,
    /// Max output tokens from the request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u64>,
    /// Whether the response was persisted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store: Option<bool>,
}

impl ResponseObject {
    /// Build the minimal in-progress skeleton for a turn.
    #[must_use]
    pub fn in_progress(
        id: impl Into<String>,
        created_at: i64,
        model: impl Into<String>,
        request: &CreateResponseRequest,
    ) -> Self {
        Self {
            id: id.into(),
            object: "response".to_string(),
            created_at,
            status: ResponseStatus::InProgress,
            model: model.into(),
            output: Vec::new(),
            usage: None,
            error: None,
            incomplete_details: None,
            previous_response_id: request.previous_response_id.clone(),
            instructions: request.instructions.clone(),
            metadata: request.metadata.clone(),
            tools: request.tools.clone(),
            tool_choice: request.tool_choice.clone(),
            temperature: request.temperature,
            top_p: request.top_p,
            parallel_tool_calls: request.parallel_tool_calls,
            max_output_tokens: request.max_output_tokens,
            store: request.store,
        }
    }
}

/// Error body embedded in a failed response object.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ErrorBodyRef {
    /// Machine-readable error code.
    pub code: String,
    /// Human-readable message.
    pub message: String,
}

/// Why a response ended as `incomplete`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IncompleteDetails {
    /// The reason, currently only `"max_output_tokens"`.
    pub reason: String,
}

/// Input token detail accounting reported by Responses providers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputTokensDetails {
    /// Cache reads, absent rather than zero if omitted by the provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_tokens: Option<u64>,
}

/// Provider-reported output token details.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputTokensDetails {
    /// Reasoning tokens, absent when not reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
}

/// Token usage reported on a response.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResponseUsage {
    /// Output token details, absent when not reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens_details: Option<OutputTokensDetails>,
    /// Provider-reported input cache details, absent when not reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens_details: Option<InputTokensDetails>,
    /// Input (prompt) tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    /// Output (completion) tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    /// Total tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_tokens: Option<u64>,
}

// ============================================================================
// Output items
// ============================================================================

/// An output item in a response.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum OutputItem {
    /// An assistant message.
    Message {
        /// Item ID, `msg_`-prefixed.
        id: String,
        /// Always `assistant`.
        role: String,
        /// Item lifecycle status.
        status: OutputItemStatus,
        /// Content parts.
        content: Vec<OutputContent>,
        /// Provider assistant phase, when returned.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        phase: Option<String>,
    },
    /// Reasoning produced by the model.
    Reasoning {
        /// Item ID, `rs_`-prefixed.
        id: String,
        /// Summary parts (provider thinking content).
        summary: Vec<SummaryTextItem>,
        /// Encrypted reasoning content, when the provider supplied it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        encrypted_content: Option<String>,
        /// Additional original provider reasoning metadata.
        #[serde(flatten)]
        extra: serde_json::Map<String, serde_json::Value>,
    },
    /// A function call the client should execute.
    FunctionCall {
        /// Item ID, `fc_`-prefixed.
        id: String,
        /// Client-visible call ID, `call_`-prefixed.
        call_id: String,
        /// Tool name.
        name: String,
        /// JSON-encoded arguments.
        arguments: String,
        /// Item lifecycle status.
        status: OutputItemStatus,
    },
}

impl OutputItem {
    /// The item ID regardless of kind.
    #[must_use]
    pub fn item_id(&self) -> &str {
        match self {
            Self::Message { id, .. } => id,
            Self::Reasoning { id, .. } => id,
            Self::FunctionCall { id, .. } => id,
        }
    }
}

/// A content part of an assistant message.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum OutputContent {
    /// Text content.
    OutputText {
        /// The text.
        text: String,
        /// Annotations (accepted, currently always empty).
        #[serde(default)]
        annotations: Vec<Value>,
    },
    /// A refusal.
    Refusal {
        /// The refusal message.
        refusal: String,
    },
}

/// A reasoning summary part.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SummaryTextItem {
    /// Always `"summary_text"`.
    #[serde(rename = "type")]
    pub kind: String,
    /// The summary text.
    pub text: String,
    /// Original provider summary metadata.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

impl SummaryTextItem {
    /// Create a summary part.
    #[must_use]
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            kind: "summary_text".to_string(),
            text: text.into(),
            extra: Default::default(),
        }
    }
}

// ============================================================================
// Streaming events
// ============================================================================

/// A streaming event, used identically by SSE and the websocket transport.
///
/// Every event carries a `sequence_number` that increases by one within a
/// single response, starting at 0 for `response.created`.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StreamEvent {
    /// The response was created.
    #[serde(rename = "response.created")]
    ResponseCreated {
        /// Sequence number.
        sequence_number: u64,
        /// The response object.
        response: ResponseObject,
    },
    /// The response is running.
    #[serde(rename = "response.in_progress")]
    ResponseInProgress {
        /// Sequence number.
        sequence_number: u64,
        /// The response object.
        response: ResponseObject,
    },
    /// An output item started.
    #[serde(rename = "response.output_item.added")]
    OutputItemAdded {
        /// Sequence number.
        sequence_number: u64,
        /// Index of the item in `output`.
        output_index: u64,
        /// The item.
        item: OutputItem,
    },
    /// An output item finished.
    #[serde(rename = "response.output_item.done")]
    OutputItemDone {
        /// Sequence number.
        sequence_number: u64,
        /// Index of the item in `output`.
        output_index: u64,
        /// The item.
        item: OutputItem,
    },
    /// A content part was added to a message item.
    #[serde(rename = "response.content_part.added")]
    ContentPartAdded {
        /// Sequence number.
        sequence_number: u64,
        /// Owning item ID.
        item_id: String,
        /// Index of the item in `output`.
        output_index: u64,
        /// Index of the part in the item's content.
        content_index: u64,
        /// The content part.
        part: OutputContent,
    },
    /// A content part finished.
    #[serde(rename = "response.content_part.done")]
    ContentPartDone {
        /// Sequence number.
        sequence_number: u64,
        /// Owning item ID.
        item_id: String,
        /// Index of the item in `output`.
        output_index: u64,
        /// Index of the part in the item's content.
        content_index: u64,
        /// The content part.
        part: OutputContent,
    },
    /// Text delta.
    #[serde(rename = "response.output_text.delta")]
    OutputTextDelta {
        /// Sequence number.
        sequence_number: u64,
        /// Owning item ID.
        item_id: String,
        /// Index of the item in `output`.
        output_index: u64,
        /// Index of the part in the item's content.
        content_index: u64,
        /// The delta text.
        delta: String,
    },
    /// Text finished.
    #[serde(rename = "response.output_text.done")]
    OutputTextDone {
        /// Sequence number.
        sequence_number: u64,
        /// Owning item ID.
        item_id: String,
        /// Index of the item in `output`.
        output_index: u64,
        /// Index of the part in the item's content.
        content_index: u64,
        /// The full text.
        text: String,
    },
    /// A reasoning summary part started.
    #[serde(rename = "response.reasoning_summary_part.added")]
    ReasoningSummaryPartAdded {
        /// Sequence number.
        sequence_number: u64,
        /// Owning item ID.
        item_id: String,
        /// Index of the item in `output`.
        output_index: u64,
        /// Index of the summary part.
        summary_index: u64,
        /// The summary part.
        part: SummaryTextItem,
    },
    /// A reasoning summary part finished.
    #[serde(rename = "response.reasoning_summary_part.done")]
    ReasoningSummaryPartDone {
        /// Sequence number.
        sequence_number: u64,
        /// Owning item ID.
        item_id: String,
        /// Index of the item in `output`.
        output_index: u64,
        /// Index of the summary part.
        summary_index: u64,
        /// The summary part.
        part: SummaryTextItem,
    },
    /// Reasoning summary delta.
    #[serde(rename = "response.reasoning_summary_text.delta")]
    ReasoningSummaryTextDelta {
        /// Sequence number.
        sequence_number: u64,
        /// Owning item ID.
        item_id: String,
        /// Index of the item in `output`.
        output_index: u64,
        /// Index of the summary part.
        summary_index: u64,
        /// The delta text.
        delta: String,
    },
    /// Reasoning summary finished.
    #[serde(rename = "response.reasoning_summary_text.done")]
    ReasoningSummaryTextDone {
        /// Sequence number.
        sequence_number: u64,
        /// Owning item ID.
        item_id: String,
        /// Index of the item in `output`.
        output_index: u64,
        /// Index of the summary part.
        summary_index: u64,
        /// The full summary text.
        text: String,
    },
    /// Function call arguments delta.
    #[serde(rename = "response.function_call_arguments.delta")]
    FunctionCallArgumentsDelta {
        /// Sequence number.
        sequence_number: u64,
        /// Owning item ID.
        item_id: String,
        /// Index of the item in `output`.
        output_index: u64,
        /// The delta (a fragment of the JSON arguments string).
        delta: String,
    },
    /// Function call arguments finished.
    #[serde(rename = "response.function_call_arguments.done")]
    FunctionCallArgumentsDone {
        /// Sequence number.
        sequence_number: u64,
        /// Owning item ID.
        item_id: String,
        /// Index of the item in `output`.
        output_index: u64,
        /// The full JSON arguments string.
        arguments: String,
    },
    /// The response completed successfully.
    #[serde(rename = "response.completed")]
    ResponseCompleted {
        /// Sequence number.
        sequence_number: u64,
        /// The final response object.
        response: ResponseObject,
    },
    /// The response failed.
    #[serde(rename = "response.failed")]
    ResponseFailed {
        /// Sequence number.
        sequence_number: u64,
        /// The final response object carrying `error`.
        response: ResponseObject,
    },
    /// The response stopped before completion.
    #[serde(rename = "response.incomplete")]
    ResponseIncomplete {
        /// Sequence number.
        sequence_number: u64,
        /// The final response object carrying `incomplete_details`.
        response: ResponseObject,
    },
}

impl StreamEvent {
    /// The event's sequence number.
    #[must_use]
    pub fn sequence_number(&self) -> u64 {
        match self {
            Self::ResponseCreated {
                sequence_number, ..
            }
            | Self::ResponseInProgress {
                sequence_number, ..
            }
            | Self::OutputItemAdded {
                sequence_number, ..
            }
            | Self::OutputItemDone {
                sequence_number, ..
            }
            | Self::ContentPartAdded {
                sequence_number, ..
            }
            | Self::ContentPartDone {
                sequence_number, ..
            }
            | Self::OutputTextDelta {
                sequence_number, ..
            }
            | Self::OutputTextDone {
                sequence_number, ..
            }
            | Self::ReasoningSummaryPartAdded {
                sequence_number, ..
            }
            | Self::ReasoningSummaryPartDone {
                sequence_number, ..
            }
            | Self::ReasoningSummaryTextDelta {
                sequence_number, ..
            }
            | Self::ReasoningSummaryTextDone {
                sequence_number, ..
            }
            | Self::FunctionCallArgumentsDelta {
                sequence_number, ..
            }
            | Self::FunctionCallArgumentsDone {
                sequence_number, ..
            }
            | Self::ResponseCompleted {
                sequence_number, ..
            }
            | Self::ResponseFailed {
                sequence_number, ..
            }
            | Self::ResponseIncomplete {
                sequence_number, ..
            } => *sequence_number,
        }
    }

    /// The event's `type` string.
    #[must_use]
    pub fn kind(&self) -> &'static str {
        match self {
            Self::ResponseCreated { .. } => "response.created",
            Self::ResponseInProgress { .. } => "response.in_progress",
            Self::OutputItemAdded { .. } => "response.output_item.added",
            Self::OutputItemDone { .. } => "response.output_item.done",
            Self::ContentPartAdded { .. } => "response.content_part.added",
            Self::ContentPartDone { .. } => "response.content_part.done",
            Self::OutputTextDelta { .. } => "response.output_text.delta",
            Self::OutputTextDone { .. } => "response.output_text.done",
            Self::ReasoningSummaryPartAdded { .. } => "response.reasoning_summary_part.added",
            Self::ReasoningSummaryPartDone { .. } => "response.reasoning_summary_part.done",
            Self::ReasoningSummaryTextDelta { .. } => "response.reasoning_summary_text.delta",
            Self::ReasoningSummaryTextDone { .. } => "response.reasoning_summary_text.done",
            Self::FunctionCallArgumentsDelta { .. } => "response.function_call_arguments.delta",
            Self::FunctionCallArgumentsDone { .. } => "response.function_call_arguments.done",
            Self::ResponseCompleted { .. } => "response.completed",
            Self::ResponseFailed { .. } => "response.failed",
            Self::ResponseIncomplete { .. } => "response.incomplete",
        }
    }
}

// ============================================================================
// Decoding of tagged output types
// ============================================================================

/// The fields of one tagged object, taken by name. The derived decoder for a tagged enum
/// builds a separate parser for every variant; these types have many variants with the
/// same few field types, so they share one parser per field type instead.
struct Fields(serde_json::Map<String, Value>);

impl Fields {
    /// Read an object and its `type`.
    fn tagged<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<(String, Self), D::Error> {
        let crate::unique_json::Unique(value) = Deserialize::deserialize(deserializer)?;
        let Value::Object(fields) = value else {
            return Err(serde::de::Error::custom("expected an object"));
        };
        let mut fields = Self(fields);
        let kind = fields.take("type")?;
        Ok((kind, fields))
    }

    /// Take a required field. A missing field is an error, as is a null one unless its
    /// type accepts null.
    fn take<T: serde::de::DeserializeOwned, E: serde::de::Error>(
        &mut self,
        name: &'static str,
    ) -> Result<T, E> {
        let value = self.0.remove(name).ok_or_else(|| E::missing_field(name))?;
        serde_json::from_value(value).map_err(E::custom)
    }

    /// Take a field that may be missing or null.
    fn take_optional<T: serde::de::DeserializeOwned, E: serde::de::Error>(
        &mut self,
        name: &'static str,
    ) -> Result<Option<T>, E> {
        self.0.remove(name).map_or(Ok(None), |value| {
            serde_json::from_value(value).map_err(E::custom)
        })
    }
}

fn unknown_type<E: serde::de::Error>(kind: &str) -> E {
    E::custom(format_args!("unknown type {kind:?}"))
}

impl<'de> Deserialize<'de> for OutputItem {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let (kind, mut fields) = Fields::tagged(deserializer)?;
        Ok(match kind.as_str() {
            "message" => Self::Message {
                id: fields.take("id")?,
                role: fields.take("role")?,
                status: fields.take("status")?,
                content: fields.take("content")?,
                phase: fields.take_optional("phase")?,
            },
            "reasoning" => Self::Reasoning {
                id: fields.take("id")?,
                summary: fields.take("summary")?,
                encrypted_content: fields.take_optional("encrypted_content")?,
                extra: fields.0,
            },
            "function_call" => Self::FunctionCall {
                id: fields.take("id")?,
                call_id: fields.take("call_id")?,
                name: fields.take("name")?,
                arguments: fields.take("arguments")?,
                status: fields.take("status")?,
            },
            kind => return Err(unknown_type(kind)),
        })
    }
}

impl<'de> Deserialize<'de> for OutputContent {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let (kind, mut fields) = Fields::tagged(deserializer)?;
        Ok(match kind.as_str() {
            "output_text" => Self::OutputText {
                text: fields.take("text")?,
                annotations: if fields.0.contains_key("annotations") {
                    fields.take("annotations")?
                } else {
                    Vec::new()
                },
            },
            "refusal" => Self::Refusal {
                refusal: fields.take("refusal")?,
            },
            kind => return Err(unknown_type(kind)),
        })
    }
}

impl<'de> Deserialize<'de> for StreamEvent {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let (kind, mut fields) = Fields::tagged(deserializer)?;
        Ok(match kind.as_str() {
            "response.created" => Self::ResponseCreated {
                sequence_number: fields.take("sequence_number")?,
                response: fields.take("response")?,
            },
            "response.in_progress" => Self::ResponseInProgress {
                sequence_number: fields.take("sequence_number")?,
                response: fields.take("response")?,
            },
            "response.output_item.added" => Self::OutputItemAdded {
                sequence_number: fields.take("sequence_number")?,
                output_index: fields.take("output_index")?,
                item: fields.take("item")?,
            },
            "response.output_item.done" => Self::OutputItemDone {
                sequence_number: fields.take("sequence_number")?,
                output_index: fields.take("output_index")?,
                item: fields.take("item")?,
            },
            "response.content_part.added" => Self::ContentPartAdded {
                sequence_number: fields.take("sequence_number")?,
                item_id: fields.take("item_id")?,
                output_index: fields.take("output_index")?,
                content_index: fields.take("content_index")?,
                part: fields.take("part")?,
            },
            "response.content_part.done" => Self::ContentPartDone {
                sequence_number: fields.take("sequence_number")?,
                item_id: fields.take("item_id")?,
                output_index: fields.take("output_index")?,
                content_index: fields.take("content_index")?,
                part: fields.take("part")?,
            },
            "response.output_text.delta" => Self::OutputTextDelta {
                sequence_number: fields.take("sequence_number")?,
                item_id: fields.take("item_id")?,
                output_index: fields.take("output_index")?,
                content_index: fields.take("content_index")?,
                delta: fields.take("delta")?,
            },
            "response.output_text.done" => Self::OutputTextDone {
                sequence_number: fields.take("sequence_number")?,
                item_id: fields.take("item_id")?,
                output_index: fields.take("output_index")?,
                content_index: fields.take("content_index")?,
                text: fields.take("text")?,
            },
            "response.reasoning_summary_part.added" => Self::ReasoningSummaryPartAdded {
                sequence_number: fields.take("sequence_number")?,
                item_id: fields.take("item_id")?,
                output_index: fields.take("output_index")?,
                summary_index: fields.take("summary_index")?,
                part: fields.take("part")?,
            },
            "response.reasoning_summary_part.done" => Self::ReasoningSummaryPartDone {
                sequence_number: fields.take("sequence_number")?,
                item_id: fields.take("item_id")?,
                output_index: fields.take("output_index")?,
                summary_index: fields.take("summary_index")?,
                part: fields.take("part")?,
            },
            "response.reasoning_summary_text.delta" => Self::ReasoningSummaryTextDelta {
                sequence_number: fields.take("sequence_number")?,
                item_id: fields.take("item_id")?,
                output_index: fields.take("output_index")?,
                summary_index: fields.take("summary_index")?,
                delta: fields.take("delta")?,
            },
            "response.reasoning_summary_text.done" => Self::ReasoningSummaryTextDone {
                sequence_number: fields.take("sequence_number")?,
                item_id: fields.take("item_id")?,
                output_index: fields.take("output_index")?,
                summary_index: fields.take("summary_index")?,
                text: fields.take("text")?,
            },
            "response.function_call_arguments.delta" => Self::FunctionCallArgumentsDelta {
                sequence_number: fields.take("sequence_number")?,
                item_id: fields.take("item_id")?,
                output_index: fields.take("output_index")?,
                delta: fields.take("delta")?,
            },
            "response.function_call_arguments.done" => Self::FunctionCallArgumentsDone {
                sequence_number: fields.take("sequence_number")?,
                item_id: fields.take("item_id")?,
                output_index: fields.take("output_index")?,
                arguments: fields.take("arguments")?,
            },
            "response.completed" => Self::ResponseCompleted {
                sequence_number: fields.take("sequence_number")?,
                response: fields.take("response")?,
            },
            "response.failed" => Self::ResponseFailed {
                sequence_number: fields.take("sequence_number")?,
                response: fields.take("response")?,
            },
            "response.incomplete" => Self::ResponseIncomplete {
                sequence_number: fields.take("sequence_number")?,
                response: fields.take("response")?,
            },
            kind => return Err(unknown_type(kind)),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deserializes_easy_input_message() {
        let req: CreateResponseRequest =
            serde_json::from_str(r#"{"model":"gpt-4o","input":"hello"}"#).unwrap();
        assert_eq!(req.input, ResponseInput::Text("hello".into()));

        let req: CreateResponseRequest = serde_json::from_str(
            r#"{"model":"gpt-4o","input":[{"role":"user","content":"hi"},{"type":"function_call_output","call_id":"call_1","output":"42"}]}"#,
        )
        .unwrap();
        match req.input {
            ResponseInput::Items(items) => {
                assert_eq!(items.len(), 2);
                assert!(matches!(items[0], InputItem::Easy(_)));
                assert!(matches!(
                    items[1],
                    InputItem::Typed(TypedInputItem::FunctionCallOutput { .. })
                ));
            }
            other => panic!("expected items, got {other:?}"),
        }
    }

    #[test]
    fn deserializes_structured_message_parts() {
        let req: CreateResponseRequest = serde_json::from_str(
            r#"{"model":"gpt-4o","input":[{"type":"message","role":"user","content":[{"type":"input_text","text":"look"},{"type":"input_image","image_url":"https://example.com/cat.png","detail":"high"}]}]}"#,
        )
        .unwrap();
        match req.input {
            ResponseInput::Items(items) => match &items[0] {
                InputItem::Typed(TypedInputItem::Message { content, .. }) => {
                    let parts = content.as_ref().unwrap();
                    let InputMessageContent::Parts(parts) = parts else {
                        panic!("expected structured content parts");
                    };
                    match &parts[1] {
                        InputContentPart::InputImage { image_url, detail } => {
                            assert_eq!(image_url.url(), "https://example.com/cat.png");
                            assert_eq!(detail.as_deref(), Some("high"));
                        }
                        other => panic!("expected image part, got {other:?}"),
                    }
                }
                other => panic!("expected typed message, got {other:?}"),
            },
            other => panic!("expected items, got {other:?}"),
        }
    }

    #[test]
    fn deserializes_tool_choice_forms() {
        let auto: ResponsesToolChoice = serde_json::from_str("\"auto\"").unwrap();
        assert_eq!(auto, ResponsesToolChoice::Mode(ToolChoiceMode::Auto));

        let specific: ResponsesToolChoice =
            serde_json::from_str(r#"{"type":"function","function":{"name":"get_weather"}}"#)
                .unwrap();
        match specific {
            ResponsesToolChoice::Function { function, .. } => {
                assert_eq!(function.name, "get_weather");
            }
            other => panic!("expected function choice, got {other:?}"),
        }
    }

    #[test]
    fn serializes_stream_events_with_dotted_type_names() {
        let event = StreamEvent::ResponseCreated {
            sequence_number: 0,
            response: ResponseObject::in_progress(
                "resp_1",
                0,
                "gpt-4o",
                &CreateResponseRequest {
                    model: "gpt-4o".into(),
                    prompt_cache_key: None,
                    input: ResponseInput::Text("".into()),
                    instructions: None,
                    tools: None,
                    tool_choice: None,
                    temperature: None,
                    top_p: None,
                    max_output_tokens: None,
                    stream: None,
                    background: None,
                    store: None,
                    previous_response_id: None,
                    reasoning: None,
                    parallel_tool_calls: None,
                    metadata: None,
                    user: None,
                    truncation: None,
                    include: None,
                    text: None,
                    service_tier: None,
                },
            ),
        };
        let json = serde_json::to_value(&event).unwrap();
        assert_eq!(json["type"], "response.created");
        assert_eq!(json["sequence_number"], 0);
        assert_eq!(json["response"]["object"], "response");
        assert_eq!(event.kind(), "response.created");
    }

    /// One value of every tagged output type, as wire JSON.
    fn tagged_samples() -> (Vec<Value>, Vec<Value>, Vec<Value>) {
        use serde_json::json;
        let content = vec![
            json!({"type": "output_text", "text": "t", "annotations": [{"a": 1}]}),
            json!({"type": "refusal", "refusal": "no"}),
        ];
        let items = vec![
            json!({"type": "message", "id": "m", "role": "assistant", "status": "completed",
                "content": content, "phase": "final"}),
            json!({"type": "reasoning", "id": "r", "encrypted_content": "e", "later": {"x": [1]},
                "summary": [{"type": "summary_text", "text": "s", "more": 2}]}),
            json!({"type": "function_call", "id": "f", "call_id": "c", "name": "n",
                "arguments": "{ }", "status": "in_progress"}),
        ];
        let response = json!({"id": "resp", "object": "response", "created_at": 1,
            "status": "completed", "model": "m", "output": items,
            "usage": {"input_tokens": 3, "output_tokens": 4}});
        let mut events = Vec::new();
        for kind in [
            "created",
            "in_progress",
            "completed",
            "failed",
            "incomplete",
        ] {
            events.push(
                json!({"type": format!("response.{kind}"), "sequence_number": 1,
                "response": response}),
            );
        }
        for kind in ["added", "done"] {
            events.push(json!({"type": format!("response.output_item.{kind}"),
                "sequence_number": 1, "output_index": 2, "item": items[1]}));
            events.push(json!({"type": format!("response.content_part.{kind}"),
                "sequence_number": 1, "item_id": "i", "output_index": 2, "content_index": 3,
                "part": content[0]}));
            events.push(
                json!({"type": format!("response.reasoning_summary_part.{kind}"),
                "sequence_number": 1, "item_id": "i", "output_index": 2, "summary_index": 3,
                "part": {"type": "summary_text", "text": "s"}}),
            );
        }
        for (kind, field) in [("delta", "delta"), ("done", "text")] {
            events.push(json!({"type": format!("response.output_text.{kind}"),
                "sequence_number": 1, "item_id": "i", "output_index": 2, "content_index": 3,
                field: "x"}));
            events.push(
                json!({"type": format!("response.reasoning_summary_text.{kind}"),
                "sequence_number": 1, "item_id": "i", "output_index": 2, "summary_index": 3,
                field: "x"}),
            );
        }
        for (kind, field) in [("delta", "delta"), ("done", "arguments")] {
            events.push(
                json!({"type": format!("response.function_call_arguments.{kind}"),
                "sequence_number": 1, "item_id": "i", "output_index": 2, field: "x"}),
            );
        }
        (content, items, events)
    }

    fn check_tagged<T: Serialize + serde::de::DeserializeOwned>(sample: &Value, optional: &[&str]) {
        let decoded: T = serde_json::from_value(sample.clone()).unwrap();
        assert_eq!(serde_json::to_value(&decoded).unwrap(), *sample);
        for key in sample.as_object().unwrap().keys() {
            let accepted = |change: &dyn Fn(&mut serde_json::Map<String, Value>)| {
                let mut changed = sample.clone();
                change(changed.as_object_mut().unwrap());
                serde_json::from_value::<T>(changed).is_ok()
            };
            let optional = optional.contains(&key.as_str());
            let missing = accepted(&|fields| drop(fields.remove(key)));
            assert_eq!(missing, optional, "missing {key} in {sample}");
            let null = accepted(&|fields| drop(fields.insert(key.clone(), Value::Null)));
            assert_eq!(
                null,
                optional && key != "annotations",
                "null {key} in {sample}"
            );
            let wrong = accepted(&|fields| drop(fields.insert(key.clone(), Value::Bool(true))));
            assert_eq!(wrong, key == "later", "wrong type of {key} in {sample}");
        }
        let text = sample.to_string();
        let key = text.split('"').nth(1).unwrap();
        let duplicate = format!("{{\"{key}\":{},{}", sample[key], &text[1..]);
        assert!(
            serde_json::from_str::<T>(&duplicate).is_err(),
            "{duplicate}"
        );
        let mut unknown = sample.clone();
        unknown["type"] = "response.other".into();
        assert!(serde_json::from_value::<T>(unknown).is_err());
    }

    #[test]
    fn tagged_types_round_trip_and_reject_missing_null_and_mistyped_fields() {
        let (content, items, events) = tagged_samples();
        assert_eq!(events.len(), 17);
        for sample in &content {
            check_tagged::<OutputContent>(sample, &["annotations"]);
        }
        for sample in &items {
            check_tagged::<OutputItem>(sample, &["phase", "encrypted_content", "later"]);
        }
        for sample in &events {
            check_tagged::<StreamEvent>(sample, &[]);
        }
    }

    #[test]
    fn roundtrips_output_items() {
        let item = OutputItem::FunctionCall {
            id: "fc_1".into(),
            call_id: "call_1".into(),
            name: "get_weather".into(),
            arguments: "{\"city\":\"NYC\"}".into(),
            status: OutputItemStatus::Completed,
        };
        let json = serde_json::to_value(&item).unwrap();
        assert_eq!(json["type"], "function_call");
        let back: OutputItem = serde_json::from_value(json).unwrap();
        assert_eq!(back, item);
    }

    #[test]
    fn rejects_builtin_tools_via_tag() {
        // Builtin tool types have unknown `type` values; they are surfaced as
        // ResponsesTool::Builtin only through the custom deserializer below.
        let json = r#"{"type":"web_search_preview"}"#;
        let tool: ResponsesTool = serde_json::from_str(json).unwrap();
        match tool {
            ResponsesTool::Builtin { tool_type } => assert_eq!(tool_type, "web_search_preview"),
            other => panic!("expected builtin, got {other:?}"),
        }
    }

    #[test]
    fn function_tool_roundtrips_with_type_tag() {
        let tool = ResponsesTool::Function {
            name: "get_weather".into(),
            description: "Look up weather".into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {"city": {"type": "string"}}
            }),
            strict: Some(true),
        };
        let json = serde_json::to_value(&tool).unwrap();
        assert_eq!(json["type"], "function");
        assert_eq!(json["name"], "get_weather");
        assert_eq!(json["strict"], true);
        let back: ResponsesTool = serde_json::from_value(json).unwrap();
        assert_eq!(back, tool);
    }
}
