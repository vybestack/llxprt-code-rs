//! Saved terminal attributes and the raw form derived from them.

use std::io;
use std::os::unix::io::RawFd;

/// Restores the exact saved attributes on drop, including on unwind.
pub struct RawGuard {
    fd: RawFd,
    saved: libc::termios,
}

/// Byte-at-a-time input with no echo, signals, flow control or CR
/// translation, and no output processing.
fn raw_from(saved: &libc::termios) -> libc::termios {
    let mut raw = *saved;
    raw.c_iflag &= !(libc::BRKINT | libc::ICRNL | libc::INPCK | libc::ISTRIP | libc::IXON);
    raw.c_oflag &= !libc::OPOST;
    raw.c_cflag |= libc::CS8;
    raw.c_lflag &= !(libc::ECHO | libc::ICANON | libc::IEXTEN | libc::ISIG);
    raw.c_cc[libc::VMIN] = 1;
    raw.c_cc[libc::VTIME] = 0;
    raw
}

fn set(fd: RawFd, when: libc::c_int, attributes: &libc::termios) -> io::Result<()> {
    loop {
        if unsafe { libc::tcsetattr(fd, when, attributes) } == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

impl RawGuard {
    /// Save the attributes of `fd` and switch it to raw mode.
    pub fn enter(fd: RawFd) -> io::Result<Self> {
        let mut saved: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(fd, &mut saved) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let guard = Self { fd, saved };
        guard.apply()?;
        Ok(guard)
    }

    /// Raw mode again, after the shell had the terminal.
    pub fn apply(&self) -> io::Result<()> {
        set(self.fd, libc::TCSANOW, &raw_from(&self.saved))
    }

    /// Back to the saved attributes. Unread input is discarded so the
    /// rest of a paste cannot reach the shell.
    pub fn restore(&self) -> io::Result<()> {
        set(self.fd, libc::TCSAFLUSH, &self.saved)
    }
}

impl Drop for RawGuard {
    fn drop(&mut self) {
        // Drop has no caller to report to; `restore` is also offered
        // for the orderly path, which does report.
        let _ = self.restore();
    }
}
