//! #451 memory: the worker serving one `history.page` slice must not grow with the
//! rounds it does not serve. Measured on the compiled binary by its peak resident size.
#![cfg(unix)]
pub mod log_fixture;
#[path = "../src/test_loopback.rs"]
mod loopback;

use llxprt_code_rs::session::{RoundRecord, SessionId, SessionStore, ToolCallRecord};
use log_fixture::Fixture as _;
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};

// The store digests results of 1 KiB or more and caps assistant and argument text at
// 1 MiB per turn, so the unserved bulk is near-cap text plus many sub-KiB results.
const TEXT_BYTES: usize = 20 * 1024;
const RESULT_BYTES: usize = 1000;
const CALLS: usize = 64;

fn build(root: &Path, id: &str, rounds: usize) -> String {
    let session = SessionId::parse(id).unwrap();
    let store = SessionStore::load_at(&session, root).unwrap();
    let cwd = root.join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let reserved = store.start_request(None, None, "prompt", &cwd).unwrap();
    let records: Vec<RoundRecord> = (0..rounds)
        .map(|n| RoundRecord {
            thinking: String::new(),
            continuation: None,
            assistant: format!("round-{n:04}-{}", "x".repeat(TEXT_BYTES)),
            // Only a completed branch's final round may be without a tool call.
            calls: (0..if n + 1 < rounds { CALLS } else { 0 })
                .map(|call| ToolCallRecord {
                    id: format!("call-{n}-{call}"),
                    name: "read_file".into(),
                    args: json!({"path": "p".repeat(if call == 0 { TEXT_BYTES } else { 1 })})
                        .to_string(),
                    ok: true,
                    refused: false,
                    result: "r".repeat(RESULT_BYTES),
                    result_live: String::new(),
                })
                .collect(),
        })
        .collect();
    let summary = records[rounds - 1].assistant.clone();
    store.finish(&reserved, &summary, &records).unwrap();
    reserved.branch_id
}

fn base64url(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, b)| n | u32::from(*b) << (16 - 8 * i));
        for i in 0..=chunk.len() {
            out.push(ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char);
        }
    }
    out
}

/// Runs one request and returns the reply with the child's peak resident bytes.
// The child is reaped by wait4, which also reports its peak memory.
#[allow(clippy::zombie_processes)]
fn measured(root: &Path, request: Value) -> (Value, u64) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_llxprt-code-rs"))
        .args(["ui", "--api-version", "1"])
        .env("LLXPRT_CONFIG_HOME", root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(request.to_string().as_bytes())
        .unwrap();
    let mut text = String::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut text)
        .unwrap();
    let mut status = 0;
    // SAFETY: rusage is plain data that wait4 fills; the pid is our unreaped child.
    let usage = unsafe {
        let mut usage: libc::rusage = std::mem::zeroed();
        let pid = child.id() as libc::pid_t;
        assert_eq!(libc::wait4(pid, &mut status, 0, &mut usage), pid);
        usage
    };
    let unit = if cfg!(target_os = "macos") { 1 } else { 1024 };
    (
        serde_json::from_str(text.trim()).unwrap(),
        usage.ru_maxrss as u64 * unit,
    )
}

