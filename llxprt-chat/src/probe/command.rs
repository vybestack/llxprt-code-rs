//! Bounded, cancellable child processes for read-only observations.

use std::io::{Read, Write};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::Arc;
use std::time::{Duration, Instant};

const STDERR_CAP: usize = 4096;
const POLL: Duration = Duration::from_millis(2);

/// Shared request to abandon a read whose result is no longer wanted.
#[derive(Debug, Clone, Default)]
pub struct Cancel(Arc<AtomicBool>);

impl Cancel {
    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ProbeError {
    #[error("{program}: {source}")]
    Io {
        program: String,
        source: std::io::Error,
    },
    #[error("{0} timed out")]
    Timeout(String),
    #[error("{0} output exceeds its limit")]
    Overflow(String),
    #[error("cancelled")]
    Cancelled,
}

#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub timeout: Duration,
    pub bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(5),
            bytes: 4 * 1024 * 1024,
        }
    }
}

#[derive(Debug)]
pub struct Output {
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: String,
}

/// Keep at most `cap` bytes plus one, and drain the rest so the child
/// never blocks on a full pipe.
fn capture(mut pipe: impl Read + Send + 'static, cap: usize) -> Receiver<Vec<u8>> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let read = pipe.by_ref().take(cap as u64 + 1).read_to_end(&mut bytes);
        if read.is_ok() && std::io::copy(&mut pipe, &mut std::io::sink()).is_ok() {
            // A closed receiver means the caller already gave up.
            let _ = tx.send(bytes);
        }
    });
    rx
}

/// Run `command` to completion within `limits`. A killed or partial
/// run is an error, never a shortened result.
pub fn run(
    mut command: Command,
    input: Option<Vec<u8>>,
    limits: Limits,
    cancel: &Cancel,
) -> Result<Output, ProbeError> {
    let program = command.get_program().to_string_lossy().into_owned();
    let io = |source| ProbeError::Io {
        program: program.clone(),
        source,
    };
    if cancel.is_cancelled() {
        return Err(ProbeError::Cancelled);
    }
    let stdin = if input.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    };
    let mut child = command
        .stdin(stdin)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(io)?;
    if let (Some(mut pipe), Some(bytes)) = (child.stdin.take(), input) {
        // A child that exits early reports through its status.
        std::thread::spawn(move || pipe.write_all(&bytes));
    }
    let stdout = child.stdout.take().map(|p| capture(p, limits.bytes));
    let stderr = child.stderr.take().map(|p| capture(p, STDERR_CAP));
    let deadline = Instant::now() + limits.timeout;
    let status = loop {
        if let Some(status) = child.try_wait().map_err(io)? {
            break status;
        }
        let failure = if cancel.is_cancelled() {
            Some(ProbeError::Cancelled)
        } else if Instant::now() >= deadline {
            Some(ProbeError::Timeout(program.clone()))
        } else {
            None
        };
        if let Some(failure) = failure {
            child.kill().map_err(io)?;
            child.wait().map_err(io)?;
            return Err(failure);
        }
        std::thread::sleep(POLL);
    };
    let collect = |rx: Option<Receiver<Vec<u8>>>| -> Result<Vec<u8>, ProbeError> {
        let Some(rx) = rx else {
            return Ok(Vec::new());
        };
        let left = deadline.saturating_duration_since(Instant::now());
        rx.recv_timeout(left).map_err(|error| match error {
            RecvTimeoutError::Timeout => ProbeError::Timeout(program.clone()),
            RecvTimeoutError::Disconnected => io(std::io::Error::other("output could not be read")),
        })
    };
    let stdout = collect(stdout)?;
    if stdout.len() > limits.bytes {
        return Err(ProbeError::Overflow(program.clone()));
    }
    let stderr = String::from_utf8_lossy(&collect(stderr)?)
        .trim()
        .to_string();
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}
