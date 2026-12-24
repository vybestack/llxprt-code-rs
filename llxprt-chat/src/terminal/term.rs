//! The terminals the chat is driven through: the real one on stdin and
//! stdout, and an in-memory one for the headless driver.

use super::decoder::{Collecting, Decoder};
use super::render::Renderer;
use super::session::Session;
use super::signals::{self, Signal, Stop};
use crate::ui::grid::Grid;
use crate::ui::keys::InputEvent;
use std::io;
use std::time::{Duration, Instant};

/// A lone ESC byte with nothing following for this long is the Escape key.
const ESCAPE_WAIT: Duration = Duration::from_millis(40);
/// Quiet this long means a link is not still delivering a paste or the
/// rest of its six-byte marker.
const STALL: Duration = Duration::from_secs(1);
/// Input taken before the screen is updated again.
const READ_BUDGET: usize = 256 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum TerminalError {
    #[error("io error: {0}")]
    Io(#[from] io::Error),
    #[error("terminal size unavailable")]
    NoSize,
    #[error("terminal is not a tty")]
    NotTty,
    #[error("terminal closed")]
    Closed,
}

impl TerminalError {
    /// A vanished terminal reports as EIO or a broken pipe.
    pub(super) fn from_io(error: io::Error) -> Self {
        if error.raw_os_error() == Some(libc::EIO) || error.kind() == io::ErrorKind::BrokenPipe {
            Self::Closed
        } else {
            Self::Io(error)
        }
    }
}

/// What one wait for input produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Polled {
    Event(InputEvent),
    /// A handled signal asks the program to end.
    Terminate(i32),
    Idle,
}

/// Restoration is the session's drop, so every exit path gets it.
pub struct RealTerminal {
    session: Session,
    decoder: Decoder,
    renderer: Renderer,
    last_byte: Instant,
}

impl RealTerminal {
    pub fn open(hyperlinks: bool) -> Result<Self, TerminalError> {
        signals::install()?;
        Ok(Self {
            session: Session::enter(libc::STDIN_FILENO, libc::STDOUT_FILENO)?,
            decoder: Decoder::default(),
            renderer: Renderer::new(hyperlinks),
            last_byte: Instant::now(),
        })
    }

    pub fn close(mut self) -> Result<(), TerminalError> {
        self.session.leave()
    }

    pub fn size(&self) -> Result<(u16, u16), TerminalError> {
        let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut ws) };
        if rc != 0 || ws.ws_col == 0 || ws.ws_row == 0 {
            return Err(TerminalError::NoSize);
        }
        Ok((ws.ws_col, ws.ws_row))
    }

    pub fn draw(&mut self, grid: &Grid) -> Result<(), TerminalError> {
        let bytes = self.renderer.frame(grid);
        self.session.write(&bytes)
    }

    /// Send a control sequence that does not paint.
    pub fn send(&mut self, bytes: &[u8]) -> Result<(), TerminalError> {
        self.session.write(bytes)
    }

    pub fn set_mouse(&mut self, on: bool) -> Result<(), TerminalError> {
        self.session.set_mouse(on)
    }

    pub fn begin_safe_paste(&mut self) {
        self.decoder.begin_safe_paste();
    }

    pub fn collecting(&self) -> Option<Collecting> {
        self.decoder.collecting()
    }

    /// Write every row on the next draw.
    pub fn redraw(&mut self) {
        self.renderer.reset();
    }

    /// Restore the terminal, stop the job, and take the terminal back
    /// when continued.
    pub fn suspend(&mut self) -> Result<(), TerminalError> {
        self.stop(Stop::Job)
    }

    fn stop(&mut self, whom: Stop) -> Result<(), TerminalError> {
        self.session.leave()?;
        signals::stop_here(whom)?;
        self.resume()
    }

    fn resume(&mut self) -> Result<(), TerminalError> {
        self.session.resume()?;
        self.renderer.reset();
        Ok(())
    }

    /// The next input event or signal, waiting at most `wait`.
    pub fn poll(&mut self, wait: Duration) -> Result<Polled, TerminalError> {
        match signals::take() {
            Some(Signal::Terminate(number)) => return Ok(Polled::Terminate(number)),
            Some(Signal::Suspend) => self.stop(Stop::Own)?,
            Some(Signal::Resume) => self.resume()?,
            // The terminal may have reflowed what was on screen.
            Some(Signal::Resized) => self.redraw(),
            None => {}
        }
        if let Some(event) = self.decoder.next_event() {
            return Ok(Polled::Event(event));
        }
        if self.read_ready(wait)? {
            return Ok(self
                .decoder
                .next_event()
                .map_or(Polled::Idle, Polled::Event));
        }
        if self.last_byte.elapsed() >= STALL {
            self.decoder.stall();
            self.decoder.expire_marker();
            if let Some(event) = self.decoder.next_event() {
                return Ok(Polled::Event(event));
            }
        }
        if self.last_byte.elapsed() >= ESCAPE_WAIT {
            if let Some(event) = self.decoder.expire_escape() {
                return Ok(Polled::Event(event));
            }
        }
        Ok(Polled::Idle)
    }

    /// Move all waiting input, up to a budget, into the decoder.
    fn read_ready(&mut self, wait: Duration) -> Result<bool, TerminalError> {
        let mut timeout = if self.decoder.pending_escape() {
            wait.min(ESCAPE_WAIT)
        } else {
            wait
        };
        let mut total = 0;
        let mut bytes = [0u8; 4096];
        while total < READ_BUDGET {
            let mut ready = libc::pollfd {
                fd: libc::STDIN_FILENO,
                events: libc::POLLIN,
                revents: 0,
            };
            let millis = i32::try_from(timeout.as_millis()).unwrap_or(i32::MAX);
            let polled = unsafe { libc::poll(&mut ready, 1, millis) };
            if polled < 0 {
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(error.into());
                }
            }
            if polled <= 0 {
                break;
            }
            let n =
                unsafe { libc::read(libc::STDIN_FILENO, bytes.as_mut_ptr().cast(), bytes.len()) };
            if n == 0 {
                return Err(TerminalError::Closed);
            }
            if n < 0 {
                let error = io::Error::last_os_error();
                match error.kind() {
                    io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock => break,
                    _ => return Err(TerminalError::from_io(error)),
                }
            }
            self.decoder.push(&bytes[..n as usize]);
            self.last_byte = Instant::now();
            total += n as usize;
            timeout = Duration::ZERO;
        }
        Ok(total > 0)
    }
}

/// Renders the same bytes the real terminal gets and decodes input with
/// the same decoder, with no file descriptors.
pub struct MemoryTerminal {
    pub bytes: Vec<u8>,
    decoder: Decoder,
    renderer: Renderer,
}

impl Default for MemoryTerminal {
    fn default() -> Self {
        Self {
            bytes: Vec::new(),
            decoder: Decoder::default(),
            renderer: Renderer::new(true),
        }
    }
}

impl MemoryTerminal {
    pub fn draw(&mut self, grid: &Grid) {
        self.bytes.extend(self.renderer.frame(grid));
    }

    pub fn feed_input(&mut self, bytes: &[u8]) {
        self.decoder.push(bytes);
    }

    /// The next decoded event. A trailing lone ESC is the Escape key.
    pub fn next_event(&mut self) -> Option<InputEvent> {
        self.decoder
            .next_event()
            .or_else(|| self.decoder.expire_escape())
    }

    pub fn begin_safe_paste(&mut self) {
        self.decoder.begin_safe_paste();
    }

    pub fn collecting(&self) -> Option<Collecting> {
        self.decoder.collecting()
    }
}
