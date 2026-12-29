//! `llxprt-code-rs-tools`: the Linux tool worker.
//!
//! The worker opens one [`WorkspaceCap`] for its guest root, serves the
//! bounded `tool-wire` protocol on stdin/stdout, and executes admitted
//! calls through the shared tools library. It has no model, registry,
//! harness, settings, or session dependencies. Guest paths and environment
//! are injected explicitly: `--root` for the workspace descriptor and
//! `--env KEY=VALUE` entries for the guest shell (never inherited).
//!
//! Byte, digest and shell-timeout bounds arrive with each `call`; the launch
//! flags apply only to a call that carries none. Frames are read while a tool
//! runs, so a `cancel` or a lost host kills the running shell group.
//!
//! Exit statuses: 0 after a clean `close`/`closed` exchange; 2 for usage
//! errors (bad flags, missing root); 1 for wire or execution-evidence
//! failures. A `cancel` retires the id without publishing a result.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use llxprt_tool_wire::{Assembler, Frame, Kind, WireError};
use llxprt_tools::{
    execute_tool_with_limit, ShellConfig, ShellTimeoutPolicy, ToolConfig, WorkspaceCap,
};

/// How often a running tool is checked, and its shell group re-killed.
const POLL: Duration = Duration::from_millis(10);
const SIGKILL: i32 = 9;
/// Longest a cancelled or orphaned tool may take to return before the worker
/// exits without it.
const STOP_BOUND: Duration = Duration::from_secs(10);
/// Matches the host's one-MiB maximum serialized arguments per turn.
const MAX_RECONSTRUCTED_ARGS: usize = 1024 * 1024;
const MAX_DEFERRED_BYTES: usize = 2 * 1024 * 1024;
const MAX_DEFERRED_FRAMES: usize = 2048;
const MAX_OPEN_CALLS: usize = 512;

struct Options {
    root: PathBuf,
    build: String,
    allow_shell: bool,
    max_output_bytes: usize,
    max_shell_output: usize,
    timeout_seconds: u64,
    env: Vec<(String, String)>,
    digest_size_floor: usize,
}

fn usage() -> String {
    "usage: llxprt-code-rs-tools --root DIR --build ID [--allow-shell] \
     [--max-output-bytes N] [--max-shell-output N] [--timeout-seconds N] \
     [--digest-size-floor N] [--env KEY=VALUE]..."
        .to_string()
}

