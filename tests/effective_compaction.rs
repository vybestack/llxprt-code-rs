//! Faithful compiled CLI workload at the unchanged 300000-token byte guard.
//! Real registered reads, edit and shell test; loopback source controls model replies.

mod compaction_output;
#[path = "compaction_output/fixture.rs"]
mod fixture;
#[path = "../src/test_loopback.rs"]
mod loopback;

use fixture::Fixture;
use llxprt_code_rs::session::{Lifecycle, SessionId, SessionStore};
use serde_json::Value;

#[test]
fn compiled_tool_workload_compacts_and_remains_productive_after_restore() {
    let fixture = Fixture::new();
    let first = fixture.run(
        "1",
        "Inspect bounded evidence, repair add, run its test. Current instructions verbatim.",
    );
    assert_eq!(first["tool_calls"], 5);
    let second = fixture.run(
        "2",
        "Verify restored task.py; preserve session permissions.",
    );
    assert_eq!(second["tool_calls"], 1);
    compaction_output::assert_restored_transcript(fixture.root.path());
    let id = SessionId::parse("effective-native").unwrap();
    let store = SessionStore::load_at(&id, fixture.root.path()).unwrap();
    let state = store.snapshot().unwrap();
    assert_eq!(state.branches.len(), 2);
    for branch in &state.branches {
        assert_eq!(branch.lifecycle, Lifecycle::Completed);
    }
    assert!(store
        .read_archived_round(&state.branches[0].branch_id, 0)
        .unwrap()
        .calls[0]
        .result
        .contains("CTXDIGEST v1"));
    assert!(state
        .branches
        .iter()
        .all(|branch| (0..branch.round_count).all(|ordinal| store
            .read_archived_round(&branch.branch_id, ordinal)
            .unwrap()
            .calls
            .iter()
            .all(|call| call.result_live.is_empty()))));
    assert!(std::fs::read_to_string(fixture.root.path().join("task.py"))
        .unwrap()
        .contains("return a + b"));
    let served = fixture.server.join().unwrap();
    assert_eq!(served.summaries.len(), 1);
    let summarized = String::from_utf8_lossy(&served.summaries[0]);
    assert!(summarized.contains("Inspect bounded evidence, repair add"));
    assert!(summarized.contains("record: bounded public evidence"));
    let bodies = served.turns;
    let values: Vec<Value> = bodies
        .iter()
        .map(|b| serde_json::from_slice(b).unwrap())
        .collect();
    println!(
        "native request bytes: {:?}",
        bodies.iter().map(Vec::len).collect::<Vec<_>>()
    );
    assert!(
        bodies[3].len() < bodies[2].len() - 200_000,
        "compaction must shrink actual serialized provider body"
    );
    let messages = values[3]["messages"].as_array().unwrap();
    let returns: Vec<_> = messages.iter().filter(|m| m["role"] == "tool").collect();
    assert_eq!(returns.len(), 1, "older reads are in the summary");
    assert!(messages.iter().any(|m| m["content"]
        .as_str()
        .is_some_and(|text| text.contains(fixture::SUMMARY))));
    assert!(returns[0]["content"]
        .as_str()
        .unwrap()
        .contains("bounded public evidence"));
    // The cut publishes a portable seed, so replayed calls carry IDs derived from
    // their journal coordinates rather than the provider's original wire IDs.
    let calls: Vec<&str> = messages
        .iter()
        .filter(|m| m["role"] == "assistant")
        .flat_map(|m| m["tool_calls"].as_array().into_iter().flatten())
        .map(|call| call["id"].as_str().unwrap())
        .collect();
    let ids: Vec<&str> = returns
        .iter()
        .map(|result| result["tool_call_id"].as_str().unwrap())
        .collect();
    assert_eq!(calls, ids, "each result pairs with its call, in call order");
    assert_eq!(
        ids.iter().collect::<std::collections::HashSet<_>>().len(),
        ids.len()
    );
    for id in &ids {
        let hex = id.strip_prefix("call_").unwrap();
        assert!(
            hex.len() == 32 && hex.bytes().all(|b| b.is_ascii_hexdigit()),
            "{id}"
        );
    }
    for (index, value) in values.iter().enumerate() {
        let key = if index < 3 {
            "effective-native"
        } else {
            "effective-native:epoch:1"
        };
        assert_eq!(value["prompt_cache_key"], key);
        assert!(value["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["function"]["name"] == "run_shell_command"));
    }
    assert!(values[6]
        .to_string()
        .contains("Fixed addition; the native tool test passed."));
}

#[test]
fn another_profile_writes_the_summary_when_one_is_named() {
    let mut fixture = Fixture::scripted(6);
    fixture.summary_model = Some("summary-writer");
    fixture.run("1", "Inspect bounded evidence, repair add, run its test.");
    let served = fixture.server.join().unwrap();
    let models = |bodies: &[Vec<u8>]| -> Vec<String> {
        bodies
            .iter()
            .map(|body| serde_json::from_slice::<Value>(body).unwrap()["model"].to_string())
            .collect()
    };
    assert_eq!(models(&served.summaries), ["\"summary-writer\""]);
    assert_eq!(models(&served.turns), ["\"fixture\""; 6]);
}
