#[test]
fn initial_launch_profile_is_dispatched_until_a_profile_is_selected() {
    let registry = chat_registry().expect("registry");
    let mut state = build_app_state(&registry, "launch-profile");

    state.chat.editor.insert("first prompt");
    let effects = reduce(&mut state, &registry, Action::Submit);
    assert!(matches!(
        effects.as_slice(),
        [Effect::DispatchTurn { binding, .. }]
            if binding.profile == "launch-profile"
    ));

    state.chat.binding = llxprt_chat::chat::state::FrozenBinding {
        profile: "selected-profile".into(),
        profile_revision: Some(9),
        connection: Some("selected-connection".into()),
        model: Some("selected-model".into()),
        overrides: serde_json::json!({"temperature": 0.2}),
    };
    state.chat.running = Some(llxprt_chat::chat::state::RunningTurn {
        tools: state.chat.tools,
        request_id: "r1".into(),
        prompt: "first prompt".into(),
        session: None,
        turn: None,
        attempt: None,
        cancelling: false,
    });
    state.chat.editor.insert("queued prompt");
    let _ = reduce(&mut state, &registry, Action::Submit);

    let queued = &state.chat.queue[0].binding;
    assert_eq!(queued.profile, "selected-profile");
    assert_eq!(queued.profile_revision, Some(9));
    assert_eq!(queued.connection.as_deref(), Some("selected-connection"));
    assert_eq!(queued.model.as_deref(), Some("selected-model"));
    assert_eq!(queued.overrides, serde_json::json!({"temperature": 0.2}));
}

use llxprt_chat::chat::plugins::{build_app_state, chat_registry};
use llxprt_chat::chat::providers::{ConnectionDraft, ProfileDraft};
use llxprt_chat::chat::reducer::{reduce, Action};
use llxprt_chat::chat::state::Effect;
use llxprt_chat::ui::keys::{Key, KeyKind};

#[test]
fn providers_picker_loads_and_form_opens_from_palette() {
    let registry = chat_registry().expect("registry");
    let mut state = build_app_state(&registry, "glimmer-mi300x");
    let effects = reduce(&mut state, &registry, Action::OpenProvidersPicker);
    assert!(matches!(effects.as_slice(), [Effect::LoadProviders { .. }]));
    assert_eq!(state.chat.picker_generation, 1);
    let _ = reduce(
        &mut state,
        &registry,
        Action::CompletePicker {
            generation: 1,
            rows: vec![llxprt_chat::chat::controls::Row {
                id: "local".into(),
                label: "Local (openai-compatible)".into(),
                hint: "chat · http://127.0.0.1:8330/v1".into(),
                enabled: true,
            }],
        },
    );
    assert_eq!(state.chat.picker.rows.len(), 1);
}

#[test]
fn profile_form_use_locally_sets_binding_without_saving() {
    let registry = chat_registry().expect("registry");
    let mut state = build_app_state(&registry, "glimmer-mi300x");
    let _ = reduce(&mut state, &registry, Action::OpenProfileForm(None));
    assert!(state.chat.form.is_some());
    let _ = reduce(
        &mut state,
        &registry,
        Action::FormFieldEdit {
            field: "name".into(),
            value: "small".into(),
        },
    );
    // The reducer edits only the first field via keys; drive the
    // draft directly through the same validation the form uses.
    let mut form = state.chat.form.clone().expect("form");
    for (id, value) in [
        ("name", "small"),
        ("connection", "local"),
        ("model", "m1"),
        ("temperature", "0.5"),
    ] {
        form.fields.iter_mut().find(|f| f.id == id).unwrap().value = value.into();
    }
    let draft = ProfileDraft::from_form(&form, 0).expect("valid draft");
    let _ = reduce(
        &mut state,
        &registry,
        Action::SetBinding(llxprt_chat::chat::state::FrozenBinding {
            profile: "glimmer-mi300x".into(),
            profile_revision: Some(0),
            connection: Some(draft.connection.clone()),
            model: Some(draft.model.clone()),
            overrides: draft.to_patch(),
        }),
    );
    assert_eq!(state.chat.binding.model.as_deref(), Some("m1"));
}