fn parse_args(args: &[String]) -> Result<Options, String> {
    let mut opts = Options {
        root: PathBuf::new(),
        build: String::new(),
        allow_shell: false,
        max_output_bytes: llxprt_tools::output_limits::MAX_TOOL_OUTPUT_DEFAULT,
        max_shell_output: llxprt_tools::output_limits::MAX_SHELL_OUTPUT_DEFAULT,
        timeout_seconds: 120,
        env: Vec::new(),
        digest_size_floor: 1024,
    };
    let mut i = 0;
    let take_value = |args: &[String], i: &mut usize, flag: &str| -> Result<String, String> {
        *i += 1;
        args.get(*i)
            .cloned()
            .ok_or_else(|| format!("{flag} requires a value"))
    };
    while i < args.len() {
        match args[i].as_str() {
            "--root" => opts.root = PathBuf::from(take_value(args, &mut i, "--root")?),
            "--build" => opts.build = take_value(args, &mut i, "--build")?,
            "--allow-shell" => opts.allow_shell = true,
            "--max-output-bytes" => {
                opts.max_output_bytes = take_value(args, &mut i, "--max-output-bytes")?
                    .parse()
                    .map_err(|_| "--max-output-bytes must be a positive integer".to_string())?;
            }
            "--max-shell-output" => {
                opts.max_shell_output = take_value(args, &mut i, "--max-shell-output")?
                    .parse()
                    .map_err(|_| "--max-shell-output must be a positive integer".to_string())?;
            }
            "--timeout-seconds" => {
                opts.timeout_seconds = take_value(args, &mut i, "--timeout-seconds")?
                    .parse()
                    .map_err(|_| "--timeout-seconds must be a non-negative integer".to_string())?;
            }
            "--digest-size-floor" => {
                opts.digest_size_floor = take_value(args, &mut i, "--digest-size-floor")?
                    .parse()
                    .map_err(|_| {
                    "--digest-size-floor must be a positive integer".to_string()
                })?;
            }
            "--env" => {
                let raw = take_value(args, &mut i, "--env")?;
                let (k, v) = raw
                    .split_once('=')
                    .ok_or_else(|| "--env requires KEY=VALUE".to_string())?;
                if k.is_empty() {
                    return Err("--env key must be nonempty".into());
                }
                opts.env.push((k.to_string(), v.to_string()));
            }
            other => return Err(format!("unknown flag: {other}")),
        }
        i += 1;
    }
    if opts.root.as_os_str().is_empty() {
        return Err("--root is required".into());
    }
    if opts.build.is_empty() {
        return Err("--build is required".into());
    }
    if opts.max_output_bytes == 0 || opts.max_shell_output == 0 || opts.digest_size_floor == 0 {
        return Err("byte bounds and digest floor must be positive".into());
    }
    Ok(opts)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let opts = match parse_args(&args) {
        Ok(o) => o,
        Err(message) => {
            eprintln!("error: {message}\n{}", usage());
            return ExitCode::from(2);
        }
    };
    match run(&opts) {
        Ok(()) => ExitCode::from(0),
        Err(WireError::Io(message)) => {
            eprintln!("error: wire: {message}");
            ExitCode::from(1)
        }
        Err(other) => {
            eprintln!("error: {other}");
            ExitCode::from(1)
        }
    }
}

fn run(opts: &Options) -> Result<(), WireError> {
    let ws =
        WorkspaceCap::open(&opts.root).map_err(|e| WireError::Io(format!("open root: {e}")))?;
    let output = Output::stdout();
    serve(&mut Inbox::stdin(), &output, opts, &ws)
}

struct Output(mpsc::SyncSender<(Frame, Option<mpsc::Sender<()>>)>);

impl Output {
    fn stdout() -> Self {
        let (sender, receiver) = mpsc::sync_channel::<(Frame, Option<mpsc::Sender<()>>)>(16);
        std::thread::spawn(move || {
            let stdout = io::stdout();
            let mut writer = stdout.lock();
            while let Ok((frame, done)) = receiver.recv() {
                if let Err(error) = llxprt_tool_wire::write_frame(&mut writer, &frame) {
                    eprintln!("error: output failed: {error}");
                    break;
                }
                if let Some(done) = done {
                    let _ = done.send(());
                }
            }
        });
        Self(sender)
    }

    fn send(&self, frame: Frame) -> Result<(), WireError> {
        let (done, written) = mpsc::channel();
        self.0
            .send((frame, Some(done)))
            .map_err(|_| WireError::Io("worker output closed".into()))?;
        written
            .recv()
            .map_err(|_| WireError::Io("worker output closed".into()))
    }
}

/// Host frames, read on their own thread so they are seen while a tool runs.
struct Inbox {
    frames: mpsc::Receiver<Result<Frame, WireError>>,
    /// Frames that arrived during execution, still to be served in order.
    deferred: VecDeque<Frame>,
    deferred_bytes: usize,
    cancelled_deferred: HashSet<u64>,
    open_calls: HashSet<u64>,
}

impl Inbox {
    fn stdin() -> Inbox {
        let (sender, frames) = mpsc::sync_channel(16);
        std::thread::spawn(move || {
            let mut reader = io::stdin().lock();
            loop {
                let frame = llxprt_tool_wire::read_frame(&mut reader);
                let last = frame.is_err();
                if sender.send(frame).is_err() || last {
                    break;
                }
            }
        });
        Inbox {
            frames,
            deferred: VecDeque::new(),
            deferred_bytes: 0,
            cancelled_deferred: HashSet::new(),
            open_calls: HashSet::new(),
        }
    }

