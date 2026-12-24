//! The real worker and a real shell: per-call bounds, `cancel` and host loss.

use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use llxprt_tool_wire::{read_frame, write_frame, Frame, Kind};
use serde_json::{json, Value};

struct Worker {
    child: Child,
    input: Option<ChildStdin>,
    output: ChildStdout,
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn frame(kind: Kind, id: u64, fields: Value) -> Frame {
    let Value::Object(fields) = fields else {
        panic!("fields must be an object");
    };
    Frame::new(kind, id, fields)
}

impl Worker {
    fn start(root: &Path) -> Worker {
        let mut child = Command::new(env!("CARGO_BIN_EXE_llxprt-code-rs-tools"))
            .args(["--build", "stop-test", "--allow-shell", "--root"])
            .arg(root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let input = child.stdin.take();
        let output = child.stdout.take().unwrap();
        let mut worker = Worker {
            child,
            input,
            output,
        };
        worker.send(Kind::Hello, 0, json!({"build": "stop-test"}));
        assert_eq!(worker.receive().kind, Kind::Ready);
        worker
    }

    fn send(&mut self, kind: Kind, id: u64, fields: Value) {
        write_frame(self.input.as_mut().unwrap(), &frame(kind, id, fields)).unwrap();
    }

    fn receive(&mut self) -> Frame {
        read_frame(&mut self.output).unwrap()
    }

    fn shell(&mut self, id: u64, command: &str, bounds: Value) {
        let mut call = json!({"name": "run_shell_command", "result_cap": 8192});
        call.as_object_mut()
            .unwrap()
            .extend(bounds.as_object().unwrap().clone());
        self.send(Kind::Call, id, call);
        let args = json!({"command": command}).to_string();
        self.send(Kind::Args, id, json!({"seq": 0, "data": args}));
        self.send(Kind::End, id, json!({}));
    }

    fn result(&mut self, id: u64) -> (bool, String) {
        let header = self.receive();
        assert_eq!((header.kind, header.id), (Kind::Result, id));
        let mut text = String::new();
        loop {
            let reply = self.receive();
            match reply.kind {
                Kind::Data => text.push_str(reply.field("data").unwrap().as_str().unwrap()),
                Kind::End => return (header.field("ok") == Some(&json!(true)), text),
                other => panic!("unexpected {other}"),
            }
        }
    }

    fn close(mut self) {
        self.send(Kind::Close, 0, json!({}));
        assert_eq!(self.receive().kind, Kind::Closed);
        assert!(self.exit().success());
    }

    fn exit(&mut self) -> ExitStatus {
        let until = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            assert!(Instant::now() < until, "worker did not exit");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

/// The pid of the sleeping grandchild, once the command has started it.
fn sleeper(root: &Path) -> String {
    let until = Instant::now() + Duration::from_secs(30);
    loop {
        match std::fs::read_to_string(root.join("pid")) {
            Ok(pid) if pid.ends_with('\n') => return pid.trim().to_string(),
            _ => assert!(Instant::now() < until, "shell never started"),
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn assert_gone(pid: &str) {
    let until = Instant::now() + Duration::from_secs(30);
    while Command::new("kill")
        .args(["-0", pid])
        .stderr(Stdio::null())
        .status()
        .unwrap()
        .success()
    {
        assert!(Instant::now() < until, "shell child {pid} survived");
        std::thread::sleep(Duration::from_millis(10));
    }
}

const SLEEP: &str = "sleep 60 & echo $! > pid; wait; echo late > late";

#[test]
fn cancel_kills_the_running_shell_and_the_worker_stays_usable() {
    let root = tempfile::tempdir().unwrap();
    let mut worker = Worker::start(root.path());
    worker.shell(1, SLEEP, json!({}));
    let pid = sleeper(root.path());
    worker.send(Kind::Cancel, 1, json!({}));
    let reply = worker.receive();
    assert_eq!((reply.kind, reply.id), (Kind::Cancelled, 1));
    assert_gone(&pid);
    assert!(!root.path().join("late").exists());
    worker.shell(2, "echo next", json!({}));
    assert_eq!(worker.result(2), (true, "next".to_string()));
    // A cancel that lost the race to its result is not an error.
    worker.send(Kind::Cancel, 2, json!({}));
    worker.close();
}

#[test]
fn losing_the_host_kills_the_running_shell() {
    let root = tempfile::tempdir().unwrap();
    let mut worker = Worker::start(root.path());
    worker.shell(1, SLEEP, json!({}));
    let pid = sleeper(root.path());
    drop(worker.input.take());
    assert!(!worker.exit().success());
    assert_gone(&pid);
    assert!(!root.path().join("late").exists());
}

#[test]
fn each_call_applies_its_own_shell_bounds() {
    let root = tempfile::tempdir().unwrap();
    let mut worker = Worker::start(root.path());
    let bounds = |cap: u64, millis: u64| {
        json!({"output_cap": 8192, "shell_cap": cap, "digest_floor": 1024,
               "shell_timeout_ms": millis, "shell_timeout_max_ms": millis})
    };
    worker.shell(1, "echo started; sleep 60", bounds(8192, 500));
    let (ok, text) = worker.result(1);
    assert!(!ok && text.contains("timed out after 500 ms"), "{text}");
    worker.shell(2, "head -c 4000 /dev/zero | tr '\\0' x", bounds(64, 30_000));
    let (ok, text) = worker.result(2);
    assert!(ok && text.len() <= 64, "{text}");
    worker.close();
}
