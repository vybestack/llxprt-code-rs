//! #454 composer and queue flows: classic paste blocks, recall,
//! capture-bound queueing and auto-drain, driven through the
//! production reducer and driver only.

use llxprt_chat::chat::compose::{insert_paste, ComposerError};
use llxprt_chat::chat::controls::TextEditor;
use llxprt_chat::chat::plugins::{build_app_state, chat_registry};
use llxprt_chat::chat::reducer::{handle_event, reduce, Action, QueueEdit};
use llxprt_chat::chat::state::{Effect, FrozenBinding, QueueStatus};
use llxprt_chat::driver::Driver;
use llxprt_chat::ui::keys::{InputEvent, Key, KeyKind, Mod};

fn state() -> (
    llxprt_chat::chat::state::AppState,
    llxprt_chat::host::registry::Registry,
) {
    let registry = chat_registry().expect("registry");
    (build_app_state(&registry, "glimmer-mi300x"), registry)
}

fn bind(state: &mut llxprt_chat::chat::state::AppState, model: &str) {
    state.chat.binding = FrozenBinding {
        profile: "glimmer-mi300x".into(),
        profile_revision: Some(7),
        connection: Some("local".into()),
        model: Some(model.into()),
        overrides: serde_json::Value::Null,
    };
}

#[test]
fn four_line_paste_collapses_inline_and_expands_once() {
    let (mut s, _r) = state();
    s.chat.editor.insert("Compare ");
    let mut next = 1u32;
    insert_paste(
        &mut s.chat.editor,
        &mut next,
        "one\r\ntwo\rthree\nfour",
        false,
    )
    .expect("paste accepted");
    s.chat.editor.insert(" with this.");
    assert_eq!(
        s.chat.editor.display_text(),
        "Compare [4 lines pasted #1] with this."
    );
    assert_eq!(
        s.chat.editor.expand().expect("expand"),
        "Compare one\ntwo\nthree\nfour with this."
    );
    // Literal marker text typed by the user stays literal and is
    // never substituted by a block body.
    let mut e = TextEditor::new();
    e.insert("[4 lines pasted #1]");
    assert_eq!(e.expand().expect("expand"), "[4 lines pasted #1]");
}

#[test]
fn collapse_thresholds_are_three_four_and_999_1000() {
    let mut next = 1u32;
    let mut e = TextEditor::new();
    insert_paste(&mut e, &mut next, "a\nb\nc", false).unwrap();
    assert!(e.paste_blocks.is_empty(), "3 lines stays literal");
    insert_paste(&mut e, &mut next, &"x".repeat(999), false).unwrap();
    assert!(e.paste_blocks.is_empty(), "999 chars stays literal");
    insert_paste(&mut e, &mut next, &"y".repeat(1000), false).unwrap();
    assert_eq!(e.paste_blocks.len(), 1, "1000 chars collapses");
    assert!(e.display_text().contains("[1000 characters pasted #1]"));
}

#[test]
fn oversized_expansion_is_rejected_but_stays_editable() {
    let mut next = 1u32;
    let mut e = TextEditor::new();
    insert_paste(&mut e, &mut next, &"z".repeat(600_000), false).unwrap();
    match e.expand() {
        Err(ComposerError::Oversized { bytes, cap }) => {
            assert_eq!(cap, 512 * 1024);
            assert!(bytes > cap);
        }
        other => panic!("expected Oversized, got {other:?}"),
    }
    // Editor still holds the draft; nothing was cleared.
    assert!(!e.text.is_empty());
}

#[test]
fn up_on_empty_editor_recalls_last_prompt_ctrl_up_inspects() {
    let (mut s, registry) = state();
    s.chat.last_prompt = Some("previous question".into());
    let _ = handle_event(&mut s, &registry, InputEvent::Key(Key::plain(KeyKind::Up)));
    assert_eq!(s.chat.editor.text, "previous question");
    // Non-empty editor: Up moves the caret, it does not recall.
    let _ = handle_event(&mut s, &registry, InputEvent::Key(Key::plain(KeyKind::Up)));
    assert_eq!(s.chat.editor.text, "previous question");
    // Ctrl+Up opens the recall inspector without touching the draft.
    let _ = handle_event(
        &mut s,
        &registry,
        InputEvent::Key(Key::with_mods(KeyKind::Up, Mod::CTRL)),
    );
    assert!(s.chat.panel_stack.last().is_some());
    assert_eq!(s.chat.editor.text, "previous question");
}

