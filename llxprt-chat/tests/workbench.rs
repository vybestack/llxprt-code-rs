use llxprt_chat::{
    chat::{
        plugins::chat_registry,
        reducer::{handle_event, reduce, Action},
    },
    driver::Driver,
    ui::{InputEvent, Key, KeyKind},
};
fn key(d: &mut Driver, k: Key) {
    let effects = handle_event(&mut d.state, &d.registry, InputEvent::Key(k));
    d.effects.extend(effects);
}
#[test]
fn projects_browse_without_retargeting_and_return_to_coordinator() {
    let mut d = Driver::new(chat_registry().unwrap(), 112, 30);
    reduce(&mut d.state, &d.registry, Action::NewChat);
    let original = d.state.chat.session_id.clone();
    d.state.chat.editor.insert("my draft");
    key(&mut d, Key::ctrl('b'));
    let first = llxprt_chat::screen::render(&mut d.state, &d.registry, 112, 30, 1).text();
    assert!(
        first.contains("Projects") && first.contains("Coordinator"),
        "{first}"
    );
    key(&mut d, Key::plain(KeyKind::Enter));
    key(&mut d, Key::ctrl('b'));
    key(&mut d, Key::char('n'));
    key(&mut d, Key::char('e'));
    key(&mut d, Key::char('w'));
    key(&mut d, Key::plain(KeyKind::Enter));
    assert_ne!(d.state.chat.session_id, original);
    key(&mut d, Key::ctrl('b'));
    key(&mut d, Key::char('s'));
    key(&mut d, Key::char('e'));
    key(&mut d, Key::char('s'));
    key(&mut d, Key::plain(KeyKind::Enter));
    let view = llxprt_chat::screen::render(&mut d.state, &d.registry, 112, 30, 2).text();
    assert!(
        view.contains("Sessions") && view.contains("Coordinator"),
        "{view}"
    );
    assert_ne!(d.state.chat.session_id, original);
    key(&mut d, Key::plain(KeyKind::Escape));
    key(&mut d, Key::ctrl('b'));
    key(&mut d, Key::plain(KeyKind::Enter));
    assert_eq!(d.state.chat.session_id, original);
    assert_eq!(d.state.chat.editor.text, "my draft");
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
    assert_eq!(surface.hit(13, 19), Some(("below", 1, 1)));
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
