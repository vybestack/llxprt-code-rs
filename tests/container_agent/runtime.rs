//! Host deadline, per-call bounds and real signals against a live container.

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

/// One disposable environment, registered under the account registry because
/// the agent reads no other. Removed even when an assertion fails.
struct Environment {
    runtime: &'static str,
    name: String,
    config: tempfile::TempDir,
}

fn helper() -> PathBuf {
    let helper = Path::new(env!("CARGO_BIN_EXE_llxprt-code-rs")).with_file_name("llxprt-env");
    assert!(helper.is_file(), "build llxprt-env first: {helper:?}");
    helper
}

fn registry_file(name: &str, suffix: &str) -> PathBuf {
    let home = std::env::var_os("HOME").expect("HOME");
    Path::new(&home)
        .join(".config/llxprt-env")
        .join(format!("{name}.{suffix}"))
}

fn manage(args: &[&str]) -> Output {
    Command::new(helper()).args(args).output().unwrap()
}

fn manage_ok(args: &[&str]) {
    let out = manage(args);
    assert!(
        out.status.success(),
        "llxprt-env {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    println!(
        "llxprt-env {args:?}: {}",
        String::from_utf8_lossy(&out.stdout).trim()
    );
}

impl Drop for Environment {
    fn drop(&mut self) {
        for args in [vec!["stop", &self.name], vec!["clean", &self.name, "--yes"]] {
            // A killed CLI's helper holds the lease until its cleanup ends.
            let until = Instant::now() + Duration::from_secs(60);
            let out = loop {
                let out = manage(&args);
                if !String::from_utf8_lossy(&out.stderr).contains("is busy")
                    || Instant::now() >= until
                {
                    break out;
                }
                std::thread::sleep(Duration::from_millis(500));
            };
            println!(
                "cleanup {args:?}: {} {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
    }
}

impl Environment {
    fn new(runtime: &'static str, tag: &str) -> Option<Environment> {
        let flag = format!("LLXPRT_AGENT_{}_TESTS", runtime.to_ascii_uppercase());
        if std::env::var_os(flag).is_none_or(|v| v != "1") {
            return None;
        }
        let env = Environment {
            runtime,
            name: format!("i466-{tag}-{runtime}-{}", std::process::id()),
            config: tempfile::tempdir().unwrap(),
        };
        std::fs::create_dir(env.config.path().join("profiles")).unwrap();
        manage_ok(&[
            "create",
            &env.name,
            "--runtime",
            runtime,
            "--grant",
            "run_shell_command",
        ]);
        manage_ok(&["start", &env.name]);
        Some(env)
    }

    fn marker(&self) -> bool {
        registry_file(&self.name, "active").exists()
    }

    fn engine(&self, args: &[&str]) -> String {
        let out = Command::new(self.runtime).args(args).output().unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn container(&self) -> String {
        let record: Value =
            serde_json::from_slice(&std::fs::read(registry_file(&self.name, "json")).unwrap())
                .unwrap();
        record["container_id"].as_str().unwrap().to_string()
    }

    fn guest(&self, script: &str) -> String {
        self.engine(&["exec", &self.container(), "sh", "-c", script])
    }

    fn processes(&self) -> String {
        self.engine(&["top", &self.container()])
    }

    /// Start a turn whose first provider reply requests `commands`.
    fn turn(
        &self,
        session: &str,
        settings: Value,
        extra: &[&str],
        commands: &[&str],
    ) -> (Turn, TcpListener) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let mut ephemeral = json!({
            "base-url": format!("http://{}", listener.local_addr().unwrap()),
            "auth-key": "fixture-secret-466",
        });
        ephemeral
            .as_object_mut()
            .unwrap()
            .extend(settings.as_object().unwrap().clone());
        std::fs::write(
            self.config.path().join("profiles/fixture.json"),
            json!({"provider": "openai", "model": "fixture", "ephemeralSettings": ephemeral})
                .to_string(),
        )
        .unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_llxprt-code-rs"))
            .env_clear()
            .env("HOME", std::env::var_os("HOME").unwrap())
            .env("LLXPRT_CONFIG_HOME", self.config.path())
            .args(["--profile", "fixture", "--session", session])
            .args(["--container", &self.name, "--allow-shell"])
            .args(["-p", "Run the tools", "--cwd"])
            .arg(self.config.path())
            .args(extra)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut turn = Turn(Some(child));
        let calls: Vec<Value> = commands
            .iter()
            .enumerate()
            .map(|(index, command)| {
                json!({"id": format!("call-{index}"), "type": "function", "function": {
                    "name": "run_shell_command",
                    "arguments": json!({"command": command}).to_string()}})
            })
            .collect();
        if !calls.is_empty() {
            turn.reply(
                &listener,
                json!({"role": "assistant", "content": "running", "tool_calls": calls}),
                "tool_calls",
            );
        }
        (turn, listener)
    }
}

fn read_line(reader: &mut impl BufRead) -> String {
    let mut line = String::new();
    assert!(reader.read_line(&mut line).unwrap() > 0);
    line.trim_end().to_string()
}

/// One request body, sized or chunked.
fn read_body(reader: &mut impl BufRead) -> Vec<u8> {
    let mut length = None;
    loop {
        let line = read_line(reader);
        if line.is_empty() {
            break;
        }
        if let Some((key, value)) = line.split_once(':') {
            if key.eq_ignore_ascii_case("content-length") {
                length = Some(value.trim().parse().unwrap());
            }
        }
    }
    let mut body = Vec::new();
    let mut read = |reader: &mut dyn BufRead, size: usize| {
        let start = body.len();
        body.resize(start + size, 0);
        reader.read_exact(&mut body[start..]).unwrap();
    };
    match length {
        Some(length) => read(reader, length),
        None => loop {
            let size = usize::from_str_radix(&read_line(reader), 16).unwrap();
            if size == 0 {
                read_line(reader);
                break;
            }
            read(reader, size);
            read_line(reader);
        },
    }
    body
}

/// A live CLI process, killed if an assertion fails first.
struct Turn(Option<Child>);

impl Drop for Turn {
    fn drop(&mut self) {
        if let Some(child) = &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Turn {
    fn pid(&self) -> i32 {
        self.0.as_ref().unwrap().id() as i32
    }

    /// Answer the next provider request and return its body.
    fn reply(&mut self, listener: &TcpListener, message: Value, finish: &str) -> Value {
        let until = Instant::now() + Duration::from_secs(90);
        let mut stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(error) => panic!("accept: {error}"),
            }
            if let Some(status) = self.0.as_mut().unwrap().try_wait().unwrap() {
                let out = self.0.take().unwrap().wait_with_output().unwrap();
                panic!("CLI exited {status} before the request: {out:?}");
            }
            assert!(Instant::now() < until, "no provider request");
            std::thread::sleep(Duration::from_millis(10));
        };
        stream.set_nonblocking(false).unwrap();
        let request = read_body(&mut BufReader::new(stream.try_clone().unwrap()));
        let body = json!({"id": "r", "object": "chat.completion", "created": 1,
            "model": "fixture",
            "choices": [{"index": 0, "finish_reason": finish, "message": message}]})
        .to_string();
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        serde_json::from_slice(&request).unwrap()
    }

    fn finish(mut self) -> Output {
        let until = Instant::now() + Duration::from_secs(120);
        while self.0.as_mut().unwrap().try_wait().unwrap().is_none() {
            assert!(Instant::now() < until, "CLI did not exit");
            std::thread::sleep(Duration::from_millis(20));
        }
        let out = self.0.take().unwrap().wait_with_output().unwrap();
        println!(
            "CLI {} stdout={} stderr={}",
            out.status,
            String::from_utf8_lossy(&out.stdout).trim(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
        out
    }
}

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let until = Instant::now() + Duration::from_secs(60);
    while !done() {
        assert!(Instant::now() < until, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn code_of(out: &Output) -> (Option<i32>, String) {
    let envelope: Value = serde_json::from_slice(&out.stdout).unwrap();
    (
        out.status.code(),
        envelope["error"]["code"].as_str().unwrap_or("").to_string(),
    )
}

/// A turn that runs one command and finishes, returning the tool results the
/// provider was sent.
fn completed_turn(
    env: &Environment,
    session: &str,
    settings: Value,
    extra: &[&str],
    commands: &[&str],
) -> Vec<String> {
    let (mut turn, listener) = env.turn(session, settings, extra, commands);
    let request = turn.reply(
        &listener,
        json!({"role": "assistant", "content": "done"}),
        "stop",
    );
    let out = turn.finish();
    assert!(out.status.success(), "{out:?}");
    assert!(!env.marker(), "verified close clears the marker");
    request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "tool")
        .map(|message| message["content"].as_str().unwrap().to_string())
        .collect()
}

/// The host's shell timeout and byte caps reach the worker with each call.
fn per_call_bounds(runtime: &'static str) {
    let Some(env) = Environment::new(runtime, "bounds") else {
        return;
    };
    let results = completed_turn(
        &env,
        "bounds",
        json!({"shell-default-timeout-seconds": 5, "shell-max-timeout-seconds": 5}),
        &["--max-shell-output", "2048"],
        &[
            "echo started; sleep 60; echo late >> /workspace/effects",
            "head -c 100000 /dev/zero | tr '\\0' x",
        ],
    );
    println!("tool results: {results:?}");
    assert!(
        results[0].contains("timed out after 5000 ms"),
        "{results:?}"
    );
    assert!(results[1].len() <= 2048 + 256, "{}", results[1].len());
    assert!(results[1].contains("xxxx"));
    assert_eq!(env.guest("cat /workspace/effects 2>/dev/null"), "");
    assert!(!env.processes().contains("sleep 60"));
}

/// The turn deadline cancels the running shell and confirms termination, so
/// the environment stays usable without `stop`.
fn deadline(runtime: &'static str) {
    let Some(env) = Environment::new(runtime, "deadline") else {
        return;
    };
    let (turn, _listener) = env.turn(
        "deadline",
        json!({}),
        &["--turn-time", "30s"],
        &["echo once >> /workspace/effects; sleep 90; echo late >> /workspace/effects"],
    );
    let started = Instant::now();
    let out = turn.finish();
    assert_eq!(code_of(&out), (Some(6), "turn-time-exhausted".into()));
    assert!(started.elapsed() < Duration::from_secs(80));
    let processes = env.processes();
    println!("top after deadline:\n{processes}");
    assert!(!processes.contains("sleep 90"));
    assert!(!processes.contains("llxprt-code-rs-tools"));
    assert!(!env.marker(), "confirmed cancel clears the marker");
    assert_eq!(env.guest("cat /workspace/effects"), "once\n");
    completed_turn(&env, "after-deadline", json!({}), &[], &["true"]);
}

/// SIGTERM to the live host: the shell really stops, the environment is
/// quarantined until `stop`, and nothing runs twice.
fn sigterm(runtime: &'static str) {
    let Some(env) = Environment::new(runtime, "sigterm") else {
        return;
    };
    let (turn, _listener) = env.turn(
        "sigterm",
        json!({}),
        &[],
        &[
            "echo once >> /workspace/effects; sleep 90; echo late >> /workspace/effects",
            "echo queued >> /workspace/effects",
        ],
    );
    wait_for("the marker append", || {
        env.guest("cat /workspace/effects 2>/dev/null") == "once\n"
    });
    wait_for("the sleeping child", || {
        env.processes().contains("sleep 90")
    });
    println!("top before SIGTERM:\n{}", env.processes());

    let (busy, _unused) = env.turn("competitor", json!({}), &[], &[]);
    assert_eq!(code_of(&busy.finish()), (Some(3), "container-busy".into()));
    assert!(!manage(&["stop", &env.name]).status.success());

    // SAFETY: signals the child this test owns.
    assert_eq!(unsafe { libc::kill(turn.pid(), libc::SIGTERM) }, 0);
    let out = turn.finish();
    assert_eq!(out.status.code(), Some(143), "{:?}", out.status.signal());
    assert!(out.stdout.is_empty());
    wait_for("the guest processes to exit", || {
        let processes = env.processes();
        !processes.contains("sleep 90") && !processes.contains("llxprt-code-rs-tools")
    });
    println!("top after SIGTERM:\n{}", env.processes());
    assert!(env.marker(), "host loss keeps the marker");

    let transcript = Command::new(env!("CARGO_BIN_EXE_llxprt-code-rs"))
        .env_clear()
        .env("LLXPRT_CONFIG_HOME", env.config.path())
        .args(["transcript", "--session", "sigterm", "--json"])
        .output()
        .unwrap();
    let transcript: Value = serde_json::from_slice(&transcript.stdout).unwrap();
    println!("transcript: {transcript}");
    assert_eq!(transcript["turns"][0]["lifecycle"], "interrupted");
    let unmatched = &transcript["turns"][0]["cancellation"]["tools"];
    assert_eq!(unmatched.as_array().unwrap().len(), 2, "{unmatched}");

    // The helper releases the lease once its cleanup ends.
    let mut refusal = (None, String::new());
    wait_for("the helper to release the lease", || {
        let (next, _unused) = env.turn("refused", json!({}), &[], &[]);
        refusal = code_of(&next.finish());
        refusal.1 != "container-busy"
    });
    assert_eq!(refusal, (Some(3), "container-quarantined".into()));
    assert!(!manage(&["clean", &env.name, "--yes"]).status.success());

    manage_ok(&["stop", &env.name]);
    assert!(!env.marker(), "a verified stop clears quarantine");
    manage_ok(&["start", &env.name]);
    assert_eq!(env.guest("cat /workspace/effects"), "once\n");
    completed_turn(&env, "after-stop", json!({}), &[], &["true"]);
}

#[test]
fn docker_per_call_bounds() {
    per_call_bounds("docker");
}

#[test]
fn podman_per_call_bounds() {
    per_call_bounds("podman");
}

#[test]
fn docker_turn_deadline_cancels_the_shell() {
    deadline("docker");
}

#[test]
fn podman_turn_deadline_cancels_the_shell() {
    deadline("podman");
}

#[test]
fn docker_sigterm_terminates_and_quarantines() {
    sigterm("docker");
}

#[test]
fn podman_sigterm_terminates_and_quarantines() {
    sigterm("podman");
}
