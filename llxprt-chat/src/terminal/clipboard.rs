//! Explicit copy routes. Nothing here reads a clipboard, and nothing
//! runs without a user action.

use crate::probe::command::{self, Cancel, Limits};
use std::process::Command;

/// Largest text offered to a clipboard route.
pub const COPY_CAP: usize = 64 * 1024;

/// Where an explicit copy goes, chosen at launch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CopyRoute {
    /// No clipboard writes; show the text for native selection.
    #[default]
    Select,
    /// Ask the terminal to set its clipboard.
    Osc52,
    /// Load the buffer of the tmux server this process runs in.
    Tmux,
}

impl std::str::FromStr for CopyRoute {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, String> {
        match value {
            "select" => Ok(Self::Select),
            "osc52" => Ok(Self::Osc52),
            "tmux" => Ok(Self::Tmux),
            _ => Err("--copy takes select, osc52 or tmux".to_string()),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum CopyError {
    #[error("{0} bytes is too large to send (limit {COPY_CAP})")]
    TooLarge(usize),
    #[error("not inside tmux")]
    NoTmux,
    #[error("tmux: {0}")]
    Tmux(String),
}

/// The sequence that asks a terminal to set its clipboard to `text`.
pub fn osc52(text: &str) -> Result<Vec<u8>, CopyError> {
    if text.len() > COPY_CAP {
        return Err(CopyError::TooLarge(text.len()));
    }
    Ok(format!("\x1b]52;c;{}\x07", base64(text.as_bytes())).into_bytes())
}

/// Load `text` into the current tmux server's paste buffer.
pub fn tmux_buffer(text: &str) -> Result<(), CopyError> {
    if text.len() > COPY_CAP {
        return Err(CopyError::TooLarge(text.len()));
    }
    // Without TMUX, the command would reach some other server.
    if std::env::var_os("TMUX").is_none() {
        return Err(CopyError::NoTmux);
    }
    let mut command = Command::new("tmux");
    command.args(["load-buffer", "-"]);
    let output = command::run(
        command,
        Some(text.as_bytes().to_vec()),
        Limits::default(),
        &Cancel::default(),
    )
    .map_err(|e| CopyError::Tmux(e.to_string()))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(CopyError::Tmux(output.stderr.trim().to_string()))
    }
}

fn base64(data: &[u8]) -> String {
    const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let mut group = [0u8; 3];
        group[..chunk.len()].copy_from_slice(chunk);
        let bits = u32::from_be_bytes([0, group[0], group[1], group[2]]);
        for i in 0..4 {
            if i <= chunk.len() {
                let index = (bits >> (18 - 6 * i)) & 0x3f;
                out.push(char::from(TABLE[index as usize]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn osc52_payloads_match_rfc_4648_vectors() {
        for (text, encoded) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foobar", "Zm9vYmFy"),
        ] {
            let want = format!("\x1b]52;c;{encoded}\x07");
            assert_eq!(osc52(text).expect("small"), want.into_bytes());
        }
        assert!(matches!(
            osc52(&"x".repeat(COPY_CAP + 1)),
            Err(CopyError::TooLarge(_))
        ));
    }
}
