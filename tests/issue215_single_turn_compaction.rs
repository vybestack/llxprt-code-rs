//! Issue #215: single-turn recovery at the reported 393216-token guard.
//! Exercise the stock CLI, registered reads, actual wire requests and durable failure.

#[path = "../src/test_loopback.rs"]
mod loopback;
use llxprt_code_rs::session::{Lifecycle, SessionId, SessionStore};
use serde_json::{json, Value};
use std::io::{BufRead, Read, Write};
use std::net::TcpListener;
use std::process::Command;

const TOKENS: usize = 393_216;
const GUARD: usize = TOKENS * 3;

/// What the scripted model answers when it is asked to summarize the session.
const SUMMARY: &str = "## Working on\nInspect evidence.txt.";

/// Requests in arrival order. Summary requests are kept apart from the turn's own.
#[derive(Default)]
struct Served {
    turns: Vec<Value>,
    summaries: Vec<Value>,
}

/// Answer one request. `index` counts the turn's own requests from 1.
fn serve_read(listener: &loopback::Listener, index: usize, latest_over: bool, served: &mut Served) {
    let mut socket = listener.accept().unwrap().0;

    let mut reader = std::io::BufReader::new(socket.try_clone().unwrap());
    let mut length = None;
    loop {
        let mut line = String::new();
        assert!(reader.read_line(&mut line).unwrap() > 0);
        if line == "\r\n" {
            break;
        }
        if let Some((key, value)) = line.split_once(':') {
            if key.eq_ignore_ascii_case("content-length") {
                length = Some(value.trim().parse::<usize>().unwrap());
            }
        }
    }
    let length = length.unwrap();
    assert!(length <= GUARD, "over-guard request sent: {length}");
    let mut body = vec![0; length];
    reader.read_exact(&mut body).unwrap();
    let body: Value = serde_json::from_slice(&body).unwrap();
    let summary = body["messages"][0]["content"]
        .as_str()
        .unwrap()
        .starts_with("You are summarizing a coding session");
    let calls_tool = !summary && index <= 3;
    let message = if summary {
        json!({"role":"assistant","content":SUMMARY})
    } else if calls_tool {
        let call = |id: String| {
            json!({"id":id,"type":"function",
            "function":{"name":"read_file","arguments":json!({
                "path":"evidence.txt","limit":GUARD + 1000,
                "max_output_bytes":GUARD + 2000,
            }).to_string()}})
        };
        let calls = if latest_over {
            vec![call("read-1".into()), call("read-2".into())]
        } else {
            vec![call(format!("read-{index}"))]
        };
        json!({"role":"assistant","content":"Read bounded evidence",
            "tool_calls":calls})
    } else {
        json!({"role":"assistant","content":"Evidence inspected; task complete."})
    };
    let finish = if calls_tool { "tool_calls" } else { "stop" };
    let response = json!({"id":format!("reply-{index}"),"object":"chat.completion",
        "created":1,"model":"fixture","choices":[{"index":0,"message":message,
            "finish_reason":finish}]})
    .to_string();
    write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}", response.len()).unwrap();
    if summary {
        served.summaries.push(body);
    } else {
        served.turns.push(body);
    }
}

fn run(evidence_bytes: usize, replies: usize) -> (Value, Served, tempfile::TempDir) {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("evidence.txt"), "x".repeat(evidence_bytes)).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();

    let profile = root.path().join("fixture.json");
    std::fs::write(
        &profile,
        json!({"provider":"openai","model":"fixture",
        "ephemeralSettings":{"base-url":format!("http://{}/v1", listener.local_addr().unwrap()),
            "auth-key":"public-issue215-fixture","context-limit":TOKENS}})
        .to_string(),
    )
    .unwrap();
    let server = loopback::spawn(listener, move |listener| {
        let mut served = Served::default();
        while served.turns.len() < replies {
            let index = served.turns.len() + 1;
            serve_read(&listener, index, replies == 1, &mut served);
        }
        listener.expect_no_more_requests();
        served
    });
    let output = Command::new(env!("CARGO_BIN_EXE_llxprt-code-rs"))
        .env("LLXPRT_CONFIG_HOME", root.path())
        .env("NO_PROXY", "127.0.0.1,localhost")
        .env_remove("no_proxy")
        .args(["--profile-load"])
        .arg(profile)
        .args(["--session", "issue215-single-turn", "--cwd"])
        .arg(root.path())
        .args([
            "--max-tool-calls",
            "8",
            "--turn-time",
            "0",
            "-p",
            "Inspect evidence.txt; preserve these current instructions verbatim.",
        ])
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(if replies == 1 { 5 } else { 0 }),
        "{output:?}"
    );
    let terminal: Value = serde_json::from_slice(&output.stdout).unwrap();
    let served = server.join().unwrap();
    (terminal, served, root)
}

