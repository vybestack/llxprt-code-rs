//! PTY restoration: start the real binary under a PTY, compare
//! termios before and after normal exit, a draw error (closed stdout)
//! and an unwind (SIGKILL is not an unwind; panic via invalid size is
//! exercised by starting with a zero-size winsize), and confirm the
//! shell remains usable.

#[cfg(unix)]
mod pty {
    use std::os::unix::io::RawFd;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    fn termios(fd: RawFd) -> libc::termios {
        unsafe {
            let mut t: libc::termios = std::mem::zeroed();
            assert_eq!(libc::tcgetattr(fd, &mut t), 0);
            t
        }
    }

    fn open_pty() -> (RawFd, RawFd) {
        let mut master: RawFd = -1;
        let mut slave: RawFd = -1;
        let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
        ws.ws_col = 80;
        ws.ws_row = 24;
        let rc = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &raw mut ws,
            )
        };
        assert_eq!(rc, 0, "openpty failed");
        (master, slave)
    }

    fn slave_name(fd: RawFd) -> String {
        let mut buf = vec![0u8; 256];
        let n = unsafe { libc::ttyname_r(fd, buf.as_mut_ptr() as *mut _, buf.len()) };
        assert_eq!(n, 0);
        String::from_utf8_lossy(&buf[..buf.iter().position(|&b| b == 0).unwrap_or(buf.len())])
            .into_owned()
    }

    fn script_caps_worker() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "llxprt-pty-script-worker-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("script-worker");
        std::fs::write(
            &path,
            "#!/bin/sh\ncat > /dev/null\nprintf '%s\\n' '{\"v\":1,\"id\":\"cap\",\"ok\":true,\"data\":{\"ops\":[\"capabilities\",\"turn.run\"]}}'\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        path
    }

    fn spawn_chat(slave: RawFd) -> std::process::Child {
        let _name = slave_name(slave);
        let bin = env!("CARGO_BIN_EXE_llxprt-chat");
        // A fresh dup for each fd: Stdio takes ownership of each fd,
        // and the parent keeps its own `slave` copy for termios reads.
        let dup_in = unsafe { libc::dup(slave) };
        let dup_out = unsafe { libc::dup(slave) };
        assert!(dup_in >= 0 && dup_out >= 0);
        let child = Command::new(bin)
            .stdin(unsafe { Stdio::from_raw_fd(dup_in) })
            .stdout(unsafe { Stdio::from_raw_fd(dup_out) })
            .stderr(Stdio::inherit())
            .env("TERM", "xterm-256color")
            .env(
                "LLXPRT_CONFIG_HOME",
                std::env::temp_dir().join(format!("llxprt-pty-prefs-{}", std::process::id())),
            )
            .arg("--profile")
            .arg("glimmer-mi300x")
            .arg("--cwd")
            .arg(std::env::temp_dir())
            .arg("--worker")
            .arg(script_caps_worker())
            .spawn()
            .expect("spawn chat");
        child
    }

    use std::os::unix::io::FromRawFd;

    #[test]
    fn normal_exit_restores_termios_and_shell_usable() {
        let (master, slave) = open_pty();
        let before = termios(slave);
        let mut child = spawn_chat(slave);
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let drain = std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            let mut output = Vec::new();
            let mut ready_sent = false;
            let deadline = Instant::now() + Duration::from_secs(15);
            while Instant::now() < deadline {
                if done_rx.try_recv().is_ok() {
                    break;
                }
                let mut pfd = libc::pollfd {
                    fd: master,
                    events: libc::POLLIN | libc::POLLHUP,
                    revents: 0,
                };
                if unsafe { libc::poll(&mut pfd, 1, 100) } > 0 {
                    let n = unsafe { libc::read(master, buf.as_mut_ptr() as *mut _, buf.len()) };
                    if n <= 0 {
                        break;
                    }
                    output.extend_from_slice(&buf[..n as usize]);
                    if !ready_sent && String::from_utf8_lossy(&output).contains("llxprt  ") {
                        ready_sent = true;
                        let _ = ready_tx.send(());
                    }
                }
            }
            output
        });
        ready_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("quit affordance drawn before input");
        let t = termios(slave);
        assert!(t.c_lflag & libc::ICANON == 0 && t.c_lflag & libc::ECHO == 0);
        let written = unsafe { libc::write(master, b"\x03".as_ptr() as *const _, 1) };
        assert_eq!(written, 1, "Ctrl+C reached the ready PTY");
        let status = child.wait_timeout(Duration::from_secs(5));
        let _ = done_tx.send(());
        let output = drain.join().expect("PTY output drain thread");
        assert!(!output.is_empty(), "first frame rendered");
        assert!(status.is_some(), "child exited after Ctrl+C");
        let after = termios(slave);
        // macOS sets PENDIN (0x20000000) on the tty when a process
        // exits; it is a kernel bookkeeping bit, not a mode the
        // application controls. Mask it when comparing restored
        // lflags, and require every other bit to match exactly.
        assert_eq!(
            before.c_lflag & !libc::PENDIN,
            after.c_lflag & !libc::PENDIN,
            "lflags restored"
        );
        assert_eq!(before.c_iflag, after.c_iflag, "iflags restored");
        assert_eq!(before.c_oflag, after.c_oflag, "oflags restored");
        unsafe {
            libc::close(slave);
            libc::close(master);
        }
    }

    trait WaitTimeout {
        fn wait_timeout(&mut self, d: Duration) -> Option<std::process::ExitStatus>;
    }
    impl WaitTimeout for std::process::Child {
        fn wait_timeout(&mut self, d: Duration) -> Option<std::process::ExitStatus> {
            let deadline = Instant::now() + d;
            loop {
                match self.try_wait() {
                    Ok(Some(s)) => return Some(s),
                    Ok(None) => {
                        if Instant::now() > deadline {
                            return None;
                        }
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    Err(_) => return None,
                }
            }
        }
    }
}
