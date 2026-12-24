//! Records the signals the terminal loop must act on. The handler only
//! sets a bit; restoration happens on the loop's own stack.

use std::io;
use std::sync::atomic::{AtomicU64, Ordering};

static PENDING: AtomicU64 = AtomicU64::new(0);

const TERMINATE: [libc::c_int; 4] = [libc::SIGTERM, libc::SIGHUP, libc::SIGINT, libc::SIGQUIT];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Signal {
    Terminate(i32),
    Suspend,
    Resume,
    Resized,
}

extern "C" fn record(number: libc::c_int) {
    PENDING.fetch_or(1 << number, Ordering::SeqCst);
}

/// Handle termination, suspension, continuation and resizing from
/// here on.
pub fn install() -> io::Result<()> {
    for number in TERMINATE
        .into_iter()
        .chain([libc::SIGTSTP, libc::SIGCONT, libc::SIGWINCH])
    {
        let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
        action.sa_sigaction = record as extern "C" fn(libc::c_int) as libc::sighandler_t;
        action.sa_flags = libc::SA_RESTART;
        unsafe {
            libc::sigemptyset(&mut action.sa_mask);
            if libc::sigaction(number, &action, std::ptr::null_mut()) != 0 {
                return Err(io::Error::last_os_error());
            }
        }
    }
    Ok(())
}

fn take_bit(number: libc::c_int) -> bool {
    PENDING.fetch_and(!(1 << number), Ordering::SeqCst) & (1 << number) != 0
}

/// The most urgent signal received since the last call.
pub fn take() -> Option<Signal> {
    if let Some(number) = TERMINATE.into_iter().find(|n| take_bit(*n)) {
        return Some(Signal::Terminate(number));
    }
    if take_bit(libc::SIGTSTP) {
        return Some(Signal::Suspend);
    }
    if take_bit(libc::SIGCONT) {
        return Some(Signal::Resume);
    }
    take_bit(libc::SIGWINCH).then_some(Signal::Resized)
}

/// Who a suspension stops.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    /// A signal reached this process; whoever sent it chose the targets.
    Own,
    /// The suspend key: stop the foreground job, as a cooked terminal
    /// would, so a script that started the chat stops with it.
    Job,
}

fn set_stop_action(handler: libc::sighandler_t) -> io::Result<libc::sigaction> {
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = handler;
        libc::sigemptyset(&mut action.sa_mask);
        let mut previous: libc::sigaction = std::mem::zeroed();
        if libc::sigaction(libc::SIGTSTP, &action, &mut previous) != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(previous)
    }
}

/// Stop as an unhandled SIGTSTP would, and return once continued.
pub fn stop_here(whom: Stop) -> io::Result<()> {
    // Ignored while the rest of the job is signalled, so this process
    // is stopped exactly once, by the raise below.
    let previous = set_stop_action(libc::SIG_IGN)?;
    if whom == Stop::Job && unsafe { libc::kill(0, libc::SIGTSTP) } != 0 {
        return Err(io::Error::last_os_error());
    }
    set_stop_action(libc::SIG_DFL)?;
    unsafe { libc::raise(libc::SIGTSTP) };
    set_stop_action(previous.sa_sigaction)?;
    // The continuation is handled by the caller returning here.
    take_bit(libc::SIGCONT);
    Ok(())
}