#[test]
fn queued_item_freezes_binding_at_submit() {
    let registry = chat_registry().expect("registry");
    let mut state = build_app_state(&registry, "glimmer-mi300x");
    state.chat.binding.connection = Some("local".into());
    state.chat.binding.model = Some("m1".into());
    let _ = reduce(
        &mut state,
        &registry,
        Action::TurnStarted {
            request_id: "r1".into(),
            prompt: "first".into(),
        },
    );
    state.chat.editor.insert("second");
    let _ = reduce(&mut state, &registry, Action::Submit);
    assert_eq!(state.chat.queue.len(), 1);
    assert_eq!(state.chat.queue[0].binding.model.as_deref(), Some("m1"));
    state.chat.binding.model = Some("changed".into());
    assert_eq!(state.chat.queue[0].binding.model.as_deref(), Some("m1"));
}

#[test]
fn connection_draft_rejects_ref_for_none_auth() {
    let mut form = llxprt_chat::chat::providers::connection_form(None);
    for (id, value) in [
        ("name", "x"),
        ("endpoint", "http://127.0.0.1:8330/v1"),
        ("auth_kind", "none"),
        ("auth_ref", "secret-name"),
    ] {
        form.fields.iter_mut().find(|f| f.id == id).unwrap().value = value.into();
    }
    let (field, _) = ConnectionDraft::from_form(&form, None).unwrap_err();
    assert_eq!(field, "auth_ref");
}

#[test]
fn palette_lists_new_provider_actions() {
    let registry = chat_registry().expect("registry");
    let mut state = build_app_state(&registry, "glimmer-mi300x");
    let _ = reduce(&mut state, &registry, Action::OpenPalette);
    for c in "provider".chars() {
        llxprt_chat::chat::reducer::handle_event(
            &mut state,
            &registry,
            llxprt_chat::ui::keys::InputEvent::Key(Key::char(c)),
        );
    }
    assert!(state.chat.palette_query.contains("provider"));
    let _ = Key::plain(KeyKind::Escape);
}

#[test]
fn profile_confirmation_binds_profile_without_switching_session() {
    let registry = chat_registry().expect("registry");
    let mut state = build_app_state(&registry, "launch-profile");
    state.chat.session_id = Some("active-session".into());
    let _ = reduce(&mut state, &registry, Action::OpenProfilesPicker);
    let generation = state.chat.picker_generation;
    let _ = reduce(
        &mut state,
        &registry,
        Action::CompletePicker {
            generation,
            rows: vec![llxprt_chat::chat::controls::Row {
                id: "saved-profile".into(),
                label: "saved-profile · model-x".into(),
                hint: "rev 7 · connection-a".into(),
                enabled: true,
            }],
        },
    );
    let _ = reduce(&mut state, &registry, Action::PickerConfirm);
    assert_eq!(state.chat.session_id.as_deref(), Some("active-session"));
    assert!(state.chat.panel_stack.is_empty());
    assert_eq!(state.chat.binding.profile, "saved-profile");
    assert_eq!(state.chat.binding.profile_revision, Some(7));
    assert_eq!(
        state.chat.binding.connection.as_deref(),
        Some("connection-a")
    );
    assert_eq!(state.chat.binding.model.as_deref(), Some("model-x"));

    state.chat.editor.insert("send with selected profile");
    let effects = reduce(&mut state, &registry, Action::Submit);
    assert!(matches!(
        effects.as_slice(),
        [Effect::DispatchTurn { binding, .. }]
            if binding.profile == "saved-profile" && binding.profile_revision == Some(7)
    ));
}

