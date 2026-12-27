//! Compiled-binary tests for #451 history: sessions.list/get, history.page,
//! preference round-trips through the worker, and reopening after restart.
//! Every model call goes to a loopback server; stores are temporary.
#[path = "../src/test_loopback.rs"]
mod loopback;

use serde_json::Value;
use std::io::{BufRead, Read, Write};
use std::net::TcpListener;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

fn bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_llxprt-code-rs"))
}

fn uniq() -> String {
    format!(
        "u{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
            % 1_000_000_000_000
    )
}

fn ui_at(config: &std::path::Path, input: &str) -> Output {
    let mut child = bin()
        .arg("ui")
        .arg("--api-version")
        .arg("1")
        .env("LLXPRT_CONFIG_HOME", config)
        .env("LLXPRT_CHAT_HOME", config.join("chat"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

fn one_line(output: &Output) -> Value {
    let text = String::from_utf8_lossy(&output.stdout);
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    assert_eq!(lines.len(), 1, "exactly one stdout line: {text:?}");
    serde_json::from_str(lines[0]).unwrap()
}

fn write_profile(dir: &std::path::Path, name: &str, addr: std::net::SocketAddr) {
    let profiles = dir.join("profiles");
    std::fs::create_dir_all(&profiles).unwrap();
    std::fs::write(
        profiles.join(format!("{name}.json")),
        serde_json::json!({
            "provider": "openai",
            "model": "ui-loopback",
            "ephemeralSettings": {
                "base-url": format!("http://{addr}"),
                "auth-key": "ui-test-key",
            }
        })
        .to_string(),
    )
    .unwrap();
}

/// Server that answers every request with a unique marker so tests can
/// verify byte-exact history content across turns.
fn spawn_marker_server() -> (std::net::SocketAddr, loopback::Server<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let counter = Arc::new(AtomicUsize::new(0));
    let server = loopback::spawn(listener, move |listener| {
        for _ in 0..64 {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
            let mut length = None;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap() == 0 {
                    break;
                }
                if line == "\r\n" {
                    break;
                }
                if let Some((key, value)) = line.split_once(':') {
                    if key.eq_ignore_ascii_case("content-length") {
                        length = Some(value.trim().parse::<usize>().unwrap());
                    }
                }
            }
            if let Some(len) = length {
                let mut body = vec![0; len];
                let _ = reader.read_exact(&mut body);
            }
            let n = counter.fetch_add(1, Ordering::SeqCst) + 1;
            let message =
                serde_json::json!({"role": "assistant", "content": format!("reply-{n}-héllo")});
            let reply = serde_json::json!({"id": "reply", "object": "chat.completion",
                "created": 1, "model": "fixture",
                "choices": [{"index": 0, "message": message, "finish_reason": "stop"}],
                "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}});
            let bytes = reply.to_string();
            let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", bytes.len(), bytes);
        }
    });
    (addr, server)
}

fn run_turn(config: &std::path::Path, cwd: &std::path::Path, session: &str, prompt: &str) -> Value {
    let req = serde_json::json!({
        "v": 1, "id": "t", "op": "turn.run", "profile": "hist",
        "cwd": cwd.to_str().unwrap(), "prompt": prompt, "tools": "none",
        "session": session
    })
    .to_string();
    let out = ui_at(config, &req);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    one_line(&out)
}

#[test]
fn sessions_list_and_get_reopen_after_turns() {
    let (addr, _server) = spawn_marker_server();
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    write_profile(dir.path(), "hist", addr);
    let session = format!("hist-{}", uniq());
    let first = run_turn(dir.path(), &cwd, &session, "first prompt");
    assert_eq!(first["data"]["session_id"], session);
    let branch = first["data"]["branch_id"].as_str().unwrap().to_string();
    let second = run_turn(dir.path(), &cwd, &session, "second prompt");
    assert_eq!(second["data"]["session_id"], session);
    assert_eq!(second["data"]["turn"], 2);

    let chat = dir.path().join("chat");
    std::fs::create_dir_all(&chat).unwrap();
    let prefs = serde_json::json!({"version":1,"revision":1,"data":{"labels":{(session.clone()):"Menu improvements"}}});
    std::fs::write(chat.join("prefs.json"), prefs.to_string()).unwrap();
    let mut query = serde_json::json!({"v":1,"id":"name","op":"sessions.resolve","session":"Menu improvements","cwd":cwd});
    assert_eq!(
        one_line(&ui_at(dir.path(), &query.to_string()))["data"]["id"],
        session
    );
    query["cwd"] = serde_json::json!(dir.path());
    assert_eq!(
        one_line(&ui_at(dir.path(), &query.to_string()))["ok"],
        false
    );

    // list: the new session is present with durable identity.
    let out = ui_at(
        dir.path(),
        r#"{"v":1,"id":"l1","op":"sessions.list","limit":20}"#,
    );
    assert_eq!(out.status.code(), Some(0));
    let v = one_line(&out);
    assert_eq!(v["ok"], true);
    let items = v["data"]["items"].as_array().expect("items");
    let found = items
        .iter()
        .find(|i| i["id"].as_str() == Some(session.as_str()))
        .expect("session listed");
    assert_eq!(found["scope"], "local");
    assert!(found["instance"].as_str().is_some_and(|s| !s.is_empty()));
    // The worker pins the canonicalized cwd; compare by suffix.
    assert!(
        found["pinned_cwd"].as_str().unwrap().ends_with("work"),
        "pinned_cwd: {}",
        found["pinned_cwd"]
    );
    assert_eq!(found["branch_heads"][0]["branch_id"], branch);
    assert!(found["generation"].as_u64().is_some());
    assert!(found["revision"].as_str().is_some());

    // get by id+scope, probing only: no prompt bodies, no creation.
    let req = serde_json::json!({
        "v": 1, "id": "g1", "op": "sessions.get", "session": session, "scope": "local"
    })
    .to_string();
    let out = ui_at(dir.path(), &req);
    assert_eq!(out.status.code(), Some(0));
    let v = one_line(&out);
    assert_eq!(v["ok"], true);
    assert_eq!(v["data"]["id"], session);
    assert_eq!(v["data"]["branch_heads"].as_array().unwrap().len(), 2);
    assert!(!v.to_string().contains("first prompt"));

    // Missing session is a distinct typed error; list must not create it.
    let missing = format!("missing-{}", uniq());
    let req = serde_json::json!({
        "v": 1, "id": "g2", "op": "sessions.get", "session": missing, "scope": "local"
    })
    .to_string();
    let out = ui_at(dir.path(), &req);
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(one_line(&out)["error"]["code"], "session_not_found");
    assert!(!dir
        .path()
        .join("code-rs-sessions")
        .join(format!("{missing}.0001.log"))
        .exists());
}

#[test]
fn sessions_list_empty_store_and_bad_scope_are_typed() {
    let dir = tempfile::tempdir().unwrap();
    let out = ui_at(
        dir.path(),
        r#"{"v":1,"id":"l1","op":"sessions.list","limit":20}"#,
    );
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(one_line(&out)["data"]["items"], serde_json::json!([]));

    let req = serde_json::json!({
        "v": 1, "id": "g1", "op": "sessions.get", "session": "x", "scope": "remote"
    })
    .to_string();
    let out = ui_at(dir.path(), &req);
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(one_line(&out)["error"]["code"], "unsupported_scope");
}

#[test]
fn history_page_walks_fields_both_ways_with_utf8_boundaries() {
    let (addr, _server) = spawn_marker_server();
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    write_profile(dir.path(), "hist", addr);
    let session = format!("page-{}", uniq());
    let r1 = run_turn(dir.path(), &cwd, &session, "αβγ first");
    let branch = r1["data"]["branch_id"].as_str().unwrap().to_string();
    let _ = run_turn(dir.path(), &cwd, &session, "second prompt");

    // tail on the first branch: every field of the branch, in
    // logical order, with half-open UTF-8 byte ranges.
    let req = serde_json::json!({
        "v": 1, "id": "p1", "op": "history.page", "session": session, "branch": branch,
        "mode": "tail", "byte_limit": 4096
    })
    .to_string();
    let out = ui_at(dir.path(), &req);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v = one_line(&out);
    assert_eq!(v["ok"], true);
    assert!(v["data"]["journal"].is_string());
    assert!(v["data"]["generation"].is_number());
    assert!(v["data"]["next_cursor"].is_string());
    let slices = v["data"]["slices"].as_array().expect("slices");
    assert!(!slices.is_empty());
    for s in slices {
        assert_eq!(s["branch"], branch);
        assert!(s["start_byte"].as_u64().unwrap() < s["end_byte"].as_u64().unwrap());
        assert!(s["kind"].is_string());
        assert!(s["field"].is_string());
        assert!(s["text"].is_string());
    }
    let joined: String = slices.iter().map(|s| s["text"].as_str().unwrap()).collect();
    assert!(joined.contains("αβγ first"), "got: {joined}");
    assert!(joined.contains("reply-1-héllo"), "got: {joined}");
    assert_eq!(v["data"]["at_end"], true);

    // Walk before the first cursor: the same branch from its start.
    let cursor = v["data"]["prev_cursor"].as_str().unwrap().to_string();
    let req = serde_json::json!({
        "v": 1, "id": "p2", "op": "history.page", "session": session, "branch": branch,
        "mode": "before", "cursor": cursor, "byte_limit": 4096
    })
    .to_string();
    let out = ui_at(dir.path(), &req);
    assert_eq!(out.status.code(), Some(0));
    let v2 = one_line(&out);
    assert_eq!(v2["ok"], true);
    assert!(!v2["data"]["slices"].as_array().unwrap().is_empty());

    // last_prompt returns the prompt field of the branch head only.
    let req = serde_json::json!({
        "v": 1, "id": "p3", "op": "history.page", "session": session,
        "mode": "last_prompt", "byte_limit": 4096
    })
    .to_string();
    let out = ui_at(dir.path(), &req);
    assert_eq!(out.status.code(), Some(0));
    let v3 = one_line(&out);
    assert_eq!(v3["ok"], true);
    let slices = v3["data"]["slices"].as_array().unwrap();
    assert_eq!(slices.len(), 1);
    assert_eq!(slices[0]["field"], "prompt");
    assert_eq!(slices[0]["text"], "second prompt");

    // A forged cursor is stale, not a crash and not a fresh page.
    let req = serde_json::json!({
        "v": 1, "id": "p4", "op": "history.page", "session": session, "branch": branch,
        "mode": "before", "cursor": "bogus", "byte_limit": 4096
    })
    .to_string();
    let out = ui_at(dir.path(), &req);
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(one_line(&out)["error"]["code"], "stale_cursor");
}

#[test]
fn history_page_bounds_single_slice_to_byte_limit() {
    let (addr, _server) = spawn_marker_server();
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    write_profile(dir.path(), "hist", addr);
    let session = format!("bound-{}", uniq());
    let r1 = run_turn(dir.path(), &cwd, &session, "bound prompt");
    let branch = r1["data"]["branch_id"].as_str().unwrap().to_string();
    // Tiny byte limit: the page must still be valid and must report a
    // gap rather than silently truncating a UTF-8 boundary.
    let req = serde_json::json!({
        "v": 1, "id": "p1", "op": "history.page", "session": session, "branch": branch,
        "mode": "tail", "byte_limit": 5
    })
    .to_string();
    let out = ui_at(dir.path(), &req);
    assert_eq!(out.status.code(), Some(0));
    let v = one_line(&out);
    let slices = v["data"]["slices"].as_array().unwrap();
    assert_eq!(slices.len(), 1);
    assert_eq!(
        slices[0]["end_byte"].as_u64().unwrap() - slices[0]["start_byte"].as_u64().unwrap(),
        5
    );
    assert!(v["data"]["truncated"].as_bool().unwrap());
    assert_eq!(v["data"]["gap"], true);
}

#[test]
fn prefs_round_trip_and_revision_conflict_is_typed() {
    let dir = tempfile::tempdir().unwrap();
    let req = serde_json::json!({
        "v": 1, "id": "w1", "op": "prefs.write", "revision": 0,
        "data": {"labels": {"chat-1": "Alpha"}, "theme": "greenscreen", "field_order": ["disk", "branch"]}
    })
    .to_string();
    let out = ui_at(dir.path(), &req);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(one_line(&out)["data"]["revision"], 1);

    let out = ui_at(dir.path(), r#"{"v":1,"id":"r1","op":"prefs.read"}"#);
    assert_eq!(out.status.code(), Some(0));
    let v = one_line(&out);
    assert_eq!(v["data"]["revision"], 1);
    assert_eq!(v["data"]["data"]["labels"]["chat-1"], "Alpha");
    assert_eq!(v["data"]["data"]["theme"], "greenscreen");

    // Stale revision: typed conflict, stored data unchanged.
    let req = serde_json::json!({
        "v": 1, "id": "w2", "op": "prefs.write", "revision": 0,
        "data": {"labels": {}, "theme": "other", "field_order": []}
    })
    .to_string();
    let out = ui_at(dir.path(), &req);
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(one_line(&out)["error"]["code"], "stale_revision");
    let out = ui_at(dir.path(), r#"{"v":1,"id":"r2","op":"prefs.read"}"#);
    assert_eq!(one_line(&out)["data"]["data"]["theme"], "greenscreen");
}

#[test]
fn capabilities_advertises_history_ops() {
    let dir = tempfile::tempdir().unwrap();
    let out = ui_at(dir.path(), r#"{"v":1,"id":"c1","op":"capabilities"}"#);
    assert_eq!(out.status.code(), Some(0));
    let caps = one_line(&out);
    let ops = caps["data"]["ops"].as_array().unwrap();
    for want in [
        "sessions.list",
        "sessions.get",
        "history.page",
        "prefs.read",
        "prefs.write",
    ] {
        assert!(
            ops.iter().any(|o| o.as_str() == Some(want)),
            "{want} missing from {ops:?}"
        );
    }
}
