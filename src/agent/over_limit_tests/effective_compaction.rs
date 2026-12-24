//! Registered-tool reproduction of the unchanged current-turn compaction guard.

use super::*;

pub(super) fn read_reply(id: &str) -> LlmResult {
    LlmResult {
        continuation: None,
        thinking: String::new(),
        text: format!("Reading evidence {id}"),
        calls: vec![ToolCall {
            id: id.into(),
            name: "read_file".into(),
            args_json: r#"{"path":"evidence.txt","max_output_bytes":16000}"#.into(),
        }],
        finish_reason: Some(FinishReason::ToolCall),
        usage: LlmUsage::default(),
    }
}

#[test]
fn current_tool_history_compacts_at_the_owning_request_source() {
    let (cwd, store, reserved) = recovery_store("effective-current");
    std::fs::write(
        cwd.path().join("evidence.txt"),
        "evidence line\n".repeat(1000),
    )
    .unwrap();
    let backend = std::sync::Arc::new(RecoveryBackend::new(vec![
        Ok(read_reply("r1")),
        Ok(read_reply("r2")),
        Ok(read_reply("r3")),
        Ok(stop_reply()),
    ]));
    let agent =
        CodingAgent::with_backend(Box::new(backend.clone()), cwd.path().to_path_buf(), false)
            .with_context_limit(Some(20_000));
    let original_id = store.journal_id();
    let run = agent
        .run(&store, &reserved)
        .expect("old results have admitted digests");
    assert_eq!(run.tool_count, 3);
    let captured = backend.requests.lock().unwrap();
    assert_eq!(captured.len(), 4);
    let tools = crate::tools::tool_specs(false);
    for requests in captured.iter() {
        assert!(
            crate::agent::estimate_request_bytes(requests)
                .saturating_add(crate::adapter::estimate_tool_schema_bytes(&tools))
                <= 60_000
        );
        crate::context_kernel::security::legal_quotes(requests).unwrap();
    }
    let last = serde_json::to_string(captured.last().unwrap()).unwrap();
    assert!(last.contains("scripted summary"));
    assert!(last.contains("current prompt verbatim"));
    assert!(last.contains("evidence line"));
    drop(store);
    let active = SessionStore::load(&SessionId::parse("effective-current").unwrap()).unwrap();
    assert_ne!(active.journal_id(), original_id);
    assert_eq!(active.generation(), 1);
    let store = active;
    let state = store.snapshot().unwrap();
    let branch = &state.branches[0];
    assert_eq!(branch.lifecycle, crate::session::Lifecycle::Completed);
    for index in 0..3 {
        let round = store.read_archived_round(&branch.branch_id, index).unwrap();
        assert_eq!(round.calls[0].id, format!("r{}", index + 1));
        assert!(round.calls[0].result.contains("CTXDIGEST v1"));
        assert!(round.calls[0].result_live.is_empty());
    }
}
