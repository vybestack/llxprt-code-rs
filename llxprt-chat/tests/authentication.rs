use llxprt_chat::chat::plugins::{build_app_state, chat_registry};
use llxprt_chat::chat::reducer::{reduce, Action};
use llxprt_chat::chat::state::Effect;

#[test]
fn authentication_picker_checks_saved_connection_without_exposing_secrets() {
    let registry = chat_registry().expect("registry");
    assert!(registry.action("authentication").is_some());
    let mut state = build_app_state(&registry, "offline");
    state.chat.editor.insert("unsent draft");
    let _ = reduce(&mut state, &registry, Action::OpenPalette);
    state.chat.palette_query = "authentication".into();
    let selected = llxprt_chat::chat::reducer::palette_actions(&registry, "authentication")
        .iter()
        .position(|action| action.id == "authentication")
        .expect("authentication action");
    let effects = reduce(&mut state, &registry, Action::ActivatePalette(selected));
    assert!(matches!(
        effects.as_slice(),
        [Effect::LoadAuthentication { .. }]
    ));
    assert_eq!(state.chat.editor.text, "unsent draft");

    let generation = state.chat.picker_generation;
    let _ = reduce(
        &mut state,
        &registry,
        Action::AuthenticationConnectionsLoaded {
            generation,
            result: Ok(vec![llxprt_chat::chat::providers::ConnectionRow {
                id: "safe-id".into(),
                name: "safe name".into(),
                implementation: "openai-compatible".into(),
                api: "chat".into(),
                endpoint: "https://must-not-render.invalid/secret-path".into(),
                revision: 4,
                auth_kind: Some("named-key".into()),
                auth_ref: Some("must-not-render".into()),
            }]),
        },
    );
    assert!(!state.chat.picker.rows[0].label.contains("must-not-render"));
    assert!(!state.chat.picker.rows[0].hint.contains("https://"));
    let effects = reduce(&mut state, &registry, Action::PickerConfirm);
    assert!(
        matches!(effects.as_slice(), [Effect::CheckAuthentication { id, revision: 4, .. }] if id == "safe-id")
    );
    assert_eq!(state.chat.editor.text, "unsent draft");

    let _ = reduce(
        &mut state,
        &registry,
        Action::AuthenticationStatusLoaded {
            generation,
            id: "safe-id".into(),
            revision: 4,
            result: Ok(llxprt_chat::chat::providers::AuthenticationStatus {
                kind: "named-key".into(),
                credential_present: Some(true),
            }),
        },
    );
    assert!(state.chat.picker.rows[0]
        .label
        .contains("credential present"));
    assert!(state.chat.picker.rows[0].label.contains("not verified"));
    assert_eq!(state.chat.editor.text, "unsent draft");

    let _ = reduce(&mut state, &registry, Action::ClosePanel);
    let _ = reduce(&mut state, &registry, Action::OpenAuthenticationPicker);
    let _ = reduce(
        &mut state,
        &registry,
        Action::AuthenticationStatusLoaded {
            generation,
            id: "safe-id".into(),
            revision: 4,
            result: Ok(llxprt_chat::chat::providers::AuthenticationStatus {
                kind: "named-key".into(),
                credential_present: Some(true),
            }),
        },
    );
    assert!(
        state.chat.picker.rows.is_empty(),
        "stale generation is ignored"
    );
    assert_eq!(state.chat.editor.text, "unsent draft");
}

#[test]
fn cancelling_status_picker_rejects_late_worker_reply() {
    let registry = chat_registry().expect("registry");
    let mut state = build_app_state(&registry, "offline");
    state.chat.editor.insert("draft stays");
    let _ = reduce(&mut state, &registry, Action::OpenAuthenticationPicker);
    let generation = state.chat.picker_generation;
    let _ = reduce(
        &mut state,
        &registry,
        Action::AuthenticationConnectionsLoaded {
            generation,
            result: Ok(vec![llxprt_chat::chat::providers::ConnectionRow {
                id: "saved-id".into(),
                name: "saved name".into(),
                implementation: "openai-compatible".into(),
                api: "chat".into(),
                endpoint: "https://private.invalid".into(),
                revision: 6,
                auth_kind: Some("named-key".into()),
                auth_ref: Some("private-ref".into()),
            }]),
        },
    );
    let _ = reduce(&mut state, &registry, Action::PickerConfirm);
    let _ = reduce(&mut state, &registry, Action::ClosePanel);
    let _ = reduce(
        &mut state,
        &registry,
        Action::AuthenticationStatusLoaded {
            generation,
            id: "saved-id".into(),
            revision: 6,
            result: Ok(llxprt_chat::chat::providers::AuthenticationStatus {
                kind: "named-key".into(),
                credential_present: Some(true),
            }),
        },
    );
    assert_eq!(state.chat.picker.rows[0].label, "saved name");
    assert_eq!(state.chat.editor.text, "draft stays");
}