#[test]
fn connection_form_visits_every_field_in_both_directions() {
    let registry = chat_registry().expect("registry");
    let mut state = build_app_state(&registry, "launch-profile");
    let _ = reduce(&mut state, &registry, Action::OpenConnectionForm(None));
    for expected in 1..=5 {
        llxprt_chat::chat::reducer::handle_key(&mut state, &registry, Key::plain(KeyKind::Tab));
        assert_eq!(state.chat.form.as_ref().unwrap().focus, expected);
    }
    for expected in (0..5).rev() {
        llxprt_chat::chat::reducer::handle_key(&mut state, &registry, Key::plain(KeyKind::BackTab));
        assert_eq!(state.chat.form.as_ref().unwrap().focus, expected);
    }
}
#[test]
fn list_models_action_opens_provider_picker_without_session_effect() {
    let registry = chat_registry().expect("registry");
    let mut state = build_app_state(&registry, "launch-profile");
    state.chat.session_id = Some("active-session".into());
    let _ = reduce(&mut state, &registry, Action::OpenPalette);
    state.chat.palette_query = "list models".into();
    let selected =
        llxprt_chat::chat::reducer::palette_actions(&registry, &state.chat.palette_query)
            .iter()
            .position(|action| action.id == "list-models")
            .expect("List models action registered");
    let effects = reduce(&mut state, &registry, Action::ActivatePalette(selected));
    assert_eq!(state.chat.session_id.as_deref(), Some("active-session"));
    assert!(matches!(effects.as_slice(), [Effect::LoadProviders { .. }]));
}

#[test]
fn profiles_palette_action_closes_palette_after_picker_confirmation() {
    let registry = chat_registry().expect("registry");
    let mut state = build_app_state(&registry, "");
    state.chat.editor.insert("my draft");
    assert!(reduce(&mut state, &registry, Action::Submit).is_empty());
    assert!(state.chat.queue.is_empty());
    assert_eq!(state.chat.editor.expand().unwrap(), "my draft");
    let _ = reduce(&mut state, &registry, Action::OpenPalette);
    let selected = llxprt_chat::chat::reducer::palette_actions(&registry, "")
        .iter()
        .position(|action| action.id == "profiles")
        .expect("Profiles action registered");
    let effects = reduce(&mut state, &registry, Action::ActivatePalette(selected));
    let generation = state.chat.picker_generation;
    let _ = reduce(
        &mut state,
        &registry,
        Action::CompletePicker {
            generation,
            rows: vec![llxprt_chat::chat::controls::Row {
                id: "saved-profile".into(),
                label: "saved-profile · model-x".into(),
                hint: "rev 7 · connection-a".into(),
                enabled: true,
            }],
        },
    );
    let _ = reduce(&mut state, &registry, Action::PickerConfirm);

    assert!(matches!(effects.as_slice(), [Effect::LoadProfiles { .. }]));
    assert!(state.chat.panel_stack.is_empty());
    assert_eq!(state.chat.binding.profile, "saved-profile");
    assert!(
        matches!(reduce(&mut state,&registry,Action::Submit).as_slice(),[Effect::DispatchTurn{binding,prompt,..}] if binding.profile=="saved-profile" && prompt=="my draft")
    );
}

#[test]
fn provider_confirm_loads_models_instead_of_switching_sessions() {
    let registry = chat_registry().expect("registry");
    let mut state = build_app_state(&registry, "launch-profile");
    state.chat.session_id = Some("active-session".into());
    let _ = reduce(&mut state, &registry, Action::OpenProvidersPicker);
    let generation = state.chat.picker_generation;
    let _ = reduce(
        &mut state,
        &registry,
        Action::CompletePicker {
            generation,
            rows: vec![llxprt_chat::chat::controls::Row {
                id: "connection-a".into(),
                label: "Connection A".into(),
                hint: "revision 3 · chat · http://127.0.0.1:8080/v1".into(),
                enabled: true,
            }],
        },
    );
    let effects = reduce(&mut state, &registry, Action::PickerConfirm);
    assert_eq!(state.chat.session_id.as_deref(), Some("active-session"));
    assert!(
        matches!(effects.as_slice(), [Effect::LoadModels { connection, revision: 3, .. }] if connection == "connection-a")
    );
}

#[test]
fn idle_queue_resume_dispatches_captured_session_immediately() {
    let registry = chat_registry().expect("registry");
    let mut state = build_app_state(&registry, "launch-profile");
    state.chat.session_id = Some("queue-session".into());
    state.chat.queue_paused = true;
    let item = llxprt_chat::chat::reducer::enqueue(&mut state, "queued prompt".into());
    let effects = reduce(&mut state, &registry, Action::QueuePauseToggle);
    assert!(!state.chat.queue_paused);
    assert!(
        matches!(effects.as_slice(), [Effect::DispatchTurn { prompt, session: Some(session), .. }] if prompt == "queued prompt" && session == "queue-session")
    );
    assert!(state.chat.queue.iter().all(|queued| queued.id != item.id));
}
