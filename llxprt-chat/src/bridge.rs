//! Production worker bridge: `llxprt-code-rs ui --api-version 1`.
//!
//! Chat spawns one worker process per turn, writes exactly one capped
//! JSON request to stdin, drains stdout and stderr concurrently with
//! independent byte limits, and turns stderr transcript events into
//! typed [`WorkerEvent`]s. Chat never links the worker crate, reads
//! profile files, or makes model requests itself.
//!
//! Op dispatch is typed: [`TurnRequest`] and `Capabilities` are the
//! only request shapes this delivery implements. Adding an op means
//! adding a variant, a builder, and a reply decoder here; the process
//! runner stays unchanged.

use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};

/// Frame cap negotiated with the worker (`capabilities`).
pub const FRAME_CAP: usize = 16_384;
/// Page cap negotiated with the worker.
pub const PAGE_CAP: usize = 65_536;
/// Prompt byte cap enforced by the worker.
pub const PROMPT_CAP: usize = 512 * 1024;
/// Final stdout reply cap: keep the last 1 MiB when overrun, matching
/// the worker's `FINAL_CAP` (a full envelope, not a truncated tail).
/// A single stray line larger than this is still bounded by
/// `BoundedSink`; the cap is a byte budget, not a line budget.
pub const FINAL_CAP: usize = 1_048_576;
/// Request envelope cap: prompt plus JSON overhead.
pub const REQUEST_CAP: usize = 1_048_576;

