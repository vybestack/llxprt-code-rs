//! Paste through the real binary under a pseudo terminal: what the
//! user sees and what the worker is asked to run.
#![cfg(unix)]

mod pty;

use pty::{Launch, Pty};
use std::time::Duration;

const START: &[u8] = b"\x1b[200~";
const END: &[u8] = b"\x1b[201~";

fn framed(text: &str) -> Vec<u8> {
    [START, text.as_bytes(), END].concat()
}

#[test]
fn hostile_content_arriving_a_byte_at_a_time_is_one_block_and_sends_only_on_enter() {
    let mut t = Pty::start(Launch::default());
    let pasted = "first line\r\n\ttabbed\r\ne\u{301} combining\r\n\u{1f600} \u{6f22}\u{5b57}\r\n\
                  [4 lines pasted #1] literal\r\nchords \u{3}\u{b}\u{16}\u{4} end\r\n[201~ bare\r\n";
    let bytes = framed(pasted);
    let chunks: Vec<&[u8]> = bytes.chunks(1).collect();
    t.send_slowly(&chunks, Duration::from_millis(2));
    t.shows("[8 lines pasted #1]");
    t.settle();
    assert!(t.prompts().is_empty(), "sent before Enter");
    assert!(!t.screen().text().contains("Find an action"), "chord ran");
    t.send(b"\r");
    let expected = pasted.replace("\r\n", "\n");
    assert_eq!(t.wait_prompts(1), [expected]);
    t.quit();
}

#[test]
fn start_marker_split_after_escape_is_still_a_paste() {
    let mut t = Pty::start(Launch::default());
    t.send_slowly(
        &[b"\x1b", b"[2", b"00~\ta\rb\rc\rd\r\x1b[20", b"1~"],
        Duration::from_millis(150),
    );
    t.shows("[5 lines pasted #1]");
    assert!(t.prompts().is_empty(), "a pasted newline sent the draft");
    t.send(b"\r");
    assert_eq!(t.wait_prompts(1), ["\ta\nb\nc\nd\n"]);
    t.quit();
}

#[test]
fn safe_paste_takes_unframed_text_until_the_explicit_finish() {
    let mut t = Pty::start(Launch::default());
    t.send(b"\x16");
    t.shows("Safe paste");
    // What a terminal sends when it strips the framing.
    t.send_slowly(
        &[b"one\rtwo\r", b"three\x0b\x03\r", b"four\x04x\rfive"],
        Duration::from_millis(100),
    );
    t.shows("(27 B)");
    assert!(t.prompts().is_empty(), "sent during safe paste");
    assert!(!t.screen().text().contains("Find an action"), "chord ran");
    t.send(b"\x04");
    t.send(b"\x04");
    t.shows("[5 lines pasted #1]");
    assert!(t.prompts().is_empty(), "finishing must not send");
    t.send(b"\r");
    assert_eq!(
        t.wait_prompts(1),
        ["one\ntwo\nthree\u{b}\u{3}\nfour\u{4}x\nfive"]
    );
    t.quit();
}

#[test]
fn missing_end_marker_sends_nothing_and_can_be_ended() {
    let mut t = Pty::start(Launch::default());
    t.send(&[START, b"alpha\rbeta\r\x0b"].concat());
    t.shows("Receiving paste:");
    t.settle();
    assert!(t.prompts().is_empty());
    assert!(!t.screen().text().contains("Find an action"));
    // Pasting anything again brings the end marker that was lost.
    t.send(&framed("!"));
    t.until("paste ended", |s| !s.text().contains("Receiving paste"));
    t.shows("beta");
    t.settle();
    assert!(t.prompts().is_empty(), "ending a paste must not send");
    t.quit();
}

#[test]
fn oversized_paste_is_discarded_whole() {
    let mut t = Pty::start(Launch::default());
    t.send(b"keep");
    t.shows("> keep");
    let body = "x\r".repeat(2 * 1024 * 1024 + 8);
    t.send(&framed(&body));
    t.shows("discarded");
    assert!(t.prompts().is_empty());
    t.send(b"\r");
    assert_eq!(t.wait_prompts(1), ["keep"]);
    t.quit();
}

#[test]
fn disconnect_during_a_paste_exits_without_sending() {
    let mut t = Pty::start(Launch::default());
    t.send(&[START, b"half a paste\r"].concat());
    t.settle();
    t.disconnect();
    let status = t.exit();
    assert_eq!(status.code(), Some(3), "{}", t.stderr());
    assert!(t.prompts().is_empty());
}

