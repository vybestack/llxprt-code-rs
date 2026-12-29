use llxprt_chat::{
    chat::{
        plugins::chat_registry,
        reducer::{reduce, Action},
    },
    driver::Driver,
    ui::{Key, KeyKind},
};
fn workbench() -> Driver {
    let mut d = Driver::new(chat_registry().unwrap(), 112, 30);
    reduce(&mut d.state, &d.registry, Action::NewChat);
    d.state.bench.name = "llxprt-code-rs".into();
    d.key(Key::ctrl('b'));
    d
}

#[test]
fn projects_browse_without_retargeting_and_return_to_coordinator() {
    let mut d = workbench();
    let text = d.frame_text();
    assert!(
        text.contains("▾ llxprt-code-rs")
            && text.contains("Coordinator")
            && text.contains("Sessions"),
        "{text}"
    );
    assert!(
        !text.contains("Set project default")
            && text.contains("+ New project")
            && !text.contains("+ New session")
            && !text.contains("+ New ·")
    );
    let original = d.state.chat.session_id.clone();
    d.key(Key::plain(KeyKind::Enter));
    d.paste("my draft");
    assert!(d.frame_text().contains("Tab Projects"));
    d.key(Key::plain(KeyKind::Tab));
    d.key(Key::plain(KeyKind::Down));
    d.key(Key::plain(KeyKind::Enter));
    let view = d.frame_text();
    assert!(
        view.contains("Sessions · llxprt-code-rs") && view.contains("+ New session"),
        "{view}"
    );
    assert_eq!(d.state.chat.session_id, original);
    d.key(Key::plain(KeyKind::Home));
    d.key(Key::plain(KeyKind::Enter));
    assert_ne!(d.state.chat.session_id, original);
    assert!(d.state.chat.editor.text.is_empty());
    d.paste("other draft");
    d.key(Key::plain(KeyKind::Tab));
    d.key(Key::plain(KeyKind::Enter));
    assert_eq!(d.state.chat.session_id, original);
    assert_eq!(d.state.chat.editor.text, "my draft");
    assert!(!d.frame_text().contains("+ New session"));
}

#[test]
fn empty_session_search_can_back_out_through_rail_even_on_narrow_terminal() {
    let mut d = workbench();
    d.key(Key::plain(KeyKind::Enter));
    d.resize(48, 12);
    d.paste("keep");
    d.key(Key::plain(KeyKind::Tab));
    d.key(Key::plain(KeyKind::Down));
    d.key(Key::plain(KeyKind::Enter));
    for c in "nothinghere".chars() {
        d.key(Key::char(c));
    }
    assert!(d.frame_text().contains("No matches"));
    d.key(Key::plain(KeyKind::Escape));
    assert!(d.frame_text().contains("▾ llxprt-code-rs"));
    d.key(Key::plain(KeyKind::Escape));
    assert_eq!(d.state.chat.editor.text, "keep");
    assert!(d.frame_text().contains("Tab Projects"));
}

#[test]
fn configurable_replacement_multiple_instances_and_hit_offsets() {
    use llxprt_chat::host::panels::{Panel, Panels, Surface};
    use llxprt_chat::ui::{greenscreen, Grid, Rect};
    let mut layout = Panels::<(), String>::default();
    layout
        .register(
            "document",
            Panel {
                visible: |_, _| true,
                paint: |_, id, t, _, g| {
                    g.draw_text(0, 0, id, t.text(), g.width);
                },
                input: |_, id, _| Some(id.to_owned()),
            },
        )
        .unwrap();
    layout
        .configure(
            serde_json::from_str(
                r#"[
       {"id":"right","plugin":"document","edge":"right","size":16},
       {"id":"left","plugin":"document","edge":"left","size":12},
       {"id":"below","plugin":"document","edge":"bottom","size":4},
       {"id":"body","plugin":"document","edge":"fill"}]
    "#,
            )
            .unwrap(),
        )
        .unwrap();
    let mut surface = Surface::default();
    let mut g = Grid::new(96, 22, 1);
    layout.layout(&(), &mut surface, Rect::full(96, 22));
    layout.paint(&mut (), &surface, &greenscreen(), &mut g);
    assert_eq!(surface.hit(13, 20), Some(("below", 1, 1)));
    for id in ["left", "right", "below", "body"] {
        assert!(g.text().contains(id));
    }
    assert!(layout.configure(vec![]).is_err());
    surface.focus = Some("right".into());
    layout.layout(&(), &mut surface, Rect::full(32, 8));
    assert_eq!(surface.areas.len(), 1);
    assert_eq!(surface.hit(0, 0), Some(("right", 0, 0)));
}

