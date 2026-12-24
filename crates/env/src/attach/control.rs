//! Control channel between the agent and the helper.
//!
//! The helper only *writes* control frames (agent-api.md: "Only the
//! helper writes control frames"). Frames use the same 4-byte
//! big-endian length prefix and `v: 1` JSON shape as the data pipe,
//! with kinds `attach-ready`, `attach-failed`, `terminated`,
//! `quarantine`, `diagnostic`. The helper learns of host loss only
//! from control EOF, which `wait_for_eof` polls for.
//!
//! The inherited FD is named by `LLXPRT_ENV_CONTROL_FD`. The agent
//! passes one end of a socketpair; it is close-on-exec once claimed, so the
//! runtime client never receives it.

use crate::Record;
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::time::Duration;

pub const ENV_CONTROL_FD: &str = "LLXPRT_ENV_CONTROL_FD";
const MAX_FRAME_LEN: usize = 65536;

pub struct Control {
    stream: std::fs::File,
}

impl Control {
    pub fn from_env() -> Result<Control, String> {
        super::lease::claim(ENV_CONTROL_FD).map(|stream| Control { stream })
    }

    fn send(&mut self, kind: &str, record: &Record, invocation: &str, class: Option<&str>) {
        let mut object = serde_json::Map::new();
        object.insert("v".into(), serde_json::Value::from(1u64));
        object.insert("kind".into(), serde_json::Value::String(kind.into()));
        object.insert(
            "generation".into(),
            serde_json::Value::String(record.generation.clone()),
        );
        object.insert(
            "container_id".into(),
            serde_json::Value::String(record.container_id.clone()),
        );
        object.insert(
            "invocation".into(),
            serde_json::Value::String(invocation.into()),
        );
        if let Some(class) = class {
            object.insert("class".into(), serde_json::Value::String(class.into()));
        }
        let bytes = match serde_json::to_vec(&serde_json::Value::Object(object)) {
            Ok(bytes) if (1..=MAX_FRAME_LEN).contains(&bytes.len()) => bytes,
            _ => return,
        };
        let mut frame = (bytes.len() as u32).to_be_bytes().to_vec();
        frame.extend_from_slice(&bytes);
        // A vanished host is detected by `closed_within`.
        let _ = self.stream.write_all(&frame);
    }

    pub fn attach_ready(&mut self, record: &Record, invocation: &str) {
        self.send("attach-ready", record, invocation, None);
    }

    pub fn terminated(&mut self, record: &Record, invocation: &str) {
        self.send("terminated", record, invocation, None);
    }

    pub fn diagnostic(&mut self, record: &Record, invocation: &str, class: &str) {
        self.send("diagnostic", record, invocation, Some(class));
    }

    /// Wait up to `timeout` for the host end to close. Payload bytes are
    /// discarded: the helper never interprets control input.
    pub fn closed_within(&mut self, timeout: Duration) -> bool {
        let mut poll = libc::pollfd {
            fd: self.stream.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let millis = i32::try_from(timeout.as_millis()).unwrap_or(i32::MAX);
        // SAFETY: one initialised pollfd that outlives the call.
        if unsafe { libc::poll(&mut poll, 1, millis) } <= 0 {
            return false;
        }
        let mut buffer = [0u8; 4096];
        match self.stream.read(&mut buffer) {
            Ok(read) => read == 0,
            Err(error) => error.kind() != std::io::ErrorKind::Interrupted,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;

    #[test]
    fn host_close_is_observed_only_after_the_peer_drops() {
        let (helper, agent) = UnixStream::pair().unwrap();
        let mut control = Control {
            stream: std::fs::File::from(OwnedFd::from(helper)),
        };
        assert!(!control.closed_within(Duration::from_millis(10)));
        drop(agent);
        assert!(control.closed_within(Duration::from_secs(5)));
    }
}
