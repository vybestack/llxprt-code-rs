use super::*;
use std::{
    fs::{File, OpenOptions, TryLockError},
    io::{Read, Write},
    os::unix::{
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawFd,
        process::CommandExt,
    },
    process::{Command as Process, Stdio},
    thread,
    time::{Duration, Instant},
};
const CHECK: Duration = Duration::from_millis(50);
impl Catalog {
    // Anchor election in the catalog directory itself, not the replaceable
    // diagnostic PID file. Both this directory and the transition inode
    // (the read-only key handle) are pinned by the authenticated header.
    fn lock(&self, gate: bool) -> Result<Option<File>> {
        Directory::pin(&self.home)?;
        let root = self.home.join(".llxprt-project");
        storage::private(&root, true)?;
        let path = if gate { root.join(storage::KEY) } else { root };
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)?;
        let m = file.metadata()?;
        if storage::private(&path, !gate)? != (m.dev(), m.ino()) {
            return Err(Error::Protected);
        }
        let start = Instant::now();
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Some(file)),
                Err(TryLockError::WouldBlock) if !gate => return Ok(None),
                Err(TryLockError::WouldBlock) if start.elapsed() < Duration::from_secs(5) => {
                    thread::sleep(Duration::from_millis(5))
                }
                _ => return Err(Error::Unavailable),
            }
        }
    }
    fn gate(&self) -> Result<File> {
        self.lock(true)?.ok_or(Error::Unavailable)
    }
    pub fn execute(&self, request: Request) -> Result<Value> {
        let submit = matches!(
            request.command,
            Submit { .. } | Resume { .. } | Nudge { .. } | Cancel { .. }
        );
        let attach = matches!(request.command, Run { .. } | Events { .. });
        if !submit && !attach {
            return self.transaction(request);
        }
        let after = match &request.command {
            Events { after_seq, .. } => Some(*after_seq),
            _ => None,
        };
        let _gate = self.gate()?;
        let mut result = self.transaction(request)?;
        if submit || matches!(result["state"].as_str(), Some("running" | "queued")) {
            let wake = self.wake().unwrap_or("wake_failed");
            if attach && wake == "started" {
                let run = result["run"].as_str().ok_or(Error::Protected)?.into();
                result = self.transaction(Request {
                    command: match after {
                        Some(after_seq) => Events { run, after_seq },
                        None => Run { run, control: None },
                    },
                    expected_rev: None,
                    key: None,
                })?;
            }
            result["wake"] = json!(wake);
        }
        Ok(result)
    }
    fn wake(&self) -> Result<&'static str> {
        if self.lock(false)?.is_none() {
            return Ok("active");
        }
        if !self.update(|c| {
            c.extend_runtime()?;
            Ok(c.db
                .prepare(
                    "SELECT 1 FROM eligible UNION ALL SELECT 1 FROM run WHERE state='running'",
                )?
                .exists([])?)
        })? {
            return Ok("idle");
        }
        let mut cmd = self.process("llxprt-project", true)?;
        #[cfg(any(debug_assertions, feature = "fixtures"))]
        if self.fixture {
            cmd.env("LLXPRT_PROJECT_TEST_ROOT", &self.home);
        }
        let mut child = cmd
            .arg("runner")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let mut pipe = child.stdout.take().ok_or(Error::Unavailable)?;
        let mut fd = libc::pollfd {
            fd: pipe.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let mut ack = [0];
        // SAFETY: poll borrows one initialized descriptor until timeout.
        if unsafe { libc::poll(&mut fd, 1, 3000) } > 0
            && pipe.read_exact(&mut ack).is_ok()
            && ack == [1]
        {
            // Long-lived library clients must also reap their detached child.
            thread::spawn(move || {
                let _ = child.wait();
            });
            return Ok("started");
        }
        let _ = child.kill();
        thread::spawn(move || {
            let _ = child.wait();
        });
        Err(Error::Unavailable)
    }
    pub(super) fn process(&self, name: &str, detach: bool) -> Result<Process> {
        let path = std::env::current_exe()?.with_file_name(name);
        let parent = path.parent().ok_or(Error::Protected)?;
        for p in [path.as_path(), parent] {
            let m = p.symlink_metadata()?;
            if m.file_type().is_symlink()
                || (m.uid() != storage::uid() && m.uid() != 0)
                || m.mode() & 0o022 != 0
                || (p == path && !m.is_file())
            {
                return Err(Error::Protected);
            }
        }
        let mut cmd = Process::new(path);
        cmd.env_clear()
            .env("HOME", &self.home)
            .env("LLXPRT_CONFIG_HOME", &self.config)
            .env("TMPDIR", self.home.join(".llxprt-project"))
            .current_dir(self.home.join(".llxprt-project"));
        // SAFETY: only async-signal-safe syscalls between fork and exec. Preserve
        // Rust's exec-error pipe until exec, not arbitrary inherited descriptors.
        unsafe {
            let max = libc::sysconf(libc::_SC_OPEN_MAX);
            if max < 3 {
                return Err(Error::Protected);
            }
            cmd.pre_exec(move || {
                if detach && libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                libc::umask(0o077);
                #[cfg(target_os = "linux")]
                if libc::syscall(
                    libc::SYS_close_range,
                    3u32,
                    u32::MAX,
                    libc::CLOSE_RANGE_CLOEXEC,
                ) == 0
                {
                    return Ok(());
                }
                for fd in 3..max as i32 {
                    if libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) < 0 {
                        let error = std::io::Error::last_os_error();
                        if error.raw_os_error() != Some(libc::EBADF) {
                            return Err(error);
                        }
                    }
                }
                Ok(())
            });
        }
        Ok(cmd)
    }
    fn recover(&self) -> Result<u64> {
        let orphaned = self.owner_update(|c| {
            c.extend_runtime()?;
            let epoch = c.epoch()?;
            let mut jobs = vec![];
            let mut stmt =
                c.db.prepare("SELECT id,spec FROM run WHERE state='running'")?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let id: String = row.get(0)?;
                let spec = c
                    .vault
                    .open(&format!("spec:1:{id}"), &row.get::<_, Vec<u8>>(1)?)?;
                let start = c.observe(&id, None)?["snapshot"].clone();
                jobs.push((
                    Job {
                        reservation: None,
                        id,
                        epoch,
                        spec,
                        config_identity: (c.config.dev, c.config.ino),
                        deadline: Instant::now(),
                    },
                    start,
                ));
            }
            Ok(jobs)
        })?;
        // Keep SQL transactions short. The lifetime lock, not a PID or timeout,
        // excludes any other owner while the bounded inspection children run.
        let recovered = thread::scope(|scope| {
            let readers: Vec<_> = orphaned
                .iter()
                .map(|(job, start)| scope.spawn(|| worker::evidence(self, job, start)))
                .collect();
            readers
                .into_iter()
                .map(|r| r.join().unwrap_or(None))
                .collect::<Vec<_>>()
        });
        self.owner_update(|c| {
            let old = c.epoch()?;
            for ((job, mut snapshot), evidence) in orphaned.into_iter().zip(recovered) {
                if let Some(r) = &job.spec.resource {
                    r.recover(self, &job, &mut snapshot);
                }
                let id = job.id;
                snapshot
                    .as_object_mut()
                    .ok_or(Error::Protected)?
                    .remove("latest");
                c.reconcile(&id, &mut snapshot, evidence.as_ref())?;
                snapshot["reason"] = json!("owner_lost");
                c.settle_controls(&id)?;
                c.publish(
                    &id,
                    old,
                    "interrupted",
                    &snapshot,
                    &[json!({"kind":"owner_lost"})],
                )?;
            }
            c.db.execute("UPDATE runtime SET epoch=epoch+1", [])?;
            c.epoch()
        })
    }
    pub fn run_owner(&self) -> Result<()> {
        // Reject an ordinary terminal invocation of the internal entry point.
        // SAFETY: these calls only read the calling process's session IDs.
        if unsafe { libc::getsid(0) != libc::getpid() }
            || std::env::current_dir()? != self.home.join(".llxprt-project")
        {
            return Err(Error::Invalid);
        }
        let owner = self.lock(false)?.ok_or(Error::Unavailable)?;
        // Diagnostic only. Election and recovery never depend on a PID.
        let path = self.home.join(".llxprt-project/owner");
        let pid = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)?;
        let metadata = pid.metadata()?;
        if storage::private(&path, false)? != (metadata.dev(), metadata.ino()) {
            return Err(Error::Protected);
        }
        pid.try_lock().map_err(|_| Error::Unavailable)?;
        pid.set_len(0)?;
        writeln!(&pid, "{}", std::process::id())?;
        let epoch = self.recover()?;
        // A submitter may disappear after commit, even before reading ACK.
        // The elected owner still owes a drain to every committed submitter.
        let mut ready = std::io::stdout().lock();
        if let Err(e) = ready.write_all(&[1]).and_then(|()| ready.flush())
            && e.kind() != std::io::ErrorKind::BrokenPipe
        {
            return Err(Error::Unavailable);
        }
        drop(ready);
        // SAFETY: runner stdin is /dev/null. Close the ready channel before spawning workers.
        if unsafe { libc::dup2(0, 1) } < 0 {
            return Err(Error::Unavailable);
        }
        thread::scope(|scope| {
            let (tx, rx) = std::sync::mpsc::channel();
            let mut active = 0;
            let mut last = String::new();
            loop {
                while active < 4 {
                    let Some(job) = self.owner_update(|c| c.claim(epoch, &last))? else {
                        break;
                    };
                    last.clone_from(&job.spec.project);
                    active += 1;
                    let done = tx.clone();
                    scope.spawn(move || {
                        let result = std::panic::catch_unwind(|| worker::execute(self, job))
                            .unwrap_or(Err(Error::Unavailable));
                        let _ = done.send(result);
                    });
                }
                if active > 0 {
                    if let Ok(result) = rx.recv_timeout(CHECK) {
                        active -= 1;
                        result?;
                    }
                    continue;
                }
                let _gate = self.gate()?;
                if !self
                    .owner_update(|c| Ok(c.db.prepare("SELECT 1 FROM eligible")?.exists([])?))?
                {
                    drop(pid);
                    drop(owner);
                    return Ok(());
                }
            }
        })
    }
}
