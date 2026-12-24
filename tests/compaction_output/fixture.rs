//! Compiled CLI workload at the unchanged 300000-token byte guard.
//! Real registered reads, edit and shell test; the loopback source scripts model replies.

use super::compaction_output;
use super::loopback;
use serde_json::{json, Value};
use std::io::{BufRead, Read, Write};
use std::net::TcpListener;
use std::process::Command;

/// What the scripted model answers when it is asked to summarize the session.
pub(super) const SUMMARY: &str = "## Working on\nRepair add in task.py and run its test.";

/// Request bodies in arrival order. Summary requests are kept apart from the turns' own.
#[derive(Default)]
pub(super) struct Served {
    pub(super) turns: Vec<Vec<u8>>,
    pub(super) summaries: Vec<Vec<u8>>,
}

pub(super) struct Fixture {
    pub(super) root: tempfile::TempDir,
    pub(super) server: loopback::Server<Served>,
    /// Model of a second profile that writes the summary. The session's own when absent.
    pub(super) summary_model: Option<&'static str>,
    address: std::net::SocketAddr,
}

fn tool(id: &str, name: &str, args: Value) -> Value {
    json!({"role":"assistant","content":"Inspecting and implementing the bounded task",
        "tool_calls":[{"id":id,"type":"function","function":{"name":name,"arguments":args.to_string()}}]})
}

fn replies() -> Vec<Value> {
    let mut messages = Vec::new();
    for i in 1..=3 {
        messages.push(tool(
            &format!("read-{i}"),
            "read_file",
            json!({
                "path":"evidence.txt", "offset":0, "limit":310000, "max_output_bytes":312000,
            }),
        ));
    }
    messages.push(tool("edit", "replace", json!({
        "path":"task.py", "old_string":"return a - b", "new_string":"return a + b", "expected":1,
    })));
    messages.push(tool(
        "test",
        "run_shell_command",
        json!({
            "command":"python3 test_task.py", "timeout_seconds":10,
        }),
    ));
    messages
        .push(json!({"role":"assistant","content":"Fixed addition; the native tool test passed."}));
    messages.push(tool(
        "restored-read",
        "read_file",
        json!({"path":"task.py","max_output_bytes":512}),
    ));
    messages.push(json!({"role":"assistant","content":"Restored session verified the addition implementation."}));
    messages
}

fn is_summary_request(body: &[u8]) -> bool {
    let body: Value = serde_json::from_slice(body).unwrap();
    body["messages"][0]["content"]
        .as_str()
        .unwrap()
        .starts_with("You are summarizing a coding session")
}

fn serve(listener: loopback::Listener, script: Vec<Value>) -> Served {
    let mut served = Served::default();
    let mut script = script.into_iter().peekable();
    while script.peek().is_some() {
        let mut socket = listener.accept().unwrap().0;

        let mut reader = std::io::BufReader::new(&mut socket);
        let mut length = None;
        loop {
            let mut line = String::new();
            assert!(reader.read_line(&mut line).unwrap() > 0);
            if line == "\r\n" {
                break;
            }
            if let Some(n) = line.to_lowercase().strip_prefix("content-length:") {
                length = Some(n.trim().parse::<usize>().unwrap());
            }
        }
        let length = length.unwrap();
        assert!(
            length <= 900_000,
            "native wire body exceeded guard: {length}"
        );
        let mut bytes = vec![0; length];
        reader.read_exact(&mut bytes).unwrap();
        let round = served.turns.len() + served.summaries.len();
        let message = if is_summary_request(&bytes) {
            served.summaries.push(bytes);
            json!({"role":"assistant","content":SUMMARY})
        } else {
            served.turns.push(bytes);
            script.next().unwrap()
        };
        let finish = if message.get("tool_calls").is_some() {
            "tool_calls"
        } else {
            "stop"
        };
        let response = json!({"id":format!("reply-{round}"),"object":"chat.completion","created":1,"model":"fixture",
            "choices":[{"index":0,"finish_reason":finish,"message":message}],
            "usage":{"prompt_tokens":100,"completion_tokens":10,"total_tokens":110,
                "prompt_tokens_details":{"cached_tokens":20}}}).to_string();
        write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", response.len(), response).unwrap();
    }
    // A request beyond the script is a real failure, not a reply the test forgot.
    listener.expect_no_more_requests();
    served
}

impl Fixture {
    /// Script both turns of the workload.
    pub(super) fn new() -> Self {
        Self::scripted(replies().len())
    }

    /// Script only the first `count` replies, for tests that stop early.
    pub(super) fn scripted(count: usize) -> Self {
        let mut script = replies();
        assert!(count <= script.len(), "only {} replies exist", script.len());
        script.truncate(count);
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join("task.py"),
            "def add(a, b):\n    return a - b\n",
        )
        .unwrap();
        // The test tool counts its own executions so replay can prove it never re-dispatches.
        std::fs::write(root.path().join("test_task.py"), "import pathlib\nfrom task import add\nassert add(7, 4) == 11\nassert add(-2, 2) == 0\ncounter = pathlib.Path(__file__).with_name('counter')\ncounter.write_text(str(int(counter.read_text()) + 1) if counter.exists() else '1')\nprint('task tests passed')\n").unwrap();
        // Controlled public evidence, not a historical/private session payload.
        std::fs::write(
            root.path().join("evidence.txt"),
            "record: bounded public evidence\n".repeat(10_000),
        )
        .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = loopback::spawn(listener, move |listener| serve(listener, script));
        Self {
            root,
            server,
            summary_model: None,
            address,
        }
    }

    pub(super) fn run(&self, turn: &str, prompt: &str) -> Value {
        let profile = self.root.path().join("loopback.json");
        let mut settings = json!({"provider":"openai","model":"fixture","ephemeralSettings":{
            "base-url":format!("http://{}/v1", self.address),"auth-key":"public-loopback-marker","context-limit":300000,
        }});
        if let Some(model) = self.summary_model {
            let mut writer = settings.clone();
            writer["model"] = model.into();
            let profiles = self.root.path().join("profiles");
            std::fs::create_dir_all(&profiles).unwrap();
            std::fs::write(profiles.join("writer.json"), writer.to_string()).unwrap();
            settings["ephemeralSettings"]["compression.profile"] = "writer".into();
        }
        std::fs::write(&profile, settings.to_string()).unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_llxprt-code-rs"))
            .env("LLXPRT_CONFIG_HOME", self.root.path())
            .env("NO_PROXY", "127.0.0.1,localhost")
            .env_remove("HTTP_PROXY")
            .env_remove("HTTPS_PROXY")
            .env_remove("ALL_PROXY")
            .env_remove("http_proxy")
            .env_remove("https_proxy")
            .env_remove("all_proxy")
            .arg("--profile-load")
            .arg(profile)
            .args(["--session", "effective-native", "--turn", turn, "--cwd"])
            .arg(self.root.path())
            .arg("--cache-observations")
            .arg(self.root.path().join(format!("cache-{turn}.jsonl")))
            .args(["--emit", "text", "--emit", "results"])
            .args([
                "--allow-shell",
                "--max-tool-calls",
                "8",
                "--turn-time",
                "0",
                "-p",
                prompt,
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let envelope: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(envelope["status"], "ok");
        assert_eq!(envelope["replayed"], false);
        // Cache output covers the session's own model only.
        let summary_calls = usize::from(self.summary_model.is_none());
        compaction_output::assert_streams(
            self.root.path(),
            turn,
            summary_calls,
            &output.stderr,
            &envelope,
        );
        envelope
    }
}
