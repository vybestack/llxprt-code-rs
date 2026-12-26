//! Container execution on the agent side (issues #464/#465).
//!
//! Host-side only: name validation, registry read, nonblocking lease,
//! grant intersection, and a framed worker attachment
//! through the sibling `llxprt-env attach` helper. The helper owns the
//! runtime; this module never invokes Docker/Podman, never creates or
//! starts an environment, and never falls back to local execution.

use std::collections::BTreeSet;
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::io::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

use llxprt_tool_wire::{self, Assembler, Frame, IdAllocator, Kind, WireError};
use llxprt_tools::{AdmittedCall, ExecutionLost, ToolConfig, ToolOutcome};

use crate::envelope::Code;

/// Longest the helper may take to report a verified running exec.
const ATTACH_BOUND: Duration = Duration::from_secs(60);
/// Longest wait for a reply from a tool other than the shell.
const REPLY_BOUND: Duration = Duration::from_secs(180);
/// Allowed beyond the shell timeout ceiling for the reply to arrive.
const REPLY_MARGIN: Duration = Duration::from_secs(60);
/// Longest wait for the rest of a frame that has started to arrive.
const FRAME_BOUND: Duration = Duration::from_secs(30);
/// Longest wait for the worker to confirm a cancel.
const CANCEL_BOUND: Duration = Duration::from_secs(15);
/// Longest wait for `closed` plus the helper's termination evidence.
const CLOSE_BOUND: Duration = Duration::from_secs(60);
const HELPER_DIAGNOSTIC_CAP: u64 = 4096;
const ARGS_CHUNK: usize = 4096;

pub fn is_valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && name.len() <= 48
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistryRecord {
    pub name: String,
    pub generation: String,
    pub container_id: String,
    pub worker_build: String,
    pub grants: Vec<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum ContainerError {
    #[error("usage: invalid container name {0:?}")]
    Usage(String),
    #[error("container-attach: {0}")]
    Attach(String),
    #[error("container-busy: environment {0} is busy")]
    Busy(String),
    #[error("container-quarantined: environment {0} has an unconfirmed active marker; verify with `llxprt-env stop`")]
    Quarantined(String),
    #[error("container-mismatch: {0}")]
    Mismatch(String),
    #[error("container-interrupted: {0}")]
    Interrupted(String),
}

impl ContainerError {
    pub fn code(&self) -> &'static str {
        match self {
            ContainerError::Usage(_) => "usage",
            ContainerError::Attach(_) => "container-attach",
            ContainerError::Busy(_) => "container-busy",
            ContainerError::Quarantined(_) => "container-quarantined",
            ContainerError::Mismatch(_) => "container-mismatch",
            ContainerError::Interrupted(_) => "container-interrupted",
        }
    }

    /// Exit class of the CLI envelope.
    pub fn envelope_code(&self) -> Code {
        match self {
            ContainerError::Usage(_) => Code::Usage,
            ContainerError::Attach(_)
            | ContainerError::Busy(_)
            | ContainerError::Quarantined(_) => Code::Config,
            ContainerError::Mismatch(_) => Code::Session,
            ContainerError::Interrupted(_) => Code::Turn,
        }
    }
}

/// Registry directory: `$HOME/.config/llxprt-env`. Never workspace-relative.
pub fn registry_dir() -> Result<PathBuf, ContainerError> {
    let home = std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .ok_or_else(|| ContainerError::Attach("HOME is not set".into()))?;
    Ok(PathBuf::from(home).join(".config").join("llxprt-env"))
}

fn registry_file(name: &str, suffix: &str) -> Result<PathBuf, ContainerError> {
    if !is_valid_name(name) {
        return Err(ContainerError::Usage(name.to_string()));
    }
    Ok(registry_dir()?.join(format!("{name}.{suffix}")))
}

