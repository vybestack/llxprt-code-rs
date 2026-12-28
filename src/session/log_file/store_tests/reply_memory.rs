use super::*;
use crate::allocation_counters::test_peak;
use crate::session::conversation::{assistant_request, assistant_request_in};
use serdes_ai::core::messages::{ModelResponse, ModelResponsePart, TextPart};

const TEXT: usize = 1_000_000;

#[test]
fn saving_a_reply_holds_few_copies_of_its_text() {
    check_copies("tttttttttt");
    check_copies("a line of\n");
}

fn check_copies(line: &str) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut s = open(root);
    let r = start(&mut s, root);
    let mut send = intent(&r, "big");
    send.allowance = 64 * TEXT;
    let permit = s.send_intent(&r, send).unwrap();
    let identity = permit.consume().identity;
    let response = ModelResponse::with_parts(vec![ModelResponsePart::Text(TextPart::new(
        line.repeat(TEXT / line.len()),
    ))]);
    let mut result = None;
    let convert = test_peak(|| result = Some(LlmResult::from_response(&response, &[])));
    let mut result = result.unwrap();
    let mut message = None;
    let build = test_peak(|| message = Some(assistant_request(&result)));
    let message = message.unwrap();
    let encode = test_peak(|| drop(message.encode().unwrap()));
    drop(message);
    let before = result.text.clone();
    let empty = ModelResponse::new();
    let project = |result: &LlmResult, text| assistant_request_in(empty.clone(), result, text);
    let save = test_peak(|| {
        s.admit_projected_reply(&r, &identity, &mut result, vec![], None, (&project, None))
            .unwrap()
    });
    assert_eq!(result.text, before, "the reply keeps its text");
    // Records hold the text as JSON, where a line break takes two bytes.
    let stored = serde_json::to_string(&result.text).unwrap().len();
    for (step, peak, copies) in [
        ("provider response to reply", convert, 1),
        ("reply to history message", build, 1),
        ("encode message", encode, 1),
        ("save reply and message", save, 1),
    ] {
        // A quarter of the text covers the small allocations around the copies.
        assert!(
            peak <= copies * stored + TEXT / 4,
            "{step}: {peak} bytes for {stored} bytes of stored text"
        );
    }
}

#[test]
fn uploading_a_reply_copies_its_text_once() {
    let response = ModelResponse::with_parts(vec![ModelResponsePart::Text(TextPart::new(
        "t".repeat(TEXT),
    ))]);
    let model = serdes_ai::models::openai::OpenAIChatModel::new("model", "key");
    let peak = test_peak(|| drop(model.convert_response_to_message(&response)));
    assert!(
        peak <= TEXT + TEXT / 4,
        "{peak} bytes for {TEXT} bytes of text"
    );
}

#[test]
fn a_message_that_changes_while_it_is_saved_is_never_written() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut s = open(root);
    let r = start(&mut s, root);
    let permit = s.send_intent(&r, intent(&r, "changed")).unwrap();
    let identity = permit.consume().identity;
    let mut result = reply(&[]);
    let text = result.text.clone();
    let empty = ModelResponse::new();
    let builds = std::cell::Cell::new(0);
    let project = |result: &LlmResult, text| {
        builds.set(builds.get() + 1);
        let mut message = assistant_request_in(empty.clone(), result, text);
        if builds.get() == 2 {
            message.kind.push('x');
        }
        message
    };
    assert!(matches!(
        s.admit_projected_reply(&r, &identity, &mut result, vec![], None, (&project, None)),
        Err(StoreError::Invalid(_))
    ));
    assert_eq!(builds.get(), 2);
    assert_eq!(result.text, text);
    // The reply record is already appended, so only a reopen may resolve the turn.
    assert!(matches!(s.fail(&r, "error", None), Err(StoreError::Stale)));
    drop(s);
    let s = open(root);
    assert!(matches!(
        s.last_end().unwrap().unwrap().outcome,
        Outcome::Interrupted { .. }
    ));
}

#[test]
fn every_build_of_a_reply_message_is_the_same() {
    let result = reply(&["c1"]);
    let empty = ModelResponse::new();
    let text = || result.text.clone();
    let first = assistant_request_in(empty.clone(), &result, text());
    // The clock moves on between the check and the write.
    std::thread::sleep(std::time::Duration::from_millis(2));
    assert_eq!(first, assistant_request_in(empty, &result, text()));
}

#[test]
fn a_reply_written_in_place_has_the_bytes_of_one_built_first() {
    let mut result = reply(&["c1"]);
    result.text = "line one\nline \"two\" \\ \u{1}\u{e9}\u{1f600}\r\n".into();
    let built = Reply {
        codex_bucket: None,
        identity: "send".into(),
        response: serde_json::to_string(&result).unwrap(),
        usage: result.usage.clone(),
        input_tokens: Some(3),
        executions: vec![],
    };
    let in_place = Reply {
        codex_bucket: None,
        identity: "send".into(),
        response: JsonText(&result),
        usage: result.usage.clone(),
        input_tokens: Some(3),
        executions: vec![],
    };
    let body = encode_json(&in_place, <Reply>::KIND, <Reply>::LIMIT).unwrap();
    assert_eq!(body, built.encode().unwrap());
}
