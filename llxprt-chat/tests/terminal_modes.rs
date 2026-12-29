//! Terminal modes and keys through the real binary under a pseudo
//! terminal: restoration on every catchable path and the bindings.
#![cfg(unix)]

mod pty;

use pty::{Launch, Pty, Stdout};
use std::os::unix::process::ExitStatusExt;
use std::time::Duration;

fn signal(t: &Pty, signal: libc::c_int) {
    assert_eq!(
        unsafe { libc::kill(t.child.id() as libc::pid_t, signal) },
        0
    );
}

fn args(list: &[&str]) -> Vec<String> {
    list.iter().map(ToString::to_string).collect()
}

fn launch(list: &[&str]) -> Launch {
    Launch {
        args: args(list),
        ..Launch::default()
    }
}

fn wait_stopped(t: &Pty) {
    let mut status = 0;
    let pid = t.child.id() as libc::pid_t;
    let deadline = std::time::Instant::now() + pty::WAIT;
    loop {
        let got = unsafe { libc::waitpid(pid, &mut status, libc::WUNTRACED | libc::WNOHANG) };
        if got == pid && libc::WIFSTOPPED(status) {
            return;
        }
        assert!(std::time::Instant::now() < deadline, "child never stopped");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn raw_mode_clears_line_and_flow_control_flags_and_exit_restores_them() {
    let mut t = Pty::start(Launch::default());
    let raw = t.termios();
    assert_eq!(raw.c_lflag & (libc::ICANON | libc::ECHO | libc::ISIG), 0);
    assert_eq!(raw.c_iflag & (libc::IXON | libc::ICRNL), 0);
    // Flow control bytes reach the application instead of freezing it.
    t.send(b"\x13after");
    t.shows("> after");
    t.quit();
    t.assert_restored();
    t.assert_modes_off();
}

#[test]
fn handled_signals_restore_the_terminal() {
    for number in [libc::SIGTERM, libc::SIGHUP, libc::SIGINT, libc::SIGQUIT] {
        let mut t = Pty::start(Launch::default());
        t.wait_raw();
        signal(&t, number);
        let status = t.exit();
        assert_eq!(
            status.code(),
            Some(128 + number),
            "signal {number} killed: {:?}",
            status.signal()
        );
        t.assert_restored();
        t.assert_modes_off();
    }
}

#[test]
fn suspend_restores_the_terminal_and_resume_takes_it_back() {
    let mut t = Pty::start(Launch::default());
    t.send(b"kept draft");
    t.shows("kept draft");
    signal(&t, libc::SIGTSTP);
    wait_stopped(&t);
    t.settle();
    t.assert_restored();
    t.assert_modes_off();
    signal(&t, libc::SIGCONT);
    t.wait_raw();
    t.shows("kept draft");
    t.send(b" more");
    t.shows("kept draft more");
    t.quit();
    t.assert_restored();
}

#[test]
fn continue_after_an_uncatchable_stop_takes_the_terminal_back() {
    let mut t = Pty::start(Launch::default());
    signal(&t, libc::SIGSTOP);
    wait_stopped(&t);
    // What a job-control shell does while the job is stopped.
    t.set_termios(&t.before.clone());
    signal(&t, libc::SIGCONT);
    t.wait_raw();
    t.send(b"typed");
    t.shows("typed");
    t.quit();
    t.assert_restored();
}

#[test]
fn partial_initialisation_restores_the_terminal() {
    let mut t = Pty::spawn(Launch {
        stdout: Stdout::ReadOnly,
        ..Launch::default()
    });
    assert_eq!(t.exit().code(), Some(2));
    t.assert_restored();
    assert!(t.stderr().contains("llxprt-chat:"));
}

#[test]
fn a_draw_failure_after_entry_restores_the_terminal() {
    let mut t = Pty::spawn(Launch {
        size: (0, 0),
        ..Launch::default()
    });
    assert_eq!(t.exit().code(), Some(2));
    t.assert_restored();
    t.assert_modes_off();
}

#[test]
fn native_selection_is_the_default_and_mouse_capture_is_a_switch() {
    let mut t = Pty::start(Launch::default());
    assert!(!t.output_text().contains("\x1b[?1000h"));
    t.send(b"\x1bOQ");
    t.shows("mouse captured");
    assert!(t.output_text().contains("\x1b[?1000h"));
    t.send(b"\x1bOQ");
    t.until("released", |s| !s.text().contains("mouse captured"));
    let text = t.output_text();
    assert!(text.rfind("\x1b[?1000l") > text.rfind("\x1b[?1000h"));
    t.quit();

    let mut t = Pty::start(launch(&["--mouse"]));
    assert!(t.output_text().contains("\x1b[?1000h"));
    t.quit();
    let text = t.output_text();
    assert!(text.rfind("\x1b[?1000l") > text.rfind("\x1b[?1000h"));
}

#[test]
fn newline_alternatives_never_send_and_enter_sends() {
    let mut t = Pty::start(Launch::default());
    // Ctrl+J, Alt+Enter, and Shift+Enter in both extended encodings.
    t.send_slowly(
        &[
            b"a",
            b"\n",
            b"b",
            b"\x1b\r",
            b"c",
            b"\x1b[13;2u",
            b"d",
            b"\x1b[27;2;13~",
            b"e",
        ],
        Duration::from_millis(30),
    );
    t.shows("e");
    t.settle();
    assert!(t.prompts().is_empty(), "{:?}", t.prompts());
    t.send(b"\r");
    assert_eq!(t.wait_prompts(1), ["a\nb\nc\nd\ne"]);
    t.quit();
}

#[test]
fn chords_arrive_as_the_terminal_encodes_them() {
    let mut t = Pty::start(Launch::default());
    // Ctrl+Alt+Q is ESC followed by the Ctrl+Q byte.
    t.send(b"\x1b\x11");
    t.shows("paused");
    t.send(b"\x1b\x11");
    t.until("resumed", |s| !s.text().contains("paused"));
    t.send(b"\x0b");
    t.shows("Find an action");
    t.send(b"\x1b");
    t.until("escape closes", |s| !s.text().contains("Find an action"));
    t.send(b"\x1b[1;5A");
    t.shows("Last prompt");
    t.send(b"\x1b");
    t.until("closed", |s| !s.text().contains("Last prompt"));
    // Ctrl+K as an extended-keyboard report.
    t.send(b"\x1b[107;5u");
    t.shows("Find an action");
    t.send(b"\x1b");
    t.until("closed", |s| !s.text().contains("Find an action"));
    t.quit();
}

#[test]
fn a_colliding_chord_can_be_remapped() {
    let mut t = Pty::start(launch(&["--bind", "queue-pause=F4"]));
    t.send(b"\x1b\x11");
    t.settle();
    assert!(
        !t.screen().text().contains("paused"),
        "old chord still bound"
    );
    t.send(b"\x1bOS");
    t.shows("paused");
    t.send(b"\x0bkeyboard shortcuts\r");
    t.shows("F4  Pause queue");
    t.send(b"\x1b");
    t.until("help closed", |s| !s.text().contains("F4  Pause queue"));
    t.send(b"\x1b");
    t.until("palette closed", |s| !s.text().contains("Find an action"));
    t.quit();
}

#[test]
fn a_binding_conflict_is_refused_before_raw_mode() {
    let mut t = Pty::spawn(launch(&["--bind", "thinking=Ctrl+K"]));
    assert_eq!(t.exit().code(), Some(2));
    let error = t.stderr();
    assert!(error.contains("Ctrl+K"), "{error}");
    assert!(error.contains("palette"), "{error}");
    t.assert_restored();
    assert!(!t.output_text().contains("\x1b[?1049h"));
}

#[test]
fn resize_redraws_at_each_size_and_keeps_the_draft() {
    let mut t = Pty::start(Launch {
        size: (120, 40),
        ..Launch::default()
    });
    t.send(b"resize draft");
    t.shows("resize draft");
    for (cols, rows) in [(80, 24), (40, 12), (120, 40)] {
        t.resize(cols, rows);
        t.until("redrawn", |s| {
            let text = s.text();
            text.starts_with("llxprt") && text.lines().any(|l| l == "> resize draft")
        });
    }
    t.quit();
}

#[test]
fn unwinding_restores_the_terminal() {
    let (mut master, mut slave) = (-1, -1);
    let rc = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    assert_eq!(rc, 0, "openpty");
    let before = pty::termios(slave);
    let reader = std::thread::spawn(move || {
        let mut seen = Vec::new();
        let mut buf = [0u8; 256];
        while !seen.windows(8).any(|w| w == b"\x1b[?1049l") {
            let n = unsafe { libc::read(master, buf.as_mut_ptr().cast(), buf.len()) };
            assert!(n > 0, "pty closed before the leave sequence");
            seen.extend_from_slice(&buf[..n as usize]);
        }
        seen
    });
    let unwound = std::panic::catch_unwind(move || {
        let mut session = llxprt_chat::terminal::Session::enter(slave, slave).expect("enter");
        session.set_mouse(true).expect("mouse");
        assert_eq!(pty::termios(slave).c_lflag & libc::ICANON, 0);
        panic!("fault inside the session");
    });
    assert!(unwound.is_err());
    let seen = String::from_utf8(reader.join().expect("reader")).expect("ascii");
    assert!(seen.rfind("\x1b[?1000l") > seen.rfind("\x1b[?1000h"));
    let after = pty::termios(slave);
    assert_eq!(
        before.c_lflag & !libc::PENDIN,
        after.c_lflag & !libc::PENDIN
    );
    assert_eq!(before.c_iflag, after.c_iflag);
    unsafe {
        libc::close(slave);
        libc::close(master);
    }
}

#[test]
fn ctrl_c_closes_a_panel_without_quitting() {
    let mut t = Pty::start(Launch::default());
    for (open, shown) in [
        (&b"\x0b"[..], "Find an action"),
        (b"\x1b[1;5A", "Last prompt"),
    ] {
        t.send(open);
        t.shows(shown);
        t.send(b"\x03");
        t.until("panel closed", |s| !s.text().contains(shown));
        t.settle();
        assert!(t.child.try_wait().expect("wait").is_none(), "quit");
    }
    t.quit();
}

#[test]
fn the_suspend_key_stops_and_resume_redraws() {
    let mut t = Pty::start(Launch::default());
    t.send(b"\x1a");
    wait_stopped(&t);
    t.settle();
    t.assert_restored();
    t.assert_modes_off();
    signal(&t, libc::SIGCONT);
    t.wait_raw();
    t.send(b"back");
    t.shows("> back");
    t.quit();
}

#[test]
fn text_typed_after_escape_is_not_held_for_long() {
    let mut t = Pty::start(Launch::default());
    t.send(b"\x1b");
    t.settle();
    t.send(b"[2");
    t.shows("> [2");
    t.quit();
}

#[test]
fn ctrl_c_that_dismisses_a_panel_does_not_also_quit() {
    let mut t = Pty::start(Launch::default());
    t.send(b"\x0bsessions\r");
    t.shows("Sessions");
    for _ in 0..3 {
        t.send(b"\x03");
        t.settle();
        if !t.screen().text().contains("Sessions") {
            break;
        }
    }
    t.settle();
    assert!(t.child.try_wait().expect("wait").is_none(), "quit");
    t.quit();
}

#[test]
fn alt_navigation_works_where_ctrl_arrows_are_taken() {
    let mut t = Pty::start(Launch::default());
    t.send(b"\x1b[1;3A");
    t.shows("Last prompt");
    t.send(b"\x1b");
    t.until("closed", |s| !s.text().contains("Last prompt"));
    t.quit();
}

#[test]
fn the_suspend_key_stops_the_whole_foreground_group() {
    let mut t = Pty::start(Launch {
        wrapped: true,
        ..Launch::default()
    });
    t.send(b"\x1a");
    // The waiting script must stop too, or the shell stays blocked.
    wait_stopped(&t);
    t.assert_restored();
    let group = -(t.child.id() as libc::pid_t);
    assert_eq!(unsafe { libc::kill(group, libc::SIGCONT) }, 0);
    t.wait_raw();
    t.send(b"back");
    t.shows("> back");
    t.quit();
}

#[test]
fn a_chord_no_terminal_can_send_is_refused() {
    for chord in ["thinking=Ctrl+H", "thinking=Ctrl+I", "thinking=Ctrl+M"] {
        let mut t = Pty::spawn(launch(&["--bind", chord]));
        assert_eq!(t.exit().code(), Some(2), "{chord}");
        let error = t.stderr();
        assert!(error.contains("terminals send"), "{error}");
    }
}

#[test]
fn mouse_capture_is_announced_at_the_smallest_size() {
    let mut t = Pty::start(Launch {
        size: (40, 12),
        ..Launch::default()
    });
    t.send(b"\x1bOQ");
    t.shows("Mouse captured");
    t.send(b"\x1bOQ");
    t.shows("Mouse released");
    t.quit();
}

#[test]
fn every_shortcut_can_be_read_at_each_size() {
    for size in [(80, 24), (40, 12)] {
        let mut t = Pty::start(Launch {
            size,
            ..Launch::default()
        });
        t.send(b"\x0bkeyboard shortcuts\r");
        t.shows("Keyboard shortcuts");
        let mut seen = String::new();
        for _ in 0..30 {
            std::thread::sleep(Duration::from_millis(40));
            seen.push_str(&t.screen().logical_text());
            t.send(b"\x1b[B");
        }
        for wanted in [
            "Ctrl+V  Safe paste",
            "F3  Copy reply",
            "Ctrl+End, Ctrl+Down, Alt+End, Alt+Down  Jump to latest",
            "Ctrl+Z  Suspend",
        ] {
            assert!(seen.contains(wanted), "{size:?} never shows {wanted}");
        }
        t.send(b"\x1b");
        t.until("closed", |s| !s.text().contains("Esc closes"));
        t.send(b"\x1b");
        t.until("palette closed", |s| !s.text().contains("Find an action"));
        t.quit();
    }
}
#[test]
fn multiline_right_up_and_down_edit_before_submit() {
    let mut t = Pty::start(Launch::default());
    t.send(b"ab\ncd\x1b[D\x1b[C\x1b[AX\x1b[BY\r");
    assert_eq!(t.wait_prompts(1), ["abX\ncdY"]);
    t.quit();
}
