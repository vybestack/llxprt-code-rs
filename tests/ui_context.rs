//! Compiled-binary tests for #457 `context.get`: the read-only projection of the next
//! request, compared with what the next real `turn.run` estimates for the same input.
//! Every model call goes to a loopback server; stores are temporary.
#[path = "../src/test_loopback.rs"]
mod loopback;

use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::{BufRead, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

#[derive(Clone, Copy)]
enum Wire {
    Chat,
    ChatWithoutUsage,
    Anthropic,
}

struct Fixture {
    dir: tempfile::TempDir,
    cwd: PathBuf,
    calls: Arc<AtomicUsize>,
    _server: loopback::Server<()>,
}

const INPUT_TOKENS: u64 = 5000;
const OUTPUT_TOKENS: u64 = 7;

fn reply_body(wire: Wire, n: usize) -> Value {
    let text = format!("reply-{n}-héllo");
    let chat = json!({"id": "reply", "object": "chat.completion", "created": 1,
        "model": "fixture", "choices": [{"index": 0,
        "message": {"role": "assistant", "content": text}, "finish_reason": "stop"}]});
    match wire {
        Wire::Chat => {
            let mut chat = chat;
            chat["usage"] = json!({"prompt_tokens": INPUT_TOKENS,
                "completion_tokens": OUTPUT_TOKENS,
                "total_tokens": INPUT_TOKENS + OUTPUT_TOKENS});
            chat
        }
        Wire::ChatWithoutUsage => chat,
        Wire::Anthropic => json!({"id": "msg", "type": "message", "role": "assistant",
            "model": "fixture", "content": [{"type": "text", "text": text}],
            "stop_reason": "end_turn", "stop_sequence": null,
            "usage": {"input_tokens": INPUT_TOKENS, "output_tokens": OUTPUT_TOKENS,
                "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0}}),
    }
}

fn serve(wire: Wire) -> (std::net::SocketAddr, Arc<AtomicUsize>, loopback::Server<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = calls.clone();
    let server = loopback::spawn(listener, move |listener| {
        for _ in 0..64 {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
            let mut length = 0;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                    break;
                }
                if let Some((key, value)) = line.split_once(':') {
                    if key.eq_ignore_ascii_case("content-length") {
                        length = value.trim().parse::<usize>().unwrap();
                    }
                }
            }
            let mut body = vec![0; length];
            let _ = reader.read_exact(&mut body);
            let n = seen.fetch_add(1, Ordering::SeqCst) + 1;
            let bytes = reply_body(wire, n).to_string();
            let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", bytes.len(), bytes);
        }
    });
    (addr, calls, server)
}

impl Fixture {
    fn new(wire: Wire) -> Self {
        let (addr, calls, server) = serve(wire);
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("work");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(dir.path().join("profiles")).unwrap();
        let fixture = Self {
            dir,
            cwd,
            calls,
            _server: server,
        };
        let provider = match wire {
            Wire::Anthropic => "anthropic",
            _ => "openai",
        };
        fixture.write_profile(
            "ctx",
            provider,
            json!({"base-url": format!("http://{addr}"), "auth-key": "ui-test-key",
                "context-limit": 100_000, "maxOutput": 256}),
        );
        fixture
    }

    fn write_profile(&self, name: &str, provider: &str, ephemeral: Value) {
        std::fs::write(
            self.dir.path().join(format!("profiles/{name}.json")),
            json!({"provider": provider, "model": "ui-loopback",
                "ephemeralSettings": ephemeral})
            .to_string(),
        )
        .unwrap();
    }

    fn profile(&self) -> Value {
        serde_json::from_slice(&std::fs::read(self.dir.path().join("profiles/ctx.json")).unwrap())
            .unwrap()
    }

    fn ui(&self, request: Value) -> (Value, Option<i32>) {
        let mut child = Command::new(env!("CARGO_BIN_EXE_llxprt-code-rs"))
            .args(["ui", "--api-version", "1"])
            .env("LLXPRT_CONFIG_HOME", self.dir.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(request.to_string().as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
        assert_eq!(lines.len(), 1, "one stdout line: {text:?}");
        (serde_json::from_str(lines[0]).unwrap(), out.status.code())
    }

    fn turn(&self, session: &str, prompt: &str) -> Value {
        let (reply, code) = self.ui(json!({"v":1,"id":"t","op":"turn.run","profile":"ctx",
            "cwd": self.cwd, "prompt": prompt, "tools": "none", "session": session}));
        assert_eq!(code, Some(0), "{reply}");
        reply["data"].clone()
    }

    fn request(&self, session: &str, data: Value) -> Value {
        json!({"v":1,"id":"c","op":"context.get","profile":"ctx","cwd": self.cwd,
            "session": session, "data": data})
    }

    fn context(&self, session: &str, data: Value) -> Value {
        let (reply, code) = self.ui(self.request(session, data));
        assert_eq!(code, Some(0), "{reply}");
        reply["data"].clone()
    }

    fn files(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut files = BTreeMap::new();
        walk(self.dir.path(), &mut files);
        files
    }
}

fn walk(dir: &Path, files: &mut BTreeMap<PathBuf, Vec<u8>>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files.insert(path.clone(), Vec::new());
            walk(&path, files);
        } else {
            files.insert(path.clone(), std::fs::read(&path).unwrap());
        }
    }
}

/// The estimate the worker recorded for the first provider call of a turn.
fn sent_estimate(turn: &Value) -> u64 {
    turn["telemetry"]["rounds"][0]["request_token_estimate"]
        .as_u64()
        .unwrap_or_else(|| panic!("turn telemetry: {turn}"))
}

fn assert_projection_tracks_sends(wire: Wire, anchored_input: u64) {
    let fx = Fixture::new(wire);

    // Cold start: no session exists, and projecting one does not create it.
    let before = fx.files();
    let cold = fx.context("s1", json!({"draft": "first prompt"}));
    assert_eq!(fx.files(), before, "cold context.get wrote");
    assert_eq!(fx.calls.load(Ordering::SeqCst), 0);
    assert_eq!(cold["basis"], "neutral-content", "{cold}");
    assert_eq!(cold["configured_limit"], 100_000);
    assert_eq!(cold["output_reserve"], 256);
    assert_eq!(cold["terminal_reserve"], 0);
    assert_eq!(cold["margin"], Value::Null);
    assert_eq!(cold["includes_draft"], true);
    let first = fx.turn("s1", "first prompt");
    assert_eq!(cold["estimated_input"], sent_estimate(&first), "{cold}");

    for (turn, prompt) in ["second prompt ünicode", "third prompt"].iter().enumerate() {
        let before = fx.files();
        let calls = fx.calls.load(Ordering::SeqCst);
        let projected = fx.context("s1", json!({"draft": prompt}));
        let without = fx.context("s1", json!({}));
        assert_eq!(fx.files(), before, "context.get wrote");
        assert_eq!(fx.calls.load(Ordering::SeqCst), calls, "context.get sent");
        assert_eq!(projected["basis"], "provider-anchored", "{projected}");
        assert_eq!(without["includes_draft"], false);
        let with_draft = projected["estimated_input"].as_u64().unwrap();
        let history_only = without["estimated_input"].as_u64().unwrap();
        // One exchange plus what was added since, never a sum of billed turns.
        assert!(history_only >= anchored_input + OUTPUT_TOKENS, "{without}");
        assert!(with_draft > history_only, "{projected} {without}");
        assert!(with_draft < 2 * anchored_input, "{projected}");
        let sent = fx.turn("s1", prompt);
        assert_eq!(with_draft, sent_estimate(&sent), "turn {turn}: {projected}");
    }
}

#[test]
fn discussion_after_yolo_projects_the_new_system_head() {
    let fx = Fixture::new(Wire::Chat);
    let (reply, code) = fx.ui(json!({"v":1,"id":"t","op":"turn.run","profile":"ctx",
        "cwd": fx.cwd, "prompt": "first", "tools": "yolo", "session": "switch"}));
    assert_eq!(code, Some(0), "{reply}");
    let before = fx.files();
    let projected = fx.context("switch", json!({"draft": "discussion"}));
    assert_eq!(fx.files(), before, "context.get wrote");
    assert_eq!(projected["basis"], "neutral-content", "{projected}");
    let sent = fx.turn("switch", "discussion");
    assert_eq!(projected["estimated_input"], sent_estimate(&sent));
}

#[test]
fn chat_projection_matches_each_next_send() {
    assert_projection_tracks_sends(Wire::Chat, INPUT_TOKENS);
}

#[test]
fn anthropic_projection_matches_each_next_send() {
    assert_projection_tracks_sends(Wire::Anthropic, INPUT_TOKENS);
}

#[test]
fn missing_provider_counts_stay_a_neutral_estimate() {
    let fx = Fixture::new(Wire::ChatWithoutUsage);
    fx.turn("s1", "first prompt");
    let projected = fx.context("s1", json!({"draft": "next"}));
    assert_eq!(projected["basis"], "neutral-content", "{projected}");
    assert_eq!(projected["margin"], Value::Null);
    let sent = fx.turn("s1", "next");
    assert_eq!(projected["estimated_input"], sent_estimate(&sent));
}

#[test]
fn route_change_drops_observations_and_unknown_terms_stay_unknown() {
    let fx = Fixture::new(Wire::Chat);
    fx.turn("s1", "first prompt");
    let mut ephemeral = fx.profile()["ephemeralSettings"].clone();
    let fields = ephemeral.as_object_mut().unwrap();
    fields.remove("context-limit");
    fields.remove("maxOutput");
    fx.write_profile("ctx", "openai", ephemeral);
    let projected = fx.context("s1", json!({"draft": "next"}));
    assert_eq!(projected["basis"], "neutral-content", "{projected}");
    assert_eq!(projected["configured_limit"], Value::Null);
    assert_eq!(projected["output_reserve"], Value::Null);
    assert_eq!(projected["margin"], Value::Null);
    assert!(projected["estimated_input"].as_u64().unwrap() < INPUT_TOKENS);
    let sent = fx.turn("s1", "next");
    assert_eq!(projected["estimated_input"], sent_estimate(&sent));
}

#[test]
fn a_model_override_is_a_different_route() {
    let fx = Fixture::new(Wire::Chat);
    fx.turn("s1", "first prompt");
    let projected = fx.context(
        "s1",
        json!({"draft": "next", "overrides": {"model": "smaller", "context_limit": 9000}}),
    );
    assert_eq!(projected["basis"], "neutral-content", "{projected}");
    assert_eq!(projected["configured_limit"], 9000);
}

#[test]
fn projection_needs_no_credential() {
    let fx = Fixture::new(Wire::Chat);
    let mut ephemeral = fx.profile()["ephemeralSettings"].clone();
    let fields = ephemeral.as_object_mut().unwrap();
    fields.remove("auth-key");
    fields.insert("auth-key-name".into(), json!("no-such-stored-key"));
    fx.write_profile("ctx", "openai", ephemeral);
    let projected = fx.context("s1", json!({"draft": "hello"}));
    assert!(
        projected["estimated_input"].as_u64().is_some(),
        "{projected}"
    );
}

#[test]
fn a_history_that_needs_compaction_is_unavailable() {
    let fx = Fixture::new(Wire::Chat);
    fx.turn("s1", "first prompt");
    let before = fx.files();
    let projected = fx.context(
        "s1",
        json!({"draft": "next", "overrides": {"context_limit": 10}}),
    );
    assert_eq!(fx.files(), before);
    assert_eq!(projected["basis"], "unavailable", "{projected}");
    assert_eq!(projected["reason"], "compaction_required");
    assert_eq!(projected["estimated_input"], Value::Null);
    assert_eq!(projected["configured_limit"], 10);
    assert_eq!(projected["output_reserve"], 256);
}

#[test]
fn stale_revisions_and_foreign_workspaces_are_refused() {
    let fx = Fixture::new(Wire::Chat);
    let first = fx.turn("s1", "first prompt");
    let branch = first["branch_id"].clone();
    let current = fx.context("s1", json!({}));
    let revision = current["as_of"]["session_revision"].as_str().unwrap();
    assert_eq!(current["as_of"]["branch_id"], branch);
    let (listed, _) = fx.ui(json!({"v":1,"id":"g","op":"sessions.get","session":"s1"}));
    assert_eq!(listed["data"]["revision"], revision);

    let mut selected = fx.request("s1", json!({"session_revision": revision}));
    selected["branch"] = branch;
    assert_eq!(fx.ui(selected).1, Some(0));

    fx.turn("s1", "second prompt");
    for (request, code) in [
        (
            fx.request("s1", json!({"session_revision": revision})),
            "stale_revision",
        ),
        (
            {
                let mut request = fx.request("s1", json!({}));
                request["profile_revision"] = json!(9);
                request
            },
            "stale_revision",
        ),
        (
            {
                let mut request = fx.request("s1", json!({}));
                request["branch"] = json!("b99");
                request
            },
            "unknown_branch",
        ),
        (
            {
                let mut request = fx.request("s1", json!({}));
                request["cwd"] = json!(fx.dir.path());
                request
            },
            "workspace_mismatch",
        ),
        (
            fx.request("s1", json!({"draft": 3})),
            "invalid_context_request",
        ),
    ] {
        let (reply, exit) = fx.ui(request);
        assert_eq!(reply["error"]["code"], code, "{reply}");
        assert_eq!(exit, Some(2));
    }
}

#[test]
fn a_draft_that_would_replay_a_completed_turn_is_not_estimated() {
    let fx = Fixture::new(Wire::Chat);
    let first = fx.turn("s1", "first prompt");
    fx.turn("s1", "second prompt");
    let mut request = fx.request("s1", json!({"draft": "second prompt"}));
    request["branch"] = first["branch_id"].clone();
    let (reply, _) = fx.ui(request);
    assert_eq!(reply["data"]["basis"], "unavailable", "{reply}");
    assert_eq!(reply["data"]["reason"], "replay");
    assert_eq!(reply["data"]["estimated_input"], Value::Null);
}

#[test]
fn a_recreated_workspace_directory_is_refused_like_a_turn() {
    let fx = Fixture::new(Wire::Chat);
    fx.turn("s1", "first prompt");
    std::fs::rename(&fx.cwd, fx.dir.path().join("moved")).unwrap();
    std::fs::create_dir_all(&fx.cwd).unwrap();
    let (reply, code) = fx.ui(fx.request("s1", json!({})));
    assert_eq!(reply["error"]["code"], "workspace_mismatch", "{reply}");
    assert_eq!(code, Some(2));
}

#[test]
fn workspace_ranking_precedes_paging_and_rejects_replaced_directories() {
    let fx = Fixture::new(Wire::Chat);
    fx.turn("a_first", "one");
    fx.turn("a_first", "two");
    // Force distinct times even on a filesystem with coarse timestamps.
    let age = |id: &str, seconds| {
        std::fs::File::open(
            fx.dir
                .path()
                .join(format!("code-rs-sessions/{id}.0001.log")),
        )
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(seconds))
        .unwrap();
    };
    age("a_first", 100);
    fx.turn("default", "newest here");
    age("default", 200);
    let other = fx.dir.path().join("other");
    std::fs::create_dir(&other).unwrap();
    let mut turn = json!({"v":1,"id":"t","op":"turn.run","cwd":other,"profile":"ctx","tools":"none","prompt":"other"});
    assert_eq!(fx.ui(turn.clone()).0["error"]["code"], "missing_session");
    for i in 0..51 {
        turn["session"] = json!(format!("remote-{i}"));
        let (reply, status) = fx.ui(turn.clone());
        assert_eq!(status, Some(0), "{reply}");
    }
    let list = || {
        fx.ui(json!({"v":1,"id":"s","op":"sessions.list","cwd":fx.cwd,"limit":3}))
            .0
    };
    let page = list();
    let items = &page["data"]["items"];
    assert_eq!(items[0]["id"], "default", "{page}");
    assert_eq!(items[0]["matches_workspace"], true);
    assert_eq!(items[0]["last_activity"], 200_000_000_000u64);
    let get = fx
        .ui(json!({"v":1,"id":"g","op":"sessions.get","session":"default"}))
        .0;
    assert_eq!(get["data"]["last_activity"], items[0]["last_activity"]);
    assert_eq!(items[1]["id"], "a_first");
    assert!(items[2]["workspace_error"]
        .as_str()
        .unwrap()
        .contains(other.canonicalize().unwrap().to_str().unwrap()));
    fx.turn("a_first", "new activity");
    let updated = list();
    assert_eq!(updated["data"]["items"][0]["id"], "a_first");
    assert!(
        updated["data"]["items"][0]["last_activity"]
            .as_u64()
            .unwrap()
            > 200_000_000_000
    );
    turn["session"] = json!("default");
    let err = fx.ui(turn.clone()).0;
    let message = err["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("--cwd")
            && message.contains("New chat")
            && message.contains(fx.cwd.canonicalize().unwrap().to_str().unwrap()),
        "{err}"
    );
    std::fs::rename(&fx.cwd, fx.dir.path().join("original")).unwrap();
    std::fs::create_dir(&fx.cwd).unwrap();
    assert_eq!(list()["data"]["items"][0]["matches_workspace"], false);
    turn["cwd"] = json!(fx.cwd);
    let err = fx.ui(turn).0;
    assert!(
        err["error"]["message"]
            .as_str()
            .unwrap()
            .contains("replaced"),
        "{err}"
    );
    assert_eq!(fx.calls.load(Ordering::SeqCst), 55);
}
