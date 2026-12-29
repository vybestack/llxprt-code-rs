use super::*;
use serdes_ai::models::history::scan;

fn prompts(count: usize) -> Vec<ModelRequest> {
    (0..count)
        .map(|index| crate::adapter::user_request(&format!("prompt {index} {}", "x".repeat(64))))
        .collect()
}

fn tagged_reply(contract: &str) -> ModelRequest {
    let mut response = serdes_ai::core::ModelResponse::text("answer");
    response.vendor_details = Some(serde_json::json!({ "host_render_contract": contract }));
    let mut request = ModelRequest::new();
    request
        .parts
        .push(ModelRequestPart::ModelResponse(response.into()));
    request
}

#[test]
fn a_shape_keeps_each_distinct_reply_tag_once_and_in_order() {
    let mut requests = prompts(1);
    requests.extend(["a", "a", "b", "a"].map(tagged_reply));
    let mut shape = Shape::of(&requests);
    let matches = |shape: &Shape, contracts: &[&str]| {
        let wanted = contracts
            .iter()
            .map(|contract| Shape::of(&[tagged_reply(contract)]).tags.remove(0));
        shape.reply_tags().cloned().eq(wanted)
    };
    assert_eq!(shape.tags.len(), 2);
    assert!(!shape.is_reply(0));
    assert!(shape.is_reply(4));
    assert!(matches(&shape, &["a", "a", "b", "a"]));
    shape.pop();
    assert!(matches(&shape, &["a", "a", "b"]));
}

/// Admits one tool round with a 100 KiB result and adds its messages to `history`.
fn large_round(store: &SessionStore, reserved: &ReservedRequest, history: &mut History, id: &str) {
    use crate::log_fixture::Fixture;
    let mut reply = LlmResult {
        thinking: String::new(),
        continuation: None,
        text: String::new(),
        calls: vec![crate::adapter::ToolCall {
            id: id.into(),
            name: "read_file".into(),
            args_json: "{}".into(),
        }],
        usage: Default::default(),
        finish_reason: None,
    };
    store.admit(reserved, &mut reply).unwrap();
    history.push(crate::adapter::assistant_request(&reply));
    let call = crate::session::ToolCallRecord {
        id: id.into(),
        name: "read_file".into(),
        args: "{}".into(),
        ok: true,
        refused: false,
        result: "digest".into(),
        result_live: "x".repeat(100 * 1024),
    };
    let message = store.complete_tool_message(reserved, &call, None).unwrap();
    history.push(message);
}

#[test]
fn a_later_send_checks_only_the_added_records_and_agrees_with_a_full_check() {
    let (_cwd, store, reserved) = crate::agent::over_limit_tests::recovery_store("checked");
    store
        .log()
        .unwrap()
        .bind_root_system(&reserved.request, || {
            crate::adapter::system_request("instructions")
        })
        .unwrap();
    let target = ReplayTarget::new("provider", "api", "endpoint", "model", "codec");
    let check = |history: &History, contract: &str| {
        let mut audit = Audit::new(contract, 1, None);
        let before = store.io().payload_read_bytes;
        let feed = history
            .feed()
            .project(target.clone(), (&store, &reserved), contract, &mut audit)
            .unwrap();
        let read = store.io().payload_read_bytes - before;
        audit.quotes().unwrap();
        audit.calls().unwrap();
        let shape = &feed.shape;
        let sizes = (shape.len(), shape.quoted_estimate(), shape.raw_estimate());
        // A provider that scans the history before writing it continues the same way.
        let before = store.io().payload_read_bytes;
        let seen = scan(feed.as_ref(), |seen: &mut Vec<String>, request| {
            seen.push(serde_json::to_string(request).unwrap());
            Ok::<_, SourceError>(())
        })
        .unwrap();
        let scanned = store.io().payload_read_bytes - before;
        assert_eq!(*seen, texts(feed.open().unwrap().as_mut()).unwrap());
        (read, scanned, (audit.request_hash().unwrap(), sizes))
    };
    let mut history = History::saved(store.pin_messages(&reserved).unwrap(), Vec::new()).unwrap();
    check(&history, "contract");
    let mut reads = Vec::new();
    let mut scans = Vec::new();
    for n in 0..8 {
        large_round(&store, &reserved, &mut history, &format!("tool{n}"));
        history.seal(&store, &reserved).unwrap();
        let (read, scanned, continued) = check(&history, "contract");
        let fresh = History::saved(store.pin_messages(&reserved).unwrap(), Vec::new()).unwrap();
        assert_eq!(continued, check(&fresh, "contract").2, "round {n}");
        reads.push(read);
        scans.push(scanned);
    }
    // Early rounds are still in the frame cache. After that each check reads one round.
    for read in &reads[4..] {
        assert!((100 * 1024..150 * 1024).contains(read), "{reads:?}");
    }
    assert!(scans.iter().all(|read| *read < 150 * 1024), "{scans:?}");
    let (repeated, scanned, _) = check(&history, "contract");
    assert_eq!((repeated, scanned), (0, 0), "a retry adds nothing to check");
    let (changed, scanned, _) = check(&history, "another contract");
    let checks_everything_again = changed > 300 * 1024 && scanned > 300 * 1024;
    assert!(
        checks_everything_again,
        "a new contract checks everything again"
    );
}

