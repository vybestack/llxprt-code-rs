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

#[test]
fn palette_tracks_every_action_across_groups_scroll_resize_and_search() {
    use llxprt_chat::chat::reducer::palette_actions;
    let mut d = driver(120, 60);
    d.key(Key::ctrl('k'));
    let text = d.frame_text();
    assert!(text.contains("CHAT") && text.contains("HELP") && text.contains("Keyboard shortcuts"));
    assert_eq!(text.matches("Inspect last prompt").count(), 1);
    let labels: Vec<_> = palette_actions(&d.registry, "")
        .iter()
        .map(|a| a.label.clone())
        .collect();
    d.resize(40, 9);
    for (i, label) in labels.iter().enumerate() {
        assert!(
            d.frame_text().contains(&format!("> {label}")),
            "{i}: {}",
            d.frame_text()
        );
        d.key(Key::plain(KeyKind::Down));
    }
    d.key(Key::plain(KeyKind::Home));
    assert!(d.frame_text().contains("> New chat"));
    d.key(Key::plain(KeyKind::PageDown));
    assert!(d.state.chat.palette_selected > 1);
    d.key(Key::plain(KeyKind::End));
    assert!(d.frame_text().contains("> Keyboard shortcuts"));
    for c in "session".chars() {
        d.key(Key::char(c));
    }
    assert!(d.frame_text().contains("> Sessions"));
    d.key(Key::plain(KeyKind::Enter));
    assert!(d.frame_text().contains("Sessions"));
}

#[test]
fn language_picker_returns_to_search_or_commits_once() {
    let mut d = driver(90, 25);
    d.key(Key::ctrl('k'));
    for c in "language".chars() {
        d.key(Key::char(c));
    }
    d.key(Key::plain(KeyKind::Enter));
    let text = d.frame_text();
    assert!(text.contains("✓ English") && text.contains("Español") && text.contains("Português"));
    d.key(Key::plain(KeyKind::Escape));
    assert!(d.frame_text().contains("> Language"));
    d.key(Key::plain(KeyKind::Enter));
    d.key(Key::plain(KeyKind::Down));
    let effects =
        llxprt_chat::chat::keys::handle_key(&mut d.state, &d.registry, Key::plain(KeyKind::Enter));
    assert!(
        matches!(effects.as_slice(),[llxprt_chat::chat::state::Effect::Language(code)] if code=="es")
    );
}

#[test]
fn escape_closes_palette_before_cancelling_the_turn() {
    use llxprt_chat::chat::reducer::{reduce, Action};
    use llxprt_chat::chat::state::Effect;
    let mut d = driver(100, 24);
    reduce(
        &mut d.state,
        &d.registry,
        Action::TurnStarted {
            request_id: "r".into(),
            prompt: "hello".into(),
        },
    );
    d.key(Key::ctrl('k'));
    d.key(Key::plain(KeyKind::Escape));
    assert!(d.state.chat.panel_stack.is_empty());
    d.key(Key::ctrl('c'));
    assert!(!d.state.chat.running.as_ref().unwrap().cancelling);
    assert!(d.frame_text().contains("Esc cancel"));
    d.key(Key::plain(KeyKind::Escape));
    assert!(matches!(d.effects.last(),Some(Effect::CancelTurn{request_id}) if request_id == "r"));
}

#[test]
fn palette_uses_all_available_command_rows() {
    let mut d = driver(90, 60);
    d.key(Key::ctrl('k'));
    let n = llxprt_chat::chat::reducer::palette_actions(&d.registry, "").len();
    for h in [60, 3, n as u16 + 2, 3, 60] {
        d.resize(90, h);
        d.key(Key::plain(KeyKind::End));
        assert!(d.frame_text().contains("> Keyboard shortcuts"));
        assert_eq!(d.state.chat.palette_page, if h == 3 { 1 } else { n });
        d.key(Key::plain(KeyKind::Home));
        assert!(d.frame_text().contains("> New chat"));
    }
}

#[test]
fn double_escape_only_clears_uninterrupted_idle_draft() {
    let mut d = driver(80, 24);
    let esc = Key::plain(KeyKind::Escape);
    d.state.chat.editor.insert("one\ntwo");
    d.key(esc);
    std::thread::sleep(std::time::Duration::from_millis(450));
    d.key(esc);
    assert_eq!(d.state.chat.editor.text, "one\ntwo");
    d.key(Key::char('!'));
    d.key(esc);
    assert_eq!(d.state.chat.editor.text, "one\ntwo!");
    d.key(Key::ctrl('k'));
    d.key(esc);
    d.key(esc);
    assert_eq!(d.state.chat.editor.text, "one\ntwo!");
    let before = d.effects.len();
    d.key(esc);
    assert!(d.state.chat.editor.text.is_empty());
    assert_eq!(d.state.chat.editor.caret, 0);
    assert_eq!(d.effects.len(), before);
}
