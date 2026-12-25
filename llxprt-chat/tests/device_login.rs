use llxprt_chat::chat::device::{DeviceCode, Phase};
use llxprt_chat::chat::plugins::{build_app_state, chat_registry};
use llxprt_chat::chat::providers::{AuthenticationStatus, ConnectionRow};
use llxprt_chat::chat::reducer::{reduce, Action};
use llxprt_chat::chat::state::Effect;

#[cfg(target_os = "macos")]
#[test]
fn default_login_uses_keychain_and_leaves_the_draft_unsent() {
    let registry = chat_registry().unwrap();
    let mut state = build_app_state(&registry, "codex");
    state.chat.editor.insert("keep this draft");
    reduce(&mut state, &registry, Action::OpenAuthenticationPicker);
    let generation = state.chat.picker_generation;
    reduce(
        &mut state,
        &registry,
        Action::AuthenticationConnectionsLoaded {
            generation,
            result: Ok(vec![]),
        },
    );
    assert!(reduce(&mut state, &registry, Action::PickerConfirm).is_empty());
    assert_eq!(
        state.chat.picker.selected_id.as_deref(),
        Some("device:cancel")
    );
    assert!(state.chat.picker.rows[0].label.contains("Keychain"));
    reduce(&mut state, &registry, Action::PickerNext);
    assert_eq!(
        reduce(&mut state, &registry, Action::PickerConfirm),
        [Effect::StartDeviceLogin { generation }]
    );
    let effects = reduce(
        &mut state,
        &registry,
        Action::DeviceFinished {
            generation,
            result: Ok(()),
        },
    );
    assert_eq!(effects, [Effect::RestoreFocus]);
    assert_eq!(state.chat.editor.text, "keep this draft");
    assert!(state.chat.notice.as_deref().unwrap().contains("Keychain"));
    assert!(!state.chat.localoauth);
    assert!(state.chat.panel_stack.is_empty());
}

#[test]
fn saved_connection_must_still_match_when_consent_is_given() {
    let registry = chat_registry().unwrap();
    let mut state = build_app_state(&registry, "luna");
    state.chat.localoauth = true;
    let mut act = |action| reduce(&mut state, &registry, action);
    let effects = act(Action::OpenAuthenticationPicker);
    let [Effect::LoadAuthentication { generation }] = effects.as_slice() else {
        panic!()
    };
    let generation = *generation;
    act(Action::AuthenticationConnectionsLoaded {
        generation,
        result: Ok(vec![ConnectionRow {
            id: "saved".into(),
            name: "saved".into(),
            implementation: "codex".into(),
            api: "responses".into(),
            endpoint: "https://example.invalid".into(),
            revision: 3,
            auth_kind: Some("local-oauth".into()),
            auth_ref: None,
        }]),
    });
    act(Action::PickerConfirm);
    act(Action::AuthenticationStatusLoaded {
        generation,
        id: "saved".into(),
        revision: 3,
        result: Ok(AuthenticationStatus {
            kind: "local-oauth".into(),
            credential_present: Some(false),
        }),
    });
    act(Action::PickerNext);
    act(Action::PickerNext);
    assert!(act(Action::PickerConfirm).is_empty());
    act(Action::PickerNext);
    assert_eq!(
        act(Action::PickerConfirm),
        [Effect::LoadAuthLoginInstructions {
            generation,
            id: "saved".into(),
            revision: 3
        }]
    );
    let reply = |revision, result| Action::AuthLoginInstructionsLoaded {
        generation,
        id: "saved".into(),
        revision,
        result,
    };
    assert!(act(reply(2, Ok("stale".into()))).is_empty());
    assert!(act(reply(3, Err("stale_revision".into()))).is_empty());
    assert!(act(reply(3, Ok("late".into()))).is_empty());
    assert!(matches!(state.chat.device, Phase::Idle));
    assert!(state.chat.picker.rows[0].label.contains("Cannot verify"));
}

#[test]
fn device_code_does_not_survive_chat_switch_or_appear_in_debug_output() {
    let registry = chat_registry().unwrap();
    let mut state = build_app_state(&registry, "luna");
    state.chat.localoauth = true;
    state.chat.session_id = Some("first".into());
    let mut act = |action| reduce(&mut state, &registry, action);
    let effects = act(Action::OpenAuthenticationPicker);
    let [Effect::LoadAuthentication { generation }] = effects.as_slice() else {
        panic!()
    };
    let generation = *generation;
    act(Action::AuthenticationConnectionsLoaded {
        generation,
        result: Ok(vec![]),
    });
    act(Action::PickerConfirm);
    act(Action::PickerNext);
    act(Action::PickerConfirm);
    let action = Action::DeviceReady {
        generation,
        code: DeviceCode("synthetic-only".into()),
    };
    assert!(!format!("{action:?}").contains("synthetic-only"));
    act(action);
    assert!(matches!(state.chat.device, Phase::Waiting(Some(_))));
    assert!(!format!("{:?}", state.chat).contains("synthetic-only"));
    reduce(&mut state, &registry, Action::NewChat);
    assert!(matches!(state.chat.device, Phase::Idle));
    assert!(state.chat.panel_stack.is_empty());
    assert!(reduce(
        &mut state,
        &registry,
        Action::DeviceFinished {
            generation,
            result: Ok(())
        }
    )
    .is_empty());
    assert!(state.chat.notice.is_none());
}

#[test]
fn empty_local_store_offers_cancel_first_and_rejects_late_completion() {
    let registry = chat_registry().unwrap();
    let mut state = build_app_state(&registry, "luna");
    state.chat.localoauth = true;
    state.chat.editor.insert("draft");
    state.chat.editor.left();
    let caret = state.chat.editor.caret;
    let _ = reduce(&mut state, &registry, Action::OpenAuthenticationPicker);
    let generation = state.chat.picker_generation;
    let loaded = Action::AuthenticationConnectionsLoaded {
        generation,
        result: Ok(vec![]),
    };
    assert!(reduce(&mut state, &registry, loaded).is_empty());
    assert_eq!(state.chat.picker.rows[0].label, "Sign in to Codex");
    assert!(reduce(&mut state, &registry, Action::PickerConfirm).is_empty());
    assert_eq!(
        state.chat.picker.selected_id.as_deref(),
        Some("device:cancel")
    );
    let _ = reduce(&mut state, &registry, Action::PickerNext);
    let effects = reduce(&mut state, &registry, Action::PickerConfirm);
    assert_eq!(effects, [Effect::StartDeviceLogin { generation }]);
    assert!(reduce(&mut state, &registry, Action::PickerConfirm).is_empty());
    let _ = reduce(&mut state, &registry, Action::ClosePanel);
    assert_eq!(state.chat.editor.text, "draft");
    assert_eq!(state.chat.editor.caret, caret);
    let _ = reduce(&mut state, &registry, Action::OpenAuthenticationPicker);
    let late = Action::DeviceFinished {
        generation,
        result: Ok(()),
    };
    assert!(reduce(&mut state, &registry, late).is_empty());
    assert_eq!(state.chat.panel_stack.len(), 1);
    assert!(state.chat.notice.is_none());
}
