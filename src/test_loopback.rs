//! Shared cancellable loopback support. Fixture lifetime follows the client, not machine speed.
//!
//! Request bodies arrive framed either by `Content-Length` or by HTTP/1.1
//! chunked transfer coding. `dechunk_body` decodes the chunked form to the raw
//! payload. A [`Connection`] hands fixtures that only care about the JSON body a
//! `Content-Length` request, so they read it by length whatever the client sent;
//! a peer that asserts the framing itself sets [`Listener::keep_framing`].
use serde_json::Value;
use std::collections::VecDeque;
use std::io::{self, BufRead, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::Duration;

// A polling interval, NOT a deadline: shutdown wakes the worker immediately.
const POLL: Duration = Duration::from_millis(5);

/// Decode an HTTP/1.1 chunked message body to the raw payload bytes.
///
/// Chunk sizes are hexadecimal and may carry `;`-delimited extensions, which
/// are ignored. The body ends at the zero-size chunk; any trailer fields that
/// follow are skipped. Every other framing deviation is an error, never a
/// silently shortened payload.
pub(crate) fn dechunk_body<R: BufRead>(reader: &mut R) -> io::Result<Vec<u8>> {
    let mut body = Vec::new();
    loop {
        let line = framing_line(reader, "the end of a chunk size line")?;
        let line = line
            .strip_suffix("\r\n")
            .ok_or_else(|| malformed("chunk size line without CRLF"))?;
        let size = usize::from_str_radix(line.split(';').next().unwrap_or_default().trim(), 16)
            .map_err(|_| malformed("invalid chunk size"))?;
        if size == 0 {
            break;
        }
        let mut chunk = vec![0; size];
        reader.read_exact(&mut chunk).map_err(incomplete_chunk)?;
        body.extend_from_slice(&chunk);
        let mut terminator = [0; 2];
        reader
            .read_exact(&mut terminator)
            .map_err(incomplete_chunk)?;
        if &terminator != b"\r\n" {
            return Err(malformed("chunk data without CRLF terminator"));
        }
    }
    while framing_line(reader, "the end of the trailer")? != "\r\n" {}
    Ok(body)
}

/// Read one line. A line without its ending was cut by the end of the input.
fn framing_line<R: BufRead>(reader: &mut R, context: &str) -> io::Result<String> {
    let mut line = String::new();
    reader.read_line(&mut line)?;
    if !line.ends_with('\n') {
        return Err(eof(context));
    }
    Ok(line)
}

fn malformed(reason: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("chunked body: {reason}"),
    )
}

fn eof(context: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::UnexpectedEof,
        format!("chunked body ended before {context}"),
    )
}

fn incomplete_chunk(error: io::Error) -> io::Error {
    if error.kind() == io::ErrorKind::UnexpectedEof {
        eof("chunk data")
    } else {
        error
    }
}

struct RunningChild(Child);

