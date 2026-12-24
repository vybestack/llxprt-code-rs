//! A compressed session through the production send and store path.
use super::boundaries::admitted_round;
use super::*;
use serdes_ai::core::ModelRequest;
use std::path::PathBuf;

const CORRECTION: &str = "no, write the config as TOML, not JSON";
const SUMMARY: &str = "Correction: the config is TOML";

pub(super) fn open(name: &str) -> (tempfile::TempDir, SessionStore) {
    let cwd = tempfile::tempdir().unwrap();
    let store = SessionStore::load_at(&SessionId::parse(name).unwrap(), &cwd.path().join("config"))
        .unwrap();
    (cwd, store)
}

/// A finished turn with one tool call and a long final answer.
fn finished_turn(cwd: &tempfile::TempDir, store: &SessionStore, prompt: &str, id: &str) {
    let turn = store.start_request(None, None, prompt, cwd.path()).unwrap();
    let answer = format!("answer after {id} {}", "narration ".repeat(400));
    let call = admitted_round(store, id, &format!("evidence from {id}"));
    for round in completed_history_rounds(&answer, &[call]) {
        store.publish(&turn, std::slice::from_ref(&round)).unwrap();
    }
    store.finalize(&turn, &answer, &Default::default()).unwrap();
}

pub(super) fn four_turns(cwd: &tempfile::TempDir, store: &SessionStore) {
    finished_turn(cwd, store, "write a config loader", "call-1");
    finished_turn(cwd, store, CORRECTION, "call-2");
    finished_turn(cwd, store, "add tests", "call-3");
    finished_turn(cwd, store, "add docs", "call-4");
}

fn backend(summary: Result<&str, &str>) -> std::sync::Arc<RecoveryBackend> {
    let mut backend = RecoveryBackend::new(vec![Ok(stop_reply())]);
    backend.summary = summary.map(str::to_owned).map_err(str::to_owned);
    std::sync::Arc::new(backend)
}

/// Run one turn that asks for a compression before its first send.
fn compressing_turn(
    cwd: &tempfile::TempDir,
    store: &SessionStore,
    prompt: &str,
    backend: &std::sync::Arc<RecoveryBackend>,
) -> Result<CompletedRun, AgentError> {
    let turn = store.start_request(None, None, prompt, cwd.path()).unwrap();
    CodingAgent::with_backend(Box::new(backend.clone()), cwd.path().into(), false)
        .with_checkpoint_request()
        .run(store, &turn)
}

fn json(requests: &[ModelRequest]) -> String {
    serde_json::to_string(requests).unwrap()
}

fn log_files(store: &SessionStore) -> Vec<(PathBuf, Vec<u8>)> {
    (1..=store.generation() + 1)
        .map(|n| store.session_dir.with_extension(format!("{n:04}.log")))
        .map(|path| (path.clone(), std::fs::read(&path).unwrap()))
        .collect()
}

#[test]
fn a_correction_reaches_the_summary_and_recent_tool_calls_stay() {
    let (cwd, store) = open("summary-correction");
    four_turns(&cwd, &store);
    let backend = backend(Ok(SUMMARY));
    compressing_turn(&cwd, &store, "now ship it", &backend).unwrap();
    assert_eq!(store.generation(), 1);

    let calls = backend.summary_calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    let summarized = json(&calls[0]);
    for text in ["write a config loader", CORRECTION, "evidence from call-2"] {
        assert!(
            summarized.contains(text),
            "the summary model needs {text:?}"
        );
    }

    let sent = backend.requests.lock().unwrap();
    assert_eq!(sent.len(), 1);
    let context = json(&sent[0]);
    for text in [
        "write a config loader",
        SUMMARY,
        "add tests",
        "add docs",
        "now ship it",
    ] {
        assert!(context.contains(text), "the next context needs {text:?}");
    }
    assert!(!context.contains("call-1"));
    assert!(!context.contains("call-2"));
    let results: Vec<_> = sent[0]
        .iter()
        .flat_map(|request| request.tool_returns())
        .map(|result| result.tool_call_id.clone().unwrap())
        .collect();
    assert_eq!(results, ["call-3", "call-4"]);
    assert!(context.contains("evidence from call-3"));
    assert!(context.contains("evidence from call-4"));
}

#[test]
fn repeated_compressions_leave_every_earlier_file_unchanged() {
    let (cwd, store) = open("summary-predecessors");
    four_turns(&cwd, &store);
    let mut frozen: Vec<(PathBuf, Vec<u8>)> = Vec::new();
    for cut in 1..=4 {
        finished_turn(
            &cwd,
            &store,
            &format!("extra {cut}"),
            &format!("extra-{cut}"),
        );
        let summary = format!("summary number {cut}");
        let backend = backend(Ok(&summary));
        compressing_turn(&cwd, &store, &format!("continue {cut}"), &backend).unwrap();
        assert_eq!(store.generation(), cut);
        if cut > 1 {
            let earlier = format!("summary number {}", cut - 1);
            assert!(json(&backend.summary_calls.lock().unwrap()[0]).contains(&earlier));
            assert!(!json(&backend.requests.lock().unwrap()[0]).contains(&earlier));
        }
        let mut files = log_files(&store);
        assert_eq!(files.len() as u64, cut + 1);
        files.pop();
        assert!(
            files.starts_with(&frozen),
            "cut {cut} changed an earlier file"
        );
        frozen = files;
    }
}

#[test]
fn a_failed_summary_stops_the_turn_and_leaves_the_session_usable() {
    for (name, summary) in [("summary-refused", Err("boom")), ("summary-empty", Ok(" "))] {
        let (cwd, store) = open(name);
        four_turns(&cwd, &store);
        let before = log_files(&store);
        let failing = backend(summary);
        let error = compressing_turn(&cwd, &store, "now ship it", &failing).unwrap_err();
        assert_eq!(error.key, "compression-summary");
        assert!(error.message.contains("could not compress the session"));
        assert_eq!(
            failing.request_calls(),
            0,
            "no turn request follows a failed summary"
        );
        assert_eq!(store.generation(), 0);
        let after = log_files(&store);
        assert_eq!(after.len(), 1);
        assert!(
            after[0].1.starts_with(&before[0].1),
            "the log is only appended to"
        );
        drop(store);

        let store =
            SessionStore::load_at(&SessionId::parse(name).unwrap(), &cwd.path().join("config"))
                .unwrap();
        let working = backend(Ok(SUMMARY));
        compressing_turn(&cwd, &store, "try again", &working).unwrap();
        assert_eq!(store.generation(), 1);
        assert!(json(&working.summary_calls.lock().unwrap()[0]).contains(CORRECTION));
    }
}