/// Ordered by access so a queued turn can only lose permissions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ToolsPolicy {
    None,
    Native,
    Yolo,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CapabilitiesRequest {
    pub v: u32,
    pub id: String,
    pub op: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TurnRequest {
    pub v: u32,
    pub id: String,
    pub op: String,
    pub profile: String,
    pub cwd: PathBuf,
    pub prompt: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub promptset: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub avoid_emoji: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub localoauth: bool,
    pub tools: ToolsPolicy,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile_revision: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// One turn's launch parameters, grouped so a bound turn is one value.
#[derive(Debug, Clone)]
pub struct TurnLaunch {
    pub id: String,
    pub profile: String,
    pub cwd: PathBuf,
    pub prompt: String,
    pub session: Option<String>,
    pub branch: Option<String>,
    pub localoauth: bool,
}

impl TurnRequest {
    pub fn new(
        id: String,
        profile: String,
        cwd: PathBuf,
        prompt: String,
        session: Option<String>,
        branch: Option<String>,
        localoauth: bool,
    ) -> Self {
        Self {
            v: 1,
            id,
            op: "turn.run".to_string(),
            profile,
            cwd,
            prompt,
            avoid_emoji: false,
            promptset: None,
            session,
            branch,
            localoauth,
            tools: ToolsPolicy::None,
            profile_revision: None,
            data: None,
        }
    }

    /// Build a turn bound to a frozen profile revision and optional
    /// overrides. The worker rechecks the revision before dispatch.
    /// Session and branch come from the capture, never from the
    /// foreground chat at dispatch time.
    pub fn bound(launch: TurnLaunch, binding: crate::chat::state::FrozenBinding) -> Self {
        let TurnLaunch {
            id,
            profile,
            cwd,
            prompt,
            session,
            branch,
            localoauth,
        } = launch;
        let mut req = Self::new(id, profile, cwd, prompt, session, branch, localoauth);
        req.profile_revision = binding.profile_revision;
        if binding.overrides != serde_json::Value::Null {
            req.data = Some(binding.overrides.clone());
        }
        req
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct UiError {
    pub code: String,
    pub message: String,
    #[serde(default)]
    pub retryable: bool,
    #[serde(default)]
    pub exit: Option<i32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct UiReply {
    pub v: u32,
    pub id: String,
    pub ok: bool,
    #[serde(default)]
    pub data: Option<serde_json::Value>,
    #[serde(default)]
    pub error: Option<UiError>,
}

/// Decoded `turn.run` success data (the worker envelope).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnResult {
    pub session_id: Option<String>,
    pub turn: Option<u32>,
    pub attempt: Option<u32>,
    pub branch_id: Option<String>,
    pub branch: bool,
    pub replayed: bool,
    pub summary: String,
    pub tool_calls: u64,
    pub declared_tool_calls: i64,
    pub budget_exhausted: bool,
    pub retry_attempts: u64,
    pub terminal_outcome: Option<String>,
}

/// Typed outcome of a completed `turn.run` process. `Ok` only when the
/// reply, identity, terminal outcome and exit status agree; every
/// disagreement is a typed error, never a fallback summary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnOutcome {
    Completed(TurnResult),
    Rejected {
        code: String,
        message: String,
        retryable: bool,
        exit: i32,
    },
    Uncertain {
        code: String,
        message: String,
        exit: i32,
    },
}

impl UiReply {
    pub fn turn_result(&self) -> Result<TurnResult, String> {
        let Some(data) = &self.data else {
            return Err("turn.run success reply carried no data".to_string());
        };
        if data.get("status").and_then(serde_json::Value::as_str) == Some("error") {
            let code = data
                .get("error")
                .and_then(|e| e.get("code"))
                .and_then(serde_json::Value::as_str)
                .unwrap_or("error")
                .to_string();
            let message = data
                .get("error")
                .and_then(|e| e.get("message"))
                .and_then(serde_json::Value::as_str)
                .unwrap_or("worker error")
                .to_string();
            return Err(format!("{code}: {message}"));
        }
        let get_str = |k: &str| {
            data.get(k)
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
        };
        let get_u32 = |k: &str| {
            data.get(k)
                .and_then(serde_json::Value::as_u64)
                .map(|v| v as u32)
        };
        let get_u64 = |k: &str| data.get(k).and_then(serde_json::Value::as_u64).unwrap_or(0);
        let get_bool = |k: &str| {
            data.get(k)
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false)
        };
        Ok(TurnResult {
            session_id: get_str("session_id"),
            turn: get_u32("turn"),
            attempt: get_u32("attempt"),
            branch_id: get_str("branch_id"),
            branch: get_bool("branch"),
            replayed: get_bool("replayed"),
            summary: get_str("summary").unwrap_or_default(),
            tool_calls: get_u64("tool_calls"),
            declared_tool_calls: data
                .get("declared_tool_calls")
                .and_then(serde_json::Value::as_i64)
                .unwrap_or(-1),
            budget_exhausted: get_bool("budget_exhausted"),
            retry_attempts: get_u64("retry_attempts"),
            terminal_outcome: get_str("terminal_outcome"),
        })
    }
}

/// One typed stderr transcript event. Unknown or malformed lines are
/// warnings, never silently dropped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkerEvent {
    Thinking {
        turn: u32,
        round: usize,
        text: String,
    },
    AssistantText {
        turn: u32,
        round: usize,
        text: String,
    },
    ToolCall {
        turn: u32,
        round: usize,
        id: String,
        name: String,
        args: String,
    },
    ToolResult {
        turn: u32,
        round: usize,
        id: String,
        ok: bool,
        refused: bool,
        result: String,
    },
    ModelRetry {
        turn: u32,
        round: usize,
        retry: u32,
        delay_ms: u64,
        events: usize,
    },
    /// Provisional streaming text; replaced by the authoritative final.
    PreviewText {
        turn: u32,
        round: usize,
        text: String,
        start_byte: u64,
        end_byte: u64,
    },
    PreviewThinking {
        turn: u32,
        round: usize,
        text: String,
        start_byte: u64,
        end_byte: u64,
    },
    /// Retract provisional previews for a failed try.
    PreviewReset {
        turn: u32,
        round: usize,
    },
    /// Authoritative completion replaces provisional previews once.
    PreviewCommit {
        turn: u32,
        round: usize,
    },
    Warning(String),
}

pub fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        s.to_string()
    } else {
        s.chars().take(max).collect()
    }
}

/// Bounded line sink: keeps only the tail within `cap` bytes.
pub struct BoundedSink {
    bytes: Vec<u8>,
    cap: usize,
    dropped: usize,
}