#[test]
fn empty_and_error_connection_reads_are_visible_without_losing_the_draft() {
    let registry = chat_registry().expect("registry");
    let mut state = build_app_state(&registry, "offline");
    state.chat.editor.insert("draft survives");
    let _ = reduce(&mut state, &registry, Action::OpenAuthenticationPicker);
    let generation = state.chat.picker_generation;
    let _ = reduce(
        &mut state,
        &registry,
        Action::AuthenticationConnectionsLoaded {
            generation,
            result: Ok(Vec::new()),
        },
    );
    assert!(state.chat.authentication_connections.is_empty());
    if cfg!(target_os = "macos") {
        assert!(state.chat.picker.error.is_none());
        assert_eq!(state.chat.picker.rows.len(), 1);
        assert_eq!(state.chat.picker.rows[0].label, "Sign in to Codex");
    } else {
        assert_eq!(
            state.chat.picker.error.as_deref(),
            Some("No saved connections")
        );
        assert!(state.chat.picker.rows.is_empty());
    }
    assert_eq!(state.chat.editor.text, "draft survives");

    let _ = reduce(&mut state, &registry, Action::OpenAuthenticationPicker);
    let generation = state.chat.picker_generation;
    let _ = reduce(
        &mut state,
        &registry,
        Action::AuthenticationConnectionsLoaded {
            generation,
            result: Err("Saved connections unavailable (worker error).".into()),
        },
    );
    assert_eq!(
        state.chat.picker.error.as_deref(),
        Some("Saved connections unavailable (worker error).")
    );
    assert_eq!(state.chat.editor.text, "draft survives");
}

#[test]
fn local_oauth_sign_in_requests_only_instructions_and_recovers_from_errors() {
    let registry = chat_registry().expect("registry");
    let mut state = build_app_state(&registry, "offline");
    let _ = reduce(&mut state, &registry, Action::OpenAuthenticationPicker);
    let generation = state.chat.picker_generation;
    let _ = reduce(
        &mut state,
        &registry,
        Action::AuthenticationConnectionsLoaded {
            generation,
            result: Ok(vec![llxprt_chat::chat::providers::ConnectionRow {
                id: "oauth-id".into(),
                name: "oauth".into(),
                implementation: "codex".into(),
                api: "responses".into(),
                endpoint: "https://endpoint.invalid".into(),
                revision: 2,
                auth_kind: Some("local-oauth".into()),
                auth_ref: None,
            }]),
        },
    );
    let effects = reduce(&mut state, &registry, Action::PickerConfirm);
    assert!(
        matches!(effects.as_slice(), [Effect::CheckAuthentication { kind, .. }] if kind == "local-oauth")
    );
    let _ = reduce(
        &mut state,
        &registry,
        Action::AuthenticationStatusLoaded {
            generation,
            id: "oauth-id".into(),
            revision: 2,
            result: Ok(llxprt_chat::chat::providers::AuthenticationStatus {
                kind: "local-oauth".into(),
                credential_present: None,
            }),
        },
    );
    assert!(state.chat.picker.rows[0]
        .label
        .contains("credential status unknown"));
    let _ = reduce(&mut state, &registry, Action::PickerNext);
    let effects = reduce(&mut state, &registry, Action::PickerConfirm);
    assert!(
        matches!(effects.as_slice(), [Effect::LoadAuthLoginInstructions { id, .. }] if id == "oauth-id")
    );
    assert_eq!(
        state.chat.picker.load,
        llxprt_chat::chat::controls::LoadState::Loading
    );
    let _ = reduce(
        &mut state,
        &registry,
        Action::AuthLoginInstructionsLoaded {
            generation,
            id: "oauth-id".into(),
            revision: 1,
            result: Ok("stale instructions".into()),
        },
    );
    assert_eq!(
        state.chat.picker.load,
        llxprt_chat::chat::controls::LoadState::Loading,
        "stale revision cannot complete the sign-in request"
    );
    let _ = reduce(
        &mut state,
        &registry,
        Action::AuthLoginInstructionsLoaded {
            generation,
            id: "oauth-id".into(),
            revision: 2,
            result: Ok("Run worker with --localoauth --oauth-login".into()),
        },
    );
    assert_eq!(
        state.chat.picker.load,
        llxprt_chat::chat::controls::LoadState::Ready
    );
    assert_eq!(state.chat.picker.rows.len(), 2);
    assert!(state.chat.picker.error.is_none());
    let instructions = state
        .chat
        .picker
        .rows
        .iter()
        .map(|row| row.label.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    assert!(instructions.contains("--localoauth --oauth-login"));

    let _ = reduce(&mut state, &registry, Action::PickerConfirm);
    let _ = reduce(
        &mut state,
        &registry,
        Action::AuthLoginInstructionsLoaded {
            generation,
            id: "oauth-id".into(),
            revision: 2,
            result: Ok("Run worker with --localoauth --oauth-login".into()),
        },
    );
    assert_eq!(
        state.chat.picker.rows.len(),
        2,
        "repeats replace panel text"
    );
}

#[test]
fn auth_status_label_distinguishes_credential_presence_from_verification() {
    let status = llxprt_chat::chat::providers::AuthenticationStatus {
        kind: "named-key".into(),
        credential_present: Some(true),
    };
    let label = status.label();
    assert!(label.contains("named-key"));
    assert!(label.contains("credential present"));
    assert!(label.contains("not verified"));
}