    fn next(&mut self) -> Result<Frame, WireError> {
        match self.deferred.pop_front() {
            Some(frame) => {
                self.deferred_bytes -= frame_cost(&frame);
                Ok(frame)
            }
            None => self
                .frames
                .recv()
                .map_err(|_| WireError::Io("host input closed".into()))?,
        }
    }

    fn defer(&mut self, frame: Frame) -> Result<(), WireError> {
        let bytes = frame_cost(&frame);
        if self.deferred.len() >= MAX_DEFERRED_FRAMES
            || self.deferred_bytes.saturating_add(bytes) > MAX_DEFERRED_BYTES
        {
            return Err(WireError::Io(
                "deferred worker input exceeded bounds".into(),
            ));
        }
        self.deferred_bytes += bytes;
        self.deferred.push_back(frame);
        Ok(())
    }

    fn take_deferred_cancel(&mut self, id: u64) -> bool {
        self.cancelled_deferred.remove(&id)
    }

    fn call_opened(&mut self, id: u64) {
        self.open_calls.insert(id);
    }

    fn defer_supervised_frame(&mut self, frame: Frame, id: u64) -> Result<bool, WireError> {
        if frame.kind == Kind::Cancel && frame.id == id {
            return Ok(true);
        }
        if frame.kind == Kind::Cancel && self.open_calls.remove(&frame.id) {
            self.defer_open_call_cancel(frame)?;
            return Ok(false);
        }
        if frame.kind == Kind::Cancel {
            self.cancel_queued_call(frame.id)?;
        }
        self.defer(frame)?;
        Ok(false)
    }

    fn defer_open_call_cancel(&mut self, frame: Frame) -> Result<(), WireError> {
        self.remove_deferred_call(frame.id);
        self.cancelled_deferred.insert(frame.id);
        self.defer(frame)
    }

    fn cancel_queued_call(&mut self, id: u64) -> Result<(), WireError> {
        let queued = self
            .deferred
            .iter()
            .any(|deferred| deferred.kind == Kind::Call && deferred.id == id);
        if !queued {
            return Ok(());
        }

        let mut sequence = Assembler::new();
        sequence.open(id, MAX_RECONSTRUCTED_ARGS)?;
        let mut saw_call = false;
        let mut ended = false;
        for deferred in self.deferred.iter().filter(|deferred| deferred.id == id) {
            if ended {
                return Err(WireError::Io("frames follow deferred call end".into()));
            }
            match deferred.kind {
                Kind::Call if !saw_call => saw_call = true,
                Kind::Call => return Err(WireError::Io("duplicate deferred call".into())),
                Kind::Args if saw_call => {
                    let seq = field_u64(deferred, "seq").unwrap_or(0);
                    let data = field_str(deferred, "data").unwrap_or("");
                    sequence.chunk(id, seq, data)?;
                }
                Kind::End if saw_call => {
                    sequence.end(id)?;
                    ended = true;
                }
                _ => return Err(WireError::Io("invalid deferred call sequence".into())),
            }
        }

        self.remove_deferred_call(id);
        self.cancelled_deferred.insert(id);
        Ok(())
    }

    fn remove_deferred_call(&mut self, id: u64) {
        let mut removed_bytes = 0;
        self.deferred.retain(|deferred| {
            if deferred.id == id {
                removed_bytes += frame_cost(deferred);
                false
            } else {
                true
            }
        });
        self.deferred_bytes -= removed_bytes;
    }

