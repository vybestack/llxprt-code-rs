//! Saved history that the worker splits across pages, fed through the
//! production reader as wire JSON.

use llxprt_chat::chat::chat_registry;
use llxprt_chat::driver::Driver;
use llxprt_chat::history::Page;
use llxprt_chat::reader::doc::Side;
use llxprt_chat::reader::pager::{turn_from_page, BranchRef};
use llxprt_chat::ui::grid::text_width;
use llxprt_chat::ui::keys::{Key, KeyKind};
use serde_json::{json, Value};

fn head() -> BranchRef {
    BranchRef {
        branch_id: "b1".into(),
        turn: 1,
        attempt: 1,
        lifecycle: "completed".into(),
    }
}

/// One wire slice of `whole[range]`.
fn slice(field: &str, whole: &str, range: std::ops::Range<usize>) -> Value {
    json!({
        "source": "b1:0", "branch": "b1", "turn": 1, "attempt": 1, "round": 0,
        "field": field, "kind": field, "start_byte": range.start,
        "end_byte": range.end, "total_bytes": whole.len(), "text": whole[range.clone()],
    })
}

fn tool(field: &str, call: &str, name: &str, status: &str, whole: &str) -> Value {
    let mut value = slice(field, whole, 0..whole.len());
    value["call"] = call.into();
    value["tool"] = name.into();
    value["status"] = status.into();
    value
}

fn page(slices: Vec<Value>, at_end: bool) -> Page {
    serde_json::from_value(json!({
        "slices": slices, "next_cursor": "n", "prev_cursor": "p", "journal": "j",
        "generation": 0, "truncated": !at_end, "gap": !at_end,
        "at_start": false, "at_end": at_end,
    }))
    .expect("wire page")
}

fn driver(w: u16, h: u16) -> Driver {
    let mut d = Driver::new(chat_registry().expect("registry"), w, h);
    d.state.chat.session_id = Some("s".into());
    d.state.chat.reader.set_index(&[head()]).expect("tail page");
    d.frame();
    d
}

fn load(d: &mut Driver, ordinal: usize, page: &Page, side: Side) {
    let mut wire = page.clone();
    wire.at_start = ordinal == 0;
    let turn = turn_from_page(&head(), &wire).expect("valid page");
    d.state.chat.reader.load(turn, side);
    d.frame();
}

/// A response served as two pages cut in the middle of line 40.
fn two_pages() -> (Page, Page) {
    let text: String = (1..=80).map(|i| format!("line-{i:03} body\n")).collect();
    let cut = text.find("line-040").expect("line") + 6;
    let prompt = "the question";
    let first = page(
        vec![
            slice("prompt", prompt, 0..prompt.len()),
            slice("assistant", &text, 0..cut),
        ],
        false,
    );
    let second = page(
        vec![
            slice("prompt", prompt, 0..prompt.len()),
            slice("assistant", &text, cut..text.len()),
        ],
        true,
    );
    (first, second)
}

fn assert_whole_response(d: &mut Driver) {
    let text = d.frame_text();
    for i in 1..=80 {
        let line = format!("line-{i:03} body");
        assert_eq!(text.matches(&line).count(), 1, "{line}\n{text}");
    }
    assert_eq!(text.matches("the question").count(), 1, "{text}");
}

#[test]
fn a_field_split_across_pages_keeps_every_line_in_either_order() {
    let (first, second) = two_pages();
    let mut d = driver(80, 100);
    load(&mut d, 0, &first, Side::Replace);
    load(&mut d, 1, &second, Side::After);
    assert_whole_response(&mut d);

    let mut d = driver(80, 100);
    load(&mut d, 1, &second, Side::Replace);
    load(&mut d, 0, &first, Side::Before);
    assert_whole_response(&mut d);
}

#[test]
fn saved_calls_show_their_names_and_statuses_across_a_split() {
    let first = page(
        vec![
            slice("prompt", "do it", 0..5),
            tool("call", "c1", "read_file", "failed", "ARGS-c1"),
        ],
        false,
    );
    let second = page(
        vec![
            tool("result", "c1", "read_file", "failed", "RESULT-c1"),
            tool("call", "c2", "write_file", "refused", "ARGS-c2"),
            tool("result", "c2", "write_file", "refused", "RESULT-c2"),
        ],
        true,
    );
    let mut d = driver(100, 40);
    load(&mut d, 0, &first, Side::Replace);
    load(&mut d, 1, &second, Side::After);
    let text = d.frame_text();
    let label = "2 calls · read_file, write_file · 1 failed · 1 refused";
    assert!(text.contains(label), "{text}");
    d.key(Key::plain(KeyKind::Tab));
    d.key(Key::char('e'));
    let text = d.frame_text();
    for shown in [
        "read_file · c1 · failed",
        "write_file · c2 · refused",
        "ARGS-c1",
        "RESULT-c1",
        "ARGS-c2",
        "RESULT-c2",
    ] {
        assert_eq!(text.matches(shown).count(), 1, "{shown}\n{text}");
    }
}

