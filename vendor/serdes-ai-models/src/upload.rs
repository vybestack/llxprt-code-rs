//! One-pass streamed request bodies.
//!
//! A body plan runs on a blocking worker and writes compact JSON into a [`BodyWriter`].
//! The writer cuts the bytes into chunks of at most [`CHUNK_BYTES`], hashes them as they
//! pass, and hands them to a queue of [`QUEUED_CHUNKS`] that reqwest drains as an
//! unknown-length body, so HTTP/1.1 sends `Transfer-Encoding: chunked` and no
//! `Content-Length`. A full queue blocks the worker, which is the backpressure. At most
//! one chunk sits in the writer, [`QUEUED_CHUNKS`] in the queue, and one with the
//! transport, so application staging is 128 KiB per attempt.
//!
//! Dropping an [`Upload`] cancels it without blocking: the queue closes, a blocked
//! writer wakes and the worker exits. The worker owns everything it reads until then,
//! which is why history is handed over as a [`crate::history::HistoryLease`].
use crate::telemetry::{self, Collector, RequestDigest};
use crate::ModelError;
use bytes::Bytes;
use futures::task::AtomicWaker;
use futures::Stream;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::task::{Context, Poll};
use tokio::task::JoinHandle;

/// Largest piece of body handed to the transport.
pub const CHUNK_BYTES: usize = 32 * 1024;
/// Chunks the queue holds before the writer blocks.
pub const QUEUED_CHUNKS: usize = 2;

enum Phase {
    /// The plan is still validating its input; no byte exists, so no connection may open.
    Preparing,
    Streaming,
    Finished,
    /// The plan failed; the error is taken once by whoever reports it.
    Failed(Option<ModelError>),
    Cancelled,
}

struct State {
    queue: VecDeque<Bytes>,
    phase: Phase,
}

struct Shared {
    state: Mutex<State>,
    space: Condvar,
    consumer: AtomicWaker,
    readiness: AtomicWaker,
    cancelled: AtomicBool,
}

impl Shared {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State {
                queue: VecDeque::with_capacity(QUEUED_CHUNKS),
                phase: Phase::Preparing,
            }),
            space: Condvar::new(),
            consumer: AtomicWaker::new(),
            readiness: AtomicWaker::new(),
            cancelled: AtomicBool::new(false),
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("upload state mutex")
    }

    fn wake_all(&self) {
        self.space.notify_all();
        self.consumer.wake();
        self.readiness.wake();
    }

    /// Stop an upload that has not finished. Finished and failed uploads keep their state.
    fn cancel(&self) {
        let mut state = self.lock();
        if matches!(state.phase, Phase::Preparing | Phase::Streaming) {
            state.phase = Phase::Cancelled;
            state.queue.clear();
            self.cancelled.store(true, Ordering::Release);
        }
        drop(state);
        self.wake_all();
    }

    fn fail(&self, error: ModelError) {
        let mut state = self.lock();
        // A cancelled producer reports nothing: its error is a consequence of the cancel.
        if matches!(state.phase, Phase::Preparing | Phase::Streaming) {
            state.phase = Phase::Failed(Some(error));
        }
        drop(state);
        self.wake_all();
    }

    fn take_failure(&self) -> Option<ModelError> {
        match &mut self.lock().phase {
            Phase::Failed(error) => error.take(),
            _ => None,
        }
    }

    /// Queue a chunk, blocking while the queue is full. Fails once the upload is cancelled.
    fn push(&self, chunk: Bytes) -> io::Result<()> {
        let mut state = self.lock();
        loop {
            if matches!(state.phase, Phase::Cancelled) {
                return Err(cancelled());
            }
            if state.queue.len() < QUEUED_CHUNKS {
                state.queue.push_back(chunk);
                break;
            }
            state = self.space.wait(state).expect("upload state mutex");
        }
        drop(state);
        self.consumer.wake();
        Ok(())
    }
}

fn cancelled() -> io::Error {
    io::Error::new(io::ErrorKind::BrokenPipe, "request body upload cancelled")
}

/// The producer's side of the body: compact JSON in, hashed chunks out.
pub struct BodyWriter {
    shared: Arc<Shared>,
    chunk: Vec<u8>,
    hasher: Sha256,
    bytes: u64,
}

