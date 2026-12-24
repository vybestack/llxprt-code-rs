//! The execution binding is fixed by the first reservation and outlives it.
use super::{continuation::round, *};
use crate::session::conversation::user_request;

fn binding() -> ContainerBinding {
    ContainerBinding {
        name: "review".into(),
        generation: "gen-1".into(),
    }
}

#[test]
fn a_session_with_turns_cannot_be_bound_afterwards() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut s = open(root);
    let first = start(&mut s, root);
    finish(&mut s, &first);
    drop(s);
    let mut s = open(root);
    assert!(matches!(
        s.bind_container(binding()),
        Err(StoreError::Invalid(_))
    ));
    let next = start(&mut s, root);
    finish(&mut s, &next);
    assert_eq!(s.container_binding(), None);
}

#[test]
fn an_open_first_turn_reports_its_binding_before_and_after_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut s = open(root);
    s.bind_container(binding()).unwrap();
    start(&mut s, root);
    assert_eq!(s.container_binding(), Some(&binding()));
    assert!(s.has_turns());
    drop(s);
    let s = Store::open_read_only(root, "chat", root).unwrap();
    assert_eq!(s.container_binding(), Some(&binding()));
    drop(s);
    let mut s = open(root);
    assert_eq!(s.container_binding(), Some(&binding()));
    assert!(s.bind_container(binding()).is_err());
}

#[test]
fn binding_survives_every_first_turn_rollover_boundary() {
    for stage in 1..=4 {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mut s = open(root);
        s.bind_container(binding()).unwrap();
        let r = start(&mut s, root);
        round(&mut s, &r, "one");
        let result = s.publish_seed(
            &r,
            vec![user_request("hello")],
            SeedCarry::default(),
            |point| {
                if point == stage {
                    Err(StoreError::Stale)
                } else {
                    Ok(())
                }
            },
        );
        assert!(result.is_err());
        drop(s);
        let mut s = open(root);
        assert_eq!(s.container_binding(), Some(&binding()), "stage {stage}");
        let retry = start(&mut s, root);
        finish(&mut s, &retry);
        assert_eq!(s.container_binding(), Some(&binding()), "stage {stage}");
    }
}

#[test]
fn binding_follows_rollovers_later_turns_and_branches() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut s = open(root);
    s.bind_container(binding()).unwrap();
    let mut r = start(&mut s, root);
    for id in ["one", "two"] {
        round(&mut s, &r, id);
        r = s
            .promote(&r, vec![user_request("hello")], SeedCarry::default())
            .unwrap();
    }
    finish(&mut s, &r);
    drop(s);
    let mut s = open(root);
    let next = start(&mut s, root);
    finish(&mut s, &next);
    let branch = s.start_request(Some(2), None, "changed", root).unwrap();
    finish(&mut s, &branch);
    drop(s);
    let s = open(root);
    assert_eq!(s.generation(), 2);
    assert_eq!(s.container_binding(), Some(&binding()));
    assert!(s.replays(Some(2), None, "changed").unwrap());
}