    /// Watch the host while the tool runs as `id`, until `done` is dropped.
    /// A `cancel` or lost input kills its shell group. `Ok(true)` means the
    /// host cancelled it.
    fn supervise(&mut self, id: u64, done: mpsc::Receiver<()>) -> Result<bool, WireError> {
        let mut cancelled = false;
        let mut lost = None;
        let mut stopping: Option<Instant> = None;
        while done.try_recv() == Err(mpsc::TryRecvError::Empty) {
            if lost.is_some() {
                std::thread::sleep(POLL);
            } else {
                match self.frames.recv_timeout(POLL) {
                    Ok(Ok(frame)) => match self.defer_supervised_frame(frame, id) {
                        Ok(was_cancelled) => cancelled |= was_cancelled,
                        Err(error) => lost = Some(error),
                    },
                    Ok(Err(error)) => lost = Some(error),
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        lost = Some(WireError::Io("host input closed".into()));
                    }
                }
            }
            if cancelled || lost.is_some() {
                // Repeated so a command spawned after the request dies too.
                llxprt_tools::process::kill_active_group(SIGKILL);
                if stopping.get_or_insert_with(Instant::now).elapsed() >= STOP_BOUND {
                    eprintln!("error: tool did not stop");
                    std::process::exit(1);
                }
            }
        }
        match lost {
            Some(error) => Err(error),
            None => Ok(cancelled),
        }
    }
}
fn frame_cost(frame: &Frame) -> usize {
    frame.fields.iter().fold(32, |total, (key, value)| {
        let value_bytes = value
            .as_str()
            .map(str::len)
            .unwrap_or_else(|| value.to_string().len());
        total.saturating_add(key.len()).saturating_add(value_bytes)
    })
}

struct Pending {
    name: String,
    result_cap: usize,
    output_cap: usize,
    shell_cap: usize,
    digest_floor: usize,
    read_hint: Option<usize>,
    timeouts: ShellTimeoutPolicy,
}

impl Pending {
    fn from_call(frame: &Frame, opts: &Options) -> Pending {
        let bytes = |name| field_u64(frame, name).map(|n| usize::try_from(n).unwrap_or(usize::MAX));
        let millis = |name| field_u64(frame, name).map(Duration::from_millis);
        let flag = Some(Duration::from_secs(opts.timeout_seconds));
        let timeouts = match field_u64(frame, "output_cap") {
            Some(_) => ShellTimeoutPolicy {
                default: millis("shell_timeout_ms"),
                maximum: millis("shell_timeout_max_ms"),
            },
            None => ShellTimeoutPolicy {
                default: flag,
                maximum: flag,
            },
        };
        Pending {
            name: field_str(frame, "name").unwrap_or("").to_string(),
            result_cap: bytes("result_cap").unwrap_or(0),
            output_cap: bytes("output_cap").unwrap_or(opts.max_output_bytes),
            shell_cap: bytes("shell_cap").unwrap_or(opts.max_shell_output),
            digest_floor: bytes("digest_floor").unwrap_or(opts.digest_size_floor),
            read_hint: bytes("read_hint"),
            timeouts,
        }
    }
}

fn field_str<'a>(frame: &'a Frame, name: &str) -> Option<&'a str> {
    frame.field(name).and_then(|v| v.as_str())
}

fn field_u64(frame: &Frame, name: &str) -> Option<u64> {
    frame.field(name).and_then(|v| v.as_u64())
}

fn send(writer: &Output, frame: Frame) -> Result<(), WireError> {
    writer.send(frame)
}

fn frame_with(kind: Kind, id: u64, fields: Vec<(&str, serde_json::Value)>) -> Frame {
    let mut map = serde_json::Map::new();
    for (k, v) in fields {
        map.insert(k.to_string(), v);
    }
    Frame::new(kind, id, map)
}

