use std::io::{Read, Write};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use llxprt_tool_wire::PROTOCOL_VERSION;
use serde_json::{json, Value};

const WORKER: &str = env!("CARGO_BIN_EXE_llxprt-code-rs-tools");

fn write_frame<W: Write>(writer: &mut W, frame: &Value) {
    let bytes = serde_json::to_vec(frame).expect("serialize frame");
    writer
        .write_all(&(bytes.len() as u32).to_be_bytes())
        .and_then(|_| writer.write_all(&bytes))
        .and_then(|_| writer.flush())
        .expect("write frame");
}

fn read_frame<R: Read>(reader: &mut R) -> Value {
    let mut length = [0; 4];
    reader.read_exact(&mut length).expect("read frame length");
    let mut payload = vec![0; u32::from_be_bytes(length) as usize];
    reader.read_exact(&mut payload).expect("read frame payload");
    serde_json::from_slice(&payload).expect("parse frame")
}

fn call_frame(id: u64, name: &str) -> Value {
    json!({"v": PROTOCOL_VERSION, "kind": "call", "id": id, "name": name, "result_cap": 4096})
}

fn args_frame(id: u64, args: Value) -> Value {
    json!({"v": PROTOCOL_VERSION, "kind": "args", "id": id, "seq": 0, "data": args.to_string()})
}

struct Worker {
    child: Child,
    stdin: std::process::ChildStdin,
    stdout: std::process::ChildStdout,
}

impl Worker {
    fn spawn(root: &std::path::Path) -> Self {
        let mut child = Command::new(WORKER)
            .args([
                "--root",
                root.to_str().expect("utf8 temp path"),
                "--build",
                "queued-cancel-test",
                "--allow-shell",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn worker");
        let mut stdin = child.stdin.take().expect("worker stdin");
        let stdout = child.stdout.take().expect("worker stdout");
        write_frame(
            &mut stdin,
            &json!({"v": PROTOCOL_VERSION, "kind": "hello", "id": 0, "build": "queued-cancel-test"}),
        );
        let mut worker = Self {
            child,
            stdin,
            stdout,
        };
        assert_eq!(read_frame(&mut worker.stdout)["kind"], "ready");
        worker
    }
}

#[test]
fn cancel_open_queued_call_before_its_end_prevents_side_effect() {
    let root = tempfile::tempdir().expect("workspace");
    let pid_file = root.path().join("active.pid");
    let side_effect = root.path().join("queued-effect");
    let mut worker = Worker::spawn(root.path());

    // Both calls are opened before ID 1's End starts execution.
    write_frame(&mut worker.stdin, &call_frame(1, "run_shell_command"));
    write_frame(
        &mut worker.stdin,
        &args_frame(
            1,
            json!({"command": format!("echo $$ > '{}'; exec sleep 30", pid_file.display())}),
        ),
    );
    write_frame(&mut worker.stdin, &call_frame(2, "run_shell_command"));
    write_frame(
        &mut worker.stdin,
        &args_frame(
            2,
            json!({"command": format!("echo ran > '{}'", side_effect.display())}),
        ),
    );
    write_frame(
        &mut worker.stdin,
        &json!({"v": PROTOCOL_VERSION, "kind": "end", "id": 1}),
    );

    let deadline = Instant::now() + Duration::from_secs(10);
    while !pid_file.exists() {
        assert!(Instant::now() < deadline, "active shell did not start");
        std::thread::sleep(Duration::from_millis(10));
    }

    write_frame(
        &mut worker.stdin,
        &json!({"v": PROTOCOL_VERSION, "kind": "end", "id": 2}),
    );
    write_frame(
        &mut worker.stdin,
        &json!({"v": PROTOCOL_VERSION, "kind": "cancel", "id": 2}),
    );
    write_frame(
        &mut worker.stdin,
        &json!({"v": PROTOCOL_VERSION, "kind": "cancel", "id": 1}),
    );

    let active_cancel = read_frame(&mut worker.stdout);
    assert_eq!(active_cancel["kind"], "cancelled");
    assert_eq!(active_cancel["id"], 1);
    let queued_cancel = read_frame(&mut worker.stdout);
    assert_eq!(queued_cancel["kind"], "cancelled");
    assert_eq!(queued_cancel["id"], 2);
    assert!(!side_effect.exists(), "cancelled queued tool ran");
    write_frame(
        &mut worker.stdin,
        &json!({"v": PROTOCOL_VERSION, "kind": "close", "id": 0}),
    );
    assert_eq!(read_frame(&mut worker.stdout)["kind"], "closed");
    drop(worker.stdin);
    assert!(worker.child.wait().expect("worker exit").success());
}
