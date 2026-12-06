//! Forced summary recovery uses the original paused clock and cancellation owner.
use super::*;

#[test]
fn forced_context_recovery_never_restarts_the_turn_clock() {
    let read = |id: &str| ToolCall {
        id: id.into(),
        name: "read_file".into(),
        args_json: r#"{"path":"evidence.txt","max_output_bytes":16000}"#.into(),
    };
    let mut fixture = Fixture::new(
        vec![
            reply(1, "read", vec![read("r1")]),
            reply(1, "read", vec![read("r2")]),
            reply(1, "read", vec![read("r3")]),
            reply(1, "", vec![]),
            Reply {
                delay: Duration::from_secs(1),
                result: Err("context length exceeded".into()),
            },
            reply(6, "natural final summary", vec![]),
        ],
        Some(10),
    );
    std::fs::write(
        fixture._root.path().join("evidence.txt"),
        "evidence line\n".repeat(1000),
    )
    .unwrap();
    fixture.assert_timeout(6, 3);
    let state = fixture.store.snapshot().unwrap();
    for ordinal in 0..state.branches[0].round_count {
        let round = fixture
            .store
            .read_archived_round(&state.branches[0].branch_id, ordinal)
            .unwrap();
        assert!(round.calls.iter().all(|call| call.result_live.is_empty()));
    }
}
