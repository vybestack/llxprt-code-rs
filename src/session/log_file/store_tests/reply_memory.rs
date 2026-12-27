use super::*;
use crate::allocation_counters::test_peak;
use crate::session::conversation::assistant_request;
use serdes_ai::core::messages::{ModelResponse, ModelResponsePart, TextPart};

const TEXT: usize = 1_000_000;

#[test]
fn saving_a_reply_holds_few_copies_of_its_text() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut s = open(root);
    let r = start(&mut s, root);
    let mut send = intent(&r, "big");
    send.allowance = 64 * TEXT;
    let permit = s.send_intent(&r, send).unwrap();
    let identity = permit.consume().identity;
    let response = ModelResponse::with_parts(vec![ModelResponsePart::Text(TextPart::new(
        "t".repeat(TEXT),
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
    for (step, peak, copies) in [
        ("provider response to reply", convert, 1),
        ("reply to history message", build, 1),
        ("encode message", encode, 1),
        ("save reply and message", save, 4),
    ] {
        // A quarter of the text covers the small allocations around the copies.
        assert!(
            peak <= copies * TEXT + TEXT / 4,
            "{step}: {peak} bytes for {TEXT} bytes of text"
        );
    }
}