impl Drop for RunningChild {
    fn drop(&mut self) {
        // Also reap on early I/O errors or unwinding; no fixture child survives a test.
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn stopped() -> io::Error {
    io::Error::new(
        io::ErrorKind::ConnectionAborted,
        "CLI exited before scripted reply",
    )
}

pub fn retry<T>(
    stop: &Receiver<()>,
    mut operation: impl FnMut() -> io::Result<T>,
) -> io::Result<T> {
    loop {
        match stop.try_recv() {
            Err(mpsc::TryRecvError::Empty) => {}
            _ => return Err(stopped()),
        }
        match operation() {
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                match stop.recv_timeout(POLL) {
                    Err(RecvTimeoutError::Timeout) => {}
                    _ => return Err(stopped()),
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            result => return result,
        }
    }
}

/// Rewrites chunked requests to `Content-Length` requests as they are read, so a fixture
/// that parses `Content-Length` keeps working when the client streams its body.
#[derive(Debug, Default)]
struct RequestFraming {
    keep: bool,
    raw: Vec<u8>,
    ready: VecDeque<u8>,
    body_remaining: usize,
}

impl RequestFraming {
    fn serve(&mut self, out: &mut [u8]) -> Option<usize> {
        (!self.ready.is_empty()).then(|| self.ready.read(out).expect("memory read"))
    }

    /// At end of stream, hand over an unfinished header block unchanged.
    fn flush_partial(&mut self) -> bool {
        let pending = !self.raw.is_empty();
        self.ready.extend(self.raw.drain(..));
        pending
    }

    fn absorb(&mut self, data: &[u8]) -> io::Result<()> {
        self.raw.extend_from_slice(data);
        loop {
            let take = self.body_remaining.min(self.raw.len());
            self.ready.extend(self.raw.drain(..take));
            self.body_remaining -= take;
            let Some(end) = self.raw.windows(4).position(|w| w == b"\r\n\r\n") else {
                return Ok(());
            };
            if self.body_remaining > 0 {
                return Ok(());
            }
            let head = String::from_utf8_lossy(&self.raw[..end]).into_owned();
            let header = |name: &str| {
                head.lines().find_map(|line| {
                    let (key, value) = line.split_once(':')?;
                    key.trim().eq_ignore_ascii_case(name).then(|| value.trim())
                })
            };
            let head_end = end + 4;
            if header("transfer-encoding").is_some_and(|v| v.eq_ignore_ascii_case("chunked")) {
                // A complete body ends with the zero chunk and an empty trailer. Decode
                // only then, so a size line cut in half is not mistaken for bad framing.
                if !self.raw[head_end..].ends_with(b"0\r\n\r\n") {
                    return Ok(());
                }
                let mut cursor = io::Cursor::new(&self.raw[head_end..]);
                let body = match dechunk_body(&mut cursor) {
                    Ok(body) => body,
                    Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
                    Err(error) => return Err(error),
                };
                let mut rewritten: String = head
                    .lines()
                    .filter(|line| !line.to_ascii_lowercase().starts_with("transfer-encoding:"))
                    .map(|line| format!("{line}\r\n"))
                    .collect();
                rewritten.push_str(&format!("content-length: {}\r\n\r\n", body.len()));
                self.raw.drain(..head_end + cursor.position() as usize);
                self.ready.extend(rewritten.into_bytes());
                self.ready.extend(body);
            } else {
                self.body_remaining = header("content-length").map_or(Ok(0), |v| {
                    v.parse()
                        .map_err(|e: std::num::ParseIntError| malformed(&e.to_string()))
                })?;
                self.ready.extend(self.raw.drain(..head_end));
            }
        }
    }
}

type Framing = std::sync::Arc<std::sync::Mutex<RequestFraming>>;

#[derive(Debug)]
pub struct Connection(
    TcpStream,
    std::sync::Arc<std::sync::Mutex<Receiver<()>>>,
    Framing,
);

impl Connection {
    fn new(
        stream: TcpStream,
        stop: std::sync::Arc<std::sync::Mutex<Receiver<()>>>,
        keep_framing: bool,
    ) -> Self {
        let framing = RequestFraming {
            keep: keep_framing,
            ..Default::default()
        };
        Self(stream, stop, Framing::new(std::sync::Mutex::new(framing)))
    }

    pub fn try_clone(&self) -> io::Result<Self> {
        Ok(Self(self.0.try_clone()?, self.1.clone(), self.2.clone()))
    }
}

impl std::ops::Deref for Connection {
    type Target = TcpStream;
    fn deref(&self) -> &TcpStream {
        &self.0
    }
}

impl Read for Connection {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        if self.2.lock().unwrap().keep {
            return retry(&self.1.lock().unwrap(), || self.0.read(bytes));
        }
        loop {
            if let Some(n) = self.2.lock().unwrap().serve(bytes) {
                return Ok(n);
            }
            let mut raw = [0u8; 8192];
            let n = retry(&self.1.lock().unwrap(), || self.0.read(&mut raw))?;
            let mut framing = self.2.lock().unwrap();
            if n == 0 {
                if !framing.flush_partial() {
                    return Ok(0);
                }
            } else {
                framing.absorb(&raw[..n])?;
            }
        }
    }
}

impl Write for Connection {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        retry(&self.1.lock().unwrap(), || self.0.write(bytes))
    }

    fn flush(&mut self) -> io::Result<()> {
        retry(&self.1.lock().unwrap(), || self.0.flush())
    }
}

fn exchange(
    stream: TcpStream,
    reply: &Value,
    stop: &std::sync::Arc<std::sync::Mutex<Receiver<()>>>,
) -> Result<Value, String> {
    stream.set_nonblocking(true).map_err(|e| e.to_string())?;
    let mut stream = Connection::new(stream, stop.clone(), false);
    let mut reader = io::BufReader::new(&mut stream);
    let mut length = None;
    let mut chunked = false;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).map_err(|e| e.to_string())? == 0 {
            return Err("request ended before HTTP headers".into());
        }
        if line == "\r\n" {
            break;
        }
        if let Some((key, value)) = line.split_once(':') {
            let key = key.to_ascii_lowercase();
            let value = value.trim();
            match key.as_str() {
                "content-length" => {
                    length = Some(value.parse::<usize>().map_err(|e| e.to_string())?);
                }
                "transfer-encoding" if value.eq_ignore_ascii_case("chunked") => {
                    chunked = true;
                }
                _ => {}
            }
        }
    }
    let body = if chunked {
        dechunk_body(&mut reader).map_err(|e| e.to_string())?
    } else {
        let mut body = vec![0; length.ok_or("request missing content-length")?];
        reader.read_exact(&mut body).map_err(|e| e.to_string())?;
        body
    };
    let captured = serde_json::from_slice(&body).map_err(|e| format!("request JSON: {e}"))?;
    let body = reply.to_string();
    write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body)
        .map_err(|e| format!("write reply: {e}"))?;
    Ok(captured)
}

