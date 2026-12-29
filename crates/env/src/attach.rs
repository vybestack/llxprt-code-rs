//! Helper-side attachment for `llxprt-env attach NAME`.
//!
//! `run` is called by the `llxprt-env` binary (`main.rs`, manager
//! owned). It uses the manager crate's record, registry, runtime and
//! isolation modules and adds only what attach needs: lease/marker
//! sequencing, containment re-verification, one runtime exec, the
//! data-pipe pump, control-channel handling, termination evidence,
//! and cancellation-aware teardown.
//!
//! Lifecycle rules implemented here:
//!
//! - No creation, start, repair, pull, fallback, or retry anywhere.
//! - The agent's lease descriptor is required, so the lock outlives a dead
//!   agent until this helper has finished teardown.
//! - The durable active marker is synced before the runtime exec is issued,
//!   and removed only after the worker exited successfully and `top` shows
//!   only the container init and its idle command.
//! - Control EOF means the host is gone: the worker gets a bounded window to
//!   exit, the runtime client is then killed, and the marker stays.
//! - A stale active marker at entry means quarantine.
//!
//! The control channel is a length-prefixed JSON frame stream on the
//! inherited FD named by `LLXPRT_ENV_CONTROL_FD`; the lease FD is named by
//! `LLXPRT_ENV_LEASE_FD`. The helper only writes control frames.

pub(crate) mod child;
mod control;
mod lease;
mod pump;

use crate::EnvError;
use control::Control;
use std::io::{self, Read, Write};
use std::os::unix::io::AsRawFd;
use std::process::{Child, ExitStatus};
use std::time::{Duration, Instant};

const CLOSE_WAIT: Duration = Duration::from_secs(30);
const TERMINATE_GRACE: Duration = Duration::from_secs(5);
const CONTROL_POLL: Duration = Duration::from_millis(50);
const ENFORCEMENT_MARKER: &[u8] = b"LLXPRT-ENFORCED\n";
const ENFORCEMENT_WAIT: Duration = Duration::from_secs(30);

/// Map a manager error to the agent-facing code token used by
/// `tmp/agent-api.md`. The returned string always starts with the
/// code, followed by `: `.
fn map_error(err: &EnvError) -> String {
    match err {
        EnvError::Busy(_) => format!("container-busy: {err}"),
        EnvError::Quarantined(_) => format!("container-quarantined: {err}"),
        EnvError::InvalidName(_) | EnvError::Usage(_) => format!("container-attach: {err}"),
        EnvError::Isolation(_)
        | EnvError::NotFound(_)
        | EnvError::RuntimeUnavailable(_)
        | EnvError::Runtime(_)
        | EnvError::UnsafePath(_)
        | EnvError::AlreadyExists(_)
        | EnvError::Io(_) => format!("container-attach: {err}"),
    }
}

fn interrupted(message: impl Into<String>) -> String {
    format!("container-interrupted: {}", message.into())
}

fn verify_attach_target(
    name: &str,
    record: &crate::Record,
    runtime: &dyn crate::runtime::Runtime,
) -> Result<String, String> {
    let inspect_json = runtime
        .inspect_container(&record.container_id)
        .map_err(|e| map_error(&e))?;
    if !runtime
        .is_running(&record.container_id)
        .map_err(|e| map_error(&e))?
    {
        return Err(format!(
            "container-attach: environment {name} is not running"
        ));
    }
    crate::isolation::verify_inspect(record, &inspect_json).map_err(|e| map_error(&e))?;
    crate::isolation::verify_mount_identities(record).map_err(|e| map_error(&e))?;
    let registry = crate::registry::registry_dir().map_err(|e| map_error(&e))?;
    let home = crate::registry::home_dir().map_err(|e| map_error(&e))?;
    for mount in record.mounts.iter().filter(|mount| mount.kind == "bind") {
        let source = std::path::Path::new(&mount.source);
        crate::mounts::verify_protected(source, &registry, &home).map_err(|e| map_error(&e))?;
        crate::mounts::scan_tree(source).map_err(|e| map_error(&e))?;
    }
    Ok(inspect_json)
}

