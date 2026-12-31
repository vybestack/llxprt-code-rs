//! Streaming, one process / one turn. Only the binary installs a stream.
//! The reader owns framing and admission; only the turn writer touches the store.
pub(crate) mod host;
use crate::session::{log_file::nudge::Input, NUDGE_STORE_VERSION, STORE_VERSION};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::BTreeSet,
    io::{self, Write},
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex, OnceLock,
    },
    thread,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct First {
    prompt: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Cancel {
    cancel: bool,
}

// Keep one read-ahead buffer through the prompt/control handoff. Never grow
// a record beyond its wire cap; discard an oversized suffix through LF.
#[derive(Default)]
pub(crate) struct Reader {
    rest: Vec<u8>,
}
impl Reader {
    pub(crate) fn next(&mut self, limit: usize, stop: &AtomicBool) -> io::Result<Option<Vec<u8>>> {
        let mut line = Vec::new();
        let mut oversized = false;
        loop {
            if stop.load(Ordering::Acquire) {
                return Ok(None);
            }
            if self.rest.is_empty() && !self.refill(stop)? {
                return Ok(
                    (!stop.load(Ordering::Acquire) && (oversized || !line.is_empty()))
                        .then(Vec::new),
                );
            }
            let lf = self.rest.iter().position(|b| *b == b'\n');
            let len = lf.unwrap_or(self.rest.len());
            oversized |= line.len() + len > limit;
            if !oversized {
                line.extend_from_slice(&self.rest[..len]);
            }
            if lf.is_some() {
                self.rest.drain(..=len);
                return Ok(Some(if oversized { vec![] } else { line }));
            }
            self.rest.clear();
        }
    }

    // Bound the time to notice a stop when the writer holds stdin open.
    fn refill(&mut self, stop: &AtomicBool) -> io::Result<bool> {
        while !stop.load(Ordering::Acquire) {
            let mut fd = libc::pollfd {
                fd: 0,
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: one initialized descriptor. The sole stdin reader uses a
            // direct read, so poll never misses Rust-side buffered bytes.
            match unsafe { libc::poll(&mut fd, 1, 20) } {
                0 => continue,
                -1 => {
                    let e = io::Error::last_os_error();
                    if e.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(e);
                }
                _ => {}
            }
            let mut buf = [0; 8192];
            // SAFETY: stdin is borrowed, never closed or reconfigured here.
            let n = unsafe { libc::read(0, buf.as_mut_ptr().cast(), buf.len()) };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            self.rest.extend_from_slice(&buf[..n as usize]);
            return Ok(n != 0);
        }
        Ok(false)
    }
}
#[derive(Default)]
struct Inbox {
    pending: Vec<Input>,
    seen: BTreeSet<String>,
    in_flight: Vec<String>,
    intent: bool,
}
#[derive(Default)]
struct Stream {
    reader: Mutex<Option<Reader>>,
    worker: Mutex<Option<thread::JoinHandle<()>>>,
    inbox: Mutex<Inbox>,
    stop: AtomicBool,
    cancel: AtomicBool,
}
static STREAM: OnceLock<Stream> = OnceLock::new();
// Owner loss can interrupt a turn without installing a standalone inbox.
static OWNER_CANCEL: OnceLock<&'static AtomicBool> = OnceLock::new();

pub(crate) fn install_owner_cancel(signal: &'static AtomicBool) {
    OWNER_CANCEL
        .set(signal)
        .expect("owner signal already installed");
}
pub(crate) fn new_version() -> u32 {
    if STREAM.get().is_some() {
        NUDGE_STORE_VERSION
    } else {
        STORE_VERSION
    }
}
fn emit(v: Value) {
    let mut out = io::stdout().lock();
    let _ = writeln!(out, "{v}").and_then(|_| out.flush());
}
fn ack(id: &str, status: &str) {
    if let Some(hooks) = CONTROL.get() {
        (hooks.ack)("nudge.ack", id, status);
        return;
    }

    emit(json!({"kind":"nudge.ack","id":id,"status":status}));
}
pub fn finish(value: Value) {
    if STREAM.get().is_some() {
        stop();
        late(&take());
        emit(json!({"kind":"final","result":value}));
    } else {
        println!("{value}");
    }
}
pub(super) fn prompt(subcommand: bool) -> Result<String, &'static str> {
    let s = STREAM.get_or_init(Stream::default);
    if subcommand {
        return Err("cannot combine with subcommands");
    }
    let mut reader = Reader::default();
    let line = reader
        .next(1024 * 1024, &s.stop)
        .map_err(|_| "stdin read failed")?
        .unwrap_or_default();
    let prompt = object::<First>(&line)
        .map(|f| f.prompt)
        .filter(|p| !p.trim().is_empty() && p.len() <= 512 * 1024)
        .ok_or("expected one bounded LF-terminated prompt object")?;
    *s.reader.lock().unwrap() = Some(reader);
    Ok(prompt)
}
pub(super) fn start(version: u32, supported: bool) {
    if CONTROL.get().is_some() {
        return;
    }
    let Some(s) = STREAM.get() else { return };
    emit(json!({"kind":"started","session_state_version":version,"nudges":supported}));
    let mut reader = s.reader.lock().unwrap().take().unwrap();
    // Settle controls already read with the prompt even for an immediate replay.
    while reader.rest.contains(&b'\n') && !cancelled() {
        if let Ok(Some(line)) = reader.next(64 * 1024, &s.stop) {
            s.control(&line, supported);
        }
    }
    *s.worker.lock().unwrap() = Some(thread::spawn(move || {
        loop {
            if !cancelled() {
                match reader.next(64 * 1024, &s.stop) {
                    Ok(Some(line)) => s.control(&line, supported),
                    Ok(None) => break,
                    Err(_) => {
                        emit(json!({"kind":"control.ack","status":"rejected"}));
                        break;
                    }
                }
            }
            if s.cancel.load(Ordering::Acquire) {
                // Also cover cancellation racing tool launch and group publication.
                while !s.stop.load(Ordering::Acquire) {
                    crate::process::kill_active_group(libc::SIGKILL);
                    thread::sleep(std::time::Duration::from_millis(10));
                }
                break;
            }
        }
    }));
}
// Serde struct deserializers also accept positional arrays. The wire format does not.
fn object<T: serde::de::DeserializeOwned>(line: &[u8]) -> Option<T> {
    if !line.trim_ascii_start().starts_with(b"{") {
        return None;
    }
    serde_json::from_slice(line).ok()
}
impl Stream {
    fn control(&self, line: &[u8], supported: bool) {
        if object::<Cancel>(line).is_some_and(|c| c.cancel) {
            self.cancel.store(true, Ordering::Release);
            emit(json!({"kind":"cancel.ack","status":"received"}));
            return;
        }
        let Some(input) = object::<Input>(line) else {
            emit(json!({"kind":"control.ack","status":"rejected"}));
            return;
        };
        if !input.valid() {
            emit(json!({"kind":"control.ack","status":"rejected"}));
            return;
        }
        self.admit(input, supported);
    }
    fn admit(&self, input: Input, supported: bool) {
        let mut inbox = self.inbox.lock().unwrap();
        let id = &input.id;
        if !supported {
            ack(id, "unsupported")
        } else if inbox.seen.contains(id) {
            ack(id, "duplicate")
        } else if inbox.pending.len() == 8 || inbox.seen.len() == 64 {
            ack(id, "full")
        } else {
            inbox.seen.insert(id.clone());
            ack(id, "received");
            inbox.pending.push(input);
        }
    }
}
pub(crate) fn cancelled() -> bool {
    OWNER_CANCEL
        .get()
        .is_some_and(|signal| signal.load(Ordering::Acquire))
        || STREAM
            .get()
            .is_some_and(|s| s.cancel.load(Ordering::Acquire))
}
pub(crate) async fn interruptible<T, E>(
    f: impl std::future::Future<Output = Result<T, E>>,
    cancel: E,
) -> Result<T, E> {
    if STREAM.get().is_none() && OWNER_CANCEL.get().is_none() {
        return f.await;
    }
    let mut f = std::pin::pin!(f);
    loop {
        if cancelled() {
            return Err(cancel);
        }
        if let Ok(result) = tokio::time::timeout(std::time::Duration::from_millis(20), &mut f).await
        {
            return result;
        }
    }
}
pub(crate) fn take() -> Vec<Input> {
    STREAM
        .get()
        .map(|s| std::mem::take(&mut s.inbox.lock().unwrap().pending))
        .unwrap_or_default()
}
pub(crate) fn incorporated(inputs: &[Input]) {
    if let Some(s) = STREAM.get() {
        let mut inbox = s.inbox.lock().unwrap();
        for i in inputs {
            inbox.in_flight.push(i.id.clone());
            ack(&i.id, "incorporated");
        }
    }
}
pub(crate) fn intent(ids: &[String]) {
    if let Some(s) = STREAM.get() {
        s.inbox.lock().unwrap().intent = !ids.is_empty();
    }
}
pub(crate) fn sent(ids: &[String]) {
    if let Some(s) = STREAM.get() {
        let mut inbox = s.inbox.lock().unwrap();
        for id in ids {
            ack(id, "sent");
        }
        inbox.in_flight.clear();
        inbox.intent = false;
    }
}
pub(crate) fn stop() {
    if let Some(s) = STREAM.get() {
        s.stop.store(true, Ordering::Release);
        if let Some(worker) = s.worker.lock().unwrap().take() {
            let _ = worker.join();
        }
        let mut inbox = s.inbox.lock().unwrap();
        let status = if inbox.intent { "unknown" } else { "too_late" };
        for id in inbox.in_flight.drain(..) {
            ack(&id, status);
        }
    }
}
pub(crate) fn late(inputs: &[Input]) {
    for i in inputs {
        ack(&i.id, "too_late");
    }
}

// Managed controls share the ordinary turn writer and native format 20 ledger.
// Only this reader owns stdin; EOF is distinct from an orderly reader stop.
pub(crate) struct ControlHooks {
    pub ack: fn(&str, &str, &str),
    pub supports_nudges: fn() -> bool,
    pub cancel: fn(),
}
static CONTROL: OnceLock<ControlHooks> = OnceLock::new();

pub(crate) fn managed(mut reader: Reader, run: String, epoch: u64, hooks: ControlHooks) {
    assert!(
        CONTROL.set(hooks).is_ok(),
        "control hooks already installed"
    );
    let hooks = CONTROL.get().expect("installed");
    let s = STREAM.get_or_init(Stream::default);
    *s.worker.lock().unwrap() = Some(thread::spawn(move || {
        let mut seq = 1;
        while let Ok(Some(line)) = reader.next(65536, &s.stop) {
            if s.stop.load(Ordering::Acquire) {
                return;
            }
            let Some(frame) = object::<Control>(&line)
                .filter(|f| f.v == 1 && f.run == run && f.epoch == epoch && f.seq == seq)
            else {
                (hooks.ack)("control.ack", "", "rejected");
                continue;
            };
            seq += 1;
            if let Some(reply) = frame.reply {
                if frame.id.is_some()
                    || frame.nudge.is_some()
                    || frame.cancel.is_some()
                    || !host::deliver(reply)
                {
                    break;
                }
                continue;
            }
            match (frame.id, frame.nudge, frame.cancel) {
                (None, None, Some(true)) => {
                    (hooks.ack)("cancel.ack", "", "received");
                    break;
                }
                (Some(id), Some(nudge), None) => {
                    let input = Input { id, nudge };
                    if input.valid() {
                        s.admit(input, (hooks.supports_nudges)());
                    } else {
                        (hooks.ack)("control.ack", "", "rejected");
                    }
                }
                _ => (hooks.ack)("control.ack", "", "rejected"),
            }
        }
        if !s.stop.load(Ordering::Acquire) {
            (hooks.cancel)();
        }
    }));
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Control {
    v: u32,
    run: String,
    epoch: u64,
    seq: u64,
    reply: Option<host::Reply>,
    id: Option<String>,
    nudge: Option<String>,
    cancel: Option<bool>,
}

#[test]
fn owner_signal_interrupts_without_standalone_stream() {
    // Isolate process-wide installation from other library tests.
    const CHILD: &str = "LLXPRT_TEST_OWNER_SIGNAL";
    if std::env::var_os(CHILD).is_none() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "jsonl::owner_signal_interrupts_without_standalone_stream",
            ])
            .env(CHILD, "1")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    static SIGNAL: AtomicBool = AtomicBool::new(false);
    install_owner_cancel(&SIGNAL);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    runtime.block_on(async {
        let work = async {
            SIGNAL.store(true, Ordering::Release);
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            Ok(())
        };
        assert_eq!(interruptible(work, "cancelled").await, Err("cancelled"));
    });
}