#[test]
fn widths_follow_unicode_data() {
    // Emoji and ideographs outside the old hand-written tables.
    assert_eq!(text_width("\u{1f7e0}"), 2);
    assert_eq!(text_width("\u{17000}"), 2);
    assert_eq!(text_width("\u{2757}"), 2);
    // Conjoining Hangul jamo form one syllable.
    assert_eq!(text_width("\u{1100}\u{1161}\u{11a8}"), 2);
    // A zero-width space takes no column.
    assert_eq!(text_width("a\u{200b}b"), 2);
}

fn live(d: &mut Driver, event: llxprt_chat::bridge::WorkerEvent) {
    d.state.chat.reader.event(event);
    d.frame();
}

fn call_round(d: &mut Driver, round: usize) {
    use llxprt_chat::bridge::WorkerEvent;
    for (id, name) in [("c1", "read_file"), ("c2", "write_file")] {
        live(
            d,
            WorkerEvent::ToolCall {
                turn: 1,
                round,
                id: id.into(),
                name: name.into(),
                args: format!("ARGS-{round}-{id}"),
            },
        );
    }
    live(
        d,
        WorkerEvent::AssistantText {
            turn: 1,
            round: round + 1,
            text: format!("after round {round}"),
        },
    );
}

#[test]
fn call_ids_repeated_in_later_rounds_fold_on_their_own() {
    let mut d = driver(100, 60);
    d.state.chat.reader.begin_turn("twice");
    call_round(&mut d, 1);
    call_round(&mut d, 2);
    // Composer, reader, first group.
    d.key(Key::plain(KeyKind::Tab));
    d.key(Key::plain(KeyKind::Tab));
    d.key(Key::plain(KeyKind::Enter));
    let text = d.frame_text();
    assert_eq!(text.matches("read_file · c1").count(), 1, "{text}");
    // First call of the first group.
    d.key(Key::plain(KeyKind::Tab));
    d.key(Key::plain(KeyKind::Enter));
    let text = d.frame_text();
    assert!(text.contains("ARGS-1-c1"), "{text}");
    assert!(
        !text.contains("ARGS-2-") && !text.contains("ARGS-1-c2"),
        "{text}"
    );
}

#[test]
fn a_very_long_line_never_splits_a_word() {
    use llxprt_chat::bridge::WorkerEvent;
    let mut d = driver(100, 200);
    d.state.chat.reader.begin_turn("q");
    let line: String = (1..=1500).map(|i| format!("w{i:05} ")).collect();
    live(
        &mut d,
        WorkerEvent::AssistantText {
            turn: 1,
            round: 1,
            text: line,
        },
    );
    let text = d.frame_text();
    let shown: Vec<&str> = text.split_whitespace().collect();
    for i in 1..=1500 {
        let word = format!("w{i:05}");
        assert!(shown.contains(&word.as_str()), "{word} was split");
    }
}

#[test]
fn paging_past_a_loaded_edge_does_not_jump_to_the_tail() {
    let (first, _) = two_pages();
    let mut d = driver(80, 24);
    load(&mut d, 0, &first, Side::Replace);
    d.key(Key::with_mods(
        KeyKind::Home,
        llxprt_chat::ui::keys::Mod::CTRL,
    ));
    for _ in 0..8 {
        d.key(Key::plain(KeyKind::PageDown));
    }
    let text = d.frame_text();
    assert!(
        d.state.chat.reader.view.anchor.is_some(),
        "resumed following\n{text}"
    );
    assert!(text.contains("line-0"), "{text}");
}

#[test]
fn a_reply_too_large_to_hold_live_is_reloaded_from_history_when_saved() {
    use llxprt_chat::bridge::WorkerEvent;
    use llxprt_chat::chat::reducer::{reduce, Action};
    use llxprt_chat::chat::state::Effect;
    let mut d = driver(80, 24);
    let start = Action::TurnStarted {
        request_id: "r1".into(),
        prompt: "q".into(),
    };
    reduce(&mut d.state, &d.registry, start);
    let event = Action::WorkerEvent {
        request_id: "r1".into(),
        event: WorkerEvent::AssistantText {
            turn: 2,
            round: 1,
            text: "a long line of text\n".repeat(40_000),
        },
    };
    reduce(&mut d.state, &d.registry, event);
    let done = Action::TurnCompleted {
        request_id: "r1".into(),
        summary: String::new(),
        session_id: Some("s".into()),
        branch_id: Some("b2".into()),
        turn: Some(2),
        attempt: Some(1),
        replayed: false,
    };
    let effects = reduce(&mut d.state, &d.registry, done);
    assert!(
        matches!(effects.first(), Some(Effect::LoadPage(r)) if r.branch.branch_id == "b2"),
        "{effects:?}"
    );
}