fn registered_record(name: &str) -> Result<PathBuf, ContainerError> {
    let path = registry_file(name, "json")?;
    let dir = path
        .parent()
        .ok_or_else(|| ContainerError::Attach("registry has no parent directory".into()))?;
    let dir_meta = std::fs::symlink_metadata(dir)
        .map_err(|_| ContainerError::Attach(format!("environment {name} is not registered")))?;
    // Do not repair permissions here. Only the manager may establish the private registry.
    // SAFETY: getuid has no preconditions.
    let uid = unsafe { libc::getuid() };
    if !dir_meta.is_dir() || dir_meta.uid() != uid || dir_meta.mode() & 0o777 != 0o700 {
        return Err(ContainerError::Attach(
            "registry directory is not a private directory owned by the current user".into(),
        ));
    }
    let meta = std::fs::symlink_metadata(&path)
        .map_err(|_| ContainerError::Attach(format!("environment {name} is not registered")))?;
    if !meta.is_file() || meta.uid() != uid || meta.mode() & 0o777 != 0o600 {
        return Err(ContainerError::Attach(format!(
            "registry record for {name} is not an owner-only regular file"
        )));
    }
    Ok(path)
}

/// Read and validate only the fields the agent needs. No writes.
pub fn read_record(name: &str) -> Result<RegistryRecord, ContainerError> {
    let path = registered_record(name)?;
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|e| {
            ContainerError::Attach(format!("cannot read registry record for {name}: {e}"))
        })?;
    let meta = file
        .metadata()
        .map_err(|e| ContainerError::Attach(e.to_string()))?;
    // SAFETY: getuid has no preconditions.
    if !meta.is_file() || meta.uid() != unsafe { libc::getuid() } || meta.mode() & 0o777 != 0o600 {
        return Err(ContainerError::Attach(format!(
            "registry record for {name} is not an owner-only regular file"
        )));
    }
    let mut text = String::new();
    file.read_to_string(&mut text).map_err(|e| {
        ContainerError::Attach(format!("cannot read registry record for {name}: {e}"))
    })?;
    let json: serde_json::Value = serde_json::from_str(&text)
        .map_err(|_| ContainerError::Attach(format!("registry record for {name} is not JSON")))?;
    let field = |key: &str| {
        json.get(key)
            .and_then(|v| v.as_str())
            .filter(|v| !v.is_empty())
            .map(str::to_string)
            .ok_or_else(|| {
                ContainerError::Attach(format!("registry record for {name} lacks {key}"))
            })
    };
    let grants = json
        .get("grants")
        .and_then(|v| v.as_array())
        .and_then(|grants| {
            grants
                .iter()
                .map(|grant| {
                    grant
                        .as_str()
                        .filter(|grant| llxprt_tools::is_known_tool_name(grant))
                        .map(str::to_string)
                })
                .collect::<Option<Vec<_>>>()
        })
        .ok_or_else(|| {
            ContainerError::Attach(format!("registry record for {name} has invalid grants"))
        })?;
    let record = RegistryRecord {
        name: field("name")?,
        generation: field("generation")?,
        container_id: field("container_id")?,
        worker_build: field("worker_build")?,
        grants,
    };
    if record.name != name
        || json.get("version").and_then(|v| v.as_u64()) != Some(1)
        || record.container_id.is_empty()
    {
        return Err(ContainerError::Attach(format!(
            "registry record for {name} is inconsistent"
        )));
    }
    if json.get("protocol").and_then(|v| v.as_u64()) != Some(llxprt_tool_wire::PROTOCOL_VERSION) {
        return Err(ContainerError::Attach(format!(
            "environment {name} has an unsupported protocol"
        )));
    }
    Ok(record)
}

/// A marker seen while holding the lease has no live owner: a prior
/// attach never verified termination.
pub fn check_marker(name: &str) -> Result<(), ContainerError> {
    if registry_file(name, "active")?.exists() {
        return Err(ContainerError::Quarantined(name.to_string()));
    }
    Ok(())
}

/// Nonblocking exclusive `flock` on `<registry>/<name>.lease`, held for the
/// whole invocation. The helper inherits this open file description, so the
/// lock survives host death until the helper has finished teardown.
pub struct Lease {
    file: std::fs::File,
    name: String,
}

