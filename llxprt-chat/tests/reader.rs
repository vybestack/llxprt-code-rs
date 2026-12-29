//! Reader behavior through the production reducer, key map and screen.

use llxprt_chat::bridge::WorkerEvent;
use llxprt_chat::chat::chat_registry;
use llxprt_chat::chat::reducer::{reduce, Action};
use llxprt_chat::chat::state::{Effect, PanelKind};
use llxprt_chat::driver::Driver;
use llxprt_chat::history::{Page, Slice};
use llxprt_chat::reader::doc::{Side, TEXT_BUDGET};
use llxprt_chat::reader::pager::{turn_from_page, BranchRef, PageRef};
use llxprt_chat::ui::keys::{InputEvent, Key, KeyKind};

fn driver(w: u16, h: u16) -> Driver {
    let mut d = Driver::new(chat_registry().expect("registry"), w, h);
    d.frame();
    d
}

fn act(d: &mut Driver, action: Action) -> Vec<Effect> {
    let effects = reduce(&mut d.state, &d.registry, action);
    d.frame();
    effects
}

fn start(d: &mut Driver, id: &str, prompt: &str) {
    act(
        d,
        Action::TurnStarted {
            request_id: id.into(),
            prompt: prompt.into(),
        },
    );
}

fn event(d: &mut Driver, id: &str, event: WorkerEvent) {
    act(
        d,
        Action::WorkerEvent {
            request_id: id.into(),
            event,
        },
    );
}

fn say(d: &mut Driver, id: &str, text: &str) {
    let e = WorkerEvent::AssistantText {
        turn: 1,
        round: 1,
        text: text.into(),
    };
    event(d, id, e);
}

fn complete(d: &mut Driver, id: &str, branch: &str, turn: u32) {
    act(
        d,
        Action::TurnCompleted {
            request_id: id.into(),
            summary: String::new(),
            session_id: Some("s".into()),
            branch_id: Some(branch.into()),
            turn: Some(turn),
            attempt: Some(1),
            replayed: false,
        },
    );
}

fn call(d: &mut Driver, id: &str, round: usize, call: &str, name: &str) {
    event(
        d,
        id,
        WorkerEvent::ToolCall {
            turn: 1,
            round,
            id: call.into(),
            name: name.into(),
            args: format!("ARGS-{call}"),
        },
    );
    event(
        d,
        id,
        WorkerEvent::ToolResult {
            turn: 1,
            round,
            id: call.into(),
            ok: false,
            refused: false,
            result: format!("RESULT-{call}"),
        },
    );
}

fn key(d: &mut Driver, kind: KeyKind) {
    d.key(Key::plain(kind));
}

fn rows(n: usize) -> String {
    (1..=n).map(|i| format!("row-{i:03} words\n")).collect()
}

fn first_row(d: &mut Driver) -> String {
    let text = d.frame_text();
    let at = text.find("row-").expect("a numbered row is visible");
    text[at..at + 7].to_string()
}

#[test]
fn long_reply_scrolls_and_keeps_its_place_on_append_and_resize() {
    let mut d = driver(80, 24);
    start(&mut d, "r1", "q");
    say(&mut d, "r1", &rows(80));
    assert!(d.frame_text().contains("row-080"), "follows the tail");
    key(&mut d, KeyKind::PageUp);
    key(&mut d, KeyKind::PageUp);
    let top = first_row(&mut d);
    assert!(top.as_str() < "row-060", "{top}");
    say(&mut d, "r1", &rows(120));
    assert_eq!(first_row(&mut d), top, "append moved the reader");
    assert!(d.frame_text().contains("New output"));
    for (w, h) in [(40, 12), (120, 40), (80, 24)] {
        d.resize(w, h);
        assert_eq!(first_row(&mut d), top, "resize {w}x{h} moved the reader");
    }
    complete(&mut d, "r1", "b1", 1);
    assert_eq!(first_row(&mut d), top, "completion moved the reader");
    d.key(Key::with_mods(
        KeyKind::End,
        llxprt_chat::ui::keys::Mod::CTRL,
    ));
    assert!(d.frame_text().contains("row-120"));
    assert!(!d.frame_text().contains("New output"));
}