fn texts(source: &mut dyn RecordSource) -> Result<Vec<String>, SourceError> {
    let mut seen = Vec::new();
    while source.advance()? {
        seen.push(serde_json::to_string(source.current()).unwrap());
    }
    Ok(seen)
}

#[test]
fn a_feed_regenerates_the_same_requests_and_stops_at_a_damaged_record() {
    let (_cwd, store, reserved) = crate::agent::over_limit_tests::recovery_store("feed-damage");
    use crate::log_fixture::Fixture;
    store
        .log()
        .unwrap()
        .bind_root_system(&reserved.request, || {
            crate::adapter::system_request("instructions")
        })
        .unwrap();
    // The third message alone exceeds the 256 KiB cache, so each pass reads it from disk.
    let mut round = super::super::over_limit_tests::compactable_round();
    round.assistant = "x".repeat(256 * 1024 + 1);
    store.publish(&reserved, &[round]).unwrap();
    let base = store.pin_messages(&reserved).unwrap();
    let offsets = store
        .log()
        .unwrap()
        .history(&reserved.request)
        .unwrap()
        .offsets()
        .to_vec();
    assert_eq!(offsets.len(), 3);
    let history = History::saved(base, prompts(2)).unwrap();
    let feed = history.unsealed_feed();

    let first = texts(feed.open().unwrap().as_mut()).unwrap();
    let again = texts(feed.open().unwrap().as_mut()).unwrap();
    assert_eq!(first.len(), 5);
    assert_eq!(first, again, "a reissue reads the same pinned view");

    let pack = store.session_dir.with_extension("0001.log");
    let original = std::fs::read(&pack).unwrap();
    let damage = |index: usize| {
        let mut bytes = original.clone();
        bytes[offsets[index].get() as usize + 28] ^= 0x40;
        std::fs::write(&pack, bytes).unwrap();
    };
    damage(0);
    let replay = texts(feed.open().unwrap().as_mut()).unwrap();
    assert_eq!(
        first, replay,
        "the pinned message keeps its authenticated bytes"
    );

    damage(2);
    // A failed record must not turn into a verified end when the pass is retried.
    let mut limited = feed.source();
    assert!(RequestSource::advance(&mut limited).unwrap());
    assert!(RequestSource::advance(&mut limited).unwrap());
    for _ in 0..2 {
        assert!(matches!(
            RequestSource::advance(&mut limited),
            Err(StoreError::Corrupt(_))
        ));
    }

    let mut source = feed.open().unwrap();
    let mut released = 0;
    let failure = loop {
        match source.advance() {
            Ok(true) => released += 1,
            Ok(false) => panic!("a damaged record ended the pass as if it were complete"),
            Err(error) => break error,
        }
    };
    assert_eq!(
        released, 2,
        "nothing at or after the damaged record is yielded"
    );
    assert!(
        source.advance().is_err(),
        "the source stays failed: {failure}"
    );
}
