//! #451 chat-side history behavior: preferences round-trip, named-chat
//! switching restores per-chat state, and field paging with anchors.
//! Reducer-level tests drive the production `reduce` entry point;
//! store tests drive the real file-backed preference store.

use llxprt_chat::chat::plugins::chat_registry;
use llxprt_chat::chat::reducer::{handle_key, reduce, Action};
use llxprt_chat::chat::state::Effect;
use llxprt_chat::history::{prefs, ChatStore};
use llxprt_chat::ui::keys::{Key, KeyKind, Mod};

fn key(kind: KeyKind) -> Key {
    Key {
        kind,
        mods: Mod::NONE,
    }
}

fn registry() -> llxprt_chat::host::registry::Registry {
    chat_registry().expect("registry")
}

#[test]
fn preferences_store_round_trips_and_conflicts_on_stale_revision() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = ChatStore::new(dir.path().to_path_buf());
    let prefs = prefs::Prefs {
        labels: std::collections::BTreeMap::from([("chat-1".to_string(), "Alpha".to_string())]),
        hide_emoji: true,
        language: "pt".into(),
        theme: "greenscreen".to_string(),
        field_order: vec!["disk".to_string(), "branch".to_string()],
    };
    let revision = store.write(prefs.clone(), 0).expect("first write");
    assert_eq!(revision, 1);
    let (loaded, revision) = store.read().expect("read");
    assert_eq!(loaded, prefs);
    assert_eq!(revision, 1);
    let stale = store.write(prefs.clone(), 0);
    assert!(matches!(
        stale,
        Err(llxprt_chat::history::StoreError::StaleRevision)
    ));
    let next = store.write(prefs, 1).expect("second write");
    assert_eq!(next, 2);
}

#[test]
fn preferences_store_rejects_symlink_and_empty_store_reads_as_defaults() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = ChatStore::new(dir.path().to_path_buf());
    let (loaded, revision) = store.read().expect("empty read");
    assert_eq!(loaded, prefs::Prefs::default());
    assert_eq!(revision, 0);

    let link = dir.path().join("prefs.json");
    std::fs::write(dir.path().join("real.json"), b"{}").expect("real file");
    std::os::unix::fs::symlink(dir.path().join("real.json"), &link).expect("symlink");
    let err = store.read().expect_err("symlink rejected");
    assert!(matches!(err, llxprt_chat::history::StoreError::Symlink));
}

#[test]
fn switching_named_chats_restores_draft_caret_and_anchor() {
    let reg = registry();
    let mut state = llxprt_chat::chat::plugins::build_app_state(&reg, "demo");
    state.chat.editor.insert("draft-one");
    state.chat.editor.left();
    state.chat.session_id = Some("chat-1".to_string());
    state.chat.branch_id = Some("b1".to_string());
    let anchor = llxprt_chat::reader::view::Anchor {
        key: llxprt_chat::reader::doc::BlockKey {
            branch: "b1".to_string(),
            round: 0,
            field: llxprt_chat::reader::doc::Field::Assistant,
            call: None,
        },
        byte: 42,
        header: false,
        cursor: None,
    };
    state.chat.reader.view.anchor = Some(anchor.clone());
    let _ = reduce(
        &mut state,
        &reg,
        Action::SwitchChat {
            session_id: "chat-2".to_string(),
            branch_id: None,
            label: None,
        },
    );
    assert_eq!(state.chat.session_id.as_deref(), Some("chat-2"));
    assert_eq!(state.chat.editor.text, "");
    assert_eq!(state.chat.reader.view.anchor, None);
    let _ = reduce(
        &mut state,
        &reg,
        Action::SwitchChat {
            session_id: "chat-1".to_string(),
            branch_id: Some("b1".to_string()),
            label: Some("Alpha".to_string()),
        },
    );
    assert_eq!(state.chat.editor.text, "draft-one");
    assert_eq!(state.chat.editor.caret, 8);
    assert_eq!(state.chat.reader.view.anchor, Some(anchor));
    assert_eq!(state.chat.chat_label.as_deref(), Some("Alpha"));
}

