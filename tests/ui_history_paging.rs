//! #451/#456 history paging: oversized fields continue by byte range in both directions,
//! tool calls keep their identity and outcome, and rounds that fit a page stay whole.
//! Sessions are real temporary stores; pages come from the compiled binary.

pub mod log_fixture;
use llxprt_code_rs::session::{RoundRecord, SessionId, SessionStore, ToolCallRecord};
use log_fixture::Fixture as _;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

/// `(round, field, call id)`; the prompt is not tied to a round.
type Key = (u64, String, String);

fn call(id: &str, name: &str, ok: bool, refused: bool, result: String) -> ToolCallRecord {
    ToolCallRecord {
        id: id.into(),
        name: name.into(),
        args: json!({"path": id}).to_string(),
        ok,
        refused,
        result,
        result_live: String::new(),
    }
}

fn round(assistant: String, calls: Vec<ToolCallRecord>) -> RoundRecord {
    RoundRecord {
        thinking: String::new(),
        continuation: None,
        assistant,
        calls,
    }
}

fn build(root: &Path, id: &str, prompt: &str, rounds: &[RoundRecord]) -> String {
    let session = SessionId::parse(id).unwrap();
    let store = SessionStore::load_at(&session, root).unwrap();
    let cwd = root.join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let reserved = store.start_request(None, None, prompt, &cwd).unwrap();
    let summary = rounds.last().unwrap().assistant.clone();
    store.finish(&reserved, &summary, rounds).unwrap();
    reserved.branch_id
}

fn ui(root: &Path, request: Value) -> Value {
    let mut child = Command::new(env!("CARGO_BIN_EXE_llxprt-code-rs"))
        .args(["ui", "--api-version", "1"])
        .env("LLXPRT_CONFIG_HOME", root)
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
    let output = child.wait_with_output().unwrap();
    serde_json::from_slice(&output.stdout).unwrap()
}

fn page(root: &Path, id: &str, mode: &str, cursor: Option<&Value>, limit: usize) -> Value {
    let mut request = json!({"v":1,"id":"p","op":"history.page","session":id,
        "mode":mode,"byte_limit":limit});
    if let Some(cursor) = cursor {
        request["cursor"] = cursor.clone();
    }
    let reply = ui(root, request);
    assert_eq!(reply["ok"], true, "{reply}");
    reply["data"].clone()
}

fn key(slice: &Value) -> Key {
    let field = slice["field"].as_str().unwrap().to_string();
    let round = if field == "prompt" {
        0
    } else {
        slice["round"].as_u64().unwrap()
    };
    let call = slice["call"].as_str().unwrap_or_default().to_string();
    (round, field, call)
}

fn expected(prompt: &str, rounds: &[RoundRecord]) -> BTreeMap<Key, String> {
    let mut fields = BTreeMap::new();
    let mut put = |round: usize, field: &str, call: &str, text: &str| {
        if !text.is_empty() {
            fields.insert(
                (round as u64, field.to_string(), call.to_string()),
                text.to_string(),
            );
        }
    };
    put(0, "prompt", "", prompt);
    for (n, record) in rounds.iter().enumerate() {
        put(n, "thinking", "", &record.thinking);
        put(n, "assistant", "", &record.assistant);
        for call in &record.calls {
            put(n, "call", &call.id, &call.args);
            put(n, "result", &call.id, &call.result);
        }
    }
    fields
}

/// Follows cursors in one direction and returns every page in reading order. A page that
/// does not start the branch may repeat the head of the prompt; that echo is dropped.
fn walk(root: &Path, id: &str, forward: bool, limit: usize) -> Vec<Vec<Value>> {
    let (first, mode, edge, cursor_key) = if forward {
        ("after", "after", "at_end", "next_cursor")
    } else {
        ("tail", "before", "at_start", "prev_cursor")
    };
    let mut pages = Vec::new();
    let mut data = page(root, id, first, None, limit);
    loop {
        let served: usize = data["slices"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["text"].as_str().unwrap().len())
            .sum();
        assert!(served > 0 && served <= limit, "{served} of {limit}");
        let start_of_branch = data["at_start"] == true;
        let mut slices = data["slices"].as_array().unwrap().clone();
        let echo = !start_of_branch
            && slices[0]["field"] == "prompt"
            && slices[0]["start_byte"] == 0
            && slices.len() > 1
            && slices[1]["field"] != "prompt";
        if echo {
            slices.remove(0);
        }
        pages.push(slices);
        if data[edge] == true {
            break;
        }
        assert!(pages.len() < 200, "paging does not finish");
        data = page(root, id, mode, Some(&data[cursor_key]), limit);
    }
    if !forward {
        pages.reverse();
    }
    pages
}

/// Joins the slices of each field, requiring contiguous, non-overlapping byte ranges.
fn assemble(pages: &[Vec<Value>]) -> BTreeMap<Key, String> {
    let mut fields: BTreeMap<Key, String> = BTreeMap::new();
    for slice in pages.iter().flatten() {
        let text = fields.entry(key(slice)).or_default();
        assert_eq!(slice["start_byte"], text.len(), "{slice}");
        text.push_str(slice["text"].as_str().unwrap());
        assert_eq!(slice["end_byte"], text.len(), "{slice}");
    }
    fields
}

/// A prompt, a long multi-byte reply and three tool results, each larger than a page.
fn oversized() -> (String, Vec<RoundRecord>) {
    let calls = vec![
        call("call-1", "read_file", true, false, "a".repeat(900)),
        call("call-2", "run_shell_command", false, false, "é".repeat(500)),
        call("call-3", "write_file", false, true, "refused".into()),
    ];
    let prompt = format!("question {}", "ü".repeat(600));
    let rounds = vec![
        round("let me look".into(), calls),
        round(format!("answer {}", "héllo ".repeat(400)), Vec::new()),
    ];
    (prompt, rounds)
}

