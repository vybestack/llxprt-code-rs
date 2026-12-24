//! Stock CLI request/timeout evidence; scripted replies do not prove live-model compliance.
#[path = "../src/test_loopback.rs"]
mod loopback;
use serde_json::{json, Value};
use std::io::{BufRead, Read, Write};
use std::net::TcpListener;
use std::process::Command;

fn reply(id: &str, command: Option<&str>) -> Value {
    let calls = command.map(|command| {
        vec![json!({"id":id, "type":"function", "function":{
            "name":"run_shell_command",
            "arguments":json!({"command":command,"timeout_seconds":1}).to_string()
        }})]
    });
    json!({"id":"fixture","object":"chat.completion","created":1,"model":"loopback",
        "choices":[{"index":0,"finish_reason":if calls.is_some() {"tool_calls"} else {"stop"},
            "message":{"role":"assistant","content":if calls.is_some() {""} else {"Stopped after failed creation; evidence retained."},
                "tool_calls":calls.unwrap_or_default()}}]})
}

fn serve(listener: loopback::Listener, replies: Vec<Value>) -> Vec<Value> {
    replies.into_iter().map(|reply| {
        let mut stream = listener.accept().unwrap().0;

        let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
        let mut length = None;
        loop {
            let mut line = String::new();
            assert!(reader.read_line(&mut line).unwrap() > 0);
            if line == "\r\n" { break; }
            if let Some((key, value)) = line.split_once(':') {
                if key.eq_ignore_ascii_case("content-length") {
                    length = Some(value.trim().parse::<usize>().unwrap());
                }
            }
        }
        let mut body = vec![0; length.unwrap()];
        reader.read_exact(&mut body).unwrap();
        let captured = serde_json::from_slice(&body).unwrap();
        let body = reply.to_string();
        write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
        captured
    }).collect()
}

#[test]
fn compiled_cli_sends_worktree_safety_prompt_and_retains_timeout_and_refusal() {
    let root = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    std::fs::create_dir(root.path().join("profiles")).unwrap();
    std::fs::write(
        root.path().join("profiles/loopback.json"),
        json!({
            "provider":"openai","model":"loopback","ephemeralSettings":{
                "base-url":format!("http://{}",listener.local_addr().unwrap()),
                "auth-key":"loopback-fixture-only"
            }
        })
        .to_string(),
    )
    .unwrap();
    let worktree_root = root.path().to_path_buf();
    let server = loopback::spawn(listener, move |listener| {
        serve(
            listener,
            vec![
                reply(
                    "create",
                    Some(&format!(
                        "mkdir '{}/incomplete'; printf creation-started; sleep 3",
                        worktree_root.display()
                    )),
                ),
                reply(
                    "guard",
                    Some(&format!(
                        "test -e '{}/incomplete/.git' && touch '{}/must-not-exist'",
                        worktree_root.display(),
                        worktree_root.display()
                    )),
                ),
                reply("final", None),
            ],
        )
    });
    let output = Command::new(env!("CARGO_BIN_EXE_llxprt-code-rs"))
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("TMPDIR", root.path())
        .env("LLXPRT_CONFIG_HOME", root.path())
        .args([
            "--profile",
            "loopback",
            "--session",
            "worktree-safety",
            "--allow-shell",
            "--turn-time",
            "0",
            "--max-tool-calls",
            "4",
            "--cwd",
        ])
        .arg(root.path())
        .args([
            "-p",
            "Prepare an isolated worktree, preserving failure evidence.",
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let envelope: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(envelope["status"], "ok");
    assert!(root.path().join("incomplete").is_dir());
    assert!(!root.path().join("must-not-exist").exists());
    let requests = server.join().unwrap();
    assert_eq!(requests.len(), 3);
    for request in &requests {
        let system = request["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|message| message["role"] == "system")
            .unwrap();
        let prompt = system["content"].as_str().unwrap();
        assert!(prompt.contains("confirmed terminal success"), "{prompt}");
        assert!(prompt.contains("canonical destination"), "{prompt}");
        assert!(prompt.contains("expected branch and HEAD"), "{prompt}");
        assert!(
            prompt.contains("tracked deletions and untracked files"),
            "{prompt}"
        );
    }
    let second = requests[1].to_string();
    assert!(second.contains("partial filesystem effects"), "{second}");
    assert!(second.contains("verify repository identity"), "{second}");
    assert!(second.contains("creation-started"), "{second}");
    let third = requests[2].to_string();
    assert!(third.contains("command exited with 1"), "{third}");
    assert!(third.contains("partial filesystem effects"), "{third}");
    let store = llxprt_code_rs::session::SessionStore::load_at(
        &llxprt_code_rs::session::SessionId::parse("worktree-safety").unwrap(),
        root.path(),
    )
    .unwrap();
    let snapshot = with_archived_rounds(
        &store,
        serde_json::to_value(store.snapshot().unwrap()).unwrap(),
    )
    .to_string();
    assert!(
        snapshot.contains("partial filesystem effects"),
        "{snapshot}"
    );
    assert!(snapshot.contains("command exited with 1"), "{snapshot}");
}

/// The snapshot keeps round counts only; committed rounds live in the round
/// archive. Read them back into each branch so the assertions below see the
/// persisted rounds.
fn with_archived_rounds(store: &llxprt_code_rs::session::SessionStore, mut state: Value) -> Value {
    for branch in state["branches"].as_array_mut().unwrap() {
        let id = branch["branch_id"].as_str().unwrap().to_owned();
        let count = branch["round_count"].as_u64().unwrap() as usize;
        let rounds: Vec<Value> = (0..count)
            .map(|ordinal| {
                serde_json::to_value(store.read_archived_round(&id, ordinal).unwrap()).unwrap()
            })
            .collect();
        branch["rounds"] = Value::Array(rounds);
    }
    state
}