#[test]
fn adjacent_calls_share_a_group_and_thinking_folds_separately() {
    let mut d = driver(120, 40);
    start(&mut d, "r1", "do it");
    event(
        &mut d,
        "r1",
        WorkerEvent::Thinking {
            turn: 1,
            round: 1,
            text: "SECRET-PLAN".into(),
        },
    );
    call(&mut d, "r1", 1, "c1", "read_file");
    call(&mut d, "r1", 2, "c2", "write_file");
    let text = d.frame_text();
    assert!(text.contains("▸ thinking"), "{text}");
    assert!(
        text.contains("2 calls · read_file, write_file · 2 failed"),
        "{text}"
    );
    assert!(!text.contains("SECRET-PLAN") && !text.contains("ARGS-"));

    // Keyboard only: composer, reader, thinking, group, one call.
    key(&mut d, KeyKind::Tab);
    key(&mut d, KeyKind::Tab);
    key(&mut d, KeyKind::Enter);
    let text = d.frame_text();
    assert!(
        text.contains("SECRET-PLAN") && !text.contains("ARGS-"),
        "{text}"
    );
    key(&mut d, KeyKind::Enter);
    key(&mut d, KeyKind::Tab);
    key(&mut d, KeyKind::Enter);
    let text = d.frame_text();
    assert!(text.contains("write_file · c2 · failed"), "{text}");
    key(&mut d, KeyKind::Tab);
    key(&mut d, KeyKind::Enter);
    let text = d.frame_text();
    assert!(
        text.contains("ARGS-c1") && text.contains("RESULT-c1"),
        "{text}"
    );
    assert!(
        !text.contains("ARGS-c2") && !text.contains("SECRET-PLAN"),
        "{text}"
    );

    // Saving the turn must not reset the choices.
    complete(&mut d, "r1", "b1", 1);
    assert!(
        d.frame_text().contains("ARGS-c1"),
        "fold lost on completion"
    );
    d.key(Key::char('c'));
    assert!(!d.frame_text().contains("ARGS-c1"));
    d.key(Key::char('e'));
    let text = d.frame_text();
    assert!(
        text.contains("SECRET-PLAN") && text.contains("ARGS-c2"),
        "{text}"
    );
    key(&mut d, KeyKind::Escape);
    d.key(Key::char('z'));
    assert_eq!(d.state.chat.editor.text, "z", "focus back in composer");
}

