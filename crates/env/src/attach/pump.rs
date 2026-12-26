//! Data-pipe pump between the helper's stdio and the runtime exec
//! child.
//!
//! The helper's stdin/stdout are the worker data pipe; the runtime
//! child's stdin/stdout are the other end. Two threads copy bytes in
//! each direction without interpreting them (framing validation lives
//! in the host and the worker). A thread exits on EOF or error, which
//! propagates as pipe closure to the other side. Runtime child stderr
//! is drained and dropped, never merged into stdout.

use std::io::{self, Read, Write};
use std::process::Child;
use std::time::{Duration, Instant};

pub const PIPE_CHUNK: usize = 8192;

pub struct Pump {
    from_child: std::thread::JoinHandle<()>,
    stderr: std::thread::JoinHandle<()>,
}

impl Pump {
    pub fn start(
        child: &mut Child,
        stdin: Box<dyn Read + Send>,
        stdout: Box<dyn Write + Send>,
    ) -> io::Result<Pump> {
        let mut child_stdin = child.stdin.take().ok_or_else(|| {
            io::Error::new(io::ErrorKind::BrokenPipe, "runtime child has no stdin")
        })?;
        let mut child_stdout = child.stdout.take().ok_or_else(|| {
            io::Error::new(io::ErrorKind::BrokenPipe, "runtime child has no stdout")
        })?;
        let mut child_stderr = child.stderr.take().ok_or_else(|| {
            io::Error::new(io::ErrorKind::BrokenPipe, "runtime child has no stderr")
        })?;

        // Runtime diagnostics are drained and discarded, never relayed.
        let stderr = std::thread::spawn(move || {
            let _ = io::copy(&mut child_stderr, &mut io::sink());
        });

        // Ends with the process: the host keeps stdin open until teardown.
        std::thread::spawn(move || {
            let mut stdin = stdin;
            let mut buf = [0u8; PIPE_CHUNK];
            loop {
                match stdin.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if child_stdin.write_all(&buf[..n]).is_err() || child_stdin.flush().is_err()
                        {
                            break;
                        }
                    }
                }
            }
            // Dropping child_stdin closes the worker's stdin (EOF).
        });

        let from_child = std::thread::spawn(move || {
            let mut stdout = stdout;
            let mut buf = [0u8; PIPE_CHUNK];
            loop {
                match child_stdout.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if stdout.write_all(&buf[..n]).is_err() || stdout.flush().is_err() {
                            break;
                        }
                    }
                }
            }
            // Dropping child_stdout closes our stdout on helper exit.
        });

        Ok(Pump { from_child, stderr })
    }

    /// Wait until the child's output is fully relayed. Returns false if that
    /// does not happen within `timeout`.
    pub fn join_output(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        for handle in [&self.from_child, &self.stderr] {
            while !handle.is_finished() {
                if Instant::now() >= deadline {
                    return false;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};
    use std::sync::{Arc, Mutex as StdMutex};

    struct SharedWriter(Arc<StdMutex<Vec<u8>>>);

    impl Write for SharedWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn pumps_real_child_both_ways_without_relaying_stderr() {
        let mut child = Command::new("sh")
            .arg("-c")
            .arg("echo runtime-diagnostic >&2; cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let output = Arc::new(StdMutex::new(Vec::new()));
        let pump = Pump::start(
            &mut child,
            Box::new(io::Cursor::new(b"hello worker".to_vec())),
            Box::new(SharedWriter(Arc::clone(&output))),
        )
        .unwrap();
        let status = child.wait().unwrap();
        assert!(status.success());
        assert!(pump.join_output(Duration::from_secs(5)));
        assert_eq!(output.lock().unwrap().as_slice(), b"hello worker");
    }

    #[test]
    fn join_bounded_reports_live_threads() {
        let mut child = Command::new("sleep")
            .arg("30")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let pump = Pump::start(
            &mut child,
            Box::new(io::Cursor::new(Vec::<u8>::new())),
            Box::new(io::sink()),
        )
        .unwrap();
        assert!(!pump.join_output(Duration::from_millis(50)));
        let _ = child.kill();
        let _ = child.wait();
        assert!(pump.join_output(Duration::from_secs(5)));
    }
}
