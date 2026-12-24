//! Background turn process lifecycle and event forwarding.

use super::{
    parse_event, BoundedSink, BridgeMsg, ProcessOutcome, TurnHandle, TurnRequest, UiReply,
    FINAL_CAP,
};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{mpsc, Arc, Mutex};

/// Spawn a `turn.run` on a background thread. Stderr lines become
/// `BridgeMsg::Event`s as they arrive; the final outcome becomes
/// `BridgeMsg::Done`. Returns the handle used for cancellation.
/// The handle is registered in `handles` by request id.
pub fn spawn_turn(
    worker: PathBuf,
    request: TurnRequest,
    tx: mpsc::Sender<BridgeMsg>,
    handles: Arc<Mutex<BTreeMap<String, Arc<TurnHandle>>>>,
) -> std::io::Result<()> {
    let request_id = request.id.clone();
    let child = Command::new(&worker)
        .args(["ui", "--api-version", "1"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let handle = Arc::new(TurnHandle {
        child: Arc::new(Mutex::new(child)),
        request_id: request_id.clone(),
    });
    handles
        .lock()
        .map_err(|_| std::io::Error::other("handles poisoned"))?
        .insert(request_id.clone(), handle.clone());
    let child = handle.child.clone();
    std::thread::spawn(move || {
        let (stdin, stdout, stderr) = {
            let mut guard = match child.lock() {
                Ok(g) => g,
                Err(_) => return,
            };
            (guard.stdin.take(), guard.stdout.take(), guard.stderr.take())
        };
        let Some(mut stdin) = stdin else { return };
        let Some(stdout) = stdout else { return };
        let Some(stderr) = stderr else { return };
        let request = request.clone();
        let writer = std::thread::spawn(move || {
            let mut bytes = serde_json::to_vec(&request).unwrap_or_default();
            bytes.push(b'\n');
            let _ = stdin.write_all(&bytes);
            let _ = stdin.flush();
            drop(stdin);
        });
        let stderr_rid = request_id.clone();
        let stderr_tx = tx.clone();
        let stderr_handle =
            std::thread::spawn(move || capture_stderr(stderr, stderr_tx, stderr_rid));
        let stdout_handle = std::thread::spawn(move || capture_stdout(stdout));
        let _ = writer.join();
        let (stdout_dropped, stdout_bytes) = stdout_handle.join().unwrap_or_default();
        let sink = stderr_handle.join().unwrap_or_else(|_| BoundedSink::new(1));
        let stderr_dropped = sink.dropped();
        let stderr_bytes = sink.into_bytes();
        let status = {
            let mut guard = match child.lock() {
                Ok(g) => g,
                Err(_) => return,
            };
            match guard.wait() {
                Ok(s) => s,
                Err(_) => return,
            }
        };
        let reply = last_reply(&stdout_bytes);
        let _ = tx.send(BridgeMsg::Done {
            request_id: request_id.clone(),
            outcome: ProcessOutcome {
                status,
                reply,
                stderr_bytes,
                stderr_dropped,
                stdout_dropped,
                stdout_error: None,
            },
        });
        if let Ok(mut map) = handles.lock() {
            map.remove(&request_id);
        }
    });
    Ok(())
}

/// Confirm completion only when reply identity, terminal result, and
/// process status agree. Disagreements remain typed outcomes.
pub fn confirm_turn(
    expected_id: &str,
    expected_session: Option<&str>,
    outcome: &ProcessOutcome,
) -> super::TurnOutcome {
    use super::{TurnOutcome, UiError};

    let exit = outcome.exit_code();
    let Some(reply) = &outcome.reply else {
        return TurnOutcome::Uncertain {
            code: "no_reply".into(),
            message: format!("worker produced no reply (exit {exit})"),
            exit,
        };
    };
    if reply.id != expected_id {
        return TurnOutcome::Uncertain {
            code: "id_mismatch".into(),
            message: format!(
                "reply id {:?} does not match request id {expected_id:?}",
                reply.id
            ),
            exit,
        };
    }
    if !reply.ok {
        let err = reply.error.clone().unwrap_or(UiError {
            code: "unknown".into(),
            message: "worker failed".into(),
            retryable: false,
            exit: None,
        });
        let reply_exit = err.exit.unwrap_or(exit);
        if reply_exit != exit {
            return TurnOutcome::Uncertain {
                code: "exit_mismatch".into(),
                message: format!(
                    "typed error exit {reply_exit} disagrees with process exit {exit}"
                ),
                exit,
            };
        }
        return TurnOutcome::Rejected {
            code: err.code,
            message: err.message,
            retryable: err.retryable,
            exit,
        };
    }
    if exit != 0 {
        return TurnOutcome::Uncertain {
            code: "exit_mismatch".into(),
            message: format!("ok reply with nonzero process exit {exit}"),
            exit,
        };
    }
    match reply.turn_result() {
        Ok(result) => match validate_identity(&result, expected_session, exit) {
            Ok(()) => TurnOutcome::Completed(result),
            Err(outcome) => *outcome,
        },
        Err(message) => TurnOutcome::Uncertain {
            code: "bad_reply".into(),
            message,
            exit,
        },
    }
}

fn validate_identity(
    result: &super::TurnResult,
    expected_session: Option<&str>,
    exit: i32,
) -> Result<(), Box<super::TurnOutcome>> {
    use super::TurnOutcome;

    if result.session_id.is_none() || result.branch_id.is_none() {
        return Err(Box::new(TurnOutcome::Uncertain {
            code: "missing_identity".into(),
            message: "success reply lacks session_id or branch_id".into(),
            exit,
        }));
    }
    if let Some(expected) = expected_session {
        if result.session_id.as_deref() != Some(expected) {
            return Err(Box::new(TurnOutcome::Uncertain {
                code: "session_mismatch".into(),
                message: format!(
                    "reply session {:?} does not match expected {expected:?}",
                    result.session_id
                ),
                exit,
            }));
        }
    }
    Ok(())
}

fn capture_stderr(
    stderr: impl Read,
    tx: mpsc::Sender<BridgeMsg>,
    request_id: String,
) -> BoundedSink {
    let mut sink = BoundedSink::new(16 * 1024 * 1024);
    let mut reader = BufReader::new(stderr);
    let mut line = Vec::new();
    loop {
        line.clear();
        match reader.read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                let raw = line.strip_suffix(b"\n").unwrap_or(&line);
                let text = String::from_utf8_lossy(raw).trim().to_string();
                if !text.is_empty() {
                    let _ = tx.send(BridgeMsg::Event {
                        request_id: request_id.clone(),
                        event: parse_event(&text),
                    });
                }
                sink.push_line(raw);
            }
        }
    }
    sink
}

fn capture_stdout(stdout: impl Read) -> (usize, Vec<u8>) {
    let mut sink = BoundedSink::new(FINAL_CAP);
    let mut reader = BufReader::new(stdout);
    let mut line = Vec::new();
    loop {
        line.clear();
        match reader.read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => sink.push_line(line.strip_suffix(b"\n").unwrap_or(&line)),
        }
    }
    (sink.dropped(), sink.into_bytes())
}

fn last_reply(stdout: &[u8]) -> Option<UiReply> {
    stdout
        .split(|b| *b == b'\n')
        .rev()
        .map(|line| line.trim_ascii())
        .find(|line| !line.is_empty())
        .and_then(|line| serde_json::from_slice::<UiReply>(line).ok())
}