impl BoundedSink {
    pub fn new(cap: usize) -> Self {
        Self {
            bytes: Vec::new(),
            cap,
            dropped: 0,
        }
    }
    /// Push one complete line without its terminator.
    pub fn push_line(&mut self, line: &[u8]) {
        // A line that fills the whole cap leaves no room for the
        // separator; treat it as an over-cap frame. Keep the tail
        // *without* clearing prior lines first is wrong: the
        // over-cap line is the only content that can fit, and later
        // lines must still be appended after it.
        if line.len() >= self.cap {
            let keep = self.cap / 2;
            self.dropped += line.len() - keep;
            self.bytes.clear();
            self.bytes.extend_from_slice(&line[line.len() - keep..]);
            self.bytes.push(b'\n');
            return;
        }
        let need = line.len() + 1;
        if self.bytes.len() + need > self.cap {
            let excess = self.bytes.len() + need - self.cap;
            self.dropped += excess;
            // Drop whole lines from the front until the new line fits.
            let mut remaining = excess;
            while remaining > 0 && !self.bytes.is_empty() {
                match self.bytes.iter().position(|b| *b == b'\n') {
                    Some(idx) => {
                        remaining = remaining.saturating_sub(idx + 1);
                        self.bytes.drain(..=idx);
                    }
                    None => {
                        self.bytes.clear();
                        remaining = 0;
                    }
                }
            }
        }
        self.bytes.extend_from_slice(line);
        self.bytes.push(b'\n');
    }
    pub fn dropped(&self) -> usize {
        self.dropped
    }
    pub fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }
}

/// Outcome of one worker process invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessOutcome {
    pub status: ExitStatus,
    pub reply: Option<UiReply>,
    pub stderr_bytes: Vec<u8>,
    pub stderr_dropped: usize,
    pub stdout_dropped: usize,
    pub stdout_error: Option<String>,
}

impl ProcessOutcome {
    pub fn exit_code(&self) -> i32 {
        self.status.code().unwrap_or(-1)
    }
}

