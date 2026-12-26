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

use std::collections::{HashMap, VecDeque};
use std::io::{self, Write};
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
    let stdout = io::stdout();
    let mut writer = stdout.lock();
    serve(&mut Inbox::stdin(), &mut writer, opts, &ws)
}

/// Host frames, read on their own thread so they are seen while a tool runs.
struct Inbox {
    frames: mpsc::Receiver<Result<Frame, WireError>>,
    /// Frames that arrived during execution, still to be served in order.
    deferred: VecDeque<Frame>,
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
        }
    }

    fn next(&mut self) -> Result<Frame, WireError> {
        match self.deferred.pop_front() {
            Some(frame) => Ok(frame),
            None => self
                .frames
                .recv()
                .map_err(|_| WireError::Io("host input closed".into()))?,
        }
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
                    Ok(Ok(frame)) if frame.kind == Kind::Cancel && frame.id == id => {
                        cancelled = true;
                    }
                    Ok(Ok(frame)) => self.deferred.push_back(frame),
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

struct Pending {
    name: String,
    result_cap: usize,
    output_cap: usize,
    shell_cap: usize,
    digest_floor: usize,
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

fn send(writer: &mut impl Write, frame: Frame) -> Result<(), WireError> {
    llxprt_tool_wire::write_frame(writer, &frame)
}

fn frame_with(kind: Kind, id: u64, fields: Vec<(&str, serde_json::Value)>) -> Frame {
    let mut map = serde_json::Map::new();
    for (k, v) in fields {
        map.insert(k.to_string(), v);
    }
    Frame::new(kind, id, map)
}

fn send_result(
    writer: &mut impl Write,
    id: u64,
    ok: bool,
    text: &str,
    cap: usize,
) -> Result<(), WireError> {
    send(
        writer,
        frame_with(Kind::Result, id, vec![("ok", serde_json::Value::Bool(ok))]),
    )?;
    let bounded = truncate_utf8(text, cap);
    for (seq, chunk) in bounded.chars().collect::<Vec<_>>().chunks(1024).enumerate() {
        let seq = seq as u64;
        let data: String = chunk.iter().collect();
        send(
            writer,
            frame_with(
                Kind::Data,
                id,
                vec![
                    ("seq", serde_json::Value::from(seq)),
                    ("data", serde_json::Value::String(data)),
                ],
            ),
        )?;
    }
    send(writer, frame_with(Kind::End, id, vec![]))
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
    writer: &mut impl Write,
    opts: &Options,
    ws: &WorkspaceCap,
) -> Result<(), WireError> {
    let mut assembler = Assembler::new();
    let mut pending: HashMap<u64, Pending> = HashMap::new();
    let mut greeted = false;
    // The last id answered, whose cancel may still be in flight.
    let mut answered = 0;
    loop {
        let frame = inbox.next()?;
        match frame.kind {
            Kind::Hello => {
                if greeted {
                    return Err(WireError::DuplicateSequence { id: 0 });
                }
                let build = field_str(&frame, "build").unwrap_or("");
                if build != opts.build {
                    return Err(WireError::InvalidJson(
                        "hello build does not match worker build".into(),
                    ));
                }
                greeted = true;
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
                )?;
            }
            Kind::Call => {
                if !greeted {
                    return Err(WireError::Io("call before hello".into()));
                }
                assembler.open(frame.id, usize::MAX / 2)?;
                pending.insert(frame.id, Pending::from_call(&frame, opts));
            }
            Kind::Args => {
                let seq = field_u64(&frame, "seq").unwrap_or(0);
                let data = field_str(&frame, "data").unwrap_or("");
                assembler.chunk(frame.id, seq, data)?;
            }
            Kind::End => {
                let assembled = assembler.end(frame.id)?;
                let Some(pending_entry) = pending.remove(&frame.id) else {
                    return Err(WireError::StaleId { id: frame.id });
                };
                execute_and_reply(inbox, writer, opts, ws, frame.id, pending_entry, assembled)?;
                answered = frame.id;
            }
            // Lost the race to the result already sent.
            Kind::Cancel if frame.id == answered => {}
            Kind::Cancel => {
                // Only an id with an open args sequence can be retired
                // here. A cancel for a pending (header-received) or
                // unknown id is not open, and must fail fast rather
                // than silently dropping other pending calls.
                if !assembler.is_open(frame.id) {
                    return Err(WireError::CancelNotOpen { id: frame.id });
                }
                // Retire only this id: other open sequences stay
                // cancellable/completable, unlike a blanket clear.
                let _ = assembler.end(frame.id);
                pending.remove(&frame.id);
                send(writer, frame_with(Kind::Cancelled, frame.id, vec![]))?;
            }
            Kind::Close => {
                if !greeted {
                    return Err(WireError::Io("close before hello".into()));
                }
                if assembler.open_count() > 0 || !pending.is_empty() {
                    return Err(WireError::CloseWithOpenSequences {
                        count: assembler.open_count() + pending.len(),
                    });
                }
                send(writer, frame_with(Kind::Closed, 0, vec![]))?;
                return Ok(());
            }
            Kind::Ready | Kind::Result | Kind::Data | Kind::Cancelled | Kind::Closed => {
                return Err(WireError::Io(format!(
                    "unexpected host frame kind {}",
                    frame.kind
                )));
            }
        }
    }
}

fn execute_and_reply(
    inbox: &mut Inbox,
    writer: &mut impl Write,
    opts: &Options,
    ws: &WorkspaceCap,
    id: u64,
    pending: Pending,
    assembled_args: String,
) -> Result<(), WireError> {
    let args: serde_json::Value = match serde_json::from_str::<serde_json::Value>(&assembled_args) {
        Ok(v) if v.is_object() => v,
        _ => {
            return send_result(
                writer,
                id,
                false,
                "error: arguments must be a JSON object",
                pending.result_cap,
            );
        }
    };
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
    let body_budget = pending.result_cap.min(pending.output_cap);
    // The workspace capability stays on this thread; the watcher takes the
    // host input.
    let (cancelled, (ok, text)) = std::thread::scope(|scope| {
        let (running, done) = mpsc::channel::<()>();
        let watcher = scope.spawn(move || inbox.supervise(id, done));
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
    send_result(writer, id, ok, &text, pending.result_cap)
}