#[test]
fn oversized_fields_continue_forward_and_backward() {
    let dir = tempfile::tempdir().unwrap();
    let (prompt, rounds) = oversized();
    build(dir.path(), "big", &prompt, &rounds);
    let want = expected(&prompt, &rounds);
    for limit in [300, 1024] {
        assert_eq!(assemble(&walk(dir.path(), "big", true, limit)), want);
        assert_eq!(assemble(&walk(dir.path(), "big", false, limit)), want);
    }
    let tail = page(dir.path(), "big", "tail", None, 300);
    assert_eq!(tail["at_end"], true, "{tail}");
    assert_eq!(tail["at_start"], false, "{tail}");
    let last = tail["slices"].as_array().unwrap().last().unwrap().clone();
    assert!(last["text"].as_str().unwrap().ends_with("héllo "), "{last}");
    assert_eq!(last["end_byte"], last["total_bytes"]);
}

#[test]
fn every_tool_slice_names_its_call_outcome_and_turn() {
    let dir = tempfile::tempdir().unwrap();
    let (prompt, rounds) = oversized();
    let branch = build(dir.path(), "tools", &prompt, &rounds);
    let pages = walk(dir.path(), "tools", true, 512);
    let mut seen = BTreeSet::new();
    for slice in pages.iter().flatten() {
        assert_eq!(slice["branch"], branch.as_str());
        assert_eq!(slice["turn"], 1);
        assert_eq!(slice["attempt"], 1);
        if let Some(id) = slice["call"].as_str() {
            seen.insert((
                id.to_string(),
                slice["tool"].as_str().unwrap_or("-").to_string(),
                slice["status"].as_str().unwrap_or("-").to_string(),
            ));
        } else {
            assert!(slice.get("tool").is_none() && slice.get("status").is_none());
        }
    }
    let want = [
        ("call-1", "read_file", "ok"),
        ("call-2", "run_shell_command", "failed"),
        ("call-3", "write_file", "refused"),
    ];
    let want: BTreeSet<_> = want
        .iter()
        .map(|(a, b, c)| (a.to_string(), b.to_string(), c.to_string()))
        .collect();
    assert_eq!(seen, want);
}

#[test]
fn rounds_that_fit_a_page_are_never_split() {
    let dir = tempfile::tempdir().unwrap();
    let rounds: Vec<RoundRecord> = (0..6)
        .map(|n| {
            let calls = if n < 5 {
                vec![call(
                    &format!("call-{n}"),
                    "read_file",
                    true,
                    false,
                    "r".repeat(400),
                )]
            } else {
                Vec::new()
            };
            round(format!("round {n} {}", "x".repeat(100)), calls)
        })
        .collect();
    build(dir.path(), "whole", "short prompt", &rounds);
    let pages = walk(dir.path(), "whole", true, 1400);
    assert!(pages.len() > 2, "{}", pages.len());
    let mut served = BTreeSet::new();
    for slices in &pages {
        let rounds: BTreeSet<u64> = slices
            .iter()
            .filter(|s| s["field"] != "prompt")
            .map(|s| s["round"].as_u64().unwrap())
            .collect();
        for slice in slices {
            assert_eq!(slice["end_byte"], slice["total_bytes"], "{slice}");
        }
        for round in rounds {
            assert!(served.insert(round), "round {round} is on two pages");
        }
    }
    assert_eq!(
        assemble(&pages),
        expected("short prompt", &rounds),
        "{pages:?}"
    );
}

#[test]
fn many_tiny_calls_keep_the_reply_bounded() {
    let dir = tempfile::tempdir().unwrap();
    let rounds: Vec<RoundRecord> = (0..20)
        .map(|n| {
            let calls = (0..if n < 19 { 40 } else { 0 })
                .map(|c| call(&format!("c{n}-{c}"), "read_file", true, false, "r".into()))
                .collect();
            round(format!("round {n}"), calls)
        })
        .collect();
    build(dir.path(), "tiny", "p", &rounds);
    let pages = walk(dir.path(), "tiny", true, 65_536);
    assert!(pages.len() > 1, "{}", pages.len());
    assert!(pages.iter().all(|page| page.len() <= 512));
    assert_eq!(assemble(&pages), expected("p", &rounds));
}

#[test]
fn forged_or_foreign_cursors_and_useless_limits_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (prompt, rounds) = oversized();
    build(dir.path(), "one", &prompt, &rounds);
    build(dir.path(), "two", &prompt, &rounds);
    let first = page(dir.path(), "one", "after", None, 300);
    let request = |session: &str, limit: usize, cursor: &Value| {
        json!({"v":1,"id":"p","op":"history.page","session":session,"mode":"after",
            "cursor":cursor,"byte_limit":limit})
    };
    let reply = ui(dir.path(), request("two", 300, &first["next_cursor"]));
    assert_eq!(reply["error"]["code"], "stale_cursor", "{reply}");
    let reply = ui(dir.path(), request("one", 3, &first["next_cursor"]));
    assert_eq!(reply["error"]["code"], "history", "{reply}");
    let mut forged = first["next_cursor"].as_str().unwrap().to_string();
    forged.push_str("MTIz");
    let reply = ui(dir.path(), request("one", 300, &json!(forged)));
    assert_eq!(reply["error"]["code"], "stale_cursor", "{reply}");
}
