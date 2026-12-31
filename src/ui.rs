//! `llxprt-code-rs ui` protocol v1: one capped JSON request on stdin,
//! typed stderr events, exactly one stdout reply, then exit.
//!
//! The worker owns policy, sessions and network access. Chat never
//! links this crate. `capabilities` negotiates operations and caps;
//! `turn.run` executes one discussion turn with tools disabled.
//! Unknown operations are typed, never silently dropped. Every
//! dispatch outcome maps to a stable exit code (2..=7), so a nonzero
//! status and a typed error always agree.

use crate::cli::{self, AppError, Code};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::io::{self, Read};
use std::path::PathBuf;

mod catalog;
mod context;
pub(crate) mod managed;
pub mod session_names;
mod stored;
mod turn;
pub use managed::run_managed;
mod workspace;
use catalog::*;
use stored::*;
use turn::run_turn;

pub const API_VERSION: u32 = 1;
pub const REQUEST_CAP: usize = 1_048_576; // 1 MiB: prompt 512 KiB + JSON overhead
pub const FRAME_CAP: usize = 16_384;
pub const PAGE_CAP: usize = 65_536;
pub const FINAL_CAP: usize = 1_048_576;

pub const OPS: [&str; 21] = [
    "capabilities",
    "turn.run",
    "sessions.resolve",
    "sessions.list",
    "sessions.get",
    "history.page",
    "context.get",
    "prefs.read",
    "prefs.write",
    "providers.list",
    "providers.get",
    "providers.validate",
    "providers.save",
    "models.list",
    "auth.status",
    "auth.login",
    "auth.logout",
    "profiles.list",
    "profiles.get",
    "profiles.validate",
    "profiles.save",
];