impl Lease {
    pub fn acquire(name: &str) -> Result<Lease, ContainerError> {
        registered_record(name)?;
        let file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(registry_file(name, "lease")?)
            .map_err(|e| ContainerError::Attach(format!("cannot open lease for {name}: {e}")))?;
        let metadata = file
            .metadata()
            .map_err(|e| ContainerError::Attach(format!("cannot inspect lease for {name}: {e}")))?;
        // SAFETY: getuid has no preconditions.
        if !metadata.is_file()
            || metadata.uid() != unsafe { libc::getuid() }
            || metadata.mode() & 0o777 != 0o600
        {
            return Err(ContainerError::Attach(format!(
                "lease for {name} is not an owner-only regular file"
            )));
        }
        // SAFETY: flock on an owned open file descriptor.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::WouldBlock {
                return Err(ContainerError::Busy(name.to_string()));
            }
            return Err(ContainerError::Attach(format!(
                "cannot take lease for {name}: {error}"
            )));
        }
        Ok(Lease {
            file,
            name: name.to_string(),
        })
    }
}

/// Effective tool specs: host policy intersected with registry grants.
pub fn effective_specs(allow_shell: bool, grants: &[String]) -> Vec<llxprt_tools::ToolSpec> {
    let allowed: BTreeSet<&str> = grants.iter().map(String::as_str).collect();
    llxprt_tools::tool_specs(allow_shell)
        .into_iter()
        .filter(|spec| allowed.contains(spec.name.as_str()))
        .collect()
}

/// Whether a tool name passes both host policy and grants.
pub fn admitted(name: &str, allow_shell: bool, grants: &[String]) -> bool {
    llxprt_tools::known_tool(name, allow_shell) && grants.iter().any(|g| g == name)
}

/// The helper is installed beside the running agent. PATH and the current
/// directory are never consulted.
fn helper_path() -> Result<PathBuf, ContainerError> {
    let helper = std::env::current_exe()
        .map_err(|e| ContainerError::Attach(format!("cannot locate the agent binary: {e}")))?
        .with_file_name("llxprt-env");
    if !helper.is_file() {
        return Err(ContainerError::Attach(format!(
            "llxprt-env helper is not installed at {}",
            helper.display()
        )));
    }
    Ok(helper)
}

/// Reads that fail with `TimedOut` once `until` passes.
struct Bounded<'a, R> {
    inner: &'a mut R,
    until: Instant,
}

impl<R: Read + AsRawFd> Read for Bounded<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        wait_ready(self.inner.as_raw_fd(), libc::POLLIN, Some(self.until))?;
        self.inner.read(buf)
    }
}

/// Writes that fail with `TimedOut` once `until` passes, so a stalled reader
/// cannot hold the turn past its bounds. The descriptor must be nonblocking.
struct BoundedWrite<'a, W> {
    inner: &'a mut W,
    until: Instant,
}

impl<W: Write + AsRawFd> Write for BoundedWrite<'_, W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        loop {
            wait_ready(self.inner.as_raw_fd(), libc::POLLOUT, Some(self.until))?;
            match self.inner.write(buf) {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                written => return written,
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

fn set_nonblocking(fd: RawFd) -> io::Result<()> {
    // SAFETY: fcntl reads and sets status flags on an open descriptor.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    // SAFETY: as above.
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn wait_ready(fd: RawFd, events: libc::c_short, until: Option<Instant>) -> io::Result<()> {
    loop {
        let millis = match until {
            None => -1,
            Some(until) => {
                let left = until.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                i32::try_from(left.as_millis().max(1)).unwrap_or(i32::MAX)
            }
        };
        let mut poll = libc::pollfd {
            fd,
            events,
            revents: 0,
        };
        // SAFETY: one initialised pollfd that outlives the call.
        match unsafe { libc::poll(&mut poll, 1, millis) } {
            0 => {}
            ready if ready > 0 => return Ok(()),
            _ => {
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(error);
                }
            }
        }
    }
}

fn wait_child_until(child: &mut Child, until: Instant) -> io::Result<std::process::ExitStatus> {
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        std::thread::sleep(Duration::from_millis(10).min(left));
    }
}