fn serve(
    listener: TcpListener,
    replies: Vec<Value>,
    stop: Receiver<()>,
) -> Result<Vec<Value>, String> {
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    let stop = std::sync::Arc::new(std::sync::Mutex::new(stop));
    replies
        .iter()
        .enumerate()
        .map(|(index, reply)| {
            let request = || {
                let (stream, _) = retry(&stop.lock().unwrap(), || listener.accept())
                    .map_err(|e| e.to_string())?;
                exchange(stream, reply, &stop)
            };
            request().map_err(|e| format!("scripted reply {}/{}: {e}", index + 1, replies.len()))
        })
        .collect()
}

/// Drain both child pipes concurrently. Supervise the fixture while the child is
/// live, kill/reap on a server error, and cancel accept/read/write when it exits.
pub fn run(
    listener: TcpListener,
    replies: Vec<Value>,
    command: &mut Command,
) -> Result<(Output, Vec<Value>), String> {
    supervise(command, move |stop, _| serve(listener, replies, stop))
}

fn supervise<T: Send>(
    command: &mut Command,
    server: impl FnOnce(Receiver<()>, u32) -> Result<T, String> + Send,
) -> Result<(Output, T), String> {
    let mut child = RunningChild(
        command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| e.to_string())?,
    );
    let mut stdout = child.0.stdout.take().ok_or("missing CLI stdout")?;
    let mut stderr = child.0.stderr.take().ok_or("missing CLI stderr")?;
    std::thread::scope(|scope| {
        let capture = |stream: &mut dyn Read| {
            let mut bytes = Vec::new();
            stream
                .read_to_end(&mut bytes)
                .map(|_| bytes)
                .map_err(|e| e.to_string())
        };
        let stdout = scope.spawn(move || capture(&mut stdout));
        let stderr = scope.spawn(move || capture(&mut stderr));
        let (stop, stopped) = mpsc::channel();
        let child_id = child.0.id();
        let mut server = Some(scope.spawn(move || server(stopped, child_id)));
        let mut served = None;
        // Do not use `?` until the worker is cancelled and joined.
        let status = loop {
            match child.0.try_wait() {
                Ok(Some(status)) => break Ok(status),
                Err(error) => break Err(error.to_string()),
                Ok(None) => {}
            }
            if server.as_ref().is_some_and(|worker| worker.is_finished()) {
                served = Some(server.take().unwrap().join());
                if !matches!(served, Some(Ok(Ok(_)))) {
                    let _ = child.0.kill();
                    break child.0.wait().map_err(|e| e.to_string());
                }
            }
            std::thread::sleep(POLL);
        };
        drop(stop);
        if status.is_err() {
            let _ = child.0.kill();
            let _ = child.0.wait();
        }
        let served = match server {
            Some(worker) => worker.join(),
            None => served.unwrap(),
        };
        let stdout = stdout.join().map_err(|_| "stdout reader panicked")??;
        let stderr = stderr.join().map_err(|_| "stderr reader panicked")??;
        let output = Output {
            status: status?,
            stdout,
            stderr,
        };
        let captured = served
            .map_err(|_| format!("scripted server panicked; CLI {output:?}"))?
            .map_err(|error| format!("scripted server failed: {error}; CLI {output:?}"))?;
        Ok((output, captured))
    })
}