pub fn run(name: &str) -> Result<(), String> {
    crate::registry::validate_name(name).map_err(|e| map_error(&e))?;
    // Claim both inherited descriptors first so no runtime client inherits them.
    let control = Control::from_env();
    let lease = lease::Inherited::from_env();
    let record = crate::registry::read_record(name).map_err(|e| map_error(&e))?;

    // Quarantine first: a durable marker outlives the lease.
    if let Some(marker) = crate::registry::active_marker(name).map_err(|e| map_error(&e))? {
        return Err(format!(
            "container-quarantined: environment {name} has an active marker from a prior unclean exit ({marker}); run `llxprt-env stop {name}` to verify termination"
        ));
    }
    let mut control = control.map_err(|e| format!("container-attach: {e}"))?;
    let _lease = lease
        .and_then(|lease| lease.verify(name))
        .map_err(|e| map_error(&e))?;

    let runtime = crate::runtime::adapter_for_record(&record).map_err(|e| map_error(&e))?;
    let inspect_json = verify_attach_target(name, &record, runtime.as_ref())?;
    verify_identity(&record, &inspect_json).map_err(|e| map_error(&e))?;

    let invocation = format!("{}:{}", std::process::id(), record.generation);
    crate::registry::write_active_marker(name, &record, &invocation).map_err(|e| map_error(&e))?;
    child::verify_no_pending_execs(runtime.as_ref(), &record, &inspect_json)?;
    let mut child: Child = match crate::runtime::exec_attach(runtime.as_ref(), &record) {
        Ok(child) => child,
        Err(e) => {
            // The client never started, so no exec was issued.
            crate::registry::clear_active_marker(name).map_err(|e| map_error(&e))?;
            return Err(map_error(&e));
        }
    };
    if let Err(e) = await_enforcement(&mut child) {
        child::terminate(&mut child, TERMINATE_GRACE);
        return Err(interrupted(format!(
            "kernel enforcement was not confirmed; marker retained: {e}"
        )));
    }
    let mut pump = match pump::Pump::start(
        &mut child,
        Box::new(io::stdin()) as Box<dyn Read + Send>,
        Box::new(io::stdout()) as Box<dyn Write + Send>,
    ) {
        Ok(pump) => pump,
        Err(e) => {
            child::terminate(&mut child, TERMINATE_GRACE);
            return Err(interrupted(format!(
                "data pipe setup failed; marker retained: {e}"
            )));
        }
    };
    control.attach_ready(&record, &invocation);

    let status = wait_for_worker(&mut child, &mut control);
    if status.is_none() {
        child::terminate(&mut child, TERMINATE_GRACE);
    }
    // Deliver the worker's final frames before reporting termination.
    let drained = pump.join_output(Duration::from_secs(10));
    let verified = child::verify_terminated(runtime.as_ref(), &record);
    let clean = status.is_some_and(|status| status.success()) && matches!(drained, Ok(true));
    match verified {
        Ok(()) if clean => {
            crate::registry::clear_active_marker(name).map_err(|e| map_error(&e))?;
            control.terminated(&record, &invocation);
            Ok(())
        }
        Ok(()) => {
            control.diagnostic(&record, &invocation, "container-interrupted");
            Err(interrupted(
                "host was lost or the worker did not close cleanly; marker retained",
            ))
        }
        Err(message) => {
            control.diagnostic(&record, &invocation, "container-interrupted");
            Err(message)
        }
    }
}

