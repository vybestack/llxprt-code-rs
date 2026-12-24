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