/// A cancellable listener. Nonblocking mode is a fixture polling choice, never
/// a deadline. Accepted sockets always use the same cancellation owner.
pub struct Listener {
    socket: TcpListener,
    stop: std::sync::Arc<std::sync::Mutex<Receiver<()>>>,
    nonblocking: std::cell::Cell<bool>,
    /// Set to deliver requests exactly as the client framed them, for peers that assert
    /// the framing (or exchange bytes that are not HTTP).
    pub keep_framing: std::cell::Cell<bool>,
}
impl Listener {
    pub fn set_nonblocking(&self, value: bool) -> io::Result<()> {
        self.nonblocking.set(value);
        Ok(())
    }
    pub fn expect_no_more_requests(&self) {
        let error = self
            .accept()
            .expect_err("unexpected request after scripted replies");
        assert_eq!(error.kind(), io::ErrorKind::ConnectionAborted);
        // Cancellation is not evidence that the socket queue is empty. The
        // client can finish before this worker is scheduled after its last reply.
        let error = self
            .socket
            .accept()
            .expect_err("unexpected request after scripted replies");
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
    }
    pub fn until_client_exits(&self) {
        let _ = self.stop.lock().unwrap().recv();
    }
    pub fn accept(&self) -> io::Result<(Connection, std::net::SocketAddr)> {
        let accept = || {
            let (socket, address) = self.socket.accept()?;
            socket.set_nonblocking(true)?;
            Ok((
                Connection::new(socket, self.stop.clone(), self.keep_framing.get()),
                address,
            ))
        };
        if self.nonblocking.get() {
            accept()
        } else {
            retry(&self.stop.lock().unwrap(), accept)
        }
    }
}

/// Owned server thread: cancellation on join/unwind interrupts accept and all
/// buffered header/body reads and writes. No worker survives the fixture.
pub struct Server<T> {
    stop: Option<mpsc::Sender<()>>,
    worker: Option<std::thread::JoinHandle<T>>,
}
pub fn spawn<T: Send + 'static>(
    listener: TcpListener,
    serve: impl FnOnce(Listener) -> T + Send + 'static,
) -> Server<T> {
    listener.set_nonblocking(true).unwrap();
    let (stop, stopped) = mpsc::channel();
    let listener = Listener {
        socket: listener,
        stop: std::sync::Arc::new(std::sync::Mutex::new(stopped)),
        nonblocking: std::cell::Cell::new(false),
        keep_framing: std::cell::Cell::new(false),
    };
    Server {
        stop: Some(stop),
        worker: Some(std::thread::spawn(move || serve(listener))),
    }
}
impl<T> Server<T> {
    pub fn join(mut self) -> std::thread::Result<T> {
        self.stop.take();
        match self.worker.take().unwrap().join() {
            Ok(result) => Ok(result),
            Err(panic) => std::panic::resume_unwind(panic),
        }
    }
}
impl<T> Drop for Server<T> {
    fn drop(&mut self) {
        self.stop.take();
        if let Some(worker) = self.worker.take() {
            if let Err(panic) = worker.join() {
                if !std::thread::panicking() {
                    std::panic::resume_unwind(panic);
                }
            }
        }
    }
}

