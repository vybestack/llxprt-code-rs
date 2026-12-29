use std::io::{Read, Write};
use std::process::{ChildStdin, ChildStdout, Command, Stdio};
use std::time::Duration;

use llxprt_tool_wire::PROTOCOL_VERSION;
use serde_json::{json, Value};

fn send(input: &mut ChildStdin, value: &Value) {
    let bytes = serde_json::to_vec(value).unwrap();
    input
        .write_all(&(bytes.len() as u32).to_be_bytes())
        .unwrap();
    input.write_all(&bytes).unwrap();
    input.flush().unwrap();
}

fn receive(output: &mut ChildStdout) -> Value {
    let mut prefix = [0; 4];
    output.read_exact(&mut prefix).unwrap();
    let mut payload = vec![0; u32::from_be_bytes(prefix) as usize];
    output.read_exact(&mut payload).unwrap();
    serde_json::from_slice(&payload).unwrap()
}

fn call(input: &mut ChildStdin, id: u64, args: &str, end: bool) {
    send(
        input,
        &json!({"v": PROTOCOL_VERSION, "kind": "call", "id": id,
               "name": "read_file", "result_cap": 5_000_000}),
    );
    send(
        input,
        &json!({"v": PROTOCOL_VERSION, "kind": "args", "id": id,
               "seq": 0, "data": args}),
    );
    if end {
        send(
            input,
            &json!({"v": PROTOCOL_VERSION, "kind": "end", "id": id}),
        );
    }
}

fn drain_result(output: &mut ChildStdout, id: u64) {
    let result = receive(output);
    assert_eq!(
        (result["kind"].as_str(), result["id"].as_u64()),
        (Some("result"), Some(id))
    );
    let mut bytes = 0;
    loop {
        let frame = receive(output);
        assert_eq!(frame["id"], id);
        match frame["kind"].as_str() {
            Some("data") => bytes += frame["data"].as_str().unwrap().len(),
            Some("end") => break,
            kind => panic!("unexpected result frame {kind:?}: {frame}"),
        }
    }
    assert!(
        bytes > 65_536,
        "fixture did not create pipe pressure: {bytes}"
    );
}

