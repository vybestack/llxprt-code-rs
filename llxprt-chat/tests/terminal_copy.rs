//! Copy routes and links through the real binary: what reaches the
//! terminal, and only after an explicit action.
#![cfg(unix)]

mod pty;

use pty::{Launch, Pty};

const REPLY: &str = "## Heading\n\n> quoted words\n\nSee [docs](https://example.test/a) \
and https://example.test/b but [bad](javascript:alert(1)).\n\
\u{1b}]52;c;aGk=\u{7}\u{1b}[31mred\n\
A long line of prose that wraps across the window more than once so that a copy of it has \
to come back as a single line without any break that the window introduced on its own ok.";

fn answered(args: &[&str], reply: &str) -> Pty {
    let t = Pty::start(Launch {
        args: args.iter().map(ToString::to_string).collect(),
        reply: reply.to_string(),
        ..Launch::default()
    });
    t.send(b"question\r");
    t.wait_prompts(1);
    t.until("answer", |s| {
        s.text().contains("example.test") || s.text().contains("tail-marker")
    });
    t
}

fn palette(t: &Pty, query: &str, label: &str) {
    t.send(b"\x0b");
    t.shows("Find an action");
    t.send(query.as_bytes());
    t.shows(label);
    t.send(b"\r");
}

/// The text a copy of the reply must deliver: the source, with control
/// bytes removed.
fn expected_copy() -> String {
    REPLY.replace(['\u{1b}', '\u{7}'], "")
}

fn base64_decode(text: &str) -> Vec<u8> {
    let table = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let (mut bits, mut have, mut out) = (0u32, 0, Vec::new());
    for byte in text.bytes().filter(|b| *b != b'=') {
        let value = table.iter().position(|t| *t == byte).expect("base64") as u32;
        bits = (bits << 6) | value;
        have += 6;
        if have >= 8 {
            have -= 8;
            out.push((bits >> have) as u8);
        }
    }
    out
}

#[test]
fn only_validated_links_become_terminal_links_and_replies_stay_inert() {
    let mut t = answered(&[], REPLY);
    let output = t.output_text();
    for url in ["https://example.test/a", "https://example.test/b"] {
        assert!(
            output.contains(&format!(";{url}\x1b\\")),
            "no link for {url}"
        );
    }
    assert!(!output.contains(";javascript:"), "unvalidated link");
    assert!(!output.contains("\x1b]52"), "reply wrote the clipboard");
    assert!(!output.contains("\x1b[31mred"), "reply styled the terminal");
    t.quit();
}

#[test]
fn hyperlinks_can_be_switched_off() {
    let mut t = answered(&["--no-hyperlinks"], REPLY);
    assert!(!t.output_text().contains(";https://example.test/a"));
    t.quit();
}

#[test]
fn copy_without_a_clipboard_route_shows_the_source_and_writes_nothing() {
    let mut t = answered(&[], REPLY);
    palette(&t, "copy reply", "Copy reply or selected source");
    t.shows("Esc closes");
    t.until("unbroken source", |s| {
        let logical = s.logical_text();
        expected_copy()
            .lines()
            .all(|line| logical.lines().any(|shown| shown == line))
    });
    assert!(
        !t.screen().text().contains("llxprt  "),
        "title is selectable"
    );
    assert!(!t.output_text().contains("\x1b]52"), "clipboard written");
    t.send(b"\x1b");
    t.shows("llxprt  ");
    t.quit();
}

#[test]
fn osc52_is_written_once_and_only_on_the_copy_action() {
    let mut t = answered(&["--copy", "osc52"], REPLY);
    assert!(
        !t.output_text().contains("\x1b]52"),
        "written before asking"
    );
    palette(&t, "copy reply", "Copy reply or selected source");
    t.shows("sent to the terminal");
    let output = t.output_text();
    let writes: Vec<&str> = output.split("\x1b]52;c;").skip(1).collect();
    assert_eq!(writes.len(), 1, "exactly one write");
    let payload = writes[0].split('\u{7}').next().expect("terminator");
    assert_eq!(
        String::from_utf8(base64_decode(payload)).expect("utf8"),
        expected_copy()
    );
    t.quit();
}