#[test]
fn bracketed_paste_via_driver_becomes_one_block_and_submits_expanded() {
    let mut d = Driver::new(chat_registry().expect("registry"), 80, 24);
    d.paste("l1\nl2\nl3\nl4");
    assert!(
        d.frame_text().contains("[4 lines pasted #1]"),
        "inline marker visible: {}",
        d.frame_text()
    );
    d.key(Key::plain(KeyKind::Enter));
    assert!(
        d.effects.iter().any(
            |e| matches!(e, Effect::DispatchTurn { prompt, .. } if prompt == "l1\nl2\nl3\nl4")
        ),
        "dispatch carries expanded bytes: {:?}",
        d.effects
    );
}

#[test]
fn queue_captures_binding_session_and_branch_at_submit() {
    let (mut s, registry) = state();
    bind(&mut s, "m1");
    s.chat.session_id = Some("chat-1".into());
    s.chat.branch_id = Some("b1".into());
    let _ = reduce(
        &mut s,
        &registry,
        Action::TurnStarted {
            request_id: "r1".into(),
            prompt: "first".into(),
        },
    );
    s.chat.editor.insert("second");
    let effects = reduce(&mut s, &registry, Action::Submit);
    assert!(effects.is_empty(), "no dispatch while running");
    assert_eq!(s.chat.queue.len(), 1);
    let item = &s.chat.queue[0];
    assert_eq!(item.text, "second");
    assert_eq!(item.binding.model.as_deref(), Some("m1"));
    assert_eq!(item.binding.profile_revision, Some(7));
    assert_eq!(item.session.as_deref(), Some("chat-1"));
    assert_eq!(item.branch.as_deref(), Some("b1"));
    assert_eq!(item.status, QueueStatus::Waiting);
    // Changing the live binding afterwards must not move the queued item.
    bind(&mut s, "changed");
    assert_eq!(s.chat.queue[0].binding.model.as_deref(), Some("m1"));
}

#[test]
fn completion_auto_drains_head_with_its_captured_binding() {
    let (mut s, registry) = state();
    bind(&mut s, "m1");
    s.chat.session_id = Some("chat-1".into());
    s.chat.branch_id = Some("b1".into());
    let _ = reduce(
        &mut s,
        &registry,
        Action::TurnStarted {
            request_id: "r1".into(),
            prompt: "first".into(),
        },
    );
    s.chat.editor.insert("second");
    let _ = reduce(&mut s, &registry, Action::Submit);
    bind(&mut s, "changed");
    let effects = reduce(
        &mut s,
        &registry,
        Action::TurnCompleted {
            request_id: "r1".into(),
            summary: "done".into(),
            session_id: Some("chat-1".into()),
            branch_id: Some("b1".into()),
            turn: Some(1),
            attempt: Some(1),
            replayed: false,
        },
    );
    assert!(s.chat.queue.is_empty());
    assert!(
        effects.iter().any(|e| matches!(
            e,
            Effect::DispatchTurn { prompt, binding, session, branch, .. }
                if prompt == "second"
                    && binding.model.as_deref() == Some("m1")
                    && session.as_deref() == Some("chat-1")
                    && branch.as_deref() == Some("b1")
        )),
        "head drains with captured binding: {effects:?}"
    );
}

#[test]
fn paused_queue_does_not_drain_and_failure_pauses_the_queue() {
    let (mut s, registry) = state();
    let _ = reduce(
        &mut s,
        &registry,
        Action::TurnStarted {
            request_id: "r1".into(),
            prompt: "first".into(),
        },
    );
    s.chat.editor.insert("second");
    let _ = reduce(&mut s, &registry, Action::Submit);
    let _ = reduce(&mut s, &registry, Action::QueuePauseToggle);
    let effects = reduce(
        &mut s,
        &registry,
        Action::TurnCompleted {
            request_id: "r1".into(),
            summary: "done".into(),
            session_id: None,
            branch_id: None,
            turn: None,
            attempt: None,
            replayed: false,
        },
    );
    assert!(effects.is_empty(), "paused queue must not dispatch");
    assert_eq!(s.chat.queue.len(), 1);

    // A failure pauses the queue and keeps the prompt editable.
    let _ = reduce(
        &mut s,
        &registry,
        Action::TurnStarted {
            request_id: "r2".into(),
            prompt: "retry me".into(),
        },
    );
    let _ = reduce(
        &mut s,
        &registry,
        Action::TurnFailed {
            request_id: "r2".into(),
            code: "busy".into(),
            message: "session busy".into(),

            exit: 1,
        },
    );
    assert!(s.chat.queue_paused, "failure pauses the queue");
    assert!(s.chat.editor.text.is_empty());
    assert_eq!(s.chat.failed_prompt.as_deref(), Some("retry me"));
}