#[test]
fn cancellation_is_read_while_a_result_writer_is_backpressured() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("large"), "x".repeat(4_000_000)).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_llxprt-code-rs-tools"))
        .args([
            "--root",
            root.path().to_str().unwrap(),
            "--build",
            "pressure-test",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = child.stdout.take().unwrap();
    send(
        &mut input,
        &json!({"v": PROTOCOL_VERSION, "kind": "hello", "id": 0,
               "build": "pressure-test"}),
    );
    assert_eq!(receive(&mut output)["kind"], "ready");

    call(&mut input, 1, "{\"path\":\"large\"}", true);
    std::thread::sleep(Duration::from_millis(100));
    // Leave each args sequence open, then cancel it while id 1's output
    // exceeds the OS pipe capacity and the host is not reading stdout. More
    // than one channel batch proves input progress is independent of its size.
    for id in 2..=21 {
        call(&mut input, id, "{\"path\":\"large\"}", false);
        send(
            &mut input,
            &json!({"v": PROTOCOL_VERSION, "kind": "cancel", "id": id}),
        );
    }

    drain_result(&mut output, 1);
    for id in 2..=21 {
        let cancelled = receive(&mut output);
        assert_eq!(
            cancelled,
            json!({"v": PROTOCOL_VERSION, "kind": "cancelled", "id": id})
        );
    }
    assert!(std::fs::read_to_string(root.path().join("large"))
        .unwrap()
        .starts_with("x"));

    send(
        &mut input,
        &json!({"v": PROTOCOL_VERSION, "kind": "close", "id": 0}),
    );
    assert_eq!(receive(&mut output)["kind"], "closed");
    drop(input);
    assert!(child.wait().unwrap().success());
}

#[test]
fn attached_read_hint_caps_the_production_read_including_zero() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("note"), "x".repeat(4096)).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_llxprt-code-rs-tools"))
        .args([
            "--root",
            root.path().to_str().unwrap(),
            "--build",
            "read-hint-test",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = child.stdout.take().unwrap();
    send(
        &mut input,
        &json!({"v": PROTOCOL_VERSION, "kind": "hello", "id": 0,
                            "build": "read-hint-test"}),
    );
    assert_eq!(receive(&mut output)["kind"], "ready");

    for (id, hint) in [(1, 2048u64), (2, 0)] {
        send(
            &mut input,
            &json!({"v": PROTOCOL_VERSION, "kind": "call", "id": id,
                   "name": "read_file", "result_cap": 4096,
                   "output_cap": 4096, "shell_cap": 4096,
                   "digest_floor": 1024, "read_hint": hint}),
        );
        send(
            &mut input,
            &json!({"v": PROTOCOL_VERSION, "kind": "args", "id": id,
                   "seq": 0, "data": "{\"path\":\"note\"}"}),
        );
        send(
            &mut input,
            &json!({"v": PROTOCOL_VERSION, "kind": "end", "id": id}),
        );
        let result = receive(&mut output);
        assert_eq!(result["kind"], "result");
        let mut text = String::new();
        loop {
            let frame = receive(&mut output);
            match frame["kind"].as_str() {
                Some("data") => text.push_str(frame["data"].as_str().unwrap()),
                Some("end") => break,
                kind => panic!("unexpected read frame {kind:?}: {frame}"),
            }
        }
        assert!(
            text.len() <= hint as usize,
            "hint {hint} exceeded: {}",
            text.len()
        );
        assert!(result["ok"] == true || hint == 0, "read failed: {text}");
    }

    send(
        &mut input,
        &json!({"v": PROTOCOL_VERSION, "kind": "close", "id": 0}),
    );
    assert_eq!(receive(&mut output)["kind"], "closed");
    drop(input);
    assert!(child.wait().unwrap().success());
}

#[test]
fn active_cancel_is_processed_while_result_frames_are_backpressured() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("large"), "x".repeat(4_000_000)).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_llxprt-code-rs-tools"))
        .args([
            "--root",
            root.path().to_str().unwrap(),
            "--build",
            "active-pressure-test",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = child.stdout.take().unwrap();
    send(
        &mut input,
        &json!({"v": PROTOCOL_VERSION, "kind": "hello", "id": 0,
               "build": "active-pressure-test"}),
    );
    assert_eq!(receive(&mut output)["kind"], "ready");
    call(&mut input, 1, "{\"path\":\"large\"}", true);
    std::thread::sleep(Duration::from_millis(100));
    send(
        &mut input,
        &json!({"v": PROTOCOL_VERSION, "kind": "cancel", "id": 1}),
    );

    let result = receive(&mut output);
    assert_eq!(result["kind"], "result");
    loop {
        let frame = receive(&mut output);
        assert_eq!(frame["id"], 1);
        match frame["kind"].as_str() {
            Some("data") => {}
            Some("cancelled") => break,
            kind => panic!("expected cancelled terminal frame, got {kind:?}: {frame}"),
        }
    }
    drop(input);
    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn invalid_user_output_limits_reach_read_file_validation() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("note"), "content").unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_llxprt-code-rs-tools"))
        .args([
            "--root",
            root.path().to_str().unwrap(),
            "--build",
            "invalid-limit-test",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = child.stdout.take().unwrap();
    send(
        &mut input,
        &json!({"v": PROTOCOL_VERSION, "kind": "hello", "id": 0,
               "build": "invalid-limit-test"}),
    );
    assert_eq!(receive(&mut output)["kind"], "ready");

    for (id, invalid) in [(1, json!(-1)), (2, json!(1.5)), (3, json!("12"))] {
        send(
            &mut input,
            &json!({"v": PROTOCOL_VERSION, "kind": "call", "id": id,
                   "name": "read_file", "result_cap": 4096, "read_hint": 2048}),
        );
        send(
            &mut input,
            &json!({"v": PROTOCOL_VERSION, "kind": "args", "id": id, "seq": 0,
                   "data": serde_json::to_string(&json!({"path": "note", "max_output_bytes": invalid})).unwrap()}),
        );
        send(
            &mut input,
            &json!({"v": PROTOCOL_VERSION, "kind": "end", "id": id}),
        );
        let result = receive(&mut output);
        assert_eq!(result["id"], id);
        assert_eq!(
            result["ok"], false,
            "invalid user limit was overwritten: {invalid}"
        );
        loop {
            let frame = receive(&mut output);
            if frame["kind"] == "end" {
                break;
            }
            assert_eq!(frame["kind"], "data");
        }
    }

    send(
        &mut input,
        &json!({"v": PROTOCOL_VERSION, "kind": "close", "id": 0}),
    );
    assert_eq!(receive(&mut output)["kind"], "closed");
    drop(input);
    assert!(child.wait().unwrap().success());
}