/// A validation or lookahead pass can traverse many records between writes.
/// Check cancellation at the same boundary even when no chunk is queued yet.
mod records {
    use super::*;
    use crate::history::{Notes, RecordFeed, RecordSource, SourceError};
    struct Feed(Arc<dyn RecordFeed>, Arc<Shared>);
    struct Pass(Box<dyn RecordSource>, Arc<Shared>);

    impl BodyWriter {
        /// Stop a record pass on cancellation, even when skipping a long prefix.
        pub fn records(&self, feed: Arc<dyn RecordFeed>) -> impl RecordFeed {
            Feed(feed, Arc::clone(&self.shared))
        }
    }
    impl RecordFeed for Feed {
        fn open(&self) -> Result<Box<dyn RecordSource>, SourceError> {
            Ok(Box::new(Pass(self.0.open()?, Arc::clone(&self.1))))
        }
        fn open_at(&self, at: usize) -> Result<Option<Box<dyn RecordSource>>, SourceError> {
            Ok(match self.0.open_at(at)? {
                Some(source) => Some(Box::new(Pass(source, Arc::clone(&self.1)))),
                None => None,
            })
        }
        fn notes(&self) -> Option<&Notes> {
            self.0.notes()
        }
    }
    impl RecordSource for Pass {
        fn advance(&mut self) -> Result<bool, SourceError> {
            if self.1.cancelled.load(Ordering::Acquire) {
                return Err(SourceError("upload cancelled".into()));
            }
            self.0.advance()
        }
        fn current(&self) -> &serdes_ai_core::ModelRequest {
            self.0.current()
        }
    }
}

impl BodyWriter {
    fn new(shared: Arc<Shared>) -> Self {
        Self {
            shared,
            chunk: Vec::with_capacity(CHUNK_BYTES),
            hasher: Sha256::new(),
            bytes: 0,
        }
    }

    /// The plan accepted its input and is about to write. Until then a failure is reported
    /// before any connection is opened.
    pub fn ready(&mut self) {
        let mut state = self.shared.lock();
        if matches!(state.phase, Phase::Preparing) {
            state.phase = Phase::Streaming;
        }
        drop(state);
        self.shared.readiness.wake();
    }

    /// Serialize `value` as compact JSON, exactly as `serde_json::to_vec` would.
    pub fn json<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), ModelError> {
        serde_json::to_writer(&mut *self, value).map_err(|error| {
            if self.shared.cancelled.load(Ordering::Acquire) {
                ModelError::Cancelled
            } else {
                ModelError::Serialization(error)
            }
        })
    }

    fn send_chunk(&mut self) -> io::Result<()> {
        let chunk = std::mem::replace(&mut self.chunk, Vec::with_capacity(CHUNK_BYTES));
        self.shared.push(Bytes::from(chunk))
    }

    /// Queue the final partial chunk and end the body. `None` means it was cancelled.
    fn complete(mut self) -> Option<RequestDigest> {
        if !self.chunk.is_empty() && self.send_chunk().is_err() {
            return None;
        }
        let mut state = self.shared.lock();
        if matches!(state.phase, Phase::Cancelled) {
            return None;
        }
        state.phase = Phase::Finished;
        drop(state);
        self.shared.wake_all();
        Some(RequestDigest {
            bytes: self.bytes,
            sha256: self.hasher.finalize().into(),
        })
    }
}

impl io::Write for BodyWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.shared.cancelled.load(Ordering::Acquire) {
            return Err(cancelled());
        }
        let take = buf.len().min(CHUNK_BYTES - self.chunk.len());
        self.chunk.extend_from_slice(&buf[..take]);
        self.hasher.update(&buf[..take]);
        self.bytes += take as u64;
        if self.chunk.len() == CHUNK_BYTES {
            self.send_chunk()?;
        }
        Ok(take)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The transport's side of the body.
struct BodyStream {
    shared: Arc<Shared>,
}

impl Stream for BodyStream {
    type Item = Result<Bytes, io::Error>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.shared.poll_chunk(cx)
    }
}

impl Shared {
    fn poll_chunk(&self, cx: &mut Context<'_>) -> Poll<Option<io::Result<Bytes>>> {
        self.consumer.register(cx.waker());
        let mut state = self.lock();
        if let Some(chunk) = state.queue.pop_front() {
            drop(state);
            self.space.notify_one();
            return Poll::Ready(Some(Ok(chunk)));
        }
        match state.phase {
            Phase::Finished => Poll::Ready(None),
            Phase::Failed(_) => {
                Poll::Ready(Some(Err(io::Error::other("request body producer failed"))))
            }
            Phase::Cancelled => Poll::Ready(Some(Err(cancelled()))),
            Phase::Preparing | Phase::Streaming => Poll::Pending,
        }
    }
}

