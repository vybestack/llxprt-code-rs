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

pub struct Pump {
    to_child: Option<std::thread::JoinHandle<io::Result<()>>>,
    from_child: Option<std::thread::JoinHandle<io::Result<()>>>,
    stderr: Option<std::thread::JoinHandle<io::Result<()>>>,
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
        let stderr =
            std::thread::spawn(move || io::copy(&mut child_stderr, &mut io::sink()).map(|_| ()));

        // Ends with the process: the host keeps stdin open until teardown.
        let to_child = std::thread::spawn(move || {
            let mut stdin = stdin;
            io::copy(&mut stdin, &mut child_stdin)?;
            child_stdin.flush()?;
            // Dropping child_stdin closes the worker's stdin (EOF).
            Ok(())
        });

        let from_child = std::thread::spawn(move || {
            let mut stdout = stdout;
            // Binary replies need not contain a newline. The host waits for
            // each reply before sending the next request or closing stdin.
            let mut buffer = [0; 8192];
            loop {
                match child_stdout.read(&mut buffer) {
                    Ok(0) => return Ok(()),
                    Ok(count) => {
                        stdout.write_all(&buffer[..count])?;
                        stdout.flush()?;
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error) => return Err(error),
                }
            }
        });

        Ok(Pump {
            to_child: Some(to_child),
            from_child: Some(from_child),
            stderr: Some(stderr),
        })
    }

    /// Wait until the child's output is fully relayed. Returns false if that
    /// does not happen within `timeout`.
    pub fn join_output(&mut self, timeout: Duration) -> io::Result<bool> {
        let deadline = Instant::now() + timeout;
        for handle in [&self.from_child, &self.stderr].into_iter().flatten() {
            while !handle.is_finished() {
                if Instant::now() >= deadline {
                    return Ok(false);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        let mut failure = None;
        for handle in [self.from_child.take(), self.stderr.take()]
            .into_iter()
            .flatten()
        {
            let result = handle
                .join()
                .map_err(|_| io::Error::other("pump drain thread panicked"))
                .and_then(|result| result);
            if let Err(error) = result {
                failure.get_or_insert(error);
            }
        }
        // Host stdin can remain open after the worker exits. Its forwarding
        // thread is therefore observed only when it has naturally finished.
        if self
            .to_child
            .as_ref()
            .is_some_and(|handle| handle.is_finished())
        {
            let result = self
                .to_child
                .take()
                .expect("finished input handle is present")
                .join()
                .map_err(|_| io::Error::other("pump input thread panicked"))
                .and_then(|result| result);
            if let Err(error) = result {
                failure.get_or_insert(error);
            }
        }
        match failure {
            Some(error) => Err(error),
            None => Ok(true),
        }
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
        let mut pump = Pump::start(
            &mut child,
            Box::new(io::Cursor::new(b"hello worker".to_vec())),
            Box::new(SharedWriter(Arc::clone(&output))),
        )
        .unwrap();
        let status = child.wait().unwrap();
        assert!(status.success());
        assert!(pump.join_output(Duration::from_secs(5)).unwrap());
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
        let mut pump = Pump::start(
            &mut child,
            Box::new(io::Cursor::new(Vec::<u8>::new())),
            Box::new(io::sink()),
        )
        .unwrap();
        assert!(!pump.join_output(Duration::from_millis(50)).unwrap());
        let _ = child.kill();
        let _ = child.wait();
        assert!(pump.join_output(Duration::from_secs(5)).unwrap());
    }

    #[test]
    fn forwards_binary_reply_before_worker_exit() {
        use std::os::unix::net::UnixStream;
        let (mut host, input) = UnixStream::pair().unwrap();
        let (mut output, sink) = UnixStream::pair().unwrap();
        output
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut child = Command::new("cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut pump = Pump::start(
            &mut child,
            Box::new(input),
            Box::new(io::BufWriter::new(sink)),
        )
        .unwrap();
        host.write_all(b"\0reply").unwrap();
        let mut reply = [0; 6];
        let read = output.read_exact(&mut reply);
        drop(host);
        assert!(child.wait().unwrap().success());
        assert!(pump.join_output(Duration::from_secs(10)).unwrap());
        read.unwrap();
        assert_eq!(&reply, b"\0reply");
    }

    struct FailingReader;

    impl Read for FailingReader {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::other("injected stdin read failure"))
        }
    }

    struct FailingWriter;

    impl Write for FailingWriter {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::Error::other("injected stdout write failure"))
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn real_child_input_reader_failure_is_not_a_clean_drain() {
        let mut child = Command::new("sh")
            .arg("-c")
            .arg("cat >/dev/null")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut pump =
            Pump::start(&mut child, Box::new(FailingReader), Box::new(io::sink())).unwrap();
        assert!(child.wait().unwrap().success());
        assert!(pump.join_output(Duration::from_secs(5)).is_err());
    }

    #[test]
    fn real_child_output_writer_failure_is_not_a_clean_drain() {
        let mut child = Command::new("sh")
            .arg("-c")
            .arg("printf payload")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut pump =
            Pump::start(&mut child, Box::new(io::empty()), Box::new(FailingWriter)).unwrap();
        assert!(child.wait().unwrap().success());
        assert!(pump.join_output(Duration::from_secs(5)).is_err());
    }
}
