#[test]
fn fresh_session_ids_are_distinct_and_valid() {
    let first = super::SessionId::fresh();
    let second = super::SessionId::fresh();
    assert_ne!(first.id, second.id);
    assert_eq!(super::SessionId::parse(&first.id).unwrap().id, first.id);
    assert_eq!(super::SessionId::parse(&second.id).unwrap().id, second.id);
}

use super::*;

#[test]
fn session_entries_reject_symlinks_and_special_files_without_blocking() {
    use std::os::unix::ffi::OsStrExt as _;

    let root = tempfile::tempdir().unwrap();
    let dir = openat::Dir::open(root.path()).unwrap();
    std::fs::write(root.path().join("regular"), "value").unwrap();
    std::os::unix::fs::symlink("regular", root.path().join("link")).unwrap();
    assert!(open_regular_at(&dir, "link", libc::O_RDONLY, 0).is_err());

    let fifo = root.path().join("fifo");
    let name = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    assert!(open_regular_at(&dir, "fifo", libc::O_RDONLY, 0).is_err());
    assert!(open_regular_at(&dir, ".", libc::O_RDONLY, 0).is_err());
}

#[test]
fn tool_call_record_durable_form_omits_result_live() {
    let record = ToolCallRecord {
        id: "call-1".to_string(),
        name: "read_file".to_string(),
        args: "{}".to_string(),
        ok: true,
        refused: false,
        result: "persisted-result".to_string(),
        result_live: "live-bytes".to_string(),
    };

    let json = serde_json::to_string(&record).unwrap();
    assert!(!json.contains("result_live"));
    assert!(json.contains("persisted-result"));

    let reloaded: ToolCallRecord = serde_json::from_str(&json).unwrap();
    assert_eq!(reloaded.result, "persisted-result");
    assert_eq!(reloaded.result_live, "");
}

#[test]
fn tool_call_record_debug_omits_live_payload_in_embedded_round() {
    let live_secret = "live-payload-must-not-appear";
    let round = RoundRecord {
        thinking: String::new(),
        continuation: None,
        assistant: "assistant".to_string(),
        calls: vec![ToolCallRecord {
            id: "call-1".to_string(),
            name: "read_file".to_string(),
            args: "{}".to_string(),
            ok: true,
            refused: false,
            result: "CTXDIGEST v1 tool=read_file".to_string(),
            result_live: live_secret.to_string(),
        }],
    };

    let call_debug = format!("{:?}", round.calls[0]);
    let embedded_debug = format!("{round:?}");
    for debug in [&call_debug, &embedded_debug] {
        assert!(
            !debug.contains(live_secret),
            "Debug must not expose a live provider payload: {debug}"
        );
        assert!(debug.contains("result_live_len"));
        assert!(debug.contains("CTXDIGEST v1"));
    }
}

mod telemetry_roundtrip;