#[test]
fn issue215_single_turn_observed_results_shrink_at_original_guard() {
    // Each result fits; three live results do not. The earlier rounds go into the summary.
    let (terminal, served, root) = run(400_000, 4);
    assert_eq!(served.summaries.len(), 1);
    assert!(served.summaries[0]
        .to_string()
        .contains("preserve these current instructions verbatim"));
    let requests = served.turns;
    assert_eq!(GUARD, 1_179_648);
    assert_eq!(terminal["status"], "ok");
    assert_eq!(terminal["tool_calls"], 3);
    assert_eq!(terminal["summary"], "Evidence inspected; task complete.");
    let before = requests[2].to_string().len();
    let after = requests[3].to_string().len();
    assert!(
        after < before - 300_000,
        "wire bytes did not shrink: {before} -> {after}"
    );
    let returns: Vec<_> = requests[3]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "tool")
        .collect();
    assert_eq!(returns.len(), 1, "older reads are in the summary");
    // The cut publishes a portable seed, so replayed calls carry IDs derived from
    // their journal coordinates rather than the provider's original wire IDs.
    let calls: Vec<&str> = requests[3]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["tool_calls"].as_array())
        .flatten()
        .map(|c| c["id"].as_str().unwrap())
        .collect();
    let paired: Vec<&str> = returns
        .iter()
        .map(|r| r["tool_call_id"].as_str().unwrap())
        .collect();
    assert_eq!(
        calls, paired,
        "each result pairs with its call, in call order"
    );
    assert_eq!(
        paired
            .iter()
            .collect::<std::collections::HashSet<_>>()
            .len(),
        paired.len()
    );
    for id in &paired {
        let hex = id.strip_prefix("call_").unwrap();
        assert!(
            hex.len() == 32 && hex.bytes().all(|b| b.is_ascii_hexdigit()),
            "{id}"
        );
    }
    assert!(
        returns[0]["content"]
            .as_str()
            .unwrap()
            .contains(&"x".repeat(400_000)),
        "latest live evidence was lost"
    );
    assert!(requests[3]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m["content"]
            .as_str()
            .is_some_and(|text| text.contains(SUMMARY))));
    assert!(requests[3]
        .to_string()
        .contains("preserve these current instructions verbatim"));
    let store = SessionStore::load_at(
        &SessionId::parse("issue215-single-turn").unwrap(),
        root.path(),
    )
    .unwrap();
    let state = store.snapshot().unwrap();
    assert_eq!(
        state.branches.len(),
        1,
        "this must remain a single-turn fixture"
    );
    assert_eq!(state.branches[0].lifecycle, Lifecycle::Completed);
    assert_eq!(state.branches[0].round_count, 4);
    for index in 0..3 {
        let round = store
            .read_archived_round(&state.branches[0].branch_id, index)
            .unwrap();
        assert_eq!(round.calls[0].id, format!("read-{}", index + 1));
        assert!(round.calls[0].result.contains("CTXDIGEST v1"));
        assert!(round.calls[0].result_live.is_empty());
    }
    println!("issue215 recovered wire bytes: {before} -> {after}");
}

#[test]
fn issue215_single_turn_latest_result_cannot_fit_reports_identical_measured_sizes() {
    // No prior turn and no earlier observed round exists. The newest round
    // has two reads (each below the 1 MiB read cap). Its combined evidence
    // must not be silently dropped, retried unchanged, or described as recovery.
    let (terminal, served, root) = run(GUARD / 2 + 1000, 1);
    assert_eq!(terminal["status"], "error");
    assert_eq!(terminal["error"]["code"], "context-limit");
    assert_eq!((served.turns.len(), served.summaries.len()), (1, 0));
    let message = terminal["error"]["message"].as_str().unwrap();
    let total: usize = message
        .strip_prefix("estimated request would be ")
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .parse()
        .unwrap();
    assert!(total > GUARD);
    assert!(message.contains(&format!(
        "({} bytes over the {GUARD}-byte heuristic guard)",
        total - GUARD
    )));
    assert!(message.contains(&format!(
        "still {total} bytes ({} bytes over guard)",
        total - GUARD
    )));
    assert!(message.contains("reduced by 0 bytes"));
    assert!(message.contains("compaction did not shrink the request"));
    assert!(message.contains("the messages that must be kept do not fit"));
    assert!(message.contains("latest tool evidence are retained"));
    assert!(message.contains("no request sent"));
    assert!(
        !message.contains(&"x".repeat(1000)),
        "diagnostic disclosed tool content"
    );
    let store = SessionStore::load_at(
        &SessionId::parse("issue215-single-turn").unwrap(),
        root.path(),
    )
    .unwrap();
    let state = store.snapshot().unwrap();
    assert_eq!(state.branches.len(), 1);
    let branch = &state.branches[0];
    assert_eq!(branch.lifecycle, Lifecycle::Failed);
    assert_eq!(branch.round_count, 1);
    assert_eq!(
        store
            .read_archived_round(&branch.branch_id, 0)
            .unwrap()
            .calls
            .len(),
        2
    );
    assert_eq!(
        store
            .read_archived_round(&branch.branch_id, 0)
            .unwrap()
            .calls[0]
            .id,
        "read-1"
    );
    assert_eq!(
        store
            .read_archived_round(&branch.branch_id, 0)
            .unwrap()
            .calls[1]
            .id,
        "read-2"
    );
    for call in &store
        .read_archived_round(&branch.branch_id, 0)
        .unwrap()
        .calls
    {
        assert!(call.ok);
        assert!(call.result.contains("CTXDIGEST v1"));
        assert!(call.result_live.is_empty());
    }
    assert_eq!(branch.error, message);
    println!("issue215 unrecoverable diagnostic: {message}");
}