const MAX_LIST_LIMIT: usize = 200;
const MAX_CURSOR: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ToolsPolicy {
    None,
    /// Read-only tools are intentionally not part of the worker protocol.
    Reads,
    Native,
    Yolo,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TurnRun {
    pub id: String,
    pub profile: String,
    pub cwd: PathBuf,
    pub prompt: String,
    #[serde(default)]
    pub session: Option<String>,
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub localoauth: bool,
    pub tools: ToolsPolicy,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub v: u32,
    pub id: String,
    pub op: String,
    #[serde(default)]
    pub profile: Option<String>,
    #[serde(default)]
    pub cwd: Option<PathBuf>,
    #[serde(default)]
    pub prompt: Option<String>,
    #[serde(default)]
    pub avoid_emoji: bool,
    #[serde(default)]
    pub promptset: Option<String>,
    #[serde(default)]
    pub session: Option<String>,
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub localoauth: bool,
    #[serde(default)]
    pub tools: Option<ToolsPolicy>,
    #[serde(default)]
    pub scope: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub cursor: Option<String>,
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub byte_limit: Option<usize>,
    #[serde(default)]
    pub revision: Option<u64>,
    #[serde(default)]
    pub profile_revision: Option<u64>,
    #[serde(default)]
    pub data: Option<serde_json::Value>,
}

/// A typed UI-protocol failure. `code` is the stable machine token;
/// `retryable` says whether the same request may be retried as-is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UiError {
    pub code: &'static str,
    pub message: String,
    pub retryable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit: Option<i32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UiReply {
    pub v: u32,
    pub id: String,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<UiError>,
}

/// Dispatch one parsed request. Returns the reply and the process
/// exit status. The caller prints exactly one compact stdout line.
pub fn dispatch(req: Request) -> (UiReply, i32) {
    if req.v != API_VERSION {
        return err(
            req.id.clone(),
            "unsupported_version",
            format!("api version {} is not supported (expected 1)", req.v),
            false,
            2,
        );
    }
    match req.op.as_str() {
        "capabilities" => (capabilities_reply(req.id), 0),
        "turn.run" if req.data.as_ref().and_then(|d| d.get("managed")).is_some() => err(
            req.id,
            "managed_requires_jsonl",
            "managed turns require JSON Lines".into(),
            false,
            2,
        ),
        "turn.run" => run_turn(req),
        "sessions.resolve" => resolve_session(req),
        "sessions.list" => sessions_list(req),
        "sessions.get" => sessions_get(req),
        "history.page" => history_page(req),
        "context.get" => context::context_get(req),
        "prefs.read" => prefs_read(req),
        "prefs.write" => prefs_write(req),
        "providers.list" => providers_list(req),
        "providers.get" => providers_get(req),
        "providers.validate" => providers_validate(req),
        "providers.save" => providers_save(req),
        "models.list" => models_list(req),
        "auth.status" => auth_status(req),
        "auth.login" => auth_login(req),
        "auth.logout" => auth_logout(req),
        "profiles.list" => profiles_list(req),
        "profiles.get" => profiles_get(req),
        "profiles.validate" => profiles_validate(req),
        "profiles.save" => profiles_save(req),
        other => err(
            req.id.clone(),
            "unsupported_op",
            format!("operation {other} is not supported"),
            false,
            2,
        ),
    }
}

fn resolve_session(req: Request) -> (UiReply, i32) {
    if let Err(e) = check_scope(&req) {
        return *e;
    }
    match session_names::resolve(
        req.session.as_deref().unwrap_or_default(),
        req.cwd.as_deref(),
    ) {
        Ok(id) => ok(req.id, serde_json::json!({"id":id})),
        Err(message) => err(req.id, "session", message, false, 2),
    }
}

fn capabilities_reply(id: String) -> UiReply {
    UiReply {
        v: API_VERSION,
        id,
        ok: true,
        data: Some(serde_json::json!({
            "api_version": API_VERSION,
            "managed_jsonl": 1,
            "managed_start": 1,
            "managed_writer": 2 * u8::from(cfg!(target_os="macos")),
            "managed_controls": 1,
            "ops": OPS,
            "limits": {
                "request_bytes": REQUEST_CAP,
                "frame_bytes": FRAME_CAP,
                "page_bytes": PAGE_CAP,
                "final_bytes": FINAL_CAP,
                "prompt_bytes": crate::session::MAX_PROMPT_BYTES,
            },
            "tools_policies": ["none", "native", "yolo"],
            "auth_sources": ["none", "named-key", "local-oauth", "keychain"],
            "implementations": ["openai", "openai-responses", "openaivercel", "openai-compatible", "anthropic", "codex"],
            "apis": ["chat", "responses", "anthropic-messages"],
            "streaming": {
                "chat": {"mode": "incremental_when_enabled", "opt_in": "ephemeralSettings.streaming=enabled"},
                "responses": {"mode": "round-only", "reason": "responses route is round-only"},
                "anthropic-messages": {"mode": "round-only", "reason": "anthropic-messages route is round-only"},
                "codex": {"mode": "round-only", "reason": "codex route is round-only"},
            },
        })),
        error: None,
    }
}
pub(crate) fn ok(id: String, data: serde_json::Value) -> (UiReply, i32) {
    (
        UiReply {
            v: API_VERSION,
            id,
            ok: true,
            data: Some(data),
            error: None,
        },
        0,
    )
}

pub(crate) fn config_root(req: &Request) -> Result<PathBuf, Box<(UiReply, i32)>> {
    crate::session::paths::config_root()
        .map_err(|message| Box::new(err(req.id.clone(), "config", message, false, 2)))
}

fn parse_session(req: &Request) -> Result<crate::session::SessionId, Box<(UiReply, i32)>> {
    let Some(session) = req.session.clone() else {
        return Err(Box::new(err(
            req.id.clone(),
            "missing_session",
            "operation requires session".into(),
            false,
            2,
        )));
    };
    crate::session::SessionId::parse(&session)
        .map_err(|message| Box::new(err(req.id.clone(), "session", message, false, 2)))
}

fn check_scope(req: &Request) -> Result<(), Box<(UiReply, i32)>> {
    match req.scope.as_deref() {
        None | Some("local") => Ok(()),
        Some(other) => Err(Box::new(err(
            req.id.clone(),
            "unsupported_scope",
            format!("scope {other} is not supported"),
            false,
            2,
        ))),
    }
}

pub(crate) fn err(
    id: String,
    code: &'static str,
    message: String,
    retryable: bool,
    exit: i32,
) -> (UiReply, i32) {
    (
        UiReply {
            v: API_VERSION,
            id,
            ok: false,
            data: None,
            error: Some(UiError {
                code,
                message,
                retryable,
                exit: Some(exit),
            }),
        },
        exit,
    )
}

/// Read exactly one capped JSON request from stdin. Over-cap input is
/// rejected while reading, not after allocation.
pub fn read_request<R: Read>(reader: &mut R) -> Result<Request, AppError> {
    let mut buf = Vec::with_capacity(64 * 1024);
    let mut take = reader.take(REQUEST_CAP as u64 + 1);
    take.read_to_end(&mut buf)
        .map_err(|e| AppError::new(Code::Usage, "ui-request", format!("read stdin: {e}")))?;
    if buf.len() > REQUEST_CAP {
        return Err(AppError::new(
            Code::Usage,
            "ui-request-too-large",
            "request exceeds the 1 MiB byte limit",
        ));
    }
    if buf.is_empty() {
        return Err(AppError::new(Code::Usage, "ui-request", "empty request"));
    }
    parse_request(&buf)
}

pub fn parse_request(buf: &[u8]) -> Result<Request, AppError> {
    if buf.len() > REQUEST_CAP {
        return Err(AppError::new(
            Code::Usage,
            "ui-request-too-large",
            "request exceeds the 1 MiB byte limit",
        ));
    }
    let value: serde_json::Value = serde_json::from_slice(buf)
        .map_err(|e| AppError::new(Code::Usage, "ui-request", format!("invalid JSON: {e}")))?;
    let obj = value
        .as_object()
        .ok_or_else(|| AppError::new(Code::Usage, "ui-request", "request must be a JSON object"))?;
    let allowed: BTreeSet<&str> = [
        "v",
        "id",
        "op",
        "profile",
        "cwd",
        "prompt",
        "avoid_emoji",
        "promptset",
        "session",
        "branch",
        "localoauth",
        "tools",
        "scope",
        "limit",
        "cursor",
        "mode",
        "byte_limit",
        "revision",
        "profile_revision",
        "data",
    ]
    .into_iter()
    .collect();
    let extra: Vec<&str> = obj
        .keys()
        .map(String::as_str)
        .filter(|k| !allowed.contains(k))
        .collect();
    if !extra.is_empty() {
        return Err(AppError::new(
            Code::Usage,
            "ui-request",
            format!("unknown field(s): {}", extra.join(", ")),
        ));
    }
    serde_json::from_value(value).map_err(|e| {
        AppError::new(
            Code::Usage,
            "ui-request",
            format!("invalid request shape: {e}"),
        )
    })
}

pub fn run_stdin() -> ! {
    let mut stdin = io::stdin().lock();
    let result = read_request(&mut stdin);
    match result {
        Ok(req) => {
            let (reply, status) = dispatch(req);
            println!(
                "{}",
                serde_json::to_string(&reply).unwrap_or_else(|_| "{\"v\":1,\"ok\":false}".into())
            );
            std::process::exit(status);
        }
        Err(error) => {
            let reply = UiReply {
                v: API_VERSION,
                id: String::new(),
                ok: false,
                data: None,
                error: Some(UiError {
                    code: error.key,
                    message: error.message,
                    retryable: false,
                    exit: Some(error.code as i32),
                }),
            };
            println!(
                "{}",
                serde_json::to_string(&reply).unwrap_or_else(|_| "{\"v\":1,\"ok\":false}".into())
            );
            std::process::exit(error.code as i32);
        }
    }
}
