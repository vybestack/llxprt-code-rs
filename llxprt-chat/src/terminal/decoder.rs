//! Turns terminal input bytes into events. Pasted bytes never become
//! key events, and nothing here depends on the time between bytes
//! except telling a lone Escape press from the start of a sequence.

use crate::ui::keys::{InputEvent, Key, KeyKind, Mod};

/// Largest paste held. A larger one is discarded whole.
pub const PASTE_CAP: usize = 2 * 1024 * 1024;

const START_TAIL: &[u8] = b"[200~";
const START: &[u8] = b"\x1b[200~";
const END: &[u8] = b"\x1b[201~";
/// Explicit end of a safe paste, or of a framed one that stopped
/// arriving: Ctrl+D twice.
/// Terminals that report keys by code send one of the longer forms.
const FINISH: [&[u8]; 3] = [b"\x04", b"\x1b[100;5u", b"\x1b[27;5;100~"];
/// Longest control sequence accepted before it is dropped as unknown.
const SEQUENCE_CAP: usize = 32;

/// A paste in progress, for the user to see.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Collecting {
    /// Started by the safe paste action rather than a start marker.
    pub safe: bool,
    pub bytes: usize,
    /// Over the cap; the whole paste will be rejected.
    pub discarding: bool,
}

#[derive(Debug)]
struct Collector {
    safe: bool,
    data: Vec<u8>,
    discarded: usize,
    /// Ctrl+D presses that arrived on their own, in a row, and the
    /// bytes they occupy at the end of `data`.
    presses: usize,
    press_bytes: usize,
    /// Input has been quiet long enough that no paste is still coming.
    stalled: bool,
}

impl Collector {
    fn new(safe: bool) -> Self {
        Self {
            safe,
            data: Vec::new(),
            discarded: 0,
            presses: 0,
            press_bytes: 0,
            stalled: false,
        }
    }

    /// Take `input`, leaving in it whatever follows the paste.
    fn feed(&mut self, input: &mut Vec<u8>) -> Option<InputEvent> {
        if input.is_empty() {
            return None;
        }
        // Inside a framed paste these bytes are content while it is
        // still arriving. Safe paste has no marker to wait for.
        let may_press = self.safe || self.stalled || self.presses > 0;
        self.stalled = false;
        match finish_presses(input).filter(|_| may_press) {
            Some(presses) => {
                self.presses += presses;
                self.press_bytes += input.len();
            }
            None => (self.presses, self.press_bytes) = (0, 0),
        }
        let scan_from = self.data.len().saturating_sub(END.len() - 1);
        self.data.append(input);
        if !self.safe {
            if let Some(at) = find(&self.data[scan_from..], END) {
                let at = scan_from + at;
                *input = self.data.split_off(at + END.len());
                self.data.truncate(at);
                return Some(self.finish());
            }
        }
        if self.presses >= 2 {
            self.data
                .truncate(self.data.len().saturating_sub(self.press_bytes));
            return Some(self.finish());
        }
        if self.discarded + self.data.len() > PASTE_CAP {
            let keep = END.len() - 1;
            let dropped = self.data.len().saturating_sub(keep);
            self.data.drain(..dropped);
            self.discarded += dropped;
        }
        None
    }

    fn finish(&mut self) -> InputEvent {
        let bytes = self.discarded + self.data.len();
        if self.discarded > 0 || bytes > PASTE_CAP {
            return InputEvent::PasteRejected { bytes };
        }
        let mut text = String::from_utf8_lossy(&self.data).into_owned();
        // A second paste ends one that lost its end marker, and safe
        // paste may be framed by the terminal after all. Either way the
        // markers are framing, not content.
        for marker in ["\x1b[200~", "\x1b[201~"] {
            text = text.replace(marker, "");
        }
        InputEvent::Paste(text)
    }

    fn status(&self) -> Collecting {
        Collecting {
            safe: self.safe,
            bytes: self.discarded + self.data.len(),
            discarding: self.discarded > 0,
        }
    }
}

