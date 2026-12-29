//! Runs the real binary under a pseudo terminal with a scripted worker
//! that records every request it receives.
#![allow(dead_code)]

pub mod screen;

use screen::Screen;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::{FromRawFd, RawFd};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

pub const WAIT: Duration = Duration::from_secs(20);

const WORKER: &str = r#"#!/usr/bin/env python3
import json, os, sys
base = os.path.dirname(os.path.abspath(__file__))
request = json.loads(sys.stdin.readline())
with open(os.path.join(base, "requests.jsonl"), "a") as log:
    log.write(json.dumps(request) + "\n")
op = request["op"]
if op == "capabilities":
    data = {"ops": ["capabilities", "turn.run"]}
elif op == "profiles.list" and "TEST_PROFILES" in os.environ:
    data = {"items": json.loads(os.environ["TEST_PROFILES"])}
elif op == "sessions.list":
    data = {"items": json.loads(os.environ.get("TEST_SESSIONS", "[]")),
            "states": json.loads(os.environ.get("TEST_SESSION_STATES", "[]"))}
elif op == "sessions.get":
    data = {"branch_heads": []}
elif op == "turn.run" and "TEST_TURN_ERROR" in os.environ:
    error = {"code": "session-store", "message": os.environ["TEST_TURN_ERROR"], "retryable": False, "exit": 4}
    print(json.dumps({"v": 1, "id": request["id"], "ok": False, "error": error}))
    sys.exit(4)
elif op == "turn.run":
    with open(os.path.join(base, "reply.txt"), encoding="utf-8") as f:
        reply = f.read()
    data = {"status": "ok", "session_id": request["session"], "branch_id": "b1", "turn": 1, "summary": reply}
else:
    error = {"code": "unsupported", "message": "unsupported", "retryable": False, "exit": 2}
    print(json.dumps({"v": 1, "id": request["id"], "ok": False, "error": error}))
    sys.exit(2)
print(json.dumps({"v": 1, "id": request["id"], "ok": True, "data": data}))
"#;

/// One worker script shared by every test. macOS scans a new executable
/// on its first run, which takes seconds when each test writes its own.
fn worker_script() -> &'static Path {
    static SCRIPT: OnceLock<PathBuf> = OnceLock::new();
    SCRIPT.get_or_init(|| {
        let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join("pty-worker");
        if std::fs::read_to_string(&path).ok().as_deref() != Some(WORKER) {
            let draft = path.with_extension(std::process::id().to_string());
            std::fs::write(&draft, WORKER).expect("worker script");
            std::fs::set_permissions(&draft, std::fs::Permissions::from_mode(0o755))
                .expect("chmod");
            std::fs::rename(&draft, &path).expect("worker script in place");
        }
        path
    })
}

pub enum Stdout {
    Terminal,
    /// The terminal opened read-only, so every write fails.
    ReadOnly,
}

pub struct Launch {
    pub args: Vec<String>,
    pub reply: String,
    pub size: (u16, u16),
    pub stdout: Stdout,
    /// Start the chat from a shell script that waits for it.
    pub wrapped: bool,
    pub env: Vec<(String, String)>,
}

impl Default for Launch {
    fn default() -> Self {
        Self {
            args: Vec::new(),
            reply: "short reply".into(),
            size: (80, 24),
            stdout: Stdout::Terminal,
            wrapped: false,
            env: Vec::new(),
        }
    }
}

pub struct Pty {
    master: RawFd,
    slave: RawFd,
    pub child: Child,
    output: Arc<Mutex<Vec<u8>>>,
    stop: Arc<AtomicBool>,
    reader: Option<std::thread::JoinHandle<()>>,
    size: (u16, u16),
    pub before: libc::termios,
    dir: tempfile::TempDir,
}

pub fn termios(fd: RawFd) -> libc::termios {
    unsafe {
        let mut t: libc::termios = std::mem::zeroed();
        assert_eq!(libc::tcgetattr(fd, &mut t), 0, "tcgetattr");
        t
    }
}

fn winsize((cols, rows): (u16, u16)) -> libc::winsize {
    libc::winsize {
        ws_col: cols,
        ws_row: rows,
        ws_xpixel: 0,
        ws_ypixel: 0,
    }
}

fn open_pty(size: (u16, u16)) -> (RawFd, RawFd) {
    let (mut master, mut slave) = (-1, -1);
    let mut ws = winsize(size);
    let rc = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &raw mut ws,
        )
    };
    assert_eq!(rc, 0, "openpty");
    for fd in [master, slave] {
        unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    }
    (master, slave)
}

fn read_only(slave: RawFd) -> RawFd {
    let mut name = [0 as libc::c_char; 256];
    assert_eq!(
        unsafe { libc::ttyname_r(slave, name.as_mut_ptr(), name.len()) },
        0
    );
    let fd = unsafe { libc::open(name.as_ptr(), libc::O_RDONLY | libc::O_NOCTTY) };
    assert!(fd >= 0, "open slave read-only");
    fd
}