fn frame(kind: Kind, id: u64, fields: Vec<(&str, serde_json::Value)>) -> Frame {
    let mut map = serde_json::Map::new();
    for (k, v) in fields {
        map.insert(k.to_string(), v);
    }
    Frame::new(kind, id, map)
}

/// Why an admitted call produced no result.
#[derive(Debug)]
pub enum CallFailure {
    /// The turn deadline passed and the worker confirmed it stopped, or the
    /// call was never sent. The attachment remains usable for `close`.
    TurnTime,
    /// Execution evidence is lost.
    Lost(ExecutionLost),
}

impl From<WireError> for CallFailure {
    fn from(_: WireError) -> CallFailure {
        CallFailure::Lost(ExecutionLost::ChannelLost)
    }
}

/// The host's bounds for one call, so the worker applies the same policy as
/// local execution.
fn call_fields(
    name: &str,
    cap: usize,
    config: &ToolConfig,
) -> Vec<(&'static str, serde_json::Value)> {
    let mut fields = vec![
        ("name", name.into()),
        ("result_cap", cap.into()),
        ("output_cap", config.max_output_bytes.max(1).into()),
        ("shell_cap", config.shell.max_shell_output.max(1).into()),
        ("digest_floor", config.digest_size_floor.max(1).into()),
    ];
    let timeouts = config.shell.timeouts;
    for (key, timeout) in [
        ("shell_timeout_ms", timeouts.default),
        ("shell_timeout_max_ms", timeouts.maximum),
    ] {
        if let Some(timeout) = timeout {
            let millis = u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX);
            fields.push((key, millis.max(1).into()));
        }
    }
    fields
}

fn result_cap(name: &str, requested: usize, shell_cap: usize) -> usize {
    if name == "run_shell_command" {
        requested.min(shell_cap).max(1)
    } else {
        requested.max(1)
    }
}

/// When the reply is overdue. `None` for an unlimited shell.
fn reply_bound(name: &str, config: &ToolConfig) -> Option<Instant> {
    let wait = if name == "run_shell_command" {
        config.shell.timeouts.maximum?.checked_add(REPLY_MARGIN)?
    } else {
        REPLY_BOUND
    };
    Instant::now().checked_add(wait)
}

/// Framed worker attachment over the helper's stdio, plus the
/// helper-writes-only control socket carrying trusted lifecycle evidence.
/// Dropping it closes both, which the helper treats as host loss.
pub struct WorkerAttachment {
    helper: Child,
    stdin: Option<ChildStdin>,
    stdout: ChildStdout,
    control: UnixStream,
    ids: IdAllocator,
    generation: String,
    lost: bool,
}

impl Drop for WorkerAttachment {
    fn drop(&mut self) {
        drop(self.stdin.take());
        let _ = self.control.shutdown(std::net::Shutdown::Both);
        if wait_child_until(&mut self.helper, Instant::now() + CLOSE_BOUND).is_err() {
            let _ = self.helper.kill();
            let _ = self.helper.wait();
        }
    }
}