/// Supervise a compiled client and an arbitrary scripted peer. A server panic
/// kills/reaps the client and retains the original message alongside its output.
pub fn run_listener<T: Send>(
    listener: TcpListener,
    command: &mut Command,
    serve: impl FnOnce(Listener, u32) -> T + Send,
) -> Result<(Output, T), String> {
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    supervise(command, move |stop, id| {
        let listener = Listener {
            socket: listener,
            stop: std::sync::Arc::new(std::sync::Mutex::new(stop)),
            nonblocking: std::cell::Cell::new(false),
            keep_framing: std::cell::Cell::new(false),
        };
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| serve(listener, id))).map_err(
            |panic| {
                panic
                    .downcast_ref::<String>()
                    .cloned()
                    .or_else(|| panic.downcast_ref::<&str>().map(|s| s.to_string()))
                    .unwrap_or_else(|| "non-string fixture panic".into())
            },
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn normalized(chunks: &[&[u8]]) -> Vec<u8> {
        let mut framing = RequestFraming::default();
        let mut out = Vec::new();
        for chunk in chunks {
            framing.absorb(chunk).unwrap();
            let mut buffer = [0u8; 64];
            while let Some(n) = framing.serve(&mut buffer) {
                out.extend_from_slice(&buffer[..n]);
            }
        }
        out
    }

    #[test]
    fn chunked_requests_are_read_by_length_however_the_bytes_arrive() {
        let request = b"POST /v1 HTTP/1.1\r\nTransfer-Encoding: chunked\r\nX-Key: v\r\n\r\n5\r\nhello\r\n6;ext=1\r\n world\r\n0\r\n\r\n";
        let expected =
            b"POST /v1 HTTP/1.1\r\nX-Key: v\r\ncontent-length: 11\r\n\r\nhello world".to_vec();
        assert_eq!(normalized(&[request]), expected);
        let bytes: Vec<&[u8]> = request.chunks(1).collect();
        assert_eq!(normalized(&bytes), expected);
    }

    #[test]
    fn fixed_length_requests_pass_through_and_pipelined_requests_stay_separate() {
        let first = b"POST /a HTTP/1.1\r\nContent-Length: 3\r\n\r\nabc";
        let second = b"POST /b HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n1\r\nz\r\n0\r\n\r\n";
        let mut both = first.to_vec();
        both.extend_from_slice(second);
        let mut expected = first.to_vec();
        expected.extend_from_slice(b"POST /b HTTP/1.1\r\ncontent-length: 1\r\n\r\nz");
        assert_eq!(normalized(&[&both]), expected);
    }

    #[test]
    fn malformed_chunking_is_an_error_not_a_short_body() {
        let mut framing = RequestFraming::default();
        let error = framing
            .absorb(b"POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\n0\r\n\r\n")
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn child_exit_cancels_accept_and_reports_missing_reply_with_cli_output() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let error = run(
            listener,
            vec![json!({})],
            Command::new("/bin/sh")
                .args(["-c", "printf fixture-out; printf fixture-err >&2; exit 7"]),
        )
        .unwrap_err();
        assert!(error.contains("scripted reply 1/1"), "{error}");
        assert!(
            error.contains("CLI exited before scripted reply"),
            "{error}"
        );
        assert!(error.contains("fixture-out"), "{error}");
        assert!(error.contains("fixture-err"), "{error}");
    }

    #[test]
    fn server_failure_kills_and_reaps_live_child_without_hiding_the_cause() {
        let error = supervise(
            Command::new("/bin/sh")
                .args(["-c", "read fixture_input"])
                .stdin(Stdio::piped()),
            |_stop, _id| Err::<Vec<Value>, _>("injected server failure at reply 2/3".into()),
        )
        .unwrap_err();
        assert!(error.contains("scripted server failed"), "{error}");
        assert!(
            error.contains("injected server failure at reply 2/3"),
            "{error}"
        );
    }

    #[test]
    fn child_exit_cancels_buffered_line_and_exact_body_reads() {
        for body in [false, true] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            let (stream, _) = listener.accept().unwrap();
            stream.set_nonblocking(true).unwrap();
            client.write_all(b"partial").unwrap();
            let (stop, stopped) = mpsc::channel();
            let (ready, read) = mpsc::channel();
            let worker = std::thread::spawn(move || {
                let mut reader = io::BufReader::new(Connection::new(
                    stream,
                    std::sync::Arc::new(std::sync::Mutex::new(stopped)),
                    true,
                ));
                let mut prefix = [0; 7];
                reader.read_exact(&mut prefix).unwrap();
                assert_eq!(&prefix, b"partial");
                ready.send(()).unwrap();
                if body {
                    reader.read_exact(&mut [0; 1]).unwrap_err()
                } else {
                    reader.read_line(&mut String::new()).unwrap_err()
                }
            });
            read.recv().unwrap();
            // The request is partially consumed, and the peer stays open: neither
            // cancellation before accept nor EOF can satisfy this regression test.
            drop(stop);
            let error = worker.join().unwrap();
            assert_eq!(error.kind(), io::ErrorKind::ConnectionAborted);
            assert!(error
                .to_string()
                .contains("CLI exited before scripted reply"));
            drop(client);
        }
    }

    #[test]
    fn malformed_request_is_a_script_error_not_a_later_connectivity_failure() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        client
            .write_all(b"POST / HTTP/1.1\r\nContent-Length: 1\r\n\r\nx")
            .unwrap();
        let (_stop, stopped) = mpsc::channel();
        let error = serve(listener, vec![json!({})], stopped).unwrap_err();
        assert!(
            error.contains("scripted reply 1/1: request JSON:"),
            "{error}"
        );
    }

    #[test]
    fn complete_script_still_drains_large_stdout_and_stderr_and_checks_exit() {
        let (output, requests) = supervise(
        Command::new("/bin/sh").args(["-c", "dd if=/dev/zero bs=65536 count=2 2>/dev/null; dd if=/dev/zero bs=65536 count=2 >&2 2>/dev/null; exit 7"]),
        |_stop, _id| Ok(Vec::<Value>::new()),
    ).unwrap();
        assert_eq!(output.status.code(), Some(7));
        assert_eq!(output.stdout.len(), 131072);
        assert_eq!(output.stderr.len(), 131072);
        assert!(requests.is_empty());
    }

    #[test]
    fn owned_server_cancels_accept_and_preserves_original_panic() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let server = spawn(listener, |listener| {
            let error = listener.accept().unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::ConnectionAborted);
            listener.until_client_exits();
            listener.expect_no_more_requests();
            "accept cancelled"
        });
        assert_eq!(server.join().unwrap(), "accept cancelled");
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let failure = std::panic::catch_unwind(|| {
            spawn(listener, |_| panic!("original fixture failure"))
                .join()
                .unwrap();
        })
        .unwrap_err();
        assert_eq!(
            failure.downcast_ref::<&str>(),
            Some(&"original fixture failure")
        );
    }

    #[test]
    fn owned_server_cancels_cloned_body_reader_and_nonblocking_checks_still_work() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut peer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        peer.write_all(b"partial").unwrap();
        let (ready, waiting) = mpsc::channel();
        let server = spawn(listener, move |listener| {
            listener.keep_framing.set(true);
            let (socket, _) = listener.accept().unwrap();
            let mut reader = io::BufReader::new(socket.try_clone().unwrap());
            reader.read_exact(&mut [0; 7]).unwrap();
            listener.set_nonblocking(true).unwrap();
            assert_eq!(
                listener.accept().unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
            ready.send(()).unwrap();
            let error = reader.read_exact(&mut [0; 1]).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::ConnectionAborted);
        });
        waiting.recv().unwrap();
        server.join().unwrap();
        drop(peer);
    }

    #[test]
    fn arbitrary_script_failure_supervises_the_client_with_original_message() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let error = run_listener(
            listener,
            Command::new("/bin/sh")
                .args(["-c", "read input"])
                .stdin(Stdio::piped()),
            |_, _| panic!("original arbitrary script failure"),
        )
        .unwrap_err();
        assert!(
            error.contains("original arbitrary script failure"),
            "{error}"
        );
    }
    #[test]
    fn client_unwind_cancels_a_partial_request_and_joins_the_server() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut peer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        peer.write_all(b"partial header").unwrap();
        let (ready, waiting) = mpsc::channel();
        let (cleaned, cleanup) = mpsc::channel();
        let failure = std::panic::catch_unwind(|| {
            let _server = spawn(listener, move |listener| {
                listener.keep_framing.set(true);
                let (socket, _) = listener.accept().unwrap();
                let mut reader = io::BufReader::new(socket);
                reader.read_exact(&mut [0; 14]).unwrap();
                ready.send(()).unwrap();
                let error = reader.read_until(b'\n', &mut Vec::new()).unwrap_err();
                assert_eq!(error.kind(), io::ErrorKind::ConnectionAborted);
                cleaned.send(()).unwrap();
            });
            waiting.recv().unwrap();
            panic!("original client failure");
        })
        .unwrap_err();
        assert_eq!(
            failure.downcast_ref::<&str>(),
            Some(&"original client failure")
        );
        cleanup.recv().unwrap(); // Drop joined; no detached request reader remains.
        drop(peer);
    }

    #[test]
    fn cancellation_interrupts_a_backpressured_writer() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let peer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (ready, waiting) = mpsc::channel();
        let server = spawn(listener, move |listener| {
            let (mut socket, _) = listener.accept().unwrap();
            let bytes = [0; 8192];
            // Fill the nonblocking OS buffer before testing the cancellable writer.
            // No timing threshold or sleep is needed to establish backpressure.
            loop {
                match (&*socket).write(&bytes) {
                    Ok(_) => (),
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => (),
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                    Err(error) => panic!("fill send buffer: {error}"),
                }
            }
            ready.send(()).unwrap();
            loop {
                match socket.write_all(&bytes) {
                    Ok(()) => (),
                    Err(error) => {
                        assert_eq!(error.kind(), io::ErrorKind::ConnectionAborted);
                        break;
                    }
                }
            }
        });
        waiting.recv().unwrap();
        server.join().unwrap();
        drop(peer);
    }
    #[test]
    fn returned_listener_can_check_the_socket_queue_after_cancellation() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let listener = spawn(listener, |listener| listener).join().unwrap();
        listener.set_nonblocking(true).unwrap();
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        let _peer = TcpStream::connect(address).unwrap();
        // Polling a returned listener must still detect a real unexpected send,
        // not mistake its disconnected cancellation owner for an empty queue.
        let accepted = loop {
            match listener.accept() {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => std::thread::yield_now(),
                result => break result,
            }
        };
        assert!(accepted.is_ok());
    }

    #[test]
    fn cancelled_no_more_requests_check_rejects_a_queued_request() {
        let socket = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = socket.local_addr().unwrap();
        let listener = spawn(socket, |listener| listener).join().unwrap();
        // This known-connected positive control uses blocking OS accept to
        // synchronize readiness, not an elapsed-time bound or scheduler guess.
        listener.socket.set_nonblocking(false).unwrap();
        let _peer = TcpStream::connect(address).unwrap();
        let rejected = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            listener.expect_no_more_requests();
        }));
        assert!(
            rejected.is_err(),
            "cancellation hid an unexpected queued request"
        );
    }
}

