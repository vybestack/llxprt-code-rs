use super::*;
use crate::log_fixture::Fixture;
use crate::session::{SessionId, SessionStore};
const MAX_ARGS_BYTES: usize = 8192;
#[test]
fn arguments_are_scrubbed_before_utf8_bounding() {
    let root = tempfile::tempdir().unwrap();
    let store = SessionStore::load_at(&SessionId::fresh(), root.path()).unwrap();
    let reserved = store.start_request(None, None, "P", root.path()).unwrap();
    let call = ToolCall {
        id: "bounded".into(), name: "run_shell_command".into(),
        args_json: serde_json::json!({"command":format!("echo configured-secret https://u:password@example.com/?secret=hidden {}", "é".repeat(MAX_ARGS_BYTES))}).to_string(),
    };
    let mut reply = super::super::naming_recovery_tests::reply(vec![call]);
    store.admit(&reserved, &mut reply).unwrap();
    let flight = store
        .log()
        .unwrap()
        .in_flight_with_secrets(&["configured-secret".into()])
        .unwrap()
        .unwrap()
        .tools
        .remove(0);
    assert!(flight.args.len() <= MAX_ARGS_BYTES);
    assert!(flight.args.ends_with(crate::redact::TRUNCATION_MARKER));
    assert!(flight.args.contains("[redacted]"));
    for secret in ["configured-secret", "password", "hidden"] {
        assert!(!flight.args.contains(secret));
    }
    assert_eq!(flight.round, 1);
}
#[test]
fn failed_publication_prevents_dispatch() {
    let root = tempfile::tempdir().unwrap();
    let id = SessionId::fresh();
    let store = SessionStore::load_at(&id, root.path()).unwrap();
    let reserved = store.start_request(None, None, "P", root.path()).unwrap();
    store
        .fail(&reserved, "closed", &Default::default())
        .unwrap();
    let call = ToolCall {
        id: "never-run".into(),
        name: "write_file".into(),
        args_json: "{\"path\":\"must-not-exist\",\"content\":\"bad\"}".into(),
    };
    let reply = super::super::naming_recovery_tests::reply(vec![call]);
    let agent = CodingAgent::with_backend(
        Box::new(crate::agent::tests::MockBackend::new(vec![reply])),
        root.path().into(),
        true,
    );
    assert!(agent.run(&store, &reserved).is_err());
    assert!(!root.path().join("must-not-exist").exists());
}
