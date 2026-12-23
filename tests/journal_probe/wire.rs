use super::*;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::MetadataExt;

pub(super) fn digest(body: &[u8]) -> String {
    format!("{:x}", Sha256::digest(body))
}

// Run in the peer process only, at a logical barrier before releasing the reply.
// Inventory bytes never count toward the CLI's I/O budget.
pub(super) fn inventory(home: &Path, dest: &Path) {
    fn walk(root: &Path, path: &Path, rows: &mut Vec<Value>) {
        for entry in fs::read_dir(path).unwrap() {
            let entry = entry.unwrap();
            let p = entry.path();
            let m = entry.metadata().unwrap();
            if m.is_dir() {
                walk(root, &p, rows);
            } else if m.is_file() {
                rows.push(json!({"path":p.strip_prefix(root).unwrap(), "ino":m.ino(),
                    "bytes":m.len(),"sha256":digest(&fs::read(p).unwrap())}));
            }
        }
    }
    let mut rows = Vec::new();
    walk(home, home, &mut rows);
    fs::write(dest, serde_json::to_vec(&rows).unwrap()).unwrap();
}

fn line(r: &mut impl BufRead) -> String {
    let mut s = String::new();
    r.read_line(&mut s).unwrap();
    s.strip_suffix("\r\n")
        .expect("incomplete HTTP line")
        .to_owned()
}

pub(crate) fn receive(r: &mut impl BufRead, provider: &str, hold: impl FnOnce()) -> Vec<u8> {
    let path = match provider {
        "openai" => "/v1/chat/completions",
        "anthropic" => "/v1/messages",
        "openai-responses" => "/v1/responses",
        _ => unreachable!(),
    };
    assert_eq!(line(r), format!("POST {path} HTTP/1.1"));
    let mut headers = std::collections::BTreeMap::new();
    loop {
        let header = line(r);
        if header.is_empty() {
            break;
        }
        let (k, v) = header.split_once(':').unwrap();
        headers.insert(k.to_ascii_lowercase(), v.trim().to_ascii_lowercase());
    }
    assert!(!headers.contains_key("content-length"));
    assert_eq!(headers["transfer-encoding"], "chunked");
    assert_eq!(
        headers["content-type"].split(';').next(),
        Some("application/json")
    );
    let mut body = Vec::new();
    let mut barrier = Some(hold);
    loop {
        let size = usize::from_str_radix(&line(r), 16).unwrap();
        if size == 0 {
            assert!(line(r).is_empty(), "missing final CRLF");
            assert!(!body.is_empty());
            return body;
        }
        let offset = body.len();
        body.resize(offset + size, 0);
        r.read_exact(&mut body[offset..]).unwrap();
        assert!(line(r).is_empty());
        if let Some(hold) = barrier.take() {
            hold();
        }
    }
}

/// What the scripted model answers when it is asked to summarize the session.
pub(crate) const SUMMARY: &str = "## Working on\nRead fixture.txt and report each id.";

/// Request bodies in arrival order. Summary requests are kept apart from the turn's own.
#[derive(Default)]
pub(crate) struct Served {
    pub(crate) posts: Vec<Vec<u8>>,
    pub(crate) summaries: Vec<Vec<u8>>,
}

pub(crate) fn serve(
    peer: loopback::Listener,
    provider: &str,
    home: &Path,
    output: Option<&Path>,
    replies: &[Value],
) -> Served {
    peer.keep_framing.set(true);
    let mut served = Served::default();
    while let Some(reply) = replies.get(served.posts.len()) {
        let call = served.posts.len();
        let connection = match peer.accept() {
            Ok((connection, _)) => connection,
            // Keep the typed CLI error and status for preflight failures.
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionAborted => break,
            Err(e) => panic!("loopback accept: {e}"),
        };
        let mut stream = BufReader::new(connection);
        let body = receive(&mut stream, provider, || {
            if let Some(path) = output {
                // This proves the reader stopped, not that the sender blocked.
                fs::copy(
                    path.join("memory.jsonl"),
                    path.join(format!("reader-held-{call}.jsonl")),
                )
                .unwrap();
            }
        });
        let summary = std::str::from_utf8(&body)
            .unwrap()
            .contains("You are summarizing a coding session");
        let reply = if summary {
            self::reply(provider, "summary", false, SUMMARY).to_string()
        } else {
            reply.to_string()
        };
        if let Some(path) = output.filter(|_| !summary) {
            fs::write(path.join(format!("post-{call}")), &body).unwrap();
            fs::write(path.join(format!("reply-{call}")), &reply).unwrap();
            inventory(home, &path.join(format!("received-{call}.json")));
            let phases = read_events(&path.join("memory.jsonl"));
            let held = phases.last().unwrap();
            assert_eq!(held["phase"], "model_call_before");
            assert_eq!(held["call_index"], call + served.summaries.len());
            println!(
                "{path:?} POST {call} bytes={} sha256={}",
                body.len(),
                digest(&body)
            );
        }
        if summary {
            served.summaries.push(body);
        } else {
            served.posts.push(body);
        }
        write!(stream.get_mut(), "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",reply.len()).unwrap();
    }
    peer.expect_no_more_requests();
    served
}

pub(crate) fn reply(provider: &str, id: &str, tool: bool, text: &str) -> Value {
    let args = json!({"path":"fixture.txt", "max_output_bytes":16384});
    let narration = if id.starts_with("add-") {
        "n".repeat(12288)
    } else {
        "Reading.".to_owned()
    };
    match provider {
        "openai" => json!({"id":"chat","object":"chat.completion","created":1,"model":"fixture",
            "choices":[{"index":0,"finish_reason":if tool {"tool_calls"} else {"stop"},
                "message":if tool {json!({"role":"assistant","content":narration,"tool_calls":[{"id":id,"type":"function",
                    "function":{"name":"read_file","arguments":args.to_string()}}]})}
                    else {json!({"role":"assistant","content":text})}}]}),
        "anthropic" => json!({"id":"msg","model":"fixture","type":"message","role":"assistant",
            "stop_reason":if tool {"tool_use"} else {"end_turn"},"content":[if tool {
                json!({"type":"tool_use","id":id,"name":"read_file","input":args})
            } else {json!({"type":"text","text":text})}]}),
        "openai-responses" => json!({"id":format!("resp-{id}"),"object":"response","created_at":1,
            "model":"fixture","status":"completed","output":[if tool {
                json!({"type":"function_call","id":format!("fc-{id}"),"call_id":id,"status":"completed","name":"read_file","arguments":args.to_string()})
            } else {json!({"type":"message","id":format!("msg-{id}"),"status":"completed","role":"assistant","content":[{"type":"output_text","text":text}]})}]}),
        _ => unreachable!(),
    }
}