/// Wait for the worker exec to exit, which follows a normal `close`. Once
/// the control channel reports host loss, the wait is bounded and `None`
/// means the worker never exited.
fn wait_for_worker(child: &mut Child, control: &mut Control) -> Option<ExitStatus> {
    let mut deadline = None;
    loop {
        // An unobservable child is treated like one that never exited.
        if let Some(status) = child.try_wait().ok()? {
            return Some(status);
        }
        match deadline {
            Some(deadline) if Instant::now() >= deadline => return None,
            Some(_) => std::thread::sleep(CONTROL_POLL),
            None => {
                if control.closed_within(CONTROL_POLL) {
                    deadline = Some(Instant::now() + CLOSE_WAIT);
                }
            }
        }
    }
}

/// The exec preflight writes this only after its kernel checks pass and
/// immediately before replacing itself with the worker.
fn await_enforcement(child: &mut Child) -> io::Result<()> {
    let stdout = child
        .stdout
        .as_mut()
        .ok_or_else(|| io::Error::other("runtime exec stdout is not piped"))?;
    let deadline = Instant::now() + ENFORCEMENT_WAIT;
    let mut observed = [0; ENFORCEMENT_MARKER.len()];
    let mut read = 0;
    while read < observed.len() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let mut poll = libc::pollfd {
            fd: stdout.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let timeout = i32::try_from(remaining.as_millis().max(1)).unwrap_or(i32::MAX);
        // SAFETY: one initialized pollfd remains live for the call.
        let ready = unsafe { libc::poll(&mut poll, 1, timeout) };
        if ready == 0 {
            continue;
        }
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        let count = stdout.read(&mut observed[read..])?;
        if count == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "runtime exec ended before enforcement was confirmed",
            ));
        }
        read += count;
    }
    if observed != ENFORCEMENT_MARKER {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "runtime exec enforcement marker did not match",
        ));
    }
    Ok(())
}

/// The running container must be the recorded image and worker build.
fn verify_identity(record: &crate::Record, inspect_json: &str) -> Result<(), EnvError> {
    let parsed: serde_json::Value = serde_json::from_str(inspect_json)
        .map_err(|e| EnvError::Isolation(format!("inspect parse: {e}")))?;
    let image = parsed[0]["Image"].as_str();
    let build = parsed[0]["Config"]["Labels"]["llxprt.worker_build"].as_str();
    // Podman reports the image id without the `sha256:` prefix.
    let bare = |id: &str| id.strip_prefix("sha256:").unwrap_or(id).to_string();
    if image.map(bare) != Some(bare(&record.image_digest)) {
        return Err(EnvError::Isolation("image digest drift".into()));
    }
    let (_, installed) = crate::lifecycle::installed_worker()?;
    if build != Some(record.worker_build.as_str()) || installed != record.worker_build {
        return Err(EnvError::Isolation("worker build drift".into()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_rejects_invalid_names_before_any_registry_access() {
        for bad in ["", "Review", "1bad", "-bad", "a b", "a_b", &"a".repeat(49)] {
            let result = run(bad);
            assert!(result.is_err(), "name {bad:?} must be rejected");
            assert!(
                result.unwrap_err().starts_with("container-attach"),
                "name {bad:?} must fail with container-attach"
            );
        }
    }

    #[test]
    fn map_error_uses_agent_code_tokens() {
        assert!(map_error(&EnvError::Busy("x".into())).starts_with("container-busy"));
        assert!(map_error(&EnvError::Quarantined("x".into())).starts_with("container-quarantined"));
        assert!(map_error(&EnvError::NotFound("x".into())).starts_with("container-attach"));
        assert!(map_error(&EnvError::Isolation("x".into())).starts_with("container-attach"));
        assert!(map_error(&EnvError::Runtime("x".into())).starts_with("container-attach"));
        assert!(map_error(&EnvError::Usage("x".into())).starts_with("container-attach"));
    }

    #[test]
    fn close_wait_and_grace_are_bounded() {
        assert!(CLOSE_WAIT <= Duration::from_secs(60));
        assert!(TERMINATE_GRACE <= Duration::from_secs(30));
    }
}