#[cfg(test)]
mod chunked_body_tests {
    use super::*;
    use std::io::BufReader;

    #[test]
    fn decodes_multi_chunk_bodies_with_extensions_and_ignores_trailers() {
        let wire = b"5;ext=1\r\nhello\r\n3\r\nabc\r\n0\r\nX-Note: ignored\r\n\r\n";
        let mut reader = BufReader::new(&wire[..]);
        assert_eq!(dechunk_body(&mut reader).unwrap(), b"helloabc");
    }

    #[test]
    fn chunk_boundaries_do_not_need_to_align_to_reads() {
        // The payload contains the CRLF-like byte pairs that a line-oriented
        // decoder would mistake for framing: only chunk sizes delimit chunks.
        let payload = b"line\r\nstill data";
        let mut wire = format!("{:x}\r\n", payload.len()).into_bytes();
        wire.extend_from_slice(payload);
        wire.extend_from_slice(b"\r\n0\r\n\r\n");
        let mut reader = BufReader::new(&wire[..]);
        assert_eq!(dechunk_body(&mut reader).unwrap(), payload);
    }

    #[test]
    fn empty_chunked_body_decodes_to_no_bytes() {
        let mut reader = BufReader::new(&b"0\r\n\r\n"[..]);
        assert!(dechunk_body(&mut reader).unwrap().is_empty());
    }

    #[test]
    fn malformed_chunk_sizes_and_truncated_chunks_are_errors() {
        for (wire, kind) in [
            (&b"z\r\nx\r\n0\r\n\r\n"[..], io::ErrorKind::InvalidData),
            (&b"\r\n"[..], io::ErrorKind::InvalidData),
            // Both terminator bytes present but not CRLF.
            (&b"5\r\nhelloXY"[..], io::ErrorKind::InvalidData),
            (&b"5\nhello"[..], io::ErrorKind::InvalidData),
        ] {
            let mut reader = BufReader::new(wire);
            let error = dechunk_body(&mut reader).expect_err("malformed framing must fail");
            assert_eq!(error.kind(), kind, "wire: {wire:?}: {error}");
        }
        // A read may end anywhere, including inside a size line or the trailer.
        let wire = b"5\r\nhello\r\n0\r\n\r\n";
        for end in 0..wire.len() {
            let error = dechunk_body(&mut &wire[..end]).expect_err("cut body must fail");
            assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof, "cut at {end}");
        }
    }
}