#[test]
fn split_result_retains_absolute_anchor_during_backward_prefetch_and_resize() {
    let mut d = driver(80, 24);
    let body: String = (0..100).map(|i| format!("result-{i:03}\n")).collect();
    let part = |range| {
        let mut s = slice("result", &body, range);
        s["call"] = "a".into();
        s["tool"] = "read".into();
        s["status"] = "ok".into();
        s
    };
    let cut = body.find("result-030").unwrap() + 3;
    d.state.chat.reader.set_all(true);
    load(
        &mut d,
        1,
        &page(vec![part(cut..body.len())], true),
        Side::Replace,
    );
    d.key(Key::plain(KeyKind::PageUp));
    let anchor = d.state.chat.reader.visible()[0].byte;
    assert!(anchor > cut as u64);
    load(&mut d, 0, &page(vec![part(0..cut)], false), Side::Before);
    d.resize(40, 12);
    assert_eq!(d.state.chat.reader.visible()[0].byte, anchor);
    d.resize(80, 120);
    d.key(Key::with_mods(
        KeyKind::End,
        llxprt_chat::ui::keys::Mod::CTRL,
    ));
    assert!(d.frame_text().contains("result-030"));
}

#[test]
fn split_prompt_and_grapheme_reassemble_once_without_byte_budget_warning() {
    let mut d = driver(80, 24);
    let prompt = "question with two parts";
    let text = "start e\u{301} end";
    load(
        &mut d,
        0,
        &page(vec![slice("prompt", prompt, 0..8)], false),
        Side::Replace,
    );
    load(
        &mut d,
        1,
        &page(
            vec![
                slice("prompt", prompt, 8..prompt.len()),
                slice("assistant", text, 0..7),
            ],
            false,
        ),
        Side::After,
    );
    load(
        &mut d,
        2,
        &page(
            vec![
                slice("prompt", prompt, 0..4),
                slice("assistant", text, 7..text.len()),
            ],
            true,
        ),
        Side::After,
    );
    let shown = d.frame_text();
    assert!(
        shown.contains(prompt) && shown.contains(text) && !shown.contains("truncated"),
        "{shown}"
    );
}

#[test]
fn detached_live_anchor_seeks_the_right_slice_after_save() {
    use llxprt_chat::bridge::WorkerEvent;
    use llxprt_chat::reader::Saved;
    let mut d = driver(80, 24);
    let answer: String = (0..60000).map(|i| format!("msg-{i:05}\n")).collect();
    let r = &mut d.state.chat.reader;
    r.begin_turn("question");
    r.event(WorkerEvent::AssistantText {
        turn: 1,
        round: 1,
        text: answer.clone(),
    });
    r.page_up();
    let top = r.visible()[0].byte;
    let mut req = r.finish_turn(Saved {
        branch: "b1".into(),
        turn: Some(1),
        attempt: Some(1),
        replayed: false,
        summary: String::new(),
    });
    for _ in 0..4 {
        let Some(request) = req else {
            break;
        };
        let wire = serve(&answer, &request.page);
        r.load(turn_from_page(&head(), &wire).unwrap(), request.side);
        req = r.wanted();
    }
    assert_eq!(r.visible()[0].byte, top);
}

fn serve(answer: &str, request: &llxprt_chat::reader::pager::PageRef) -> Page {
    use llxprt_chat::reader::pager::PageRef;
    const SIZE: usize = 60_000;
    let from = match request {
        PageRef::First => 0,
        PageRef::Last => answer.len().saturating_sub(SIZE),
        PageRef::After(s) => s.parse().unwrap(),
        PageRef::Before(s) => s.parse::<usize>().unwrap().saturating_sub(SIZE),
    };
    let to = (from + SIZE).min(answer.len());
    let mut p = page(
        vec![slice("assistant", answer, from..to)],
        to == answer.len(),
    );
    p.at_start = from == 0;
    p.prev_cursor = from.to_string();
    p.next_cursor = to.to_string();
    p
}

#[test]
fn oversized_reply_crosses_evicted_edges_and_reopens_at_the_same_byte() {
    use llxprt_chat::reader::doc::TEXT_BUDGET;
    let mut d = driver(80, 24);
    let r = &mut d.state.chat.reader;
    let answer: String = (0..120000).map(|i| format!("msg{i:06}\n")).collect();
    let mut req = r.jump_top().unwrap();
    for _ in 0..20 {
        r.load(
            turn_from_page(&head(), &serve(&answer, &req.page)).unwrap(),
            req.side,
        );
        assert!(r.doc.bytes() <= TEXT_BUDGET);
        let Some(next) = r.doc.after_request() else {
            break;
        };
        req = next;
    }
    r.jump_tail();
    r.page_up();
    let top = r.visible()[0].byte;
    assert!(top > TEXT_BUDGET as u64);
    let resume = r.set_index(&[head()]).unwrap();
    r.load(
        turn_from_page(&head(), &serve(&answer, &resume.page)).unwrap(),
        resume.side,
    );
    assert_eq!(r.visible()[0].byte, top);
    for _ in 0..20 {
        let Some(prev) = r.doc.before_request() else {
            break;
        };
        r.load(
            turn_from_page(&head(), &serve(&answer, &prev.page)).unwrap(),
            prev.side,
        );
        assert!(r.doc.bytes() <= TEXT_BUDGET);
    }
    r.jump_top();
    assert!(d.frame_text().contains("msg000000"));
}
