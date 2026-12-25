use serde_json::Value;
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::path::Path;
use std::process::{Child, ChildStderr, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

const DEADLINE: Duration = Duration::from_secs(15 * 60);
const MAX_STDOUT: usize = 1024;
const MAX_STDERR: usize = 512;
const INSTRUCTION: &str = "Open https://auth.openai.com/codex/device and enter code ";
const INSTRUCTION_END: &str = ". Authorization can wait up to 15 minutes.";

pub(super) enum Update {
    Code(String),
    Complete,
    Failed(&'static str),
}

pub(super) struct DeviceLogin {
    child: Child,
    stdout: ChildStdout,
    stderr: ChildStderr,
    stdout_bytes: Vec<u8>,
    stderr_bytes: Vec<u8>,
    stdout_eof: bool,
    stderr_eof: bool,
    code_sent: bool,
    session_id: String,
    localoauth: bool,
    deadline: Instant,
    terminal: bool,
}

impl DeviceLogin {
    pub(super) fn start(worker: &Path, generation: u64, localoauth: bool) -> io::Result<Self> {
        let mut command = Command::new(worker);
        if localoauth {
            command.arg("--localoauth");
        }
        let mut child = command
            .args(["--oauth-login", "--session", &format!("login-{generation}")])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");
        let login = Self {
            child,
            stdout,
            stderr,
            stdout_bytes: Vec::new(),
            stderr_bytes: Vec::new(),
            stdout_eof: false,
            stderr_eof: false,
            code_sent: false,
            session_id: format!("login-{generation}"),
            localoauth,
            deadline: Instant::now() + DEADLINE,
            terminal: false,
        };
        set_nonblocking(&login.stdout)?;
        set_nonblocking(&login.stderr)?;
        Ok(login)
    }

    pub(super) fn poll(&mut self) -> Option<Update> {
        if self.terminal {
            return None;
        }
        if Instant::now() >= self.deadline {
            self.stop();
            return Some(Update::Failed("Device sign-in timed out."));
        }
        // Observe exit before draining: a child can write and exit between reads.
        let status = match self.child.try_wait() {
            Ok(status) => status,
            Err(_) => return self.fail(),
        };
        if drain(
            &mut self.stdout,
            &mut self.stdout_bytes,
            MAX_STDOUT,
            &mut self.stdout_eof,
        )
        .is_err()
            || drain(
                &mut self.stderr,
                &mut self.stderr_bytes,
                MAX_STDERR,
                &mut self.stderr_eof,
            )
            .is_err()
        {
            return self.fail();
        }
        let code = match instruction(&self.stderr_bytes, self.stderr_eof) {
            Ok(code) => code,
            Err(()) => return self.fail(),
        };
        if let Some(code) = code {
            if !self.code_sent {
                self.code_sent = true;
                return Some(Update::Code(code));
            }
        }
        if let Some(status) = status {
            if !status.success()
                || !self.stdout_eof
                || !self.stderr_eof
                || !self.code_sent
                || !valid_reply(&self.stdout_bytes, &self.session_id, self.localoauth)
            {
                return self.fail();
            }
            self.terminal = true;
            return Some(Update::Complete);
        }
        None
    }

    fn fail(&mut self) -> Option<Update> {
        self.stop();
        Some(Update::Failed(if self.localoauth {
            "Codex sign-in failed (disk)."
        } else {
            "Codex sign-in failed (Keychain)."
        }))
    }
    fn stop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.terminal = true;
    }
}

impl Drop for DeviceLogin {
    fn drop(&mut self) {
        if !self.terminal {
            self.stop();
        }
    }
}

fn set_nonblocking(file: &impl AsRawFd) -> io::Result<()> {
    let fd = file.as_raw_fd();
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn drain(
    file: &mut impl Read,
    bytes: &mut Vec<u8>,
    limit: usize,
    eof: &mut bool,
) -> io::Result<()> {
    let mut buf = [0_u8; 256];
    loop {
        match file.read(&mut buf) {
            Ok(0) => {
                *eof = true;
                return Ok(());
            }
            Ok(n) if n <= limit.saturating_sub(bytes.len()) => bytes.extend_from_slice(&buf[..n]),
            Ok(_) => return Err(io::Error::other("worker output exceeds limit")),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(()),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
}

fn instruction(bytes: &[u8], eof: bool) -> Result<Option<String>, ()> {
    if bytes.is_empty() && !eof {
        return Ok(None);
    }
    if !eof && !bytes.contains(&b'\n') {
        return Ok(None);
    }
    let text = std::str::from_utf8(bytes).map_err(|_| ())?;
    let line = text
        .strip_suffix('\n')
        .ok_or(())?
        .strip_suffix('\r')
        .unwrap_or(text.strip_suffix('\n').ok_or(())?);
    let payload = line.strip_prefix(INSTRUCTION).ok_or(())?;
    let code = payload.strip_suffix(INSTRUCTION_END).ok_or(())?;
    if code.is_empty()
        || code.len() > 32
        || !code.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        || !code.bytes().any(|b| b.is_ascii_alphanumeric())
    {
        return Err(());
    }
    Ok(Some(code.to_owned()))
}

fn valid_reply(bytes: &[u8], expected_session: &str, localoauth: bool) -> bool {
    let storage = if localoauth { "local" } else { "keychain" };
    let Ok(text) = std::str::from_utf8(bytes) else {
        return false;
    };
    let Ok(value) = serde_json::from_str::<Value>(text) else {
        return false;
    };
    let Some(object) = value.as_object() else {
        return false;
    };
    object.len() == 3
        && object.get("session_id").and_then(Value::as_str) == Some(expected_session)
        && object.get("status").and_then(Value::as_str) == Some("ok")
        && object.get("oauth_storage").and_then(Value::as_str) == Some(storage)
}

#[cfg(test)]
mod tests {
    use super::{DeviceLogin, Update};
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::thread;
    use std::time::Duration;
    use tempfile::tempdir;

    fn executable(dir: &Path, body: &str) -> std::path::PathBuf {
        let path = dir.join("worker");
        fs::write(&path, format!("#!/bin/sh\nset -eu\n{body}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        path
    }

    fn collect(body: &str) -> Vec<Update> {
        collect_for(body, true)
    }

    fn collect_for(body: &str, localoauth: bool) -> Vec<Update> {
        let dir = tempdir().unwrap();
        let worker = executable(dir.path(), body);
        let mut login = DeviceLogin::start(&worker, 7, localoauth).unwrap();
        let mut updates = Vec::new();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while std::time::Instant::now() < deadline {
            if let Some(update) = login.poll() {
                let done = matches!(update, Update::Complete | Update::Failed(_));
                updates.push(update);
                if done {
                    return updates;
                }
            }
            thread::sleep(Duration::from_millis(10));
        }
        panic!("synthetic login did not terminate");
    }

    const VALID: &str = r#"
        test "$*" = '--localoauth --oauth-login --session login-7'
        echo 'Open https://auth.openai.com/codex/device and enter code AB-12. Authorization can wait up to 15 minutes.' >&2
        echo '{"session_id":"login-7","status":"ok","oauth_storage":"local"}'
    "#;

    #[test]
    fn emits_only_valid_code_then_success_after_valid_exit() {
        let updates = collect(VALID);
        assert!(matches!(&updates[..], [Update::Code(code), Update::Complete] if code == "AB-12"));
    }

    #[test]
    fn login_requires_the_requested_store_in_both_directions() {
        let default = VALID.replace("--localoauth ", "");
        let keychain = default.replace("\"local\"", "\"keychain\"");
        let updates = collect_for(&keychain, false);
        assert!(matches!(&updates[..], [Update::Code(code), Update::Complete] if code == "AB-12"));
        assert!(matches!(
            collect_for(&default, false).last(),
            Some(Update::Failed(_))
        ));
        let wrong = VALID.replace("\"local\"", "\"keychain\"");
        assert!(matches!(collect(&wrong).last(), Some(Update::Failed(_))));
    }

    #[test]
    fn rejects_malformed_reply_and_extra_stderr() {
        for body in [
            VALID.replace("\"local\"", "\"local\",\"extra\":true"),
            VALID.replace("\"login-7\"", "\"login-8\""),
            format!("{VALID}exit 2"),
            format!("{VALID}echo private-diagnostic >&2"),
            format!("{VALID}printf '%2048s' x"),
        ] {
            assert!(matches!(collect(&body).last(), Some(Update::Failed(_))));
        }
    }

    #[test]
    fn untrusted_destination_or_control_bytes_do_not_reach_the_panel() {
        for body in [
            VALID.replace("auth.openai.com", "example.invalid"),
            VALID.replace("AB-12", "AB\x1b[0m"),
        ] {
            assert!(matches!(collect(&body).as_slice(), [Update::Failed(_)]));
        }
    }

    #[test]
    fn drop_cancels_and_reaps_worker() {
        let dir = tempdir().unwrap();
        let worker = executable(dir.path(), "exec sleep 30");
        let login = DeviceLogin::start(&worker, 8, true).unwrap();
        let pid = login.child.id() as i32;
        drop(login);
        let result = unsafe { libc::kill(pid, 0) };
        assert_eq!(result, -1);
    }

    #[test]
    fn expiry_reaps_the_child_without_a_success_notice() {
        let dir = tempdir().unwrap();
        let worker = executable(dir.path(), "exec sleep 30");
        let mut login = DeviceLogin::start(&worker, 8, true).unwrap();
        login.deadline = std::time::Instant::now();
        assert!(matches!(
            login.poll(),
            Some(Update::Failed("Device sign-in timed out."))
        ));
        assert!(login.child.try_wait().unwrap().is_some());
    }
}