#[test]
fn new_chat_copies_settings_without_draft_history_or_queue() {
    let reg = registry();
    let mut state = llxprt_chat::chat::plugins::build_app_state(&reg, "demo");
    state.chat.editor.insert("unsent");
    state.chat.queue.push(llxprt_chat::chat::state::QueuedItem {
        id: "q1".to_string(),
        text: "queued".to_string(),
        frozen_profile: "demo".to_string(),
        binding: llxprt_chat::chat::state::FrozenBinding {
            profile: "demo".into(),
            profile_revision: None,
            connection: None,
            model: None,
            overrides: serde_json::Value::Null,
        },
        session: None,
        branch: None,
        lineage: "After:running".into(),
        status: Default::default(),
        tools: llxprt_chat::bridge::ToolsPolicy::None,
    });
    let _ = reduce(&mut state, &reg, Action::NewChat);
    assert_eq!(state.chat.editor.text, "");
    assert!(state.chat.queue.is_empty());
    let fresh = state.chat.session_id.as_deref().expect("new chat session");
    assert_ne!(fresh, "");
    assert_eq!(state.profile, "demo");
}

#[test]
fn picker_confirm_switches_to_selected_named_chat() {
    let reg = registry();
    let mut state = llxprt_chat::chat::plugins::build_app_state(&reg, "demo");
    let effects = reduce(&mut state, &reg, Action::OpenSessionsPicker);
    assert_eq!(effects.len(), 1);
    match &effects[0] {
        Effect::LoadSessions { generation } => assert_eq!(*generation, 1),
        other => panic!("expected LoadSessions, got {other:?}"),
    }
    let rows = vec![
        llxprt_chat::chat::controls::Row {
            id: "chat-1".to_string(),
            label: "Alpha".to_string(),
            hint: "chat-1".to_string(),
            enabled: true,
        },
        llxprt_chat::chat::controls::Row {
            id: "chat-2".to_string(),
            label: "Beta".to_string(),
            hint: "chat-2".to_string(),
            enabled: true,
        },
    ];
    let _ = reduce(
        &mut state,
        &reg,
        Action::CompletePicker {
            generation: 1,
            rows,
        },
    );
    handle_key(&mut state, &reg, key(KeyKind::Down));
    let _ = reduce(&mut state, &reg, Action::PickerConfirm);
    let _ = reduce(&mut state, &reg, Action::ConfirmYes);
    assert_eq!(state.chat.session_id.as_deref(), Some("chat-2"));
}

#[test]
fn stale_picker_completion_is_dropped() {
    let reg = registry();
    let mut state = llxprt_chat::chat::plugins::build_app_state(&reg, "demo");
    let _ = reduce(&mut state, &reg, Action::OpenSessionsPicker);
    let _ = reduce(&mut state, &reg, Action::ClosePanel);
    let _ = reduce(&mut state, &reg, Action::OpenSessionsPicker);
    // Generation is now 2; a completion stamped 1 must not populate.
    let _ = reduce(
        &mut state,
        &reg,
        Action::CompletePicker {
            generation: 1,
            rows: vec![llxprt_chat::chat::controls::Row {
                id: "stale".to_string(),
                label: "Stale".to_string(),
                hint: String::new(),
                enabled: true,
            }],
        },
    );

    assert!(state.chat.picker.rows.is_empty());
}

#[test]
fn cancelling_session_switch_keeps_draft_and_pasted_block() {
    let reg = registry();
    let mut state = llxprt_chat::chat::plugins::build_app_state(&reg, "demo");
    state.chat.session_id = Some("named".into());
    state.chat.editor.insert("keep this draft");
    let mut next_paste = 1;
    llxprt_chat::chat::compose::insert_paste(
        &mut state.chat.editor,
        &mut next_paste,
        "one\ntwo\nthree\nfour\n",
        false,
    )
    .expect("paste fits");
    let before = state.chat.editor.clone();
    let _ = reduce(&mut state, &reg, Action::OpenSessionsPicker);
    let _ = reduce(
        &mut state,
        &reg,
        Action::CompletePicker {
            generation: 1,
            rows: vec![llxprt_chat::chat::controls::Row {
                id: "other".into(),
                label: "other".into(),
                hint: "b1|".into(),
                enabled: true,
            }],
        },
    );
    let _ = reduce(&mut state, &reg, Action::PickerConfirm);
    let _ = reduce(&mut state, &reg, Action::ConfirmNo);
    assert_eq!(state.chat.session_id.as_deref(), Some("named"));
    assert_eq!(state.chat.editor.text, before.text);
    assert_eq!(state.chat.editor.paste_blocks, before.paste_blocks);
}
