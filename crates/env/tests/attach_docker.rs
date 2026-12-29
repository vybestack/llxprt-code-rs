//! Opt-in Docker and Podman integration tests for helper-side attach.
//!
//! Gated on `LLXPRT_ATTACH_DOCKER_TESTS=1` and
//! `LLXPRT_ATTACH_PODMAN_TESTS=1`; requires `LLXPRT_WORKER_BIN`
//! naming a Linux worker. It creates one disposable environment in a
//! temporary registry with the real `llxprt-env`, drives the real worker
//! through `attach`, and removes exactly that environment.

use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::Duration;

const HELPER: &str = env!("CARGO_BIN_EXE_llxprt-env");

fn manage(registry: &Path, args: &[&str]) -> Output {
    Command::new(HELPER)
        .args(args)
        .env("LLXPRT_ENV_DIR", registry)
        .output()
        .expect("run llxprt-env")
}

fn manage_ok(registry: &Path, args: &[&str]) {
    let out = manage(registry, args);
    assert!(
        out.status.success(),
        "llxprt-env {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The disposable environment; removed even when an assertion fails.
struct Environment {
    registry: PathBuf,
    name: String,
}

impl Drop for Environment {
    fn drop(&mut self) {
        let _ = manage(&self.registry, &["stop", &self.name]);
        let _ = manage(&self.registry, &["clean", &self.name, "--yes"]);
    }
}

fn lock(registry: &Path, name: &str) -> std::fs::File {
    let file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(registry.join(format!("{name}.lease")))
        .unwrap();
    // SAFETY: flock on an owned descriptor.
    let locked = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    assert_eq!(locked, 0, "lease must be free");
    file
}

fn spawn_attach(env: &Environment, lease: &std::fs::File) -> (Child, UnixStream) {
    let (helper_side, agent_side) = UnixStream::pair().unwrap();
    let control_fd = helper_side.as_raw_fd();
    let lease_fd = lease.as_raw_fd();
    let mut command = Command::new(HELPER);
    command
        .args(["attach", &env.name])
        .env("LLXPRT_ENV_DIR", &env.registry)
        .env("LLXPRT_ENV_CONTROL_FD", control_fd.to_string())
        .env("LLXPRT_ENV_LEASE_FD", lease_fd.to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // SAFETY: fcntl is async-signal-safe; both descriptors outlive spawn.
    unsafe {
        command.pre_exec(move || {
            for fd in [control_fd, lease_fd] {
                if libc::fcntl(fd, libc::F_SETFD, 0) != 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    let child = command.spawn().expect("spawn llxprt-env attach");
    agent_side
        .set_read_timeout(Some(Duration::from_secs(60)))
        .unwrap();
    (child, agent_side)
}

fn read_frame(reader: &mut impl Read) -> serde_json::Value {
    let mut prefix = [0u8; 4];
    reader.read_exact(&mut prefix).expect("frame prefix");
    let mut payload = vec![0u8; u32::from_be_bytes(prefix) as usize];
    reader.read_exact(&mut payload).expect("frame payload");
    serde_json::from_slice(&payload).expect("frame JSON")
}

fn write_frame(writer: &mut impl Write, frame: serde_json::Value) {
    let payload = serde_json::to_vec(&frame).unwrap();
    writer
        .write_all(&(payload.len() as u32).to_be_bytes())
        .unwrap();
    writer.write_all(&payload).unwrap();
    writer.flush().unwrap();
}

/// One tool call, returning the worker's success bit and result text.
fn call(
    input: &mut impl Write,
    output: &mut impl Read,
    name: &str,
    args: serde_json::Value,
) -> (bool, String) {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    write_frame(
        input,
        serde_json::json!({"v":llxprt_tool_wire::PROTOCOL_VERSION,"kind":"call","id":id,"name":name,"result_cap":8192}),
    );
    write_frame(
        input,
        serde_json::json!({"v":llxprt_tool_wire::PROTOCOL_VERSION,"kind":"args","id":id,"seq":0,"data":args.to_string()}),
    );
    write_frame(
        input,
        serde_json::json!({"v":llxprt_tool_wire::PROTOCOL_VERSION,"kind":"end","id":id}),
    );
    let result = read_frame(output);
    assert_eq!(result["kind"], "result");
    let mut text = String::new();
    loop {
        let frame = read_frame(output);
        match frame["kind"].as_str() {
            Some("data") => text.push_str(frame["data"].as_str().unwrap()),
            Some("end") => return (result["ok"] == true, text),
            other => panic!("unexpected frame kind {other:?}"),
        }
    }
}

#[test]
fn docker_attach_rejects_limit_drift_and_unsafe_bind_changes() {
    attach_preflight("docker");
}

#[test]
fn podman_attach_rejects_limit_drift_and_unsafe_bind_changes() {
    attach_preflight("podman");
}

fn attach_preflight(runtime: &str) {
    let flag = format!("LLXPRT_ATTACH_{}_TESTS", runtime.to_ascii_uppercase());
    if std::env::var_os(flag).is_none_or(|v| v != "1") {
        return;
    }
    let scratch = tempfile::tempdir().unwrap();
    let scratch_root = scratch.path().canonicalize().unwrap();
    let env = Environment {
        registry: scratch_root.join("llxprt-env"),
        name: format!("i462-preflight-{runtime}-{}", std::process::id()),
    };
    let bind = scratch_root.join("workspace");
    std::fs::create_dir(&bind).unwrap();
    manage_ok(
        &env.registry,
        &[
            "create",
            &env.name,
            "--runtime",
            runtime,
            "--grant",
            "list_directory",
            "--mount",
            &format!("{}:/workspace", bind.display()),
        ],
    );
    manage_ok(&env.registry, &["start", &env.name]);
    let id = serde_json::from_slice::<serde_json::Value>(
        &std::fs::read(env.registry.join(format!("{}.json", env.name))).unwrap(),
    )
    .unwrap()["container_id"]
        .as_str()
        .unwrap()
        .to_string();

    let socket_path = scratch.path().join("socket");
    let socket = std::os::unix::net::UnixListener::bind(&socket_path).unwrap();
    drop(socket);
    std::fs::rename(socket_path, bind.join("unsafe.sock")).unwrap();
    let lease = lock(&env.registry, &env.name);
    let (mut helper, control) = spawn_attach(&env, &lease);
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while helper.try_wait().unwrap().is_none() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    let rejected_before_exec = helper.try_wait().unwrap().is_some();
    if !rejected_before_exec {
        helper.kill().unwrap();
    }
    let refused = helper.wait_with_output().unwrap();
    drop(control);
    assert!(rejected_before_exec, "attach accepted a newly added socket");
    assert!(
        !refused.status.success(),
        "attach accepted a newly added socket"
    );
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("socket"),
        "{}",
        String::from_utf8_lossy(&refused.stderr)
    );
    drop(lease);
    std::fs::remove_file(bind.join("unsafe.sock")).unwrap();

    let update = Command::new(runtime)
        .args(["update", "--memory=2g", "--memory-swap=2g", &id])
        .status()
        .unwrap();
    assert!(update.success(), "runtime limit update failed");
    let lease = lock(&env.registry, &env.name);
    let (helper, control) = spawn_attach(&env, &lease);
    let refused = helper.wait_with_output().unwrap();
    drop(control);
    assert!(!refused.status.success(), "attach accepted limit drift");
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("Memory"),
        "{}",
        String::from_utf8_lossy(&refused.stderr)
    );
    drop(lease);
    manage_ok(&env.registry, &["stop", &env.name]);
}

#[test]
fn docker_attach_runs_the_real_worker_and_tracks_termination() {
    attach_journey("docker");
}

#[test]
fn podman_attach_runs_the_real_worker_and_tracks_termination() {
    attach_journey("podman");
}

fn attach_journey(runtime: &str) {
    let flag = format!("LLXPRT_ATTACH_{}_TESTS", runtime.to_ascii_uppercase());
    if std::env::var_os(flag).is_none_or(|v| v != "1") {
        return;
    }
    let scratch = tempfile::tempdir().unwrap();
    let env = Environment {
        registry: scratch.path().join("llxprt-env"),
        name: format!("i466-att-{runtime}-{}", std::process::id()),
    };
    manage_ok(
        &env.registry,
        &[
            "create",
            &env.name,
            "--runtime",
            runtime,
            "--grant",
            "read_file",
            "--grant",
            "write_file",
        ],
    );
    manage_ok(&env.registry, &["start", &env.name]);
    let record: serde_json::Value = serde_json::from_slice(
        &std::fs::read(env.registry.join(format!("{}.json", env.name))).unwrap(),
    )
    .unwrap();
    let marker = env.registry.join(format!("{}.active", env.name));

    // Two turns against one environment: each uses a fresh worker.
    for turn in 0..2 {
        let lease = lock(&env.registry, &env.name);
        let (mut helper, mut control) = spawn_attach(&env, &lease);
        let ready = read_frame(&mut control);
        assert_eq!(ready["kind"], "attach-ready", "turn {turn}");
        assert_eq!(ready["generation"], record["generation"]);
        assert!(marker.exists(), "marker precedes execution");
        let mut input = helper.stdin.take().unwrap();
        let mut output = helper.stdout.take().unwrap();
        write_frame(
            &mut input,
            serde_json::json!({"v":llxprt_tool_wire::PROTOCOL_VERSION,"kind":"hello","id":0,"build":record["worker_build"]}),
        );
        assert_eq!(read_frame(&mut output)["kind"], "ready");
        // The second worker reads what the first one wrote.
        if turn == 0 {
            let args = serde_json::json!({"path": "note", "content": "blue"});
            let (ok, text) = call(&mut input, &mut output, "write_file", args);
            assert!(ok, "{text}");
        }
        let args = serde_json::json!({"path": "note"});
        let (ok, text) = call(&mut input, &mut output, "read_file", args);
        assert!(ok && text.contains("blue"), "turn {turn}: {text}");
        write_frame(
            &mut input,
            serde_json::json!({"v":llxprt_tool_wire::PROTOCOL_VERSION,"kind":"close","id":0}),
        );
        assert_eq!(read_frame(&mut output)["kind"], "closed");
        // Termination evidence arrives while the host still holds both pipes.
        assert_eq!(read_frame(&mut control)["kind"], "terminated");
        assert!(helper.wait().unwrap().success());
        assert!(!marker.exists(), "verified close clears the marker");
    }

    // Losing the host mid-turn quarantines the environment until `stop`.
    let lease = lock(&env.registry, &env.name);
    let (mut helper, mut control) = spawn_attach(&env, &lease);
    assert_eq!(read_frame(&mut control)["kind"], "attach-ready");
    drop(control);
    drop(helper.stdin.take());
    assert!(!helper.wait().unwrap().success());
    assert!(marker.exists(), "host loss keeps the marker");

    let (helper, _control) = spawn_attach(&env, &lease);
    let refused = helper.wait_with_output().unwrap();
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("container-quarantined"));

    drop(lease);
    manage_ok(&env.registry, &["stop", &env.name]);
    assert!(!marker.exists(), "a verified stop clears quarantine");
    manage_ok(&env.registry, &["clean", &env.name]);
    manage_ok(&env.registry, &["clean", &env.name, "--yes"]);
}