#[test]
fn link_needs_confirmation_and_cancel_is_the_default() {
    let mut d = driver(100, 30);
    start(&mut d, "r1", "q");
    say(
        &mut d,
        "r1",
        "[guide](https://docs.example.test/a) and [no](javascript:x)",
    );
    complete(&mut d, "r1", "b1", 1);
    assert!(d
        .frame_text()
        .contains("guide <https://docs.example.test/a>"));
    assert!(d.frame_text().contains("[no](javascript:x)"));
    key(&mut d, KeyKind::Tab);
    key(&mut d, KeyKind::Tab);
    d.effects.clear();
    key(&mut d, KeyKind::Enter);
    assert!(d.frame_text().contains("[Cancel]"), "{}", d.frame_text());
    key(&mut d, KeyKind::Enter);
    assert!(!d.effects.iter().any(|e| matches!(e, Effect::OpenLink(_))));
    key(&mut d, KeyKind::Enter);
    key(&mut d, KeyKind::Tab);
    key(&mut d, KeyKind::Enter);
    let opened: Vec<_> = d
        .effects
        .iter()
        .filter_map(|e| match e {
            Effect::OpenLink(link) => Some(link.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(opened, ["https://docs.example.test/a"]);

    // A click on the link asks the same question.
    let y = (0..30)
        .find(|y| d.frame().row_text(*y).contains("guide <"))
        .expect("link row");
    let effects = llxprt_chat::chat::reducer::handle_event(
        &mut d.state,
        &d.registry,
        InputEvent::Pointer {
            x: 2,
            y,
            pressed: true,
        },
    );
    assert!(effects.is_empty());
    assert!(matches!(
        d.state.chat.panel_stack.last().map(|p| &p.kind),
        Some(PanelKind::OpenLink {
            open_focused: false,
            ..
        })
    ));
}

#[test]
fn hostile_and_wide_text_reaches_cells_safely() {
    let mut d = driver(20, 12);
    start(&mut d, "r1", "q");
    say(
        &mut d,
        "r1",
        "\u{1b}]52;c;eA==\u{7}\u{202e}\r e\u{301} \u{1f468}\u{200d}\u{1f469} 漢字漢字漢字漢字漢字漢字漢字漢字漢字漢字",
    );
    let grid = d.frame();
    let text = grid.text();
    assert!(!text.chars().any(|c| c.is_control() && c != '\n'));
    assert!(!text.contains('\u{202e}'));
    assert!(text.contains("e\u{301}") && text.contains("\u{1f468}\u{200d}\u{1f469}"));
    for y in 0..grid.height {
        assert!(llxprt_chat::ui::grid::text_width(&grid.row_text(y)) <= 20);
    }
}

fn head(n: u32) -> BranchRef {
    BranchRef {
        branch_id: format!("b{n}"),
        turn: n,
        attempt: 1,
        lifecycle: "completed".into(),
    }
}

fn page(branch: &BranchRef, text: String) -> Page {
    let slice = |field: &str, text: String| Slice {
        source: format!("s/{}/0", branch.branch_id),
        branch: branch.branch_id.clone(),
        turn: branch.turn,
        attempt: 1,
        round: 0,
        call: None,
        tool: None,
        status: None,
        total_bytes: text.len() as u64,
        field: field.into(),
        start_byte: 0,
        end_byte: text.len() as u64,
        kind: field.into(),
        text,
    };
    Page {
        slices: vec![
            slice("prompt", format!("prompt {}", branch.turn)),
            slice("assistant", text),
        ],
        next_cursor: String::new(),
        prev_cursor: String::new(),
        journal: "j".into(),
        generation: 0,
        truncated: false,
        gap: false,
        at_start: true,
        at_end: true,
    }
}

#[test]
fn history_window_stays_bounded_while_walking_to_the_oldest_turn() {
    let mut d = driver(80, 24);
    d.state.chat.session_id = Some("s".into());
    let heads: Vec<_> = (1..=60).map(head).collect();
    let mut request = d.state.chat.reader.set_index(&heads).expect("tail page");
    assert_eq!(request.branch.branch_id, "b60");
    assert_eq!(request.page, PageRef::Last);
    let body = "history line of saved text\n".repeat(2000);
    for _ in 0..59 {
        let turn = turn_from_page(&request.branch, &page(&request.branch, body.clone())).unwrap();
        d.state.chat.reader.load(turn, request.side);
        assert!(d.state.chat.reader.doc.bytes() <= TEXT_BUDGET);
        d.frame();
        request = d
            .state
            .chat
            .reader
            .doc
            .before_request()
            .expect("older turn");
        assert_eq!(request.side, Side::Before);
    }
    let effects = act(&mut d, Action::JumpTop);
    let Some(Effect::LoadPage(oldest)) = effects.first() else {
        panic!("expected a page load, got {effects:?}");
    };
    assert_eq!(oldest.branch.branch_id, "b1");
}

#[test]
fn submitting_while_reading_old_history_loads_the_tail() {
    let mut d = driver(80, 24);
    d.state.chat.session_id = Some("s".into());
    let heads: Vec<_> = (1..=3).map(head).collect();
    d.state.chat.reader.set_index(&heads).expect("tail page");
    let turn = turn_from_page(&heads[0], &page(&heads[0], "old".into())).unwrap();
    d.state.chat.reader.load(turn, Side::Replace);
    let effects = act(
        &mut d,
        Action::TurnStarted {
            request_id: "r1".into(),
            prompt: "new".into(),
        },
    );
    assert!(
        matches!(effects.first(), Some(Effect::LoadPage(r)) if r.branch.branch_id == "b3"),
        "{effects:?}"
    );
}
#[test]
fn emoji_toggle_preserves_source_and_code_in_live_and_saved_views() {
    let text = "Á👩🏽‍💻界 🇧🇷 `😀`\n```\n😺\n```";
    for saved in [false, true] {
        let mut d = driver(32, 24);
        d.state.hide_emoji = true;
        if saved {
            let h = head(1);
            let turn = turn_from_page(&h, &page(&h, text.into())).unwrap();
            d.state.chat.reader.load(turn, Side::Replace);
        } else {
            start(&mut d, "r", "😃");
            say(&mut d, "r", text);
            assert!(d.frame_text().contains("😃"));
        }
        let shown = d.frame_text();
        assert!(
            shown.contains("Á界")
                && shown.contains("😀")
                && shown.contains("😺")
                && !shown.contains("🇧🇷"),
            "{shown}"
        );
        d.state.hide_emoji = false;
        assert!(d.frame_text().contains("👩🏽‍💻"));
    }
}