impl Pty {
    pub fn spawn(launch: Launch) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        // The worker finds its files beside the name it was run by.
        let worker = dir.path().join("worker");
        std::os::unix::fs::symlink(worker_script(), &worker).expect("worker link");
        std::fs::write(dir.path().join("reply.txt"), &launch.reply).expect("reply");

        let (master, slave) = open_pty(launch.size);
        let before = termios(slave);
        let output_fd = match launch.stdout {
            Stdout::Terminal => unsafe { libc::dup(slave) },
            Stdout::ReadOnly => read_only(slave),
        };
        let binary = env!("CARGO_BIN_EXE_llxprt-chat");
        let mut command = if launch.wrapped {
            let mut shell = Command::new("/bin/sh");
            shell.args(["-c", "\"$0\" \"$@\"; exit $?", binary]);
            shell
        } else {
            Command::new(binary)
        };
        command
            .stdin(unsafe { Stdio::from_raw_fd(libc::dup(slave)) })
            .stdout(unsafe { Stdio::from_raw_fd(output_fd) })
            .stderr(Stdio::piped())
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", dir.path())
            .env("LLXPRT_CONFIG_HOME", dir.path().join("chat-home"))
            .env("TERM", "xterm-256color")
            .envs(launch.env.iter().cloned())
            .arg("--profile")
            .arg("fixture")
            .arg("--cwd")
            .arg(dir.path())
            .arg("--worker")
            .arg(&worker)
            .args(&launch.args);
        unsafe {
            command.pre_exec(|| {
                libc::setpgid(0, 0);
                Ok(())
            })
        };

