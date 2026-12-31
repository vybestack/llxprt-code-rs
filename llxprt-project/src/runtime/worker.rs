//! Bounded duplex transport. Reaping and pipe EOF are separate observations:
//! a successful wait must not discard buffered frames (or prove a final).
use super::*;
use std::{
    io::{ErrorKind, Read, Write},
    os::fd::AsRawFd,
    process::{Child, ExitStatus, Stdio},
    time::{Duration, Instant},
};
// Debug-only rendezvous for process-boundary crash tests. No signal handling
// or alternate dispatch path; the test kills its own detached session leader.
#[cfg(any(debug_assertions, feature = "fixtures"))]
fn boundary(cat: &Catalog, point: &str) {
    if cat.fixture && cat.home.join(format!("hold-{point}")).is_file() {
        let _ = std::fs::File::create_new(cat.home.join("at-boundary"));
        let until = Instant::now() + Duration::from_secs(15);
        while Instant::now() < until {
            if cat.home.join("release-boundary").is_file() {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        std::process::exit(4);
    }
}
#[cfg(not(any(debug_assertions, feature = "fixtures")))]
fn boundary(_: &Catalog, _: &str) {}
const MAX: usize = 1 << 20;
struct Owned {
    child: Child,
    grace_end: Option<Instant>,
}
impl Owned {
    fn reaped(&mut self, end: Instant) -> bool {
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => return true,
                Ok(None) if Instant::now() < end => std::thread::sleep(Duration::from_millis(20)),
                _ => return false,
            }
        }
    }
}
impl Drop for Owned {
    fn drop(&mut self) {
        // exchange's locally owned pipes drop first. Managed EOF requests
        // cooperative shutdown even when the frame parser failed.
        self.child.stdin.take();
        let grace = self
            .grace_end
            .unwrap_or_else(|| Instant::now() + Duration::from_secs(5));
        if self.reaped(grace) {
            return;
        }
        // SAFETY: only signal our own unreaped child, never a recorded PID.
        if matches!(self.child.try_wait(), Ok(None)) {
            unsafe {
                libc::kill(self.child.id() as i32, libc::SIGTERM);
            }
        }
        if !self.reaped(Instant::now() + Duration::from_secs(2)) {
            let _ = self.child.kill();
            if !self.reaped(Instant::now() + Duration::from_secs(2)) {
                // Do not admit more work on an unproven release. Leave the
                // dispatch fenced for recovery by the next owner.
                std::process::exit(4);
            }
        }
    }
}
fn nonblock(fd: &impl AsRawFd) -> Result<()> {
    // SAFETY: the child pipe remains borrowed; only our end changes mode.
    if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) } < 0 {
        return Err(Error::Unavailable);
    }
    Ok(())
}
#[derive(Default)]
struct Frames {
    buf: Vec<u8>,
    overflow: bool,
}
impl Frames {
    fn feed(
        &mut self,
        bytes: &[u8],
        cap: usize,
        mut emit: impl FnMut(Option<Value>) -> Result<()>,
    ) -> Result<()> {
        for part in bytes.split_inclusive(|b| *b == b'\n') {
            self.overflow |= self.buf.len() + part.len() > cap + 1;
            if !self.overflow {
                self.buf.extend_from_slice(part)
            }
            if part.ends_with(b"\n") {
                emit(
                    serde_json::from_slice(&self.buf)
                        .ok()
                        .filter(|_| !self.overflow),
                )?;
                self.buf.clear();
                self.overflow = false;
            }
        }
        Ok(())
    }
}
#[derive(Default)]
struct Output {
    started: Option<Value>,
    terminal: Option<Value>,
    events: Vec<Value>,
    lost: bool,
    acks: Vec<Value>,
    sequence: u64,
    start: Option<Value>,
    starts: usize,
}
impl Output {
    fn stdout(&mut self, v: Option<Value>, probe: bool, job: &Job) -> Result<()> {
        let v = v.ok_or(Error::Unavailable)?;
        if self.terminal.is_some() {
            return Err(Error::Unavailable);
        }
        if probe {
            self.terminal = Some(v);
            return Ok(());
        }
        if v["epoch"] != job.epoch {
            return Err(Error::Unavailable);
        }
        match v["kind"].as_str() {
            Some("started")
                if self.started.is_none()
                    && v["id"] == job.id
                    && v["session"] == job.spec.session
                    && v["branch"].is_string()
                    && v["turn"].is_u64()
                    && v["attempt"].is_u64()
                    && v["journal"].is_string()
                    && v.to_string().len() <= 22000 =>
            {
                self.events.push(json!({"kind":"started"}));
                self.started = Some(v)
            }
            Some("nudge.ack" | "cancel.ack")
                if v["v"] == 1
                    && v["run"] == job.id
                    && v["seq"] == self.sequence + 1
                    && self.sequence < 32 =>
            {
                self.sequence += 1;
                if v["kind"] == "nudge.ack" {
                    self.acks.push(v)
                }
            }
            Some("session.start")
                if job.spec.delegation.is_some()
                    && self.started.is_some()
                    && self.start.is_none()
                    && self.starts < 4
                    && v["v"] == 1
                    && v["run"] == job.id
                    && matches!(v["round"].as_u64(), Some(1..=4))
                    && matches!(v["ordinal"].as_u64(), Some(0..=3))
                    && v["args"].as_str().is_some_and(|a| a.len() <= 16384) =>
            {
                self.starts += 1;
                self.start = Some(v);
            }
            Some("final") => self.terminal = Some(v),
            _ => return Err(Error::Unavailable),
        }
        Ok(())
    }
    fn stderr(&mut self, v: Option<Value>) -> Result<()> {
        match v {
            Some(v) if v["type"].is_string() && v.to_string().len() <= 16384 => {
                if self.events.len() >= 32 {
                    self.lost = true;
                    self.events.remove(0);
                }
                self.events.push(v)
            }
            _ => self.lost = true,
        }
        Ok(())
    }
    fn flush(&mut self, cat: &Catalog, job: &Job) -> Result<()> {
        if self.events.is_empty() && !self.lost {
            return Ok(());
        }
        if self.lost {
            self.events.insert(0, json!({"kind":"gap"}));
            self.lost = false;
        }
        let mut snapshot = self
            .started
            .clone()
            .unwrap_or_else(|| json!({"kind":"dispatch"}));
        snapshot["history"] = job.spec.history.clone();
        snapshot["latest"] = self.events.last().cloned().unwrap_or_default();
        cat.owner_update(|c| c.publish(&job.id, job.epoch, "running", &snapshot, &self.events))?;
        self.events.clear();
        Ok(())
    }
}
#[derive(PartialEq)]
enum Mode {
    Probe,
    Turn,
    Evidence,
}
fn request(cat: &Catalog, job: &Job, mode: Mode, deadline: Instant) -> Result<Vec<u8>> {
    let s = &job.spec;
    let d = &s.dest;
    let mut request = if mode == Mode::Evidence {
        json!({"v":1,"id":job.id,"op":"sessions.get","session":s.session,"cwd":d.workspace.path,"data":{"managed_evidence":1}})
    } else if mode == Mode::Probe {
        json!({"v":1,"id":job.id,"op":"capabilities"})
    } else {
        let remaining = deadline
            .saturating_duration_since(Instant::now())
            .as_millis();
        if remaining == 0 {
            return Err(Error::Unavailable);
        }
        json!({
            "v":1,"id":job.id,"op":"turn.run","tools":"none","prompt":s.prompt,
            "session":s.session,"cwd":d.workspace.path,"profile":d.profile,"profile_revision":d.revision,
            "data":{"managed":{
                "epoch":job.epoch,"environment":"discussion","config_identity":job.config_identity,
                "expected_head":s.head,"cwd_identity":[d.workspace.dev,d.workspace.ino],
                "limits":{"tool_calls":0,"wall_ms":remaining}
            }}
        })
    };
    if mode == Mode::Turn
        && let Some(token) = &job.reservation
    {
        request["tools"] = json!("native");
        let grant = &mut request["data"]["managed"];
        grant["environment"] = json!("writer");
        grant["reservation"] = json!(token);
        grant["limits"]["tool_calls"] = json!(1);
    }
    if mode == Mode::Turn
        && let Some(grant) = &s.delegation
    {
        request["tools"] = json!("native");
        request["data"]["managed"]["environment"] = json!(grant.environment());
        request["data"]["managed"]["limits"]["tool_calls"] = json!(4);
    }
    let mut wire = serde_json::to_vec(&request)?;
    if wire.len() > MAX {
        return Err(Error::Invalid);
    }
    wire.push(b'\n');
    if mode == Mode::Turn {
        cat.owner_update(|c| {
            let event = json!({"kind":"dispatch"});
            c.publish(
                &job.id,
                job.epoch,
                "running",
                &event,
                std::slice::from_ref(&event),
            )
        })?;
        boundary(cat, "before-write");
    }
    Ok(wire)
}
struct Writer {
    stdin: Option<std::process::ChildStdin>,
    wire: Vec<u8>,
    offset: usize,
    first: bool,
    sent: usize,
    sequence: usize,
    cancelling: Option<Instant>,
}
impl Writer {
    fn write(&mut self, cat: &Catalog, probe: bool) -> Result<()> {
        if self.offset < self.wire.len() {
            let input = self.stdin.as_mut().ok_or(Error::Unavailable)?;
            match input.write(&self.wire[self.offset..]) {
                Ok(n) => self.offset += n,
                Err(e) if !self.first && e.kind() == ErrorKind::BrokenPipe => {
                    self.offset = self.wire.len()
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => (),
                Err(_) => return Err(Error::Unavailable),
            }
            if self.offset == self.wire.len() {
                if self.first && !probe {
                    boundary(cat, "after-write");
                }
                self.first = false;
                if probe {
                    self.stdin.take();
                }
            }
        }
        Ok(())
    }
    fn update(&mut self, cat: &Catalog, job: &Job, data: &mut Output) -> Result<()> {
        data.flush(cat, job)?;
        let ready =
            data.terminal.is_none() && self.offset == self.wire.len() && self.cancelling.is_none();
        let (cancel, mut input) = cat
            .owner_update(|c| c.poll(job, &data.acks, self.sent, ready && data.start.is_none()))?;
        if ready
            && !cancel
            && let Some(frame) = data.start.take()
        {
            let result = match cat.owner_update(|c| c.start(job, &frame)) {
                Ok(receipt) => {
                    boundary(cat, "start-commit");
                    receipt
                }
                Err(e) if e.response().0 != 4 => e.response().1,
                Err(e) => return Err(e),
            };
            input = Some(
                json!({"reply":{"round":frame["round"],"ordinal":frame["ordinal"],"result":result}}),
            );
        }
        data.acks.clear();
        if cancel || data.terminal.is_none() {
            self.control(job, cancel, input)?;
        }
        Ok(())
    }
    fn control(&mut self, job: &Job, cancel: bool, input: Option<Value>) -> Result<()> {
        if self.cancelling.is_none() {
            if cancel {
                self.cancelling = Some(Instant::now() + Duration::from_secs(5));
            }
            if self.offset == self.wire.len() && (cancel || input.is_some()) {
                let mut frame = if cancel {
                    json!({"cancel":true})
                } else {
                    input.ok_or(Error::Protected)?
                };
                frame["v"] = json!(1);
                frame["epoch"] = json!(job.epoch);
                frame["run"] = json!(job.id);
                self.sequence += 1;
                frame["seq"] = json!(self.sequence);
                if !cancel && frame.get("reply").is_none() {
                    self.sent += 1;
                }
                self.wire = serde_json::to_vec(&frame)?;
                self.wire.push(b'\n');
                self.offset = 0;
            } else if cancel {
                self.stdin.take();
                self.offset = self.wire.len();
            }
        }
        Ok(())
    }
}
#[derive(Default)]
struct Pipes {
    out: Frames,
    err: Frames,
    eof: [bool; 2],
}
impl Pipes {
    fn drain<'a>(
        &mut self,
        stdout: &'a mut dyn Read,
        stderr: &'a mut dyn Read,
        data: &mut Output,
        probe: bool,
        job: &Job,
    ) -> Result<bool> {
        let mut buf = [0; 32768];
        let mut activity = false;
        for (i, pipe) in [stdout, stderr].into_iter().enumerate() {
            if self.eof[i] {
                continue;
            }
            match pipe.read(&mut buf) {
                Ok(0) => self.eof[i] = true,
                Ok(n) => {
                    activity = true;
                    if i == 0 {
                        self.out
                            .feed(&buf[..n], MAX, |v| data.stdout(v, probe, job))?
                    } else if !probe {
                        self.err.feed(&buf[..n], 16384, |v| data.stderr(v))?
                    }
                }
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => (),
                Err(_) => return Err(Error::Unavailable),
            }
        }
        Ok(activity)
    }
}
// None is a locally confirmed cancellation before the prompt terminator.
fn exchange(
    cat: &Catalog,
    job: &Job,
    deadline: Instant,
    mode: Mode,
) -> Result<Option<(Output, ExitStatus)>> {
    let probe = mode != Mode::Turn;
    let mut cmd = cat.process("llxprt-code-rs", false)?;
    cmd.args(["ui", "--api-version", "1"]);
    if !probe {
        cmd.arg("--jsonl");
    }
    let mut owned = Owned {
        grace_end: None,
        child: cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?,
    };
    let child = &mut owned.child;
    let stdin = child.stdin.take();
    let mut stdout = child.stdout.take().ok_or(Error::Unavailable)?;
    let mut stderr = child.stderr.take().ok_or(Error::Unavailable)?;
    nonblock(stdin.as_ref().ok_or(Error::Unavailable)?)?;
    nonblock(&stdout)?;
    nonblock(&stderr)?;
    let mut writer = Writer {
        stdin,
        wire: request(cat, job, mode, deadline)?,
        offset: 0,
        first: true,
        sent: 0,
        sequence: 0,
        cancelling: None,
    };
    let mut data = Output::default();
    let mut pipes = Pipes::default();
    let mut status = None;
    let mut flush = Instant::now();
    loop {
        if Instant::now() >= deadline
            || owned.grace_end.is_some_and(|limit| Instant::now() >= limit)
        {
            return Err(Error::Unavailable);
        }
        // Dispatch intent is durable, but cancellation or storage loss can
        // intervene before the first write (or while a partial frame stalls).
        if !probe && writer.first {
            let cancel = cat.owner_update(|c| {
                let s = &job.spec;
                if s.delegation.is_some() {
                    c.require_coordinator(&s.project, &s.session)?;
                }
                if c.destination(&s.project, &s.session).as_ref().ok() != Some(&s.dest) {
                    return Err(Error::Stale);
                }
                Ok(c.poll(job, &[], 0, false)?.0)
            })?;
            if cancel {
                // Only here can we prove the prompt LF never reached the child.
                return Ok(None);
            }
            if Instant::now() >= deadline {
                return Err(Error::Unavailable);
            }
        }
        writer.write(cat, probe)?;
        let activity = pipes.drain(&mut stdout, &mut stderr, &mut data, probe, job);
        // A repeated sequence still fails the exchange, but must not discard
        // valid ACKs earlier in the same read. Never forward more input here.
        if activity.is_err() && !data.acks.is_empty() {
            cat.owner_update(|c| c.poll(job, &data.acks, writer.sent, false))?;
        }
        let activity = activity?;
        #[cfg(any(debug_assertions, feature = "fixtures"))]
        if !data.acks.is_empty() && cat.fixture && cat.home.join("lose-disposition").is_file() {
            data.acks.retain(|ack| ack["status"] != "too_late");
        }
        if status.is_none() {
            status = child.try_wait()?;
        }
        if let Some(exit) = status.filter(|_| pipes.eof == [true, true]) {
            if !pipes.out.buf.is_empty() || pipes.out.overflow || writer.first {
                return Err(Error::Unavailable);
            }
            if !probe {
                boundary(cat, "terminal");
                data.lost |= pipes.err.overflow || !pipes.err.buf.is_empty();
                data.flush(cat, job)?;
                cat.owner_update(|c| c.poll(job, &data.acks, writer.sent, false))?;
            }
            return Ok(Some((data, exit)));
        }
        if !probe && flush.elapsed() >= Duration::from_millis(50) {
            writer.update(cat, job, &mut data)?;
            owned.grace_end = writer.cancelling;
            flush = Instant::now();
        }
        if !activity {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}
fn matches_history(page: &Value, head: &Value, start: &Value) -> bool {
    page["gap"] == true
        || (page["journal"] == head["journal"]
            && page["generation"] == head["generation"]
            && page["slices"].as_array().is_some_and(|rows| {
                !rows.is_empty()
                    && rows.iter().all(|row| {
                        row["branch"] == start["branch"]
                            && row["turn"] == start["turn"]
                            && row["attempt"] == start["attempt"]
                    })
            }))
}
fn valid_cursor(v: &Value, start: &Value) -> bool {
    let head = &v["head"];
    pinned_file(start)
        && head["file"] == start["file"]
        && head.to_string().len() <= 1024
        && head["journal"] == start["journal"]
        && head["generation"].is_u64()
        && head["tip"].is_u64()
        && head["identity"].as_array().is_some_and(|a| a.len() == 32)
        && v["history"].to_string().len() <= 16384
        && matches_history(&v["history"], head, start)
}
fn confirm_turn(job: &Job, output: Output, exit: ExitStatus) -> Result<(&'static str, Value)> {
    let v = output.terminal.ok_or(Error::Unavailable)?;
    if job.reservation.is_some() && v["cleanup"] != "verified" {
        return Err(Error::Unavailable);
    }
    let reply = &v["result"];
    let d = &reply["data"];
    if reply["v"] != 1 || reply["id"] != job.id {
        return Err(Error::Unavailable);
    }
    if reply["ok"] == false
        && !exit.success()
        && exit.code().is_some()
        && reply["error"]["exit"] == json!(exit.code())
    {
        let code = reply["error"]["code"]
            .as_str()
            .filter(|x| reference(x))
            .unwrap_or("worker_error");
        return Ok((
            if code == "external_busy" && output.started.is_none() {
                "external_busy"
            } else {
                "failed"
            },
            json!({"reason":code}),
        ));
    }
    let start = output.started.ok_or(Error::Unavailable)?;
    let declared = d["declared_tool_calls"]
        .as_u64()
        .ok_or(Error::Unavailable)?;
    let valid_cap = if job.spec.delegation.is_some() {
        (1..=4).contains(&declared)
    } else {
        declared == u64::from(job.reservation.is_some())
    };
    if !exit.success()
        || reply["ok"] != true
        || !reply["error"].is_null()
        || d["status"] != "ok"
        || d["session_id"] != job.spec.session
        || d["turn"] != start["turn"]
        || d["attempt"] != start["attempt"]
        || d["branch_id"] != start["branch"]
        || d["replayed"] != false
        || d["tool_calls"].as_u64().is_none_or(|n| n>declared)
        || !valid_cap
        // Native budget_exhausted is true for a zero-call allowance, even
        // on an ordinary answer. Check actual and declared calls instead.
        || !d["terminal_outcome"].is_null()
        || !valid_cursor(&v,&start)
    {
        return Err(Error::Unavailable);
    }
    let summary = d["summary"].as_str().ok_or(Error::Unavailable)?;
    Ok((
        "succeeded",
        json!({"branch":d["branch_id"],"turn":d["turn"],"attempt":d["attempt"],"head":v["head"],"history":v["history"],"summary":summary.chars().take(4096).collect::<String>(),"truncated":summary.chars().count()>4096}),
    ))
}
// Inspection uses a fresh read-only worker, never turn.run. A cursor is only
// eligible for *explicit* resume after matching the durable start identity.
pub(super) fn evidence(cat: &Catalog, job: &Job, start: &Value) -> Option<Value> {
    if start["kind"] != "started" {
        return None;
    }
    let (output, exit) = exchange(
        cat,
        job,
        Instant::now() + Duration::from_millis(1800),
        Mode::Evidence,
    )
    .ok()??;
    let v = output.terminal?;
    let data = &v["data"];
    if !exit.success()
        || v["id"] != job.id
        || v["ok"] != true
        || v["v"] != 1
        || data["session"] != job.spec.session
        || !pinned_file(start)
        || data["head"]["file"] != start["file"]
        || data["head"]["journal"] != start["journal"]
        || ["branch", "turn", "attempt"]
            .iter()
            .any(|k| data[*k] != start[*k])
    {
        return None;
    }
    Some(data.clone())
}
pub(super) fn execute(cat: &Catalog, mut job: Job) -> Result<()> {
    if let Err(reason) = job.reserve(cat) {
        return cat.owner_update(|c| {
            c.finish(
                &job,
                "failed",
                json!({"reason":reason,"retry":"new submission"}),
            )
        });
    }
    boundary(cat, "before-launch");
    let deadline = job.deadline;
    let capable = exchange(
        cat,
        &job,
        deadline.min(Instant::now() + Duration::from_secs(5)),
        Mode::Probe,
    )
    .ok()
    .flatten()
    .is_some_and(|(out, status)| {
        status.success()
            && out.terminal.is_some_and(|v| {
                v["id"] == job.id
                    && v["v"] == 1
                    && v["ok"] == true
                    && v["data"]["api_version"] == 1
                    && v["data"]["managed_jsonl"] == 1
                    && v["data"]["managed_controls"] == 1
                    && (job.spec.delegation.is_none() || v["data"]["managed_start"] == 1)
                    && (job.reservation.is_none() || v["data"]["managed_writer"] == 2)
                    && v["data"]["ops"]
                        .as_array()
                        .is_some_and(|ops| ops.iter().any(|op| op == "turn.run"))
                    && v["data"]["tools_policies"]
                        .as_array()
                        .is_some_and(|tools| tools.iter().any(|policy| policy == "none"))
            })
    });
    let (state, body) = if !capable {
        ("failed", json!({"reason":"unsupported_worker"}))
    } else {
        exchange(cat, &job, deadline, Mode::Turn)
            .and_then(|exit| match exit {
                Some((out, status)) => confirm_turn(&job, out, status),
                None => Ok(("failed", json!({"reason":"cancelled"}))),
            })
            .unwrap_or_else(|_| {
                let reason = if Instant::now() >= deadline {
                    "deadline"
                } else {
                    "unconfirmed"
                };
                ("interrupted", json!({"reason":reason}))
            })
    };
    let mut body = body;
    job.settle(cat, state, &mut body);
    let view = cat.owner_update(|c| c.observe(&job.id, None))?;
    let unresolved = view["controls"].as_array().is_some_and(|items| {
        items
            .iter()
            .any(|i| !matches!(i["status"].as_str(), Some("sent" | "unsent")))
    });
    let evidence = if matches!(state, "interrupted" | "failed") || unresolved {
        evidence(cat, &job, &view["snapshot"])
    } else {
        None
    };
    cat.owner_update(|c| {
        c.reconcile(&job.id, &mut body, evidence.as_ref())?;
        // Intent alone cannot replace a final+exit or resolve a lost reply.
        c.finish(&job, state, body)
    })
}