impl Drop for BodyStream {
    fn drop(&mut self) {
        // The transport abandoned the body (early status, closed peer, deadline).
        self.shared.cancel();
    }
}

/// Cancels an upload from a place that cannot own it, such as a guard beside an
/// aborted task that the runtime will not drop until it is polled again.
#[derive(Clone)]
pub struct Canceller(Arc<Shared>);

impl Canceller {
    /// Close the queue and wake the producer. Does not wait for it.
    pub fn cancel(&self) {
        self.0.cancel();
    }
}

/// A running body producer.
pub struct Upload {
    shared: Arc<Shared>,
    worker: Option<JoinHandle<()>>,
}

impl Upload {
    /// Start `plan` on a blocking worker. Must be called inside a Tokio runtime.
    ///
    /// The digest reaches the current telemetry collector, if any, only after the plan has
    /// written the whole body.
    pub fn start<F>(plan: F) -> Self
    where
        F: FnOnce(&mut BodyWriter) -> Result<(), ModelError> + Send + 'static,
    {
        let shared = Shared::new();
        let collector = telemetry::current();
        let worker = tokio::task::spawn_blocking({
            let shared = Arc::clone(&shared);
            move || produce(&shared, collector, plan)
        });
        Self {
            shared,
            worker: Some(worker),
        }
    }

    /// A handle that cancels this upload without owning it.
    #[must_use]
    pub fn canceller(&self) -> Canceller {
        Canceller(Arc::clone(&self.shared))
    }

    /// Wait until the plan accepts its input. A plan that rejects it reports that typed
    /// error here, before anything is sent.
    pub async fn ready(&mut self) -> Result<(), ModelError> {
        std::future::poll_fn(|cx| {
            self.shared.readiness.register(cx.waker());
            let mut state = self.shared.lock();
            match &mut state.phase {
                Phase::Preparing => Poll::Pending,
                Phase::Failed(error) => Poll::Ready(Err(error
                    .take()
                    .expect("a plan failure is taken once, by the first caller"))),
                Phase::Streaming | Phase::Finished => Poll::Ready(Ok(())),
                Phase::Cancelled => Poll::Ready(Err(ModelError::Cancelled)),
            }
        })
        .await
    }

    /// Drain a non-HTTP upload with the same backpressure as the HTTP body. Only a
    /// successful producer (including digest publication) can yield a clean end.
    pub async fn next_chunk(&mut self) -> Result<Option<Bytes>, ModelError> {
        let next = std::future::poll_fn(|cx| self.shared.poll_chunk(cx)).await;
        match next {
            Some(Ok(chunk)) => Ok(Some(chunk)),
            Some(Err(_)) => {
                self.join().await?;
                Err(self.shared.take_failure().unwrap_or(ModelError::Cancelled))
            }
            None => {
                self.join().await?;
                Ok(None)
            }
        }
    }

    /// Stop a non-HTTP upload on a transport error, preserving any producer failure.
    pub async fn abort(mut self) -> Result<(), ModelError> {
        self.shared.cancel();
        self.join().await?;
        self.shared.take_failure().map_or(Ok(()), Err)
    }

    fn body(&self) -> reqwest::Body {
        reqwest::Body::wrap_stream(BodyStream {
            shared: Arc::clone(&self.shared),
        })
    }

    /// Stop the producer and wait until it has exited.
    async fn join(&mut self) -> Result<(), ModelError> {
        let Some(worker) = self.worker.take() else {
            return Ok(());
        };
        match worker.await {
            Ok(()) => Ok(()),
            Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
            Err(_) => Err(ModelError::Cancelled),
        }
    }

    /// Resolve the send, leaving no producer running.
    ///
    /// An error status cancels the producer, so an early rejection keeps its status. A
    /// transport failure reports a producer failure first: it is the cause, and it must
    /// not look like a connection that failed before the send.
    async fn settle(
        mut self,
        sent: Result<reqwest::Response, reqwest::Error>,
    ) -> Result<reqwest::Response, ModelError> {
        if sent.as_ref().map_or(true, |r| !r.status().is_success()) {
            self.shared.cancel();
        }
        self.join().await?;
        match sent {
            Ok(response) => match self.shared.take_failure() {
                Some(error) if response.status().is_success() => Err(error),
                _ => Ok(response),
            },
            Err(error) => Err(self
                .shared
                .take_failure()
                .unwrap_or_else(|| ModelError::from(error))),
        }
    }
}

