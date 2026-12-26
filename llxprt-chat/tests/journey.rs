use llxprt_chat::chat::{chat_registry, ChatState};
use llxprt_chat::driver::Driver;
use llxprt_chat::ui::keys::{Key, KeyKind, Mod};

fn driver(w: u16, h: u16) -> Driver {
    Driver::new(chat_registry().expect("builtin registry validates"), w, h)
}

#[test]
fn two_line_draft_palette_picker_page_confirm_resize_escape_twice() {
    let mut d = driver(80, 24);
    for c in "hello".chars() {
        d.key(Key::char(c));
    }
    d.key(Key::enter_with_shift());
    for c in "world".chars() {
        d.key(Key::char(c));
    }
    assert!(d.frame_text().contains("hello"), "draft line 1 visible");
    assert!(d.frame_text().contains("world"), "draft line 2 visible");
    let caret_before = d.state.chat.editor.caret;
    d.key(Key::ctrl('k'));
    assert!(d.frame_text().contains("Find an action"), "palette opens");
    for c in "session".chars() {
        d.key(Key::char(c));
    }
    assert!(d.frame_text().contains("Sessions"), "filter keeps Sessions");
    assert!(
        !d.frame_text().contains("Worktrees"),
        "filter excludes Worktrees"
    );
    d.key(Key::plain(KeyKind::Enter));
    assert!(d.frame_text().contains("Sessions"), "picker opens");
    // No synthetic rows: complete the picker with the current session row
    // through the production completion path.
    d.complete(d.last_ticket(), vec!["chat1".to_string()]);
    d.key(Key::plain(KeyKind::PageDown));
    d.key(Key::plain(KeyKind::Enter));
    // Nested confirmation for the picker choice.
    assert!(
        d.frame_text().contains("Switch") || d.frame_text().contains("Confirm"),
        "confirmation nested over picker"
    );
    d.resize(40, 12);
    d.key(Key::plain(KeyKind::Escape));
    d.key(Key::plain(KeyKind::Escape));
    assert_eq!(
        d.state.chat.editor.caret, caret_before,
        "double escape restores caret"
    );
    assert_eq!(
        d.state.chat.editor.text,
        "hello
world",
        "draft preserved after escapes"
    );
}

#[test]
fn obsolete_completion_does_not_repopulate_reopened_picker() {
    let mut d = driver(80, 24);
    d.key(Key::ctrl('k'));
    for c in "sessions".chars() {
        d.key(Key::char(c));
    }
    d.key(Key::plain(KeyKind::Enter));
    let stale = d.last_ticket();
    d.key(Key::plain(KeyKind::Escape));
    d.key(Key::ctrl('k'));
    for c in "sessions".chars() {
        d.key(Key::char(c));
    }
    d.key(Key::plain(KeyKind::Enter));
    let current = d.last_ticket();
    assert_ne!(stale, current);
    d.complete(stale, vec!["stale-row".to_string()]);
    assert!(
        !d.frame_text().contains("stale-row"),
        "obsolete result dropped"
    );
    d.complete(current, vec!["current-row".to_string()]);
    assert!(d.frame_text().contains("current-row"));
}

#[test]
fn new_chat_uses_fresh_session_and_submit_keeps_it() {
    let registry = chat_registry().expect("registry");
    let mut state = llxprt_chat::chat::plugins::build_app_state(&registry, "launch-profile");
    state.chat.session_id = Some("launch-session".into());
    let _ = llxprt_chat::chat::reducer::reduce(
        &mut state,
        &registry,
        llxprt_chat::chat::reducer::Action::NewChat,
    );
    let session = state.chat.session_id.clone().expect("new session id");
    assert_ne!(session, "launch-session");
    assert!(llxprt_chat::bridge::valid_session_id(&session));
    state.chat.editor.insert("first prompt");
    let effects = llxprt_chat::chat::reducer::reduce(
        &mut state,
        &registry,
        llxprt_chat::chat::reducer::Action::Submit,
    );
    assert!(
        matches!(effects.as_slice(), [llxprt_chat::chat::state::Effect::DispatchTurn { session: Some(submitted), .. }] if submitted == &session)
    );
}
#[test]
fn frames_at_three_sizes_have_no_overflow() {
    for (w, h) in [(120, 40), (80, 24), (40, 12)] {
        let mut d = driver(w, h);
        for c in "resize me".chars() {
            d.key(Key::char(c));
        }
        let frame = d.frame();
        assert_eq!(frame.width, w);
        assert_eq!(frame.height, h);
        assert!(frame.text().contains("resize me"));
    }
    let _ = ChatState::default();
    let _ = Mod::CTRL;
}