#[test]
fn failed_turn_keeps_new_draft_and_paste_blocks_recoverable() {
    let (mut s, registry) = state();
    s.chat.session_id = Some("named-session".into());
    s.chat.editor.insert("submitted prompt");
    let _ = reduce(&mut s, &registry, Action::Submit);
    let _ = reduce(
        &mut s,
        &registry,
        Action::TurnStarted {
            request_id: "r1".into(),
            prompt: "submitted prompt".into(),
        },
    );
    let _ = reduce(
        &mut s,
        &registry,
        Action::PlainPaste("unsent paste\\n".into()),
    );
    let before = s.chat.editor.clone();
    let _ = reduce(
        &mut s,
        &registry,
        Action::TurnFailed {
            request_id: "r1".into(),
            code: "busy".into(),
            message: "try later".into(),
            exit: 1,
        },
    );
    assert_eq!(s.chat.editor.text, before.text);
    assert_eq!(s.chat.editor.paste_blocks, before.paste_blocks);
    assert_eq!(s.chat.failed_prompt.as_deref(), Some("submitted prompt"));
    let _ = reduce(&mut s, &registry, Action::RecoverFailedPrompt);
    assert_eq!(s.chat.editor.paste_blocks, before.paste_blocks);
    assert!(s.chat.editor.text.ends_with("submitted prompt"));
}

#[test]
fn queue_picker_moves_and_removes_any_selected_item() {
    let (mut s, registry) = state();
    let _ = reduce(
        &mut s,
        &registry,
        Action::TurnStarted {
            request_id: "r1".into(),
            prompt: "active".into(),
        },
    );
    for text in ["one", "two", "three"] {
        s.chat.editor.insert(text);
        let _ = reduce(&mut s, &registry, Action::Submit);
    }
    let _ = reduce(&mut s, &registry, Action::OpenQueueEdit(QueueEdit::MoveUp));
    let _ = reduce(&mut s, &registry, Action::PickerNext);
    let _ = reduce(&mut s, &registry, Action::PickerNext);
    assert_eq!(
        s.chat.picker.selected_id.as_deref(),
        Some(s.chat.queue[2].id.as_str())
    );
    let _ = reduce(&mut s, &registry, Action::PickerConfirm);
    assert_eq!(
        s.chat
            .queue
            .iter()
            .map(|item| item.text.as_str())
            .collect::<Vec<_>>(),
        ["one", "three", "two"]
    );

    let _ = reduce(&mut s, &registry, Action::OpenQueueEdit(QueueEdit::Remove));
    let _ = reduce(&mut s, &registry, Action::PickerNext);
    let _ = reduce(&mut s, &registry, Action::PickerConfirm);
    assert_eq!(
        s.chat
            .queue
            .iter()
            .map(|item| item.text.as_str())
            .collect::<Vec<_>>(),
        ["one", "two"]
    );
}
#[test]
fn queue_move_remove_and_clear_preserve_captured_text() {
    let (mut s, registry) = state();
    let _ = reduce(
        &mut s,
        &registry,
        Action::TurnStarted {
            request_id: "r1".into(),
            prompt: "first".into(),
        },
    );
    for text in ["one", "two", "three"] {
        s.chat.editor.insert(text);
        let _ = reduce(&mut s, &registry, Action::Submit);
    }
    assert_eq!(s.chat.queue.len(), 3);
    let _ = reduce(&mut s, &registry, Action::QueueMoveUp(2));
    assert_eq!(s.chat.queue[1].text, "three");
    assert_eq!(s.chat.queue[2].text, "two");
    let _ = reduce(&mut s, &registry, Action::QueueRemove(0));
    assert_eq!(s.chat.queue.len(), 2);
    assert_eq!(s.chat.queue[0].text, "three");
    let _ = reduce(&mut s, &registry, Action::QueueClear);
    assert!(s.chat.queue.is_empty());
}

#[test]
fn queue_full_keeps_the_draft() {
    let (mut s, registry) = state();
    let _ = reduce(
        &mut s,
        &registry,
        Action::TurnStarted {
            request_id: "r1".into(),
            prompt: "first".into(),
        },
    );
    for _ in 0..8 {
        s.chat.editor.insert("q");
        let _ = reduce(&mut s, &registry, Action::Submit);
    }
    assert_eq!(s.chat.queue.len(), 8);
    s.chat.editor.insert("ninth");
    let _ = reduce(&mut s, &registry, Action::Submit);
    assert_eq!(s.chat.queue.len(), 8, "ninth item refused");
    assert_eq!(s.chat.editor.text, "ninth", "draft kept when queue is full");
}