        let child = command.spawn().expect("spawn chat");
        let output = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let reader = Some(drain(master, output.clone(), stop.clone()));
        Self {
            master,
            slave,
            child,
            output,
            stop,
            reader,
            size: launch.size,
            before,
            dir,
        }
    }

    /// Start and wait for the first frame.
    pub fn start(launch: Launch) -> Self {
        let mut pty = Self::spawn(launch);
        let began = Instant::now();
        while !pty.screen().text().contains("llxprt") {
            if began.elapsed() >= WAIT {
                let status = pty.child.try_wait().expect("wait");
                let written = pty.raw_output().len();
                pty.kill();
                panic!(
                    "no first frame: status {status:?}, {written} bytes written, stderr: {}",
                    pty.stderr()
                );
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        pty
    }

    pub fn send(&self, bytes: &[u8]) {
        let mut at = 0;
        while at < bytes.len() {
            let n =
                unsafe { libc::write(self.master, bytes[at..].as_ptr().cast(), bytes.len() - at) };
            assert!(n > 0, "write to pty: {}", std::io::Error::last_os_error());
            at += n as usize;
        }
    }

    /// Send with a pause between chunks, as a slow link would.
    pub fn send_slowly(&self, chunks: &[&[u8]], gap: Duration) {
        for chunk in chunks {
            self.send(chunk);
            std::thread::sleep(gap);
        }
    }

    pub fn raw_output(&self) -> Vec<u8> {
        self.output.lock().expect("output").clone()
    }

    pub fn output_text(&self) -> String {
        String::from_utf8_lossy(&self.raw_output()).into_owned()
    }

    pub fn screen(&self) -> Screen {
        Screen::decode(&self.raw_output(), self.size.0, self.size.1)
    }

    pub fn until(&self, what: &str, predicate: impl Fn(&Screen) -> bool) {
        let deadline = Instant::now() + WAIT;
        while Instant::now() < deadline {
            if predicate(&self.screen()) {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("timed out waiting for {what}\n{}", self.screen().text());
    }

    pub fn shows(&self, needle: &str) {
        self.until(needle, |s| s.text().contains(needle));
    }

    /// Time for input to be processed where nothing visible is expected.
    pub fn settle(&self) {
        std::thread::sleep(Duration::from_millis(250));
    }

    pub fn resize(&mut self, cols: u16, rows: u16) {
        self.output.lock().expect("output").clear();
        self.size = (cols, rows);
        let ws = winsize(self.size);
        assert_eq!(
            unsafe { libc::ioctl(self.master, libc::TIOCSWINSZ, &ws) },
            0
        );
    }

    /// Prompts of every turn the worker was asked to run.
    pub fn turn_sessions(&self) -> Vec<String> {
        self.turn_fields("session")
    }

    pub fn prompts(&self) -> Vec<String> {
        self.turn_fields("prompt")
    }

    pub fn turn_fields(&self, field: &str) -> Vec<String> {
        self.turn_values(field)
            .iter()
            .map(|v| v.as_str().unwrap_or_default().to_string())
            .collect()
    }

    pub fn turn_values(&self, field: &str) -> Vec<serde_json::Value> {
        let log =
            std::fs::read_to_string(self.dir.path().join("requests.jsonl")).unwrap_or_default();
        log.lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .filter(|request| request["op"] == "turn.run")
            .map(|request| request[field].clone())
            .collect()
    }

    pub fn wait_prompts(&self, count: usize) -> Vec<String> {
        let deadline = Instant::now() + WAIT;
        while self.prompts().len() < count {
            assert!(
                Instant::now() < deadline,
                "no turn.run\n{}",
                self.screen().text()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        self.prompts()
    }

    pub fn termios(&self) -> libc::termios {
        termios(self.slave)
    }

    pub fn set_termios(&self, value: &libc::termios) {
        assert_eq!(
            unsafe { libc::tcsetattr(self.slave, libc::TCSANOW, value) },
            0
        );
    }

    pub fn wait_raw(&self) {
        let deadline = Instant::now() + WAIT;
        while self.termios().c_lflag & (libc::ICANON | libc::ECHO) != 0 {
            assert!(Instant::now() < deadline, "terminal never became raw");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    pub fn assert_restored(&self) {
        let after = self.termios();
        // macOS sets PENDIN itself; the application does not own it.
        let lflag = |t: &libc::termios| t.c_lflag & !libc::PENDIN;
        assert_eq!(lflag(&self.before), lflag(&after), "local flags");
        assert_eq!(self.before.c_iflag, after.c_iflag, "input flags");
        assert_eq!(self.before.c_oflag, after.c_oflag, "output flags");
        assert_eq!(self.before.c_cflag, after.c_cflag, "control flags");
    }

    /// The modes were switched off after they were last switched on.
    pub fn assert_modes_off(&self) {
        let text = self.output_text();
        for (on, off) in [
            ("\x1b[?1049h", "\x1b[?1049l"),
            ("\x1b[?2004h", "\x1b[?2004l"),
        ] {
            let on = text.rfind(on).expect("mode was switched on");
            let off = text.rfind(off).expect("mode was switched off");
            assert!(off > on, "mode left on");
        }
        let shown = text.rfind("\x1b[?25h").expect("cursor shown");
        assert!(
            shown > text.rfind("\x1b[?25l").unwrap_or(0),
            "cursor hidden"
        );
    }

    /// End the child and whatever it started.
    fn kill(&mut self) {
        let group = -(self.child.id() as libc::pid_t);
        unsafe { libc::kill(group, libc::SIGKILL) };
        let _ = self.child.wait();
    }

    pub fn exit(&mut self) -> ExitStatus {
        let deadline = Instant::now() + WAIT;
        loop {
            if let Some(status) = self.child.try_wait().expect("wait") {
                // Let the reader collect what the child wrote last.
                self.settle();
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "child did not exit\n{}",
                self.screen().text()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    pub fn stderr(&mut self) -> String {
        use std::io::Read;
        let mut text = String::new();
        if let Some(mut pipe) = self.child.stderr.take() {
            pipe.read_to_string(&mut text).expect("stderr");
        }
        text
    }

    pub fn quit(&mut self) {
        // Ctrl+C quits only when idle.
        self.until("turn end", |s| !s.row(0).contains("running"));
        self.send(b"\x03");
        self.settle();
        if self.child.try_wait().expect("wait").is_none() {
            self.send(b"\x03");
        }
        assert_eq!(self.exit().code(), Some(0));
    }

    /// Close the terminal side, as a dropped connection does.
    pub fn disconnect(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(reader) = self.reader.take() {
            reader.join().expect("reader");
        }
        unsafe { libc::close(self.master) };
        self.master = -1;
    }
}

fn drain(
    master: RawFd,
    output: Arc<Mutex<Vec<u8>>>,
    stop: Arc<AtomicBool>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut buf = [0u8; 16 * 1024];
        while !stop.load(Ordering::SeqCst) {
            let mut fd = libc::pollfd {
                fd: master,
                events: libc::POLLIN,
                revents: 0,
            };
            if unsafe { libc::poll(&mut fd, 1, 10) } != 1 {
                continue;
            }
            let n = unsafe { libc::read(master, buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                break;
            }
            output
                .lock()
                .expect("output")
                .extend_from_slice(&buf[..n as usize]);
        }
    })
}

impl Drop for Pty {
    fn drop(&mut self) {
        // A failed test must not leave a child behind.
        if matches!(self.child.try_wait(), Ok(None)) {
            self.kill();
        }
        self.stop.store(true, Ordering::SeqCst);
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
        unsafe {
            if self.master >= 0 {
                libc::close(self.master);
            }
            libc::close(self.slave);
        }
    }
}
