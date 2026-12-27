use super::*;
use crate::allocation_counters::test_peak;
use crate::session::conversation::assistant_request;
use serdes_ai::core::messages::{ModelResponse, ModelResponsePart, TextPart};

const TEXT: usize = 1_000_000;

#[test]
fn saving_a_reply_holds_few_copies_of_its_text() {
    check_copies("tttttttttt", 2);
    // Parsing escaped text back needs a scratch buffer as well.
    check_copies("a line of\n", 3);
}

fn check_copies(line: &str, save_copies: usize) {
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
    let result = result.unwrap();
    let mut message = None;
    let build = test_peak(|| message = Some(assistant_request(&result)));
    let message = message.unwrap();
    let encode = test_peak(|| drop(message.encode().unwrap()));
    let save = test_peak(|| {
        s.admit_projected_reply(&r, &identity, &result, vec![], None, (&message, None))
            .unwrap()
    });
    // Records hold the text as JSON, where a line break takes two bytes.
    let stored = serde_json::to_string(&result.text).unwrap().len();
    for (step, peak, copies) in [
        ("provider response to reply", convert, 1),
        ("reply to history message", build, 1),
        ("encode message", encode, 1),
        ("save reply and message", save, save_copies),
    ] {
        // A quarter of the text covers the small allocations around the copies.
        assert!(
            peak <= copies * stored + TEXT / 4,
            "{step}: {peak} bytes for {stored} bytes of stored text"
        );
    }
}