fn send_result(
    inbox: &mut Inbox,
    writer: &Output,
    id: u64,
    ok: bool,
    text: &str,
    cap: usize,
) -> Result<bool, WireError> {
    let bounded = truncate_utf8(text, cap);
    let mut result_sent = false;
    let mut seq = 0_u64;
    let mut offset = 0;
    let mut end_sent = false;
    let mut cancelled = false;
    let mut pending = None;
    loop {
        let frame = match pending.take() {
            Some(frame) => frame,
            None if !result_sent => {
                frame_with(Kind::Result, id, vec![("ok", serde_json::Value::Bool(ok))])
            }
            None if offset < bounded.len() => {
                let mut end = (offset + 1024).min(bounded.len());
                while !bounded.is_char_boundary(end) {
                    end -= 1;
                }
                let data = bounded[offset..end].to_string();
                offset = end;
                let frame = frame_with(
                    Kind::Data,
                    id,
                    vec![
                        ("seq", serde_json::Value::from(seq)),
                        ("data", serde_json::Value::String(data)),
                    ],
                );
                seq += 1;
                frame
            }
            None if !end_sent => {
                end_sent = true;
                frame_with(Kind::End, id, vec![])
            }
            None => break,
        };
        match writer.0.try_send((frame, None)) {
            Ok(()) => {
                result_sent = true;
                if end_sent && offset == bounded.len() {
                    break;
                }
            }
            Err(mpsc::TrySendError::Disconnected(_)) => {
                return Err(WireError::Io("worker output closed".into()));
            }
            Err(mpsc::TrySendError::Full((frame, _))) => {
                pending = Some(frame);
                if wait_for_output(inbox, id)? {
                    cancelled = true;
                    break;
                }
            }
        }
    }
    if cancelled {
        send(writer, frame_with(Kind::Cancelled, id, vec![]))?;
    }
    Ok(cancelled)
}

fn wait_for_output(inbox: &mut Inbox, id: u64) -> Result<bool, WireError> {
    match inbox.frames.recv_timeout(POLL) {
        Ok(Ok(frame)) => inbox.defer_supervised_frame(frame, id),
        Ok(Err(error)) => Err(error),
        Err(mpsc::RecvTimeoutError::Timeout) => Ok(false),
        Err(mpsc::RecvTimeoutError::Disconnected) => Err(WireError::Io("host input closed".into())),
    }
}