impl WorkerAttachment {
    /// Spawn `llxprt-env attach NAME` sharing the held lease, require the
    /// helper's `attach-ready` for this generation, then `hello`/`ready`.
    pub fn attach(lease: &Lease, record: &RegistryRecord) -> Result<Self, ContainerError> {
        let (control, control_helper) = UnixStream::pair()
            .map_err(|e| ContainerError::Attach(format!("cannot create control channel: {e}")))?;
        let control_fd = control_helper.as_raw_fd();
        let lease_fd = lease.file.as_raw_fd();
        let mut command = Command::new(helper_path()?);
        command
            .arg("attach")
            .arg(&lease.name)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env("LLXPRT_ENV_CONTROL_FD", control_fd.to_string())
            .env("LLXPRT_ENV_LEASE_FD", lease_fd.to_string())
            .env_remove("LLXPRT_ENV_DIR")
            // A terminal interrupt must not kill the helper before it cleans up.
            .process_group(0);
        // SAFETY: fcntl is async-signal-safe; both descriptors outlive spawn.
        unsafe {
            command.pre_exec(move || {
                for fd in [control_fd, lease_fd] {
                    if libc::fcntl(fd, libc::F_SETFD, 0) != 0 {
                        return Err(io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
        let mut helper = command
            .spawn()
            .map_err(|e| ContainerError::Attach(format!("cannot start llxprt-env attach: {e}")))?;
        drop(control_helper);
        let stdin = helper.stdin.take().expect("piped helper stdin");
        let stdout = helper.stdout.take().expect("piped helper stdout");
        set_nonblocking(stdin.as_raw_fd())
            .map_err(|e| ContainerError::Attach(format!("cannot bound helper input: {e}")))?;
        let mut attachment = WorkerAttachment {
            helper,
            stdin: Some(stdin),
            stdout,
            control,
            ids: IdAllocator::new(),
            generation: record.generation.clone(),
            lost: false,
        };
        match attachment.handshake(record) {
            Ok(()) => Ok(attachment),
            Err(()) => Err(attachment.attach_failure(&lease.name)),
        }
    }

    /// Classify why the helper refused. Only its code token is used; runtime
    /// diagnostics are never relayed.
    fn attach_failure(mut self, name: &str) -> ContainerError {
        drop(self.stdin.take());
        let _ = self.control.shutdown(std::net::Shutdown::Both);
        if wait_child_until(&mut self.helper, Instant::now() + CLOSE_BOUND).is_err() {
            let _ = self.helper.kill();
            let _ = self.helper.wait();
        }
        let mut diagnostic = String::new();
        if let Some(stderr) = self.helper.stderr.take() {
            // An unreadable diagnostic leaves the generic attach class.
            let _ = stderr
                .take(HELPER_DIAGNOSTIC_CAP)
                .read_to_string(&mut diagnostic);
        }
        if diagnostic.contains("container-busy:") {
            ContainerError::Busy(name.to_string())
        } else if diagnostic.contains("container-quarantined:") {
            ContainerError::Quarantined(name.to_string())
        } else if diagnostic.contains("container-interrupted:") {
            ContainerError::Interrupted("helper could not confirm termination".into())
        } else {
            ContainerError::Attach(format!(
                "environment {name} could not be attached; check `llxprt-env inspect {name}`"
            ))
        }
    }

    fn handshake(&mut self, record: &RegistryRecord) -> Result<(), ()> {
        let until = Instant::now() + ATTACH_BOUND;
        let ready = self.control_frame(until).map_err(|_| ())?;
        if ready["kind"] != "attach-ready"
            || ready["generation"] != record.generation.as_str()
            || ready["container_id"] != record.container_id.as_str()
        {
            return Err(());
        }
        let build = serde_json::Value::from(record.worker_build.as_str());
        self.send(&frame(Kind::Hello, 0, vec![("build", build)]), Some(until))
            .map_err(|_| ())?;
        let reply = self.receive(until).map_err(|_| ())?;
        if reply.kind != Kind::Ready
            || reply.field("build").and_then(|v| v.as_str()) != Some(record.worker_build.as_str())
        {
            return Err(());
        }
        Ok(())
    }

    fn send(&mut self, frame: &Frame, deadline: Option<Instant>) -> Result<(), WireError> {
        let Some(stdin) = self.stdin.as_mut() else {
            return Err(WireError::Io("attachment input is closed".into()));
        };
        let frame_until = Instant::now() + FRAME_BOUND;
        let until = deadline.map_or(frame_until, |deadline| deadline.min(frame_until));
        let mut writer = BoundedWrite {
            inner: stdin,
            until,
        };
        llxprt_tool_wire::write_frame(&mut writer, frame)
    }

    fn receive(&mut self, until: Instant) -> Result<Frame, WireError> {
        llxprt_tool_wire::read_frame(&mut Bounded {
            inner: &mut self.stdout,
            until,
        })
    }

    /// `None` when no frame began by `start_by`; the stream stays in step.
    fn next_reply(&mut self, start_by: Option<Instant>) -> Result<Option<Frame>, WireError> {
        match wait_ready(self.stdout.as_raw_fd(), libc::POLLIN, start_by) {
            Ok(()) => {
                let frame_until = Instant::now() + FRAME_BOUND;
                let until = start_by.map_or(frame_until, |start_by| start_by.min(frame_until));
                self.receive(until).map(Some)
            }
            Err(error) if error.kind() == io::ErrorKind::TimedOut => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    fn control_frame(&mut self, until: Instant) -> io::Result<serde_json::Value> {
        let mut reader = Bounded {
            inner: &mut self.control,
            until,
        };
        let mut prefix = [0u8; 4];
        reader.read_exact(&mut prefix)?;
        let length = u32::from_be_bytes(prefix);
        if !(1..=llxprt_tool_wire::MAX_FRAME_LEN).contains(&length) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut payload = vec![0; length as usize];
        reader.read_exact(&mut payload)?;
        serde_json::from_slice(&payload).map_err(|_| io::ErrorKind::InvalidData.into())
    }

    /// Execute one admitted call under the host's bounds. At the turn
    /// deadline the call is cancelled and any racing result discarded. After
    /// `Lost` the caller must end dispatch and never retry.
    pub fn execute(
        &mut self,
        call: AdmittedCall<'_>,
        config: &ToolConfig,
        deadline: Option<Instant>,
    ) -> Result<ToolOutcome, CallFailure> {
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            return Err(CallFailure::TurnTime);
        }
        let outcome = self.exchange(call, config, deadline);
        self.lost |= matches!(outcome, Err(CallFailure::Lost(_)));
        outcome
    }

    fn exchange(
        &mut self,
        call: AdmittedCall<'_>,
        config: &ToolConfig,
        deadline: Option<Instant>,
    ) -> Result<ToolOutcome, CallFailure> {
        let unusable = || CallFailure::Lost(ExecutionLost::ChannelLost);
        let id = self.ids.next_id().ok_or_else(unusable)?;
        let args = serde_json::to_string(&call.args).map_err(|_| unusable())?;
        // The host independently applies the shell-specific bound even if the worker
        // returns more data than its advertised shell cap.
        let cap = result_cap(call.name, call.result_cap, config.shell.max_shell_output);
        let overdue = reply_bound(call.name, config);
        let write_deadline = [deadline, overdue].into_iter().flatten().min();
        self.send(
            &frame(Kind::Call, id, call_fields(call.name, cap, config)),
            write_deadline,
        )?;
        let mut rest = args.as_str();
        let mut seq = 0u64;
        while !rest.is_empty() {
            let mut end = rest.len().min(ARGS_CHUNK);
            while !rest.is_char_boundary(end) {
                end -= 1;
            }
            let (chunk, tail) = rest.split_at(end);
            self.send(
                &frame(
                    Kind::Args,
                    id,
                    vec![("seq", seq.into()), ("data", chunk.into())],
                ),
                write_deadline,
            )?;
            rest = tail;
            seq += 1;
        }
        self.send(&frame(Kind::End, id, vec![]), write_deadline)?;
        let mut outcome = self.collect(id, cap, overdue, deadline)?;
        if call.result_cap == 0 {
            outcome.text.clear();
        }
        Ok(outcome)
    }

    fn collect(
        &mut self,
        id: u64,
        cap: usize,
        overdue: Option<Instant>,
        deadline: Option<Instant>,
    ) -> Result<ToolOutcome, CallFailure> {
        let unusable = || CallFailure::Lost(ExecutionLost::ChannelLost);
        let mut assembler = Assembler::new();
        assembler.open(id, cap)?;
        let mut ok = None;
        let mut until = [overdue, deadline].into_iter().flatten().min();
        let mut cancelled = false;
        loop {
            let Some(reply) = self.next_reply(until)? else {
                let expired = deadline.is_some_and(|deadline| Instant::now() >= deadline);
                if cancelled || !expired {
                    return Err(unusable());
                }
                self.send(&frame(Kind::Cancel, id, vec![]), None)?;
                cancelled = true;
                until = Instant::now().checked_add(CANCEL_BOUND);
                continue;
            };
            if reply.id != id {
                return Err(unusable());
            }
            match reply.kind {
                Kind::Cancelled if cancelled => return Err(CallFailure::TurnTime),
                Kind::Result if ok.is_none() => {
                    ok = reply.field("ok").and_then(|v| v.as_bool());
                }
                Kind::Data if ok.is_some() => {
                    let seq = reply.field("seq").and_then(|v| v.as_u64());
                    let data = reply.field("data").and_then(|v| v.as_str());
                    let (Some(seq), Some(data)) = (seq, data) else {
                        return Err(unusable());
                    };
                    assembler.chunk(id, seq, data)?;
                }
                // The result raced the cancel, which wins.
                Kind::End if cancelled => return Err(CallFailure::TurnTime),
                Kind::End => {
                    return Ok(ToolOutcome {
                        ok: ok.ok_or_else(unusable)?,
                        text: assembler.end(id)?,
                    });
                }
                _ => return Err(unusable()),
            }
        }
    }

    /// Send `close`, then require `closed`, the helper's `terminated`
    /// evidence for this generation and a successful helper exit. `Err`
    /// leaves the helper's marker in place, quarantining the environment.
    pub fn close(mut self) -> Result<(), ContainerError> {
        let unconfirmed = |what: &str| ContainerError::Interrupted(what.to_string());
        if self.lost {
            return Err(unconfirmed("execution channel was lost"));
        }
        let until = Instant::now() + CLOSE_BOUND;
        self.send(&frame(Kind::Close, 0, vec![]), Some(until))
            .map_err(|_| unconfirmed("close could not be sent"))?;
        if self.receive(until).map(|reply| reply.kind) != Ok(Kind::Closed) {
            return Err(unconfirmed("worker did not confirm close"));
        }
        let evidence = self
            .control_frame(until)
            .map_err(|_| unconfirmed("helper reported no termination evidence"))?;
        if evidence["kind"] != "terminated" || evidence["generation"] != self.generation.as_str() {
            return Err(unconfirmed("termination is unconfirmed"));
        }
        drop(self.stdin.take());
        if !wait_child_until(&mut self.helper, until).is_ok_and(|status| status.success()) {
            return Err(unconfirmed("helper did not exit cleanly"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_validation_matches_spec() {
        assert!(is_valid_name("review"));
        assert!(is_valid_name("a"));
        assert!(is_valid_name(&"a".repeat(48)));
        for bad in ["", "Review", "1bad", "-bad", "a_b", "a b", &"a".repeat(49)] {
            assert!(!is_valid_name(bad), "{bad:?}");
        }
    }

    #[test]
    fn grants_intersect_with_host_shell_policy() {
        let specs = effective_specs(true, &["list_directory".into(), "run_shell_command".into()]);
        assert_eq!(
            specs.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
            ["list_directory", "run_shell_command"]
        );
        assert!(effective_specs(false, &["run_shell_command".into()]).is_empty());
        assert!(admitted("read_file", false, &["read_file".into()]));
        assert!(!admitted("read_file", false, &[]));
    }

    #[test]
    fn shell_results_use_the_shell_cap_before_wire_assembly() {
        assert_eq!(result_cap("run_shell_command", 4096, 64), 64);
        assert_eq!(result_cap("read_file", 4096, 64), 4096);
        assert_eq!(result_cap("run_shell_command", 32, 64), 32);
    }
}
