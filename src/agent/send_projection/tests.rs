use super::*;
use crate::context_kernel::security::{legal_quotes, quote_requests};
use serde_json::json;
use serdes_ai::core::messages::{ImageContent, ToolReturnError, ToolReturnItem};
use serdes_ai::core::ToolReturnPart;

#[test]
fn mixed_returns_match_reference_and_restore_format_10_bytes() {
    let envelope_text = r#"{"provenance":"environment","quoted_data":"still raw"}"#;
    let mut requests = vec![crate::adapter::user_request("unchanged prompt")];
    let parts = [
        ToolReturnContent::text("\0\n\r\t\u{1b} \\\" 界"),
        ToolReturnContent::Error {
            error: ToolReturnError {
                message: "error\n\"quoted\"".into(),
                kind: "custom".into(),
            },
        },
        ToolReturnContent::json(json!({"data": "\u{0001}\u{0008}\u{000c}\n\r\t\\\""})),
        ToolReturnContent::image(ImageContent::url("https://example.test/image.png")),
        ToolReturnContent::multiple(vec![
            ToolReturnItem::text("text"),
            ToolReturnItem::Json {
                value: json!([0, "\u{0000}"]),
            },
        ]),
        ToolReturnContent::text(envelope_text),
    ]
    .into_iter()
    .enumerate()
    .map(|(index, content)| {
        ModelRequestPart::ToolReturn(
            ToolReturnPart::new("read_file", content).with_tool_call_id(index.to_string()),
        )
    })
    .collect();
    requests.push(ModelRequest::with_parts(parts));
    // The format-10 prefix encoder serializes the raw request slice as JSON.
    let raw = serde_json::to_vec(&requests).unwrap();
    let expected = quote_requests(&requests);
    let raw_text = results(&mut requests)
        .next()
        .unwrap()
        .as_text()
        .unwrap()
        .as_ptr();
    for (original, quoted) in requests.iter().zip(&expected) {
        assert_eq!(&*request_for_sizing(original), quoted);
    }
    {
        let guard = SendProjection::new(&mut requests);
        let view: &[ModelRequest] = guard.history();
        assert_eq!(
            serde_json::to_vec(view).unwrap(),
            serde_json::to_vec(&expected).unwrap()
        );
        legal_quotes(view).unwrap();
        let ModelRequestPart::ToolReturn(first) = &view[1].parts[0] else {
            unreachable!()
        };
        assert_eq!(
            first.content.as_json().unwrap()["quoted_data"]
                .as_str()
                .unwrap()
                .as_ptr(),
            raw_text
        );
    }
    assert_eq!(serde_json::to_vec(&requests).unwrap(), raw);
    let unwind = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let guard = SendProjection::new(&mut requests);
        assert_eq!(&**guard.history(), expected.as_slice());
        std::panic::resume_unwind(Box::new("interrupt send"));
    }))
    .unwrap_err();
    assert_eq!(unwind.downcast_ref::<&str>(), Some(&"interrupt send"));
    assert_eq!(serde_json::to_vec(&requests).unwrap(), raw);
    assert_eq!(
        results(&mut requests)
            .next()
            .unwrap()
            .as_text()
            .unwrap()
            .as_ptr(),
        raw_text
    );
}