#[test]
fn project_profiles_round_trip_without_transient_overrides() {
    use llxprt_chat::{
        bridge::ToolsPolicy,
        history::store::PrivateStore,
        workbench::{Profile, Project},
    };
    let mut d = Driver::new(chat_registry().unwrap(), 96, 24);
    let (s, r) = (&mut d.state, &d.registry);
    reduce(s, r, Action::NewChat);
    reduce(s, r, Action::Projects);
    s.chat.binding.profile = "review".into();
    s.chat.binding.profile_revision = Some(2);
    s.chat.tools = ToolsPolicy::Native;
    s.bench.remember(&s.chat);
    reduce(s, r, Action::ProjectCommand("lead".into()));
    let lead = s.chat.session_id.clone().unwrap();
    s.bench.project.default = Some(Profile {
        name: "dev".into(),
        revision: Some(3),
    });
    reduce(s, r, Action::NewChat);
    let child = s.chat.session_id.clone().unwrap();
    assert_eq!(s.chat.binding.profile, "dev");
    assert_eq!(s.chat.tools, ToolsPolicy::None);
    s.chat.binding.overrides = serde_json::json!({"transient":true});
    reduce(s, r, Action::ProjectCommand("lead".into()));
    assert_eq!(s.chat.binding.profile, "review");
    assert_eq!(s.chat.binding.profile_revision, Some(2));
    assert!(s.chat.binding.overrides.is_null());
    let dir = tempfile::tempdir().unwrap();
    let store = PrivateStore::<Project>::new(dir.path().into());
    store.write(s.bench.project.clone(), 0).unwrap();
    let restored = store.read().unwrap().0;
    assert_eq!(restored.coordinator, Some(lead.clone()));
    assert_eq!(restored.members[&lead].name, "review");
    assert_eq!(restored.members[&child].name, "dev");
    assert!(!serde_json::to_string(&restored)
        .unwrap()
        .contains("transient"));
}

#[test]
fn unbound_member_can_return_to_coordinator_without_losing_a_draft() {
    let mut d = Driver::new(chat_registry().unwrap(), 92, 24);
    let (s, r) = (&mut d.state, &d.registry);
    reduce(s, r, Action::NewChat);
    s.chat.binding.profile.clear();
    reduce(s, r, Action::Projects);
    reduce(s, r, Action::ProjectCommand("lead".into()));
    s.chat.editor.insert("unsent");
    let id = s.chat.session_id.clone();
    reduce(s, r, Action::NewChat);
    reduce(s, r, Action::ProjectCommand("lead".into()));
    assert_eq!(s.chat.session_id, id);
    assert_eq!(s.chat.editor.text, "unsent");
    assert!(s.chat.binding.profile.is_empty());
}

#[test]
fn new_project_gets_its_own_coordinator_and_does_not_move_the_first_one() {
    let mut d = workbench();
    d.key(Key::plain(KeyKind::Enter));
    let original = d.state.chat.session_id.clone();
    d.paste("first draft");
    d.key(Key::plain(KeyKind::Tab));
    d.key(Key::plain(KeyKind::End));
    d.key(Key::plain(KeyKind::Enter));
    assert!(d.frame_text().contains("Project name"));
    for c in "Release".chars() {
        d.key(Key::char(c));
    }
    d.key(Key::plain(KeyKind::Enter));
    let second = d.state.chat.session_id.clone();
    assert_ne!(second, original);
    assert_eq!(d.state.bench.project.coordinator, second);
    assert!(d.frame_text().contains("▾ Release"));
    d.key(Key::plain(KeyKind::Tab));
    for c in "llxprt".chars() {
        d.key(Key::char(c));
    }
    d.key(Key::plain(KeyKind::Right));
    assert_eq!(d.state.chat.session_id, second);
    d.key(Key::plain(KeyKind::Enter));
    assert!(d.frame_text().contains("▸ Release"));
    assert!(d.frame_text().contains("+ New project"));
    assert_eq!(d.state.chat.session_id, original);
    assert_eq!(d.state.chat.editor.text, "first draft");
    assert!(!d
        .state
        .bench
        .project
        .members
        .contains_key(second.as_ref().unwrap()));
}

#[test]
fn changed_or_missing_profile_does_not_send_a_draft_or_drain_a_frozen_queue() {
    use llxprt_chat::chat::state::Effect;
    let mut d = workbench();
    let (s, r) = (&mut d.state, &d.registry);
    s.bench.loaded = true;
    s.bench.profiles_loaded = true;
    s.chat.binding.profile = "review".into();
    s.chat.binding.profile_revision = Some(2);
    s.bench
        .models
        .insert("review".into(), (2, "original".into()));
    reduce(
        s,
        r,
        Action::TurnStarted {
            request_id: "test".into(),
            prompt: "one".into(),
        },
    );
    s.chat.editor.insert("queued");
    reduce(s, r, Action::Submit);
    s.bench
        .models
        .insert("review".into(), (3, "replacement".into()));
    let effects = reduce(
        s,
        r,
        Action::TurnCompleted {
            request_id: "test".into(),
            summary: "ok".into(),
            session_id: None,
            branch_id: None,
            turn: None,
            attempt: None,
            replayed: false,
        },
    );
    assert!(!effects
        .iter()
        .any(|e| matches!(e, Effect::DispatchTurn { .. })));
    assert!(s.chat.queue_paused);
    assert_eq!(s.chat.queue[0].binding.profile_revision, Some(2));
    s.chat.editor.insert("unsent");
    for _ in 0..2 {
        let effects = reduce(s, r, Action::Submit);
        assert!(matches!(effects.as_slice(), [Effect::ShowError(_)]));
        assert_eq!(s.chat.editor.text, "unsent");
        s.bench.models.remove("review");
    }
}