#[test]
fn one_slice_does_not_load_the_whole_branch() {
    let dir = tempfile::tempdir().unwrap();
    let small = build(dir.path(), "small", 2);
    let large = build(dir.path(), "large", 48);
    let page = |session: &str, branch: &str, cursor: Option<&Value>| {
        let mut request = json!({"v":1,"id":"p","op":"history.page","session":session,
            "branch":branch,"mode":"after","byte_limit":1024});
        if let Some(cursor) = cursor {
            request["cursor"] = cursor.clone();
        }
        measured(dir.path(), request)
    };
    let (small_reply, small_peak) = page("small", &small, None);
    let (large_reply, large_peak) = page("large", &large, None);
    for reply in [&small_reply, &large_reply] {
        assert_eq!(reply["ok"], true, "{reply}");
        assert_eq!(reply["data"]["truncated"], true, "{reply}");
        assert_eq!(reply["data"]["at_end"], false);
        let text = reply["data"]["slices"][1]["text"].as_str().unwrap();
        assert!(text.starts_with("round-0000-"), "{text}");
    }
    // The cursor continues the cut field from the byte where the page stopped.
    let (next, next_peak) = page("large", &large, Some(&large_reply["data"]["next_cursor"]));
    let resumed = &next["data"]["slices"][1];
    assert_eq!(resumed["round"], 0, "{next}");
    assert_eq!(
        resumed["start_byte"],
        large_reply["data"]["slices"][1]["end_byte"]
    );
    // The tail is read from the newest rounds only.
    let (tail, tail_peak) = measured(
        dir.path(),
        json!({"v":1,"id":"p","op":"history.page","session":"large","branch":large,
            "mode":"tail","byte_limit":1024}),
    );
    assert_eq!(tail["data"]["at_end"], true, "{tail}");
    // A cursor minted against another journal generation is refused.
    let raw = [
        b"large".as_slice(),
        b"initial",
        b"7",
        b"1",
        large.as_bytes(),
        b"1",
        b"0",
    ]
    .join(&b'\t');
    let forged = json!(base64url(&raw));
    let (refused, _) = page("large", &large, Some(&forged));
    assert_eq!(
        refused["error"]["code"], "stale_cursor",
        "{}",
        refused["error"]
    );
    println!("peak rss small={small_peak} large={large_peak} next={next_peak} tail={tail_peak}");
    // 46 more unserved rounds hold almost 5 MiB of text.
    let allowance = 5 * 512 * 1024;
    assert!(
        [large_peak, next_peak, tail_peak]
            .iter()
            .all(|peak| *peak < small_peak + allowance),
        "small={small_peak} large={large_peak} next={next_peak} tail={tail_peak}"
    );
}

const REPLY_BYTES: usize = 256 * 1024;

fn serve() -> (std::net::SocketAddr, loopback::Server<()>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = loopback::spawn(listener, |listener| {
        for _ in 0..64 {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
            let mut length = 0;
            loop {
                let mut line = String::new();
                if std::io::BufRead::read_line(&mut reader, &mut line).unwrap() == 0
                    || line == "\r\n"
                {
                    break;
                }
                if let Some((key, value)) = line.split_once(':') {
                    if key.eq_ignore_ascii_case("content-length") {
                        length = value.trim().parse::<usize>().unwrap();
                    }
                }
            }
            let mut body = vec![0; length];
            let _ = reader.read_exact(&mut body);
            let reply = json!({"id":"reply","object":"chat.completion","created":1,
                "model":"fixture","choices":[{"index":0,"message":{"role":"assistant",
                "content":"y".repeat(REPLY_BYTES)},"finish_reason":"stop"}]})
            .to_string();
            let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", reply.len(), reply);
        }
    });
    (addr, server)
}

/// Real turns keep every reply in the provider ledger and as a branch summary.
#[test]
fn one_slice_does_not_load_earlier_turns() {
    let dir = tempfile::tempdir().unwrap();
    let (addr, _server) = serve();
    std::fs::create_dir_all(dir.path().join("profiles")).unwrap();
    std::fs::create_dir_all(dir.path().join("work")).unwrap();
    std::fs::write(
        dir.path().join("profiles/mem.json"),
        json!({"provider":"openai","model":"fixture","ephemeralSettings":
            {"base-url": format!("http://{addr}"), "auth-key": "k"}})
        .to_string(),
    )
    .unwrap();
    let turns = |session: &str, count: usize| {
        for n in 0..count {
            let (reply, _) = measured(
                dir.path(),
                json!({"v":1,"id":"t","op":"turn.run","profile":"mem","tools":"none",
                    "cwd": dir.path().join("work"), "session": session,
                    "prompt": format!("prompt {n}")}),
            );
            assert_eq!(reply["ok"], true, "turn {n}: {}", reply["error"]);
        }
    };
    turns("one", 1);
    turns("many", 8);
    let page = |session: &str| {
        let (reply, peak) = measured(
            dir.path(),
            json!({"v":1,"id":"p","op":"history.page","session":session,"mode":"after","byte_limit":1024}),
        );
        assert_eq!(reply["ok"], true, "{reply}");
        assert!(reply["data"]["slices"][1]["end_byte"].as_u64().unwrap() <= 1024);
        assert_eq!(reply["data"]["slices"][1]["field"], "assistant", "{reply}");
        peak
    };
    let one = page("one");
    let many = page("many");
    println!("peak rss one={one} many={many}");
    // Seven earlier turns hold almost 2 MiB of replies, stored more than once.
    assert!(many < one + 1024 * 1024, "one={one} many={many}");
}