#[test]
fn an_oversized_copy_is_refused_and_offered_for_selection_instead() {
    let reply = format!("{}tail-marker", "y".repeat(70 * 1024));
    let mut t = answered(&["--copy", "osc52"], &reply);
    palette(&t, "copy reply", "Copy reply or selected source");
    t.shows("Esc closes");
    t.shows("too large");
    assert!(!t.output_text().contains("\x1b]52"));
    t.send(b"\x1b");
    t.quit();
}

#[test]
fn visible_text_is_copied_without_gutters_or_wrap_breaks() {
    let mut t = answered(&["--copy", "osc52"], REPLY);
    palette(&t, "copy visible", "Copy visible text");
    t.shows("sent to the terminal");
    let output = t.output_text();
    let payload = output.split("\x1b]52;c;").nth(1).expect("write");
    let payload = payload.split('\u{7}').next().expect("terminator");
    let text = String::from_utf8(base64_decode(payload)).expect("utf8");
    let long = expected_copy().lines().last().expect("long").to_string();
    assert!(text.lines().any(|line| line == long), "{text}");
    assert!(text.lines().any(|line| line == "quoted words"), "{text}");
    assert!(!text.contains('\u{2502}'), "quote bar copied: {text}");
    t.quit();
}

#[test]
fn a_failed_opener_is_reported() {
    let mut t = answered(&["--opener", "/usr/bin/false"], REPLY);
    t.send(b"\t\t\r");
    t.shows("Open link?");
    t.send(b"\t\r");
    t.shows("open link:");
    t.quit();
}

#[test]
fn a_link_can_be_copied_from_its_confirmation() {
    let mut t = answered(&["--copy", "osc52"], REPLY);
    t.send(b"\t\t\r");
    t.shows("Open link?");
    t.send(b"c");
    t.shows("sent to the terminal");
    let output = t.output_text();
    let payload = output.split("\x1b]52;c;").nth(1).expect("write");
    let payload = payload.split('\u{7}').next().expect("terminator");
    assert_eq!(base64_decode(payload), b"https://example.test/a");
    t.quit();
}

#[test]
fn the_plain_view_keeps_its_first_line_when_text_has_tabs() {
    let body: String = (0..19)
        .map(|i| format!("\t\t\t\t\t\t\t\t\t\tcode{i:02}\n"))
        .collect();
    let reply = format!("first-line\n{body}tail-marker");
    let mut t = answered(&[], &reply);
    palette(&t, "plain text view", "Plain text view");
    t.shows("Esc closes");
    t.settle();
    let screen = t.screen();
    assert_eq!(screen.row(0), "first-line", "{}", screen.text());
    t.send(b"\x1b");
    t.quit();
}

#[test]
fn an_opened_program_is_outside_the_chat_job() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().expect("tempdir");
    let opener = dir.path().join("opener");
    let out = dir.path().join("groups");
    std::fs::write(
        &opener,
        format!(
            "#!/bin/sh\necho \"$(ps -o pgid= -p $$) $(ps -o pgid= -p $PPID)\" > '{}'\n",
            out.display()
        ),
    )
    .expect("script");
    std::fs::set_permissions(&opener, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let mut t = answered(&["--opener", opener.to_str().expect("utf8")], REPLY);
    t.send(b"\t\t\r");
    t.shows("Open link?");
    t.send(b"\t\r");
    let deadline = std::time::Instant::now() + pty::WAIT;
    let groups = loop {
        let text = std::fs::read_to_string(&out).unwrap_or_default();
        if text.ends_with('\n') {
            break text;
        }
        assert!(std::time::Instant::now() < deadline, "opener never ran");
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    let groups: Vec<&str> = groups.split_whitespace().collect();
    assert_eq!(groups.len(), 2, "{groups:?}");
    assert_ne!(groups[0], groups[1], "opener shares the chat's job");
    t.send(b"\x1b");
    t.quit();
}

#[test]
fn the_tmux_route_outside_tmux_shows_the_source_instead() {
    let mut t = answered(&["--copy", "tmux"], REPLY);
    palette(&t, "copy reply", "Copy reply or selected source");
    t.shows("not inside tmux");
    t.shows("Esc closes");
    t.send(b"\x1b");
    t.quit();
}