#[test]
fn queued_followups_advance_on_success_even_across_pause() {
    for count in [1, 2] {
        let (mut s, registry) = state();
        bind(&mut s, "original");
        s.chat.session_id = Some("chat".into());
        s.chat.branch_id = Some("b1".into());
        let mut id = String::from("active");
        for index in 0..count {
            reduce(
                &mut s,
                &registry,
                Action::TurnStarted {
                    request_id: id.clone(),
                    prompt: "busy".into(),
                },
            );
            if index == 0 {
                for i in 0..count {
                    s.chat.editor.insert(&format!("follow{i}"));
                    reduce(&mut s, &registry, Action::Submit);
                }
                bind(&mut s, "changed");
            }
            if count == 2 {
                reduce(&mut s, &registry, Action::QueuePauseToggle);
            }
            let tip = format!("b{}", index + 2);
            let mut effects = reduce(
                &mut s,
                &registry,
                Action::TurnCompleted {
                    request_id: id.clone(),
                    summary: "answer".into(),
                    session_id: Some("chat".into()),
                    branch_id: Some(tip.clone()),
                    turn: Some(index + 2),
                    attempt: Some(1),
                    replayed: false,
                },
            );
            if count == 2 {
                assert!(!effects
                    .iter()
                    .any(|e| matches!(e, Effect::DispatchTurn { .. })));
                effects = reduce(&mut s, &registry, Action::QueuePauseToggle);
            }
            let Some(Effect::DispatchTurn {
                branch,
                session,
                request_id,
                prompt,
                binding,
                ..
            }) = effects
                .iter()
                .find(|e| matches!(e, Effect::DispatchTurn { .. }))
            else {
                panic!("no dispatch")
            };
            assert_eq!(branch.as_ref(), Some(&tip));
            assert_eq!(session.as_deref(), Some("chat"));
            assert_eq!(prompt, &format!("follow{index}"));
            assert_eq!(binding.model.as_deref(), Some("original"));
            id = request_id.clone();
        }
        assert!(s.chat.queue.is_empty());
    }
}
#[test]
fn editor_cluster_word_wrap_and_goal_after_resize() {
    let mut e = TextEditor::new();
    e.insert("a\u{301}界");
    e.left();
    e.left();
    assert_eq!(e.caret, 0);
    e.right();
    assert_eq!(e.caret, 3);
    let mut e = TextEditor::new();
    e.insert("one two three");
    assert_eq!(e.wrapped_lines(6)[0].0, "one ");
    assert_eq!(e.wrapped_lines(20).len(), 1);
    e.vertical(6, false);
    assert_eq!(e.caret_position(6).1, 1);
    let mut e = TextEditor::new();
    e.insert("abcd\nx\n1234");
    e.up();
    assert_eq!(e.caret, 6);
    e.up();
    assert_eq!(e.caret, 4);
    e.down();
    e.down();
    assert_eq!(e.caret, e.text.len());
}
#[test]
fn history_returns_to_mid_paste_draft_while_running() {
    let (mut s, r) = state();
    bind(&mut s, "demo");
    reduce(
        &mut s,
        &r,
        Action::TurnStarted {
            request_id: "r".into(),
            prompt: "busy".into(),
        },
    );
    for prompt in ["one", "two"] {
        s.chat.editor.insert(prompt);
        reduce(&mut s, &r, Action::Submit);
    }
    let mut id = 1;
    insert_paste(&mut s.chat.editor, &mut id, "a\nb\nc\nd", false).unwrap();
    s.chat.editor.insert("end");
    s.chat.editor.left();
    let caret = s.chat.editor.caret;
    for (key, expected) in [
        ('p', "two"),
        ('p', "one"),
        ('p', "one"),
        ('n', "two"),
        ('n', "a\nb\nc\ndend"),
        ('n', "a\nb\nc\ndend"),
    ] {
        assert!(handle_event(
            &mut s,
            &r,
            InputEvent::Key(Key::with_mods(KeyKind::Char(key), Mod::ALT))
        )
        .is_empty());
        assert_eq!(s.chat.editor.expand().unwrap(), expected);
    }
    assert_eq!(s.chat.editor.caret, caret);
    assert_eq!(s.chat.editor.paste_blocks.len(), 1);
    assert_eq!(s.chat.queue.len(), 2);
    assert!(s.chat.running.is_some());
}