fn truncate_utf8(text: &str, cap: usize) -> &str {
    if text.len() <= cap {
        return text;
    }
    let mut end = cap;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn serve(
    inbox: &mut Inbox,
    writer: &Output,
    opts: &Options,
    ws: &WorkspaceCap,
) -> Result<(), WireError> {
    let mut state = ServeState::new();
    loop {
        let frame = inbox.next()?;
        match frame.kind {
            Kind::Hello => state.hello(writer, opts, &frame)?,
            Kind::Call => {
                inbox.call_opened(frame.id);
                state.call(opts, frame)?;
            }
            Kind::Args => state.args(frame)?,
            Kind::End => state.end(inbox, writer, opts, ws, frame)?,
            Kind::Cancel => state.cancel(inbox, writer, frame)?,
            Kind::Close => return state.close(writer),
            Kind::Ready | Kind::Result | Kind::Data | Kind::Cancelled | Kind::Closed => {
                return Err(WireError::Io(format!(
                    "unexpected host frame kind {}",
                    frame.kind
                )));
            }
        }
    }
}

struct ServeState {
    assembler: Assembler,
    pending: HashMap<u64, Pending>,
    greeted: bool,
    last_call_id: u64,
    retired_through: u64,
    reconstructed_args: usize,
}

impl ServeState {
    fn new() -> Self {
        Self {
            assembler: Assembler::new(),
            pending: HashMap::new(),
            greeted: false,
            last_call_id: 0,
            retired_through: 0,
            reconstructed_args: 0,
        }
    }

    fn hello(&mut self, writer: &Output, opts: &Options, frame: &Frame) -> Result<(), WireError> {
        if self.greeted {
            return Err(WireError::DuplicateSequence { id: 0 });
        }
        if field_str(frame, "build").unwrap_or("") != opts.build {
            return Err(WireError::InvalidJson(
                "hello build does not match worker build".into(),
            ));
        }
        self.greeted = true;
        send(
            writer,
            frame_with(
                Kind::Ready,
                0,
                vec![
                    ("build", serde_json::Value::String(opts.build.clone())),
                    (
                        "protocol",
                        serde_json::Value::from(llxprt_tool_wire::PROTOCOL_VERSION),
                    ),
                ],
            ),
        )
    }

    fn call(&mut self, opts: &Options, frame: Frame) -> Result<(), WireError> {
        if !self.greeted {
            return Err(WireError::Io("call before hello".into()));
        }
        if frame.id <= self.last_call_id {
            return Err(WireError::DuplicateSequence { id: frame.id });
        }
        if self.pending.len() == MAX_OPEN_CALLS {
            return Err(WireError::Io("too many open worker calls".into()));
        }
        self.last_call_id = frame.id;
        self.assembler.open(frame.id, MAX_RECONSTRUCTED_ARGS)?;
        self.pending
            .insert(frame.id, Pending::from_call(&frame, opts));
        Ok(())
    }

    fn args(&mut self, frame: Frame) -> Result<(), WireError> {
        let seq = field_u64(&frame, "seq").unwrap_or(0);
        let data = field_str(&frame, "data").unwrap_or("");
        if self.reconstructed_args.saturating_add(data.len()) > MAX_RECONSTRUCTED_ARGS {
            return Err(WireError::OverAllowance {
                id: frame.id,
                allowance: MAX_RECONSTRUCTED_ARGS,
            });
        }
        self.assembler.chunk(frame.id, seq, data)?;
        self.reconstructed_args += data.len();
        Ok(())
    }

    fn end(
        &mut self,
        inbox: &mut Inbox,
        writer: &Output,
        opts: &Options,
        ws: &WorkspaceCap,
        frame: Frame,
    ) -> Result<(), WireError> {
        inbox.open_calls.remove(&frame.id);
        if inbox.take_deferred_cancel(frame.id) {
            let discarded = self.assembler.end(frame.id)?;
            self.reconstructed_args -= discarded.len();
            self.pending.remove(&frame.id);
            self.retired_through = self.retired_through.max(frame.id);
            return send(writer, frame_with(Kind::Cancelled, frame.id, vec![]));
        }
        let assembled = self.assembler.end(frame.id)?;
        self.reconstructed_args -= assembled.len();
        let pending = self
            .pending
            .remove(&frame.id)
            .ok_or(WireError::StaleId { id: frame.id })?;
        execute_and_reply(inbox, writer, opts, ws, frame.id, pending, assembled)?;
        self.retired_through = self.retired_through.max(frame.id);
        Ok(())
    }

    fn cancel(
        &mut self,
        inbox: &mut Inbox,
        writer: &Output,
        frame: Frame,
    ) -> Result<(), WireError> {
        if inbox.take_deferred_cancel(frame.id) {
            if self.assembler.is_open(frame.id) {
                let discarded = self.assembler.end(frame.id)?;
                self.reconstructed_args -= discarded.len();
                self.pending.remove(&frame.id);
            }
            inbox.open_calls.remove(&frame.id);
            self.last_call_id = self.last_call_id.max(frame.id);
            self.retired_through = self.retired_through.max(frame.id);
            return send(writer, frame_with(Kind::Cancelled, frame.id, vec![]));
        }
        if frame.id <= self.retired_through && !self.assembler.is_open(frame.id) {
            return Ok(());
        }
        if !self.assembler.is_open(frame.id) {
            return Err(WireError::CancelNotOpen { id: frame.id });
        }
        let discarded = self.assembler.end(frame.id)?;
        self.reconstructed_args -= discarded.len();
        self.pending.remove(&frame.id);
        inbox.open_calls.remove(&frame.id);
        self.retired_through = self.retired_through.max(frame.id);
        send(writer, frame_with(Kind::Cancelled, frame.id, vec![]))
    }

    fn close(&self, writer: &Output) -> Result<(), WireError> {
        if !self.greeted {
            return Err(WireError::Io("close before hello".into()));
        }
        if self.assembler.open_count() > 0 || !self.pending.is_empty() {
            return Err(WireError::CloseWithOpenSequences {
                count: self.assembler.open_count() + self.pending.len(),
            });
        }
        send(writer, frame_with(Kind::Closed, 0, vec![]))
    }
}

fn execute_and_reply(
    inbox: &mut Inbox,
    writer: &Output,
    opts: &Options,
    ws: &WorkspaceCap,
    id: u64,
    pending: Pending,
    assembled_args: String,
) -> Result<(), WireError> {
    if pending.read_hint.is_some() && pending.name != "read_file" {
        return Err(WireError::InvalidJson(
            "read hint is only valid for read_file".into(),
        ));
    }
    let mut args: serde_json::Value =
        match serde_json::from_str::<serde_json::Value>(&assembled_args) {
            Ok(v) if v.is_object() => v,
            _ => {
                return send_result(
                    inbox,
                    writer,
                    id,
                    false,
                    "error: arguments must be a JSON object",
                    pending.result_cap,
                )
                .map(|_| ());
            }
        };
    let body_budget = pending.result_cap.min(pending.output_cap);
    if let Some(read_hint) = pending.read_hint {
        apply_read_hint(&mut args, read_hint, body_budget)?;
    }
    let config = ToolConfig {
        ws: ws
            .try_clone()
            .map_err(|e| WireError::Io(format!("clone workspace: {e}")))?,
        max_output_bytes: pending.output_cap,
        digest_size_floor: pending.digest_floor,
        shell: ShellConfig {
            max_shell_output: pending.shell_cap,
            timeouts: pending.timeouts,
            allow_shell: opts.allow_shell,
            guest_env: opts.env.clone(),
        },
    };
    // The workspace capability stays on this thread; the watcher takes the
    // host input.
    let (cancelled, (ok, text)) = std::thread::scope(|scope| {
        let (running, done) = mpsc::channel::<()>();
        let inbox_ref = &mut *inbox;
        let watcher = scope.spawn(move || inbox_ref.supervise(id, done));
        let outcome = execute_tool_with_limit(
            std::path::Path::new("."),
            &pending.name,
            args,
            &config,
            body_budget,
        );
        drop(running);
        let cancelled = watcher
            .join()
            .map_err(|_| WireError::Io("host watcher panicked".into()))??;
        Ok::<_, WireError>((cancelled, outcome))
    })?;
    if cancelled {
        return send(writer, frame_with(Kind::Cancelled, id, vec![]));
    }
    send_result(inbox, writer, id, ok, &text, pending.result_cap).map(|_| ())
}

fn apply_read_hint(
    args: &mut serde_json::Value,
    read_hint: usize,
    body_budget: usize,
) -> Result<(), WireError> {
    let object = args
        .as_object_mut()
        .ok_or_else(|| WireError::InvalidJson("arguments must be an object".into()))?;
    let user_limit = match object.get("max_output_bytes") {
        Some(value) => match value.as_u64().and_then(|n| usize::try_from(n).ok()) {
            Some(limit) => Some(limit),
            None => return Ok(()),
        },
        None => None,
    };
    let effective_hint = user_limit
        .map_or(read_hint, |limit| read_hint.min(limit))
        .min(body_budget);
    object.insert(
        "max_output_bytes".into(),
        serde_json::Value::from(effective_hint),
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::apply_read_hint;

    #[test]
    fn read_hint_preserves_a_smaller_user_limit_like_direct_execution() {
        let mut args = serde_json::json!({"path": "sample.txt", "max_output_bytes": 7});

        apply_read_hint(&mut args, 100, 80).expect("valid read_file args");

        assert_eq!(args["max_output_bytes"], 7);
    }

    #[test]
    fn read_hint_is_bounded_by_the_worker_body_budget() {
        let mut args = serde_json::json!({"path": "sample.txt"});

        apply_read_hint(&mut args, 100, 80).expect("valid read_file args");

        assert_eq!(args["max_output_bytes"], 80);
    }

    #[test]
    fn read_hint_does_not_replace_invalid_user_limits() {
        for invalid in [
            serde_json::json!(-1),
            serde_json::json!(1.5),
            serde_json::json!("12"),
        ] {
            let mut args = serde_json::json!({"path": "sample.txt", "max_output_bytes": invalid});
            let original = args.clone();

            apply_read_hint(&mut args, 100, 80).expect("read hint is independent of invalid input");

            assert_eq!(args, original);
        }
    }
}