#[test]
fn paste_replaces_a_selected_draft() {
    let mut t = Pty::start(Launch::default());
    t.send(b"old words");
    t.send(b"\x0bselect whole");
    t.shows("Select whole draft");
    t.send(b"\r");
    t.until("palette closed", |s| !s.text().contains("Find an action"));
    t.send(&framed("new words"));
    t.shows("> new words");
    t.send(b"\r");
    assert_eq!(t.wait_prompts(1), ["new words"]);
    t.quit();
}

#[test]
fn paste_into_the_palette_fills_the_query_and_activates_nothing() {
    let mut t = Pty::start(Launch::default());
    t.send(b"\x0b");
    t.shows("Find an action");
    t.send(&framed("worktr"));
    t.shows("> worktr");
    t.send(&framed("a\rb"));
    t.shows("one line");
    assert!(t.screen().text().contains("Find an action"), "activated");
    t.send(b"\x1b");
    t.until("closed", |s| !s.text().contains("Find an action"));
    t.quit();
}

#[test]
fn a_draft_of_only_whitespace_is_not_sent() {
    let mut t = Pty::start(Launch::default());
    t.send(&framed("  \r\t"));
    t.send(b"\r");
    t.settle();
    assert!(t.prompts().is_empty());
    t.send(b"x\r");
    assert_eq!(t.wait_prompts(1), ["  \n\tx"]);
    t.quit();
}

#[test]
fn safe_paste_finishes_when_the_terminal_encodes_ctrl_d_as_an_extended_key() {
    for press in [&b"\x1b[100;5u"[..], b"\x1b[27;5;100~"] {
        let mut t = Pty::start(Launch::default());
        t.send(b"\x16");
        t.shows("Safe paste");
        t.send(b"one\rtwo\rthree\rfour");
        t.shows("(18 B)");
        t.send(press);
        t.settle();
        t.send(press);
        t.shows("[4 lines pasted #1]");
        t.send(b"\r");
        assert_eq!(t.wait_prompts(1), ["one\ntwo\nthree\nfour"]);
        t.quit();
    }
}

#[test]
fn an_empty_paste_leaves_a_selected_draft_alone() {
    let mut t = Pty::start(Launch::default());
    t.send(b"keep me");
    t.send(b"\x0bselect whole\r");
    t.until("palette closed", |s| !s.text().contains("Find an action"));
    // Safe paste entered by mistake and finished with nothing pasted.
    t.send(b"\x16");
    t.shows("Safe paste");
    t.send(b"\x04\x04");
    t.until("ended", |s| !s.text().contains("Safe paste"));
    t.send(&framed(""));
    t.send(b"\r");
    assert_eq!(t.wait_prompts(1), ["keep me"]);
    t.quit();
}

#[test]
fn paste_instructions_are_whole_at_the_smallest_size() {
    let mut t = Pty::start(Launch {
        size: (40, 12),
        ..Launch::default()
    });
    t.send(b"\x16");
    t.shows("Ctrl+D twice");
    t.send(b"\x04\x04");
    t.until("ended", |s| !s.text().contains("Ctrl+D"));
    t.send(&[START, b"a"].concat());
    t.shows("Ctrl+D twice if stuck");
    t.send(&framed("b"));
    t.until("ended", |s| !s.text().contains("if stuck"));
    t.send(b"\x03\x03");
    assert_eq!(t.exit().code(), Some(0));
}

#[test]
fn finish_keys_inside_a_slow_paste_are_content() {
    let mut t = Pty::start(Launch::default());
    let bytes = framed("a\rb\rc\r\u{4}\u{4}\rd\r");
    let chunks: Vec<&[u8]> = bytes.chunks(1).collect();
    t.send_slowly(&chunks, Duration::from_millis(20));
    t.shows("[6 lines pasted #1]");
    t.settle();
    assert!(t.prompts().is_empty(), "the rest of the paste was typed");
    t.send(b"\r");
    assert_eq!(t.wait_prompts(1), ["a\nb\nc\n\u{4}\u{4}\nd\n"]);
    t.quit();
}

#[test]
fn a_stalled_paste_can_be_ended_by_hand() {
    let mut t = Pty::start(Launch::default());
    t.send(&[START, b"alpha\rbeta"].concat());
    t.shows("Receiving paste:");
    std::thread::sleep(Duration::from_millis(1500));
    t.send(b"\x04");
    t.settle();
    t.send(b"\x04");
    t.until("paste ended", |s| !s.text().contains("Receiving paste"));
    t.shows("beta");
    assert!(t.prompts().is_empty(), "ending a paste must not send");
    t.quit();
}

#[test]
fn a_paste_disarms_a_pending_quit() {
    let mut t = Pty::start(Launch::default());
    t.send(b"draft\x03");
    t.shows("again to quit");
    t.send(&framed(" more"));
    t.shows("draft more");
    t.send(b"\x03");
    t.settle();
    assert!(t.child.try_wait().expect("wait").is_none(), "quit");
    t.quit();
}
