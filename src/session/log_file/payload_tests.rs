use super::{records::*, Offset, Record, RecordKind};

#[test]
fn message_is_one_unwrapped_neutral_request() {
    let request = crate::session::conversation::user_request("hello\n🪐");
    let body = request.encode().unwrap();
    assert_eq!(body, serde_json::to_vec(&request).unwrap());
    let frame = Record {
        offset: Offset::FIRST,
        kind: RecordKind::Message,
        back: None,
        body,
    };
    assert_eq!(
        Message::decode(&frame).unwrap().encode().unwrap(),
        frame.body
    );
    assert!(Telemetry::decode(&frame).is_err());
}

#[test]
fn a_message_reads_back_raw_text_arguments_apart_from_json_strings() {
    use serde_json::json;
    use serdes_ai::core::{
        messages::{ToolCallArgs, ToolCallPart},
        ModelRequestPart, ModelResponse, ModelResponsePart,
    };
    let mut response = ModelResponse::text("calling");
    for args in [
        ToolCallArgs::String("{\"a\": 1".into()),
        ToolCallArgs::Json(json!("{\"a\": 1")),
        ToolCallArgs::Json(json!({"a": 1})),
        ToolCallArgs::String(String::new()),
    ] {
        response
            .parts
            .push(ModelResponsePart::ToolCall(ToolCallPart::new("t", args)));
    }
    let mut request = crate::session::conversation::user_request("hello");
    request
        .parts
        .push(ModelRequestPart::ModelResponse(response.into()));
    let frame = |body| Record {
        offset: Offset::FIRST,
        kind: RecordKind::Message,
        back: None,
        body,
    };
    let body = request.encode().unwrap();
    let stored: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(stored["raw_arguments"], json!([[1, 1], [1, 4]]));
    let loaded = Message::decode(&frame(body.clone())).unwrap();
    assert_eq!(format!("{loaded:?}"), format!("{request:?}"));
    assert_eq!(loaded.encode().unwrap(), body);

    // A position that is not a string argument is a damaged record.
    for wrong in [
        json!([[0, 0]]),
        json!([[1, 0]]),
        json!([[1, 3]]),
        json!([[1, 9]]),
        json!([[7, 1]]),
    ] {
        let mut bad = stored.clone();
        bad["raw_arguments"] = wrong;
        assert!(Message::decode(&frame(serde_json::to_vec(&bad).unwrap())).is_err());
    }
}

#[test]
fn bounds_apply_to_encoded_json_and_to_reads() {
    let value = Telemetry(serde_json::Value::String("\n".repeat(Telemetry::LIMIT / 2)));
    assert!(value.encode().is_err());
    let frame = Record {
        offset: Offset::FIRST,
        kind: RecordKind::Telemetry,
        back: None,
        body: serde_json::to_vec(&value).unwrap(),
    };
    assert!(Telemetry::decode(&frame).is_err());
    assert!(serde_json::from_str::<Offset>("63").is_err());
}
