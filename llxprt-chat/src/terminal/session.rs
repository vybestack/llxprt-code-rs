//! The one owner of terminal modes: raw attributes, alternate screen,
//! bracketed paste, cursor visibility and mouse reporting.

use super::raw::RawGuard;
use super::TerminalError;
use std::io;
use std::os::unix::io::RawFd;

const ENTER: &[u8] = b"\x1b[?1049h\x1b[?2004h\x1b[?25l";
const LEAVE: &[u8] = b"\x1b]8;;\x1b\\\x1b[0m\x1b[?2004l\x1b[?25h\x1b[?1049l";
/// Button presses in SGR coordinates. Capturing takes native
/// selection away, so it is off unless asked for.
const MOUSE_ON: &[u8] = b"\x1b[?1000h\x1b[?1006h";
const MOUSE_OFF: &[u8] = b"\x1b[?1006l\x1b[?1000l";

/// Write every byte, waiting when the terminal is slow.
fn write_all(fd: RawFd, mut data: &[u8]) -> Result<(), TerminalError> {
    while !data.is_empty() {
        // Small writes let a signal or a slow link be handled between
        // chunks.
        let chunk = data.len().min(4096);
        let n = unsafe { libc::write(fd, data.as_ptr().cast(), chunk) };
        if n >= 0 {
            data = &data[n as usize..];
            continue;
        }
        let error = io::Error::last_os_error();
        match error.kind() {
            io::ErrorKind::Interrupted => {}
            io::ErrorKind::WouldBlock => {
                let mut ready = libc::pollfd {
                    fd,
                    events: libc::POLLOUT,
                    revents: 0,
                };
                unsafe { libc::poll(&mut ready, 1, 50) };
            }
            _ => return Err(TerminalError::from_io(error)),
        }
    }
    Ok(())
}

/// An entered terminal. Dropping it restores every mode, so partial
/// initialisation, errors and unwinding need no separate path.
pub struct Session {
    output: RawFd,
    raw: RawGuard,
    mouse: bool,
    /// Modes are on; false while suspended or after leaving.
    entered: bool,
}

impl Session {
    pub fn enter(input: RawFd, output: RawFd) -> Result<Self, TerminalError> {
        let raw = RawGuard::enter(input).map_err(|_| TerminalError::NotTty)?;
        let mut session = Self {
            output,
            raw,
            mouse: false,
            entered: true,
        };
        session.write(ENTER)?;
        Ok(session)
    }

    pub fn write(&mut self, data: &[u8]) -> Result<(), TerminalError> {
        write_all(self.output, data)
    }

    pub fn set_mouse(&mut self, on: bool) -> Result<(), TerminalError> {
        if on != self.mouse {
            self.write(if on { MOUSE_ON } else { MOUSE_OFF })?;
            self.mouse = on;
        }
        Ok(())
    }

    /// Hand the terminal back as it was found.
    pub fn leave(&mut self) -> Result<(), TerminalError> {
        if !self.entered {
            return Ok(());
        }
        self.entered = false;
        let modes = if self.mouse {
            self.write(MOUSE_OFF)
        } else {
            Ok(())
        };
        let modes = modes.and_then(|()| self.write(LEAVE));
        // Attributes are restored even when the modes cannot be written.
        self.raw.restore()?;
        modes
    }

    /// Take the terminal again after suspension. The shell may have
    /// changed anything, so every mode is set from scratch.
    pub fn resume(&mut self) -> Result<(), TerminalError> {
        if self.entered {
            self.leave()?;
        }
        self.raw.apply()?;
        self.entered = true;
        self.write(ENTER)?;
        if self.mouse {
            self.write(MOUSE_ON)?;
        }
        Ok(())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // Nothing can be reported from drop.
        let _ = self.leave();
    }
}