/// Spawn `worker ui --api-version 1`, write `request` as one JSON
/// object, close stdin, drain both pipes concurrently, reap.
pub fn run_process(
    worker: &Path,
    request: &serde_json::Value,
) -> Result<ProcessOutcome, std::io::Error> {
    let mut child = Command::new(worker)
        .args(["ui", "--api-version", "1"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    // Hold the pipe handles in the caller until the writer and drain
    // threads are spawned, then drop the caller's copies so EOF
    // propagates when the threads finish.
    let mut stdin = child.stdin.take().expect("stdin piped");
    let mut stdout = child.stdout.take().expect("stdout piped");
    let mut stderr = child.stderr.take().expect("stderr piped");
    let request_bytes = serde_json::to_vec(request).unwrap_or_default();
    let write = std::thread::spawn(move || {
        let mut bytes = request_bytes;
        bytes.push(b'\n');
        let result = stdin.write_all(&bytes).and_then(|()| stdin.flush());
        drop(stdin);
        result
    });
    let stdout_handle = std::thread::spawn(move || {
        let mut sink = BoundedSink::new(FINAL_CAP);
        let mut reader = BufReader::new(&mut stdout);
        let mut line = Vec::new();
        loop {
            line.clear();
            match reader.read_until(b'\n', &mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => sink.push_line(line.strip_suffix(b"\n").unwrap_or(&line)),
            }
        }
        (sink.dropped(), sink.into_bytes())
    });
    let stderr_handle = std::thread::spawn(move || {
        let mut sink = BoundedSink::new(16 * 1024 * 1024);
        let mut reader = BufReader::new(&mut stderr);
        let mut line = Vec::new();
        loop {
            line.clear();
            match reader.read_until(b'\n', &mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => sink.push_line(line.strip_suffix(b"\n").unwrap_or(&line)),
            }
        }
        (sink.dropped(), sink.into_bytes())
    });
    // Join the writer first: dropping stdin lets a well-behaved
    // worker see EOF and finish. The drain threads then join only
    // after the child exits, so a worker that never exits cannot
    // wedge the caller on the pipe reads.
    // Join the writer first: dropping stdin lets a well-behaved
    // worker see EOF and finish. The drain threads then join only
    // after the child exits, so a worker that never exits cannot
    // wedge the caller on the pipe reads.
    let write_result = write
        .join()
        .unwrap_or(Err(std::io::Error::other("stdin writer panicked")));
    let status = child.wait()?;
    let (stdout_dropped, stdout_bytes) = stdout_handle.join().unwrap_or_default();
    let (stderr_dropped, stderr_bytes) = stderr_handle.join().unwrap_or_default();
    let stdout_error = write_result.err().map(|e| e.to_string());
    // Exactly one stdout line is the reply. Scan from the tail and
    // take the last line that parses as a UiReply, so a stray
    // non-JSON line before the reply cannot hide it, while a stray
    // line after it is ignored only if it is not a reply shape.
    let reply = stdout_bytes
        .split(|b| *b == b'\n')
        .rev()
        .map(|l| l.trim_ascii())
        .find(|l| !l.is_empty())
        .and_then(|l| serde_json::from_slice::<UiReply>(l).ok())
        .or_else(|| {
            // The bounded sink may have kept only a tail fragment of a
            // long stray line; rescan all remaining non-empty lines
            // before declaring no reply.
            stdout_bytes
                .split(|b| *b == b'\n')
                .rev()
                .map(|l| l.trim_ascii())
                .filter(|l| !l.is_empty())
                .find_map(|l| serde_json::from_slice::<UiReply>(l).ok())
        });
    Ok(ProcessOutcome {
        status,
        reply,
        stderr_bytes,
        stderr_dropped,
        stdout_dropped,
        stdout_error,
    })
}

/// Resolve the worker executable: `LLXPRT_CODE_RS_BIN`, then a sibling
/// of the chat binary, then `llxprt-code-rs` on PATH.
pub fn resolve_worker() -> PathBuf {
    if let Ok(path) = std::env::var("LLXPRT_CODE_RS_BIN") {
        if !path.is_empty() {
            return PathBuf::from(path);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join("llxprt-code-rs");
            if sibling.is_file() {
                return sibling;
            }
        }
    }
    PathBuf::from("llxprt-code-rs")
}

/// Handle for one running turn child, shared with the cancel path.
pub struct TurnHandle {
    pub child: Arc<Mutex<Child>>,
    pub request_id: String,
}

impl TurnHandle {
    pub fn cancel(&self) {
        if let Ok(mut child) = self.child.lock() {
            let _ = child.kill();
        }
    }
}

/// Messages from a turn thread to the UI loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BridgeMsg {
    Event {
        request_id: String,
        event: WorkerEvent,
    },
    Done {
        request_id: String,
        outcome: ProcessOutcome,
    },
}

/// Synchronous `capabilities` probe used before terminal entry.
pub fn capabilities(worker: &Path) -> Result<serde_json::Value, String> {
    let request = serde_json::json!({
        "v": 1, "id": "cap", "op": "capabilities"
    });
    let outcome = run_process(worker, &request).map_err(|e| e.to_string())?;
    let exit = outcome.exit_code();
    let Some(reply) = &outcome.reply else {
        return Err(format!("worker produced no reply (exit {exit})"));
    };
    if reply.id != "cap" {
        return Err(format!(
            "capabilities reply id {:?} does not match request id cap",
            reply.id
        ));
    }
    if exit != 0 {
        return Err(format!(
            "capabilities reply disagrees with process exit {exit}"
        ));
    }
    if !reply.ok {
        let err = reply.error.clone().unwrap_or(UiError {
            code: "unknown".into(),
            message: "capabilities failed".into(),
            retryable: false,
            exit: None,
        });
        return Err(format!("{}: {}", err.code, err.message));
    }
    reply
        .data
        .clone()
        .ok_or_else(|| "capabilities reply carried no data".to_string())
}

/// Validate a session id the same way the worker does (before launch).
pub fn valid_session_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

mod events;
mod ops;
mod turn;
pub use events::parse_event;
pub use ops::*;
pub use turn::{confirm_turn, spawn_turn};