impl Drop for Upload {
    fn drop(&mut self) {
        self.shared.cancel();
    }
}

fn produce<F>(shared: &Arc<Shared>, collector: Option<Collector>, plan: F)
where
    F: FnOnce(&mut BodyWriter) -> Result<(), ModelError>,
{
    let mut writer = BodyWriter::new(Arc::clone(shared));
    match plan(&mut writer) {
        Ok(()) => {
            if let (Some(digest), Some(collector)) = (writer.complete(), collector) {
                collector.record_request(digest);
            }
        }
        Err(error) => shared.fail(error),
    }
}

/// POST `request` with the body written by `upload` and return the response.
///
/// The send waits for the plan to accept its input, so a request the provider cannot
/// serialize opens no connection. When this returns, the producer has exited.
pub async fn post(
    request: reqwest::RequestBuilder,
    mut upload: Upload,
) -> Result<reqwest::Response, ModelError> {
    upload.ready().await?;
    telemetry::request_sent();
    let sent = request.body(upload.body()).send().await;
    upload.settle(sent).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::SharedHistory;
    use crate::telemetry::Collector;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc;
    use std::time::Duration;

    struct Received {
        headers: String,
        chunk_sizes: Vec<usize>,
        body: Vec<u8>,
    }

    fn read_line(stream: &mut TcpStream) -> String {
        let mut line = Vec::new();
        let mut byte = [0u8; 1];
        loop {
            stream.read_exact(&mut byte).unwrap();
            line.push(byte[0]);
            if line.ends_with(b"\r\n") {
                return String::from_utf8(line).unwrap();
            }
        }
    }

    fn read_headers(stream: &mut TcpStream) -> String {
        let mut headers = String::new();
        loop {
            let line = read_line(stream);
            if line == "\r\n" {
                return headers;
            }
            headers.push_str(&line);
        }
    }

    /// Read one chunked request, pausing between reads when `pace` is set.
    fn read_chunked(stream: &mut TcpStream, pace: Option<Duration>) -> Received {
        let headers = read_headers(stream);
        let mut chunk_sizes = Vec::new();
        let mut body = Vec::new();
        loop {
            let size = usize::from_str_radix(read_line(stream).trim(), 16).unwrap();
            if size == 0 {
                read_line(stream);
                break;
            }
            let mut chunk = vec![0; size];
            stream.read_exact(&mut chunk).unwrap();
            read_line(stream);
            chunk_sizes.push(size);
            body.extend_from_slice(&chunk);
            if let Some(pace) = pace {
                std::thread::sleep(pace);
            }
        }
        Received {
            headers,
            chunk_sizes,
            body,
        }
    }

    fn client() -> reqwest::Client {
        reqwest::Client::builder().no_proxy().build().unwrap()
    }

    fn payload(entries: usize) -> serde_json::Value {
        serde_json::Value::Array(
            (0..entries)
                .map(|index| serde_json::json!({"n": index, "text": "é".repeat(40)}))
                .collect(),
        )
    }

    fn history() -> SharedHistory {
        SharedHistory::new(vec![serdes_ai_core::ModelRequest::new()])
    }

    #[tokio::test]
    async fn body_is_chunked_without_content_length_and_digested_as_written() {
        let value = payload(9_000);
        let expected = serde_json::to_vec(&value).unwrap();
        assert!(expected.len() > 4 * CHUNK_BYTES);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let received = read_chunked(&mut stream, Some(Duration::from_millis(2)));
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .unwrap();
            received
        });
        let collector = Collector::default();
        let upload_value = value.clone();
        let response = collector
            .scope(async {
                let upload = Upload::start(move |writer| {
                    writer.ready();
                    writer.json(&upload_value)
                });
                post(client().post(&url), upload).await
            })
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let received = server.join().unwrap();

        let lowered = received.headers.to_ascii_lowercase();
        assert!(lowered.contains("transfer-encoding: chunked"));
        assert!(!lowered.contains("content-length"));
        assert_eq!(received.body, expected);
        assert!(received.chunk_sizes.len() > 4);
        assert!(received.chunk_sizes.iter().all(|size| *size <= CHUNK_BYTES));
        let digest = collector.snapshot().request.expect("digest after the body");
        assert_eq!(digest, RequestDigest::of(&expected));
    }

    #[tokio::test]
    async fn stopped_reader_blocks_the_writer_and_cancelling_releases_the_producer() {
        let history = history();
        let lease = history.lease();
        let written = Arc::new(AtomicUsize::new(0));
        let progress = Arc::clone(&written);
        let upload = Upload::start(move |writer| {
            let _lease = lease;
            writer.ready();
            let piece = [b'x'; 1024];
            for _ in 0..8 * 1024 {
                io::Write::write_all(writer, &piece).map_err(|_| ModelError::Cancelled)?;
                progress.fetch_add(piece.len(), Ordering::SeqCst);
            }
            Ok(())
        });
        // Nothing reads the body, so the writer stops after the queue and its own chunk.
        let started = std::time::Instant::now();
        while written.load(Ordering::SeqCst) < 2 * CHUNK_BYTES {
            assert!(started.elapsed() < Duration::from_secs(10), "no progress");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        let staged = written.load(Ordering::SeqCst);
        assert!(
            staged <= (QUEUED_CHUNKS + 1) * CHUNK_BYTES,
            "writer staged {staged} bytes"
        );

        drop(upload);
        // `into_vec` returns only once the producer has exited and released its lease.
        let requests = tokio::task::spawn_blocking(move || history.into_vec())
            .await
            .unwrap();
        assert_eq!(requests.len(), 1);
        assert!(written.load(Ordering::SeqCst) < 8 * 1024 * 1024);
    }

    #[tokio::test]
    async fn rejected_input_is_typed_and_opens_no_connection() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let upload = Upload::start(|_| Err(ModelError::Configuration("unsupported part".into())));
        let error = post(client().post(&url), upload).await.unwrap_err();
        assert!(
            matches!(error, ModelError::Configuration(message) if message == "unsupported part")
        );
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
    }

    #[tokio::test]
    async fn producer_failure_mid_body_is_reported_as_itself_with_no_digest() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let (finished, finish) = mpsc::channel::<()>();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            read_headers(&mut stream);
            let mut sink = [0u8; 4096];
            // Read until the client aborts the body.
            while stream.read(&mut sink).is_ok_and(|n| n > 0) {}
            finish.recv().ok();
        });
        let collector = Collector::default();
        let error = collector
            .scope(async {
                let upload = Upload::start(|writer| {
                    writer.ready();
                    writer.json(&payload(4_000))?;
                    Err(ModelError::InvalidResponse("history changed".into()))
                });
                post(client().post(&url), upload).await
            })
            .await
            .unwrap_err();
        assert!(
            matches!(error, ModelError::InvalidResponse(message) if message == "history changed")
        );
        assert!(collector.snapshot().request.is_none());
        finished.send(()).unwrap();
        server.join().unwrap();
    }

    #[tokio::test]
    async fn early_status_stops_the_producer_keeps_the_status_and_publishes_no_digest() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let (finished, finish) = mpsc::channel::<()>();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            read_headers(&mut stream);
            stream
                .write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n")
                .unwrap();
            finish.recv().ok();
        });
        let history = history();
        let lease = history.lease();
        let collector = Collector::default();
        let response = collector
            .scope(async {
                let upload = Upload::start(move |writer| {
                    let _lease = lease;
                    writer.ready();
                    writer.json(&payload(400_000))
                });
                post(client().post(&url), upload).await
            })
            .await
            .unwrap();
        assert_eq!(response.status(), 400);
        // `post` joined the producer: the history is free before the server lets go.
        assert_eq!(history.into_vec().len(), 1);
        assert!(collector.snapshot().request.is_none());
        finished.send(()).unwrap();
        server.join().unwrap();
    }

    #[tokio::test]
    async fn peer_disconnect_mid_upload_releases_the_producer() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            read_headers(&mut stream);
            let mut some = [0u8; 8192];
            stream.read_exact(&mut some).unwrap();
        });
        let history = history();
        let lease = history.lease();
        let upload = Upload::start(move |writer| {
            let _lease = lease;
            writer.ready();
            writer.json(&payload(400_000))
        });
        let error = post(client().post(&url), upload).await.unwrap_err();
        assert!(!matches!(error, ModelError::Serialization(_)), "{error:?}");
        assert_eq!(history.into_vec().len(), 1);
        server.join().unwrap();
    }
}
