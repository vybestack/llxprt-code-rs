//! Bounded helper stderr capture and safe attachment-failure classification.

use std::io::{self, Read};
use std::os::unix::io::AsRawFd;
use std::process::ChildStderr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::ContainerError;

#[cfg(test)]
use std::process::{Command, Stdio};

const HELPER_DIAGNOSTIC_CAP: usize = 4096;
const HELPER_DIAGNOSTIC_POLL: Duration = Duration::from_millis(20);

pub(super) struct HelperDiagnostic {
    cancel: Arc<AtomicBool>,
    reader: std::thread::JoinHandle<Vec<u8>>,
}

impl HelperDiagnostic {
    pub(super) fn finish(self) -> std::thread::Result<Vec<u8>> {
        self.cancel.store(true, Ordering::Release);
        self.reader.join()
    }
}

pub(super) fn drain_helper_stderr(mut stderr: ChildStderr) -> HelperDiagnostic {
    let cancel = Arc::new(AtomicBool::new(false));
    let reader_cancel = Arc::clone(&cancel);
    let reader = std::thread::spawn(move || {
        let mut retained = Vec::with_capacity(HELPER_DIAGNOSTIC_CAP);
        let mut buffer = [0; 1024];
        loop {
            let cancelled = reader_cancel.load(Ordering::Acquire);
            let until = Instant::now() + HELPER_DIAGNOSTIC_POLL;
            if let Err(error) = super::wait_ready(stderr.as_raw_fd(), libc::POLLIN, Some(until)) {
                if error.kind() == io::ErrorKind::TimedOut && !cancelled {
                    continue;
                }
                return retained;
            }
            match stderr.read(&mut buffer) {
                Ok(0) => return retained,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                    if cancelled {
                        return retained;
                    }
                }
                Err(_) => return retained,
                Ok(read) => {
                    let remaining = HELPER_DIAGNOSTIC_CAP - retained.len();
                    retained.extend_from_slice(&buffer[..read.min(remaining)]);
                    if cancelled {
                        return retained;
                    }
                }
            }
        }
    });
    HelperDiagnostic { cancel, reader }
}

pub(super) fn classify_attach_diagnostic(name: &str, diagnostic: &[u8]) -> ContainerError {
    let diagnostic = String::from_utf8_lossy(diagnostic);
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::container::wait_child_until;

    #[test]
    fn helper_stderr_is_drained_while_waiting_with_bounded_retention() {
        let mut child = Command::new("/bin/sh")
            .arg("-c")
            .arg("i=0; while [ $i -lt 2048 ]; do printf 'private-diagnostic-line-0123456789\\n' >&2; i=$((i + 1)); done")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn real stderr-writing helper");
        let stderr = child.stderr.take().expect("piped stderr");
        let diagnostic = drain_helper_stderr(stderr);

        let status = wait_child_until(&mut child, Instant::now() + Duration::from_secs(5))
            .expect("helper exits while stderr is drained");
        let captured = diagnostic.finish().expect("stderr drainer completes");

        assert!(status.success());
        assert_eq!(captured.len(), HELPER_DIAGNOSTIC_CAP);
        assert!(String::from_utf8_lossy(&captured).contains("private-diagnostic-line"));
    }

    #[test]
    fn inherited_stderr_writer_does_not_block_failed_attachment_classification() {
        let mut child = Command::new("/bin/sh")
            .arg("-c")
            .arg("printf 'container-busy: private detail\\n' >&2; sleep 2 >&2 & exit 0")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn helper with inherited stderr writer");
        let diagnostic = drain_helper_stderr(child.stderr.take().expect("piped stderr"));
        assert!(
            wait_child_until(&mut child, Instant::now() + Duration::from_secs(5))
                .expect("helper exits")
                .success()
        );

        let started = Instant::now();
        let error = classify_attach_diagnostic(
            "sample",
            &diagnostic
                .finish()
                .expect("bounded stderr drainer completion"),
        );
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(matches!(error, ContainerError::Busy(_)));
        assert!(!error.to_string().contains("private detail"));
    }
}
