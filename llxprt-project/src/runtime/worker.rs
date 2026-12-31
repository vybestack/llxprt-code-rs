//! Bounded duplex transport. Reaping and pipe EOF are separate observations:
//! a successful wait must not discard buffered frames (or prove a final).
use super::*;
use std::{
    io::{ErrorKind, Read, Write},
    os::fd::AsRawFd,
    process::{Child, ExitStatus, Stdio},
    time::{Duration, Instant},
};
const MAX: usize = 1 << 20;
struct Owned(Child);
impl Owned {
    fn reaped(&mut self, seconds: u64) -> bool {
        let end = Instant::now() + Duration::from_secs(seconds);
        loop {
            match self.0.try_wait() {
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
        self.0.stdin.take();
        if self.reaped(5) {
            return;
        }
        // SAFETY: only signal our own unreaped child, never a recorded PID.
        if matches!(self.0.try_wait(), Ok(None)) {
            unsafe {
                libc::kill(self.0.id() as i32, libc::SIGTERM);
            }
        }
        if !self.reaped(2) {
            let _ = self.0.kill();
            if !self.reaped(2) {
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
        cat.update(|c| c.publish(&job.id, job.epoch, "running", &snapshot, &self.events))?;
        self.events.clear();
        Ok(())
    }
}
fn exchange(
    cat: &Catalog,
    job: &Job,
    deadline: Instant,
    probe: bool,
) -> Result<(Output, ExitStatus)> {
    let mut cmd = cat.process("llxprt-code-rs", false)?;
    cmd.args(["ui", "--api-version", "1"]);
    if !probe {
        cmd.arg("--jsonl");
    }
    let mut owned = Owned(
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?,
    );
    let child = &mut owned.0;
    let mut stdin = child.stdin.take();
    let mut stdout = child.stdout.take().ok_or(Error::Unavailable)?;
    let mut stderr = child.stderr.take().ok_or(Error::Unavailable)?;
    nonblock(stdin.as_ref().ok_or(Error::Unavailable)?)?;
    nonblock(&stdout)?;
    nonblock(&stderr)?;
    let s = &job.spec;
    let d = &s.dest;
    let request = if probe {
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
    let mut wire = serde_json::to_vec(&request)?;
    if wire.len() > MAX {
        return Err(Error::Invalid);
    }
    wire.push(b'\n');
    let mut pending = &wire[..];
    let mut data = Output::default();
    let (mut out, mut err) = (Frames::default(), Frames::default());
    let mut eof = [false; 2];
    let mut status = None;
    let mut flush = Instant::now();
    loop {
        if Instant::now() >= deadline {
            return Err(Error::Unavailable);
        }
        if !pending.is_empty() {
            let input = stdin.as_mut().ok_or(Error::Unavailable)?;
            match input.write(pending) {
                Ok(n) => pending = &pending[n..],
                Err(e) if e.kind() == ErrorKind::WouldBlock => (),
                Err(_) => return Err(Error::Unavailable),
            }
            if pending.is_empty() && probe {
                stdin.take();
            }
        }
        let mut buf = [0; 32768];
        let mut activity = false;
        for (i, pipe) in [&mut stdout as &mut dyn Read, &mut stderr]
            .into_iter()
            .enumerate()
        {
            if eof[i] {
                continue;
            }
            match pipe.read(&mut buf) {
                Ok(0) => eof[i] = true,
                Ok(n) => {
                    activity = true;
                    if i == 0 {
                        out.feed(&buf[..n], MAX, |v| data.stdout(v, probe, job))?
                    } else if !probe {
                        err.feed(&buf[..n], 16384, |v| data.stderr(v))?
                    }
                }
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => (),
                Err(_) => return Err(Error::Unavailable),
            }
        }
        if status.is_none() {
            status = child.try_wait()?;
        }
        if let Some(exit) = status.filter(|_| eof == [true, true]) {
            if !out.buf.is_empty() || out.overflow || !pending.is_empty() {
                return Err(Error::Unavailable);
            }
            if !probe {
                data.lost |= err.overflow || !err.buf.is_empty();
                data.flush(cat, job)?;
            }
            return Ok((data, exit));
        }
        if !probe && flush.elapsed() >= Duration::from_millis(50) {
            data.flush(cat, job)?;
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
fn confirm_turn(job: &Job, output: Output, exit: ExitStatus) -> Result<(&'static str, Value)> {
    let v = output.terminal.ok_or(Error::Unavailable)?;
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
    if !exit.success()
        || reply["ok"] != true
        || !reply["error"].is_null()
        || d["status"] != "ok"
        || d["session_id"] != job.spec.session
        || d["turn"] != start["turn"]
        || d["attempt"] != start["attempt"]
        || d["branch_id"] != start["branch"]
        || d["replayed"] != false
        || d["tool_calls"] != 0
        || d["declared_tool_calls"]!=0
        // Native budget_exhausted is true for a zero-call allowance, even
        // on an ordinary answer. Check actual and declared calls instead.
        || !d["terminal_outcome"].is_null()
        || v["head"].to_string().len()>1024
        || !matches_history(&v["history"],&v["head"],&start)
        || !v["head"]["generation"].is_u64()
        || v["head"]["identity"].as_array().is_none_or(|a|a.len()!=32)
        || v["history"].to_string().len()>16384
        || v["head"]["journal"] != start["journal"]
        || !v["head"]["tip"].is_u64()
    {
        return Err(Error::Unavailable);
    }
    let summary = d["summary"].as_str().ok_or(Error::Unavailable)?;
    Ok((
        "succeeded",
        json!({"branch":d["branch_id"],"turn":d["turn"],"attempt":d["attempt"],"head":v["head"],"history":v["history"],"summary":summary.chars().take(4096).collect::<String>(),"truncated":summary.chars().count()>4096}),
    ))
}
pub(super) fn execute(cat: &Catalog, job: Job) -> Result<()> {
    let deadline = job.deadline;
    let capable = exchange(
        cat,
        &job,
        deadline.min(Instant::now() + Duration::from_secs(5)),
        true,
    )
    .ok()
    .is_some_and(|(out, status)| {
        status.success()
            && out.terminal.is_some_and(|v| {
                v["id"] == job.id
                    && v["v"] == 1
                    && v["ok"] == true
                    && v["data"]["api_version"] == 1
                    && v["data"]["managed_jsonl"] == 1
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
        exchange(cat, &job, deadline, false)
            .and_then(|(out, status)| confirm_turn(&job, out, status))
            .unwrap_or_else(|_| {
                (
                    "interrupted",
                    json!({"reason":if Instant::now()>=deadline{"deadline"}else{"unconfirmed"}}),
                )
            })
    };
    cat.update(|c| c.finish(&job, state, body))
}