/// The number of Ctrl+D presses, if `input` holds nothing else.
fn finish_presses(mut input: &[u8]) -> Option<usize> {
    let mut presses = 0;
    while !input.is_empty() {
        input = FINISH.iter().find_map(|form| input.strip_prefix(*form))?;
        presses += 1;
    }
    Some(presses)
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

#[derive(Debug, Default)]
pub struct Decoder {
    input: Vec<u8>,
    paste: Option<Collector>,
    /// A lone ESC was just reported as the Escape key. If the bytes of
    /// a paste start marker follow, they still start a paste.
    escaped: bool,
}

enum Step {
    Event(InputEvent, usize),
    PasteStart(usize),
    Incomplete,
}

impl Decoder {
    pub fn push(&mut self, bytes: &[u8]) {
        self.input.extend_from_slice(bytes);
    }

    pub fn next_event(&mut self) -> Option<InputEvent> {
        loop {
            if let Some(paste) = &mut self.paste {
                let event = paste.feed(&mut self.input)?;
                self.paste = None;
                return Some(event);
            }
            match self.step() {
                Step::Event(event, used) => {
                    self.input.drain(..used);
                    self.escaped = false;
                    return Some(event);
                }
                Step::PasteStart(used) => {
                    self.input.drain(..used);
                    self.escaped = false;
                    self.paste = Some(Collector::new(false));
                }
                Step::Incomplete => return None,
            }
        }
    }

    fn step(&self) -> Step {
        if self.input.is_empty() {
            return Step::Incomplete;
        }
        if self.escaped {
            if self.input.starts_with(START_TAIL) {
                return Step::PasteStart(START_TAIL.len());
            }
            if START_TAIL.starts_with(&self.input) {
                return Step::Incomplete;
            }
        }
        if self.input.starts_with(START) {
            return Step::PasteStart(START.len());
        }
        match self.input[0] {
            0x1b => escape(&self.input),
            _ => match plain(&self.input) {
                Some((key, used)) => Step::Event(InputEvent::Key(key), used),
                None => Step::Incomplete,
            },
        }
    }

    /// Only a lone ESC byte is waiting.
    pub fn pending_escape(&self) -> bool {
        self.paste.is_none() && self.input == [0x1b]
    }

    /// Nothing followed the lone ESC: it was the Escape key.
    pub fn expire_escape(&mut self) -> Option<InputEvent> {
        if !self.pending_escape() {
            return None;
        }
        self.input.clear();
        self.escaped = true;
        Some(InputEvent::Key(Key::plain(KeyKind::Escape)))
    }

    /// No input has arrived for a while.
    pub fn stall(&mut self) {
        if let Some(paste) = &mut self.paste {
            paste.stalled = true;
        }
    }

    /// Text that could still be the rest of a start marker after an
    /// expired Escape is being held back.
    pub fn pending_marker(&self) -> bool {
        self.paste.is_none()
            && self.escaped
            && !self.input.is_empty()
            && self.input.len() < START_TAIL.len()
            && START_TAIL.starts_with(&self.input)
    }

    /// The rest never came: what is held was typed.
    pub fn expire_marker(&mut self) {
        if self.pending_marker() {
            self.escaped = false;
        }
    }

    /// Collect everything from here as one paste until Ctrl+D twice.
    pub fn begin_safe_paste(&mut self) {
        self.paste = Some(Collector::new(true));
    }

    pub fn collecting(&self) -> Option<Collecting> {
        self.paste.as_ref().map(Collector::status)
    }
}

fn unknown(used: usize) -> Step {
    Step::Event(InputEvent::Key(Key::plain(KeyKind::Unknown)), used)
}

/// One key that does not start with ESC, or `None` when its UTF-8
/// bytes are incomplete.
fn plain(input: &[u8]) -> Option<(Key, usize)> {
    let byte = input[0];
    let key = match byte {
        b'\r' => Key::plain(KeyKind::Enter),
        b'\t' => Key::plain(KeyKind::Tab),
        0x08 | 0x7f => Key::plain(KeyKind::Backspace),
        0x00 => Key::ctrl(' '),
        // Ctrl+J arrives as a line feed; Enter arrives as CR.
        0x01..=0x1a => Key::ctrl(char::from(byte + 0x60)),
        0x1c..=0x1f => Key::ctrl(char::from(byte + 0x40)),
        0x20..=0x7e => Key::char(char::from(byte)),
        _ => return utf8(input),
    };
    Some((key, 1))
}

fn utf8(input: &[u8]) -> Option<(Key, usize)> {
    let invalid = (Key::plain(KeyKind::Unknown), 1);
    let len = match input[0] {
        0xc2..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf4 => 4,
        _ => return Some(invalid),
    };
    let bytes = input.get(..len)?;
    let scalar = std::str::from_utf8(bytes)
        .ok()
        .and_then(|s| s.chars().next());
    Some(scalar.map_or(invalid, |ch| (Key::char(ch), len)))
}

fn escape(input: &[u8]) -> Step {
    match input.get(1) {
        None => Step::Incomplete,
        Some(b'[') => csi(input),
        Some(b'O') => ss3(input),
        Some(0x1b) => Step::Event(InputEvent::Key(Key::plain(KeyKind::Escape)), 1),
        // ESC before a key is that key with Alt.
        Some(_) => match plain(&input[1..]) {
            Some((mut key, used)) => {
                key.mods = Mod(key.mods.0 | Mod::ALT.0);
                Step::Event(InputEvent::Key(key), used + 1)
            }
            None => Step::Incomplete,
        },
    }
}

fn cursor_key(last: u8) -> Option<KeyKind> {
    Some(match last {
        b'A' => KeyKind::Up,
        b'B' => KeyKind::Down,
        b'C' => KeyKind::Right,
        b'D' => KeyKind::Left,
        b'H' => KeyKind::Home,
        b'F' => KeyKind::End,
        b'P' => KeyKind::F(1),
        b'Q' => KeyKind::F(2),
        b'R' => KeyKind::F(3),
        b'S' => KeyKind::F(4),
        _ => return None,
    })
}

fn ss3(input: &[u8]) -> Step {
    let Some(last) = input.get(2) else {
        return Step::Incomplete;
    };
    match cursor_key(*last) {
        Some(kind) => Step::Event(InputEvent::Key(Key::plain(kind)), 3),
        None => unknown(3),
    }
}

fn csi(input: &[u8]) -> Step {
    let body = &input[2..];
    let Some(end) = body.iter().position(|b| !(0x20..=0x3f).contains(b)) else {
        return if input.len() > SEQUENCE_CAP {
            unknown(input.len())
        } else {
            Step::Incomplete
        };
    };
    let last = body[end];
    if !(0x40..=0x7e).contains(&last) {
        return unknown(2 + end);
    }
    let used = 3 + end;
    let params = std::str::from_utf8(&body[..end]).unwrap_or("");
    if let Some(mouse) = params.strip_prefix('<') {
        return Step::Event(pointer(mouse, last == b'M'), used);
    }
    match csi_key(params, last) {
        Some(key) => Step::Event(InputEvent::Key(key), used),
        None => unknown(used),
    }
}

/// The modifier parameter is one more than a Shift, Alt, Ctrl bit set.
fn modifiers(param: u32) -> Mod {
    let bits = param.saturating_sub(1);
    let mut mods = Mod::NONE;
    for (bit, value) in [(1, Mod::SHIFT), (2, Mod::ALT), (4, Mod::CTRL)] {
        if bits & bit != 0 {
            mods = Mod(mods.0 | value.0);
        }
    }
    mods
}

/// Keys reported by code point, as extended keyboard modes send them.
fn coded(code: u32, mods: Mod) -> Option<Key> {
    let kind = match code {
        9 => KeyKind::Tab,
        13 => KeyKind::Enter,
        27 => KeyKind::Escape,
        127 => KeyKind::Backspace,
        _ => KeyKind::Char(char::from_u32(code).filter(|c| !c.is_control())?),
    };
    Some(Key::with_mods(kind, mods))
}

fn tilde_key(code: u32) -> Option<KeyKind> {
    Some(match code {
        1 | 7 => KeyKind::Home,
        2 => KeyKind::Insert,
        3 => KeyKind::Delete,
        4 | 8 => KeyKind::End,
        5 => KeyKind::PageUp,
        6 => KeyKind::PageDown,
        11..=15 => KeyKind::F(code as u8 - 10),
        17..=21 => KeyKind::F(code as u8 - 11),
        23 | 24 => KeyKind::F(code as u8 - 12),
        _ => return None,
    })
}

fn csi_key(params: &str, last: u8) -> Option<Key> {
    let mut numbers = params.split(';').map(|p| {
        p.split(':')
            .next()
            .unwrap_or("")
            .parse::<u32>()
            .unwrap_or(0)
    });
    let first = numbers.next().unwrap_or(0);
    let mods = modifiers(numbers.next().unwrap_or(0));
    let third = numbers.next();
    match last {
        b'u' => coded(first, mods),
        b'~' if first == 27 => coded(third?, mods),
        b'~' => Some(Key::with_mods(tilde_key(first)?, mods)),
        b'Z' => Some(Key::plain(KeyKind::BackTab)),
        _ => Some(Key::with_mods(cursor_key(last)?, mods)),
    }
}

/// SGR mouse report: `button;column;row`, pressed or released.
fn pointer(params: &str, pressed: bool) -> InputEvent {
    let mut numbers = params.split(';').map(str::parse::<u16>);
    match (numbers.next(), numbers.next(), numbers.next()) {
        (Some(Ok(button)), Some(Ok(x)), Some(Ok(y))) => {
            // Bits 2 to 4 carry modifiers.
            match button & !0b1_1100 {
                64 => InputEvent::Wheel { up: true },
                65 => InputEvent::Wheel { up: false },
                0 => InputEvent::Pointer {
                    x: x.saturating_sub(1),
                    y: y.saturating_sub(1),
                    pressed,
                },
                _ => InputEvent::Tick,
            }
        }
        _ => InputEvent::Tick,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all(chunks: &[&[u8]]) -> Vec<InputEvent> {
        let mut decoder = Decoder::default();
        let mut events = Vec::new();
        for chunk in chunks {
            decoder.push(chunk);
            events.extend(std::iter::from_fn(|| decoder.next_event()));
        }
        events
    }

    fn key(kind: KeyKind, mods: Mod) -> InputEvent {
        InputEvent::Key(Key::with_mods(kind, mods))
    }

    #[test]
    fn every_split_of_a_paste_and_a_following_key_decodes_the_same() {
        let bytes = b"\x1b[200~a\r\x1b[20 b\x04c\x1b[201~\r";
        let expected = vec![
            InputEvent::Paste("a\r\u{1b}[20 b\u{4}c".into()),
            key(KeyKind::Enter, Mod::NONE),
        ];
        for at in 0..bytes.len() {
            let (head, tail) = bytes.split_at(at);
            assert_eq!(all(&[head, tail]), expected, "split at {at}");
        }
    }

    #[test]
    fn modified_keys_use_the_xterm_modifier_bits() {
        let alt_ctrl = Mod(Mod::ALT.0 | Mod::CTRL.0);
        assert_eq!(
            all(&[b"\x1b[1;5A\x1b[1;3B\x1b[13;2u\x1b[27;5;13~\x1b\x11\x1b\r\n"]),
            vec![
                key(KeyKind::Up, Mod::CTRL),
                key(KeyKind::Down, Mod::ALT),
                key(KeyKind::Enter, Mod::SHIFT),
                key(KeyKind::Enter, Mod::CTRL),
                key(KeyKind::Char('q'), alt_ctrl),
                key(KeyKind::Enter, Mod::ALT),
                key(KeyKind::Char('j'), Mod::CTRL),
            ]
        );
    }

    #[test]
    fn mouse_reports_and_unsupported_sequences_are_not_text() {
        assert_eq!(
            all(&[b"\x1b[<0;3;4M\x1b[<64;1;1M\x1b[?62;4cx"]),
            vec![
                InputEvent::Pointer {
                    x: 2,
                    y: 3,
                    pressed: true
                },
                InputEvent::Wheel { up: true },
                key(KeyKind::Unknown, Mod::NONE),
                InputEvent::Key(Key::char('x')),
            ]
        );
    }

    #[test]
    fn an_expired_escape_followed_by_a_marker_still_starts_a_paste() {
        let mut decoder = Decoder::default();
        decoder.push(b"\x1b");
        assert_eq!(decoder.next_event(), None);
        assert_eq!(
            decoder.expire_escape(),
            Some(key(KeyKind::Escape, Mod::NONE))
        );
        decoder.push(b"[20");
        assert_eq!(decoder.next_event(), None);
        decoder.push(b"0~x\r\x1b[201~");
        assert_eq!(decoder.next_event(), Some(InputEvent::Paste("x\r".into())));
    }

    #[test]
    fn a_paste_over_the_cap_is_rejected_and_the_next_key_survives() {
        let mut decoder = Decoder::default();
        decoder.push(b"\x1b[200~");
        for _ in 0..3 {
            decoder.push(&vec![b'x'; PASTE_CAP / 2]);
            assert_eq!(decoder.next_event(), None);
        }
        assert!(decoder.collecting().is_some_and(|c| c.discarding));
        decoder.push(b"tail\x1b[201~k");
        assert_eq!(
            decoder.next_event(),
            Some(InputEvent::PasteRejected {
                bytes: PASTE_CAP / 2 * 3 + 4
            })
        );
        assert_eq!(decoder.next_event(), Some(InputEvent::Key(Key::char('k'))));
    }
}
