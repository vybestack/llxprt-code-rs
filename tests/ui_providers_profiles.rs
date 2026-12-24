//! Compiled-binary tests for #452 providers and #453 profiles over
//! `ui --api-version 1`. Loopback only, temporary config roots.

use serde_json::Value;
use std::io::{BufRead, Read as _, Write};
use std::net::TcpListener;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

fn bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_llxprt-code-rs"))
}

fn ui_in(root: &std::path::Path, input: &str) -> Output {
    let mut child = bin()
        .arg("ui")
        .arg("--api-version")
        .arg("1")
        .env("LLXPRT_CONFIG_HOME", root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

fn one(output: &Output) -> Value {
    let text = String::from_utf8_lossy(&output.stdout);
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    assert_eq!(lines.len(), 1, "one stdout line: {text:?}");
    serde_json::from_str(lines[0]).unwrap()
}

fn save_conn(root: &std::path::Path, endpoint: &str, auth: Value) -> Value {
    let req = serde_json::json!({"v":1,"id":"save","op":"providers.save","data":{
        "name":"local-one","implementation":"openai-compatible","api":"chat",
        "endpoint":endpoint,"auth_source":auth}})
    .to_string();
    let out = ui_in(root, &req);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    one(&out)
}

#[test]
fn capabilities_advertises_provider_and_profile_ops() {
    let dir = tempfile::tempdir().unwrap();
    let out = ui_in(dir.path(), r#"{"v":1,"id":"r1","op":"capabilities"}"#);
    assert_eq!(out.status.code(), Some(0));
    let v = one(&out);
    for op in [
        "providers.list",
        "providers.get",
        "providers.validate",
        "providers.save",
        "models.list",
        "auth.status",
        "auth.login",
        "auth.logout",
        "profiles.list",
        "profiles.get",
        "profiles.validate",
        "profiles.save",
    ] {
        assert!(
            v["data"]["ops"]
                .as_array()
                .unwrap()
                .iter()
                .any(|o| o.as_str() == Some(op)),
            "missing {op}"
        );
    }
    assert!(v["data"]["auth_sources"].is_array());
}

#[test]
fn save_list_get_validate_round_trip_and_stale_revision_refused() {
    let dir = tempfile::tempdir().unwrap();
    let saved = save_conn(
        dir.path(),
        "http://127.0.0.1:9/v1",
        serde_json::json!({"kind":"none"}),
    );
    assert_eq!(saved["ok"], true, "{saved}");
    assert_eq!(saved["data"]["id"], "local-one");
    assert_eq!(saved["data"]["revision"], 1);
    assert_eq!(saved["data"]["endpoint"], "http://127.0.0.1:9/v1");
    assert!(saved["data"]["auth_source"]["ref"].is_null());

    let out = ui_in(dir.path(), r#"{"v":1,"id":"l","op":"providers.list"}"#);
    let v = one(&out);
    assert_eq!(v["data"]["items"][0]["id"], "local-one");
    assert_eq!(v["data"]["items"][0]["revision"], 1);

    // Restart persistence: a fresh process sees the same connection.
    let out = ui_in(
        dir.path(),
        r#"{"v":1,"id":"g","op":"providers.get","data":{"id":"local-one"}}"#,
    );
    assert_eq!(one(&out)["data"]["endpoint"], "http://127.0.0.1:9/v1");

    // Replace without the current revision is stale; with it succeeds.
    let stale = serde_json::json!({"v":1,"id":"s","op":"providers.save","data":{
        "id":"local-one","revision":99,"name":"local-one","implementation":"openai-compatible",
        "api":"chat","endpoint":"http://127.0.0.1:9/v1","auth_source":{"kind":"none"}}})
    .to_string();
    let out = ui_in(dir.path(), &stale);
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(one(&out)["error"]["code"], "stale_revision");

    let ok = serde_json::json!({"v":1,"id":"s","op":"providers.save","data":{
        "id":"local-one","revision":1,"name":"local-one-renamed","implementation":"openai-compatible",
        "api":"chat","endpoint":"http://127.0.0.1:9/v1","auth_source":{"kind":"none"}}}).to_string();
    let out = ui_in(dir.path(), &ok);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(one(&out)["data"]["revision"], 2);
    assert_eq!(
        one(&ui_in(
            dir.path(),
            r#"{"v":1,"id":"l","op":"providers.list"}"#
        ))["data"]["items"][0]["name"],
        "local-one-renamed"
    );
}

#[test]
fn validate_rejects_bad_endpoints_and_combinations_without_writing() {
    let dir = tempfile::tempdir().unwrap();
    let cases: Vec<(&str, Value)> = vec![
        (
            "userinfo",
            serde_json::json!({"name":"x","implementation":"openai-compatible","api":"chat","endpoint":"http://user@127.0.0.1:9/v1","auth_source":{"kind":"none"}}),
        ),
        (
            "query",
            serde_json::json!({"name":"x","implementation":"openai-compatible","api":"chat","endpoint":"http://127.0.0.1:9/v1?key=1","auth_source":{"kind":"none"}}),
        ),
        (
            "fragment",
            serde_json::json!({"name":"x","implementation":"openai-compatible","api":"chat","endpoint":"http://127.0.0.1:9/v1#x","auth_source":{"kind":"none"}}),
        ),
        (
            "bad-pair",
            serde_json::json!({"name":"x","implementation":"openai-compatible","api":"responses","endpoint":"http://127.0.0.1:9/v1","auth_source":{"kind":"none"}}),
        ),
        (
            "unknown-auth",
            serde_json::json!({"name":"x","implementation":"openai-compatible","api":"chat","endpoint":"http://127.0.0.1:9/v1","auth_source":{"kind":"inline","ref":"abc"}}),
        ),
    ];
    for (label, data) in cases {
        let req =
            serde_json::json!({"v":1,"id":"v","op":"providers.validate","data":data}).to_string();
        let out = ui_in(dir.path(), &req);
        assert_eq!(out.status.code(), Some(2), "{label}");
        let v = one(&out);
        assert_eq!(v["ok"], false, "{label}");
        assert!(
            !v["error"]["message"].as_str().unwrap().contains("abc"),
            "{label} leaked a ref"
        );
    }
    // Nothing was persisted by validation failures.
    let out = ui_in(dir.path(), r#"{"v":1,"id":"l","op":"providers.list"}"#);
    assert_eq!(one(&out)["data"]["items"].as_array().unwrap().len(), 0);
    // Saving the same bad pair is refused too.
    let bad = serde_json::json!({"v":1,"id":"v","op":"providers.save","data":{
        "name":"x","implementation":"openai-compatible","api":"responses",
        "endpoint":"http://127.0.0.1:9/v1","auth_source":{"kind":"none"}}})
    .to_string();
    assert_eq!(ui_in(dir.path(), &bad).status.code(), Some(2));
}

#[test]
fn models_list_loopback_two_endpoints_distinct_and_auth_ref_presence_only() {
    let counts = Arc::new(AtomicUsize::new(0));
    let spawn = |ids: Vec<&str>| {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let counts = counts.clone();
        let ids: Vec<String> = ids.into_iter().map(str::to_string).collect();
        std::thread::spawn(move || loop {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            counts.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf);
            let body = serde_json::json!({"object":"list","data": ids.iter().map(|id| serde_json::json!({"id":id})).collect::<Vec<_>>()}).to_string();
            let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body);
        });
        addr
    };
    let a = spawn(vec!["shared", "only-a"]);
    let b = spawn(vec!["shared", "only-b"]);
    let dir = tempfile::tempdir().unwrap();
    let saved_a = save_conn(
        dir.path(),
        &format!("http://{a}/v1"),
        serde_json::json!({"kind":"none"}),
    );
    assert_eq!(saved_a["ok"], true);
    let req = serde_json::json!({"v":1,"id":"save2","op":"providers.save","data":{
        "id":"second","name":"second","implementation":"openai-compatible","api":"chat",
        "endpoint":format!("http://{b}/v1"),"auth_source":{"kind":"none"}}})
    .to_string();
    let out = ui_in(dir.path(), &req);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let list = |id: &str| {
        let req = serde_json::json!({"v":1,"id":"m","op":"models.list","data":{"id":id,"revision":1,"limit":10}}).to_string();
        let out = ui_in(dir.path(), &req);
        assert_eq!(
            out.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&out.stdout)
        );
        one(&out)
    };
    let va = list("local-one");
    assert_eq!(va["data"]["items"][0]["id"], "shared");
    assert!(va["data"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .any(|i| i["id"] == "only-a"));
    assert!(!va["data"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .any(|i| i["id"] == "only-b"));
    let vb = list("second");
    assert!(vb["data"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .any(|i| i["id"] == "only-b"));
    let before = counts.load(Ordering::SeqCst);
    let req = serde_json::json!({"v":1,"id":"m","op":"models.list","data":{"id":"local-one","revision":99,"limit":10}}).to_string();
    let out = ui_in(dir.path(), &req);
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(one(&out)["error"]["code"], "stale_revision");
    std::thread::sleep(std::time::Duration::from_millis(100));
    assert_eq!(counts.load(Ordering::SeqCst), before);
    let req = serde_json::json!({"v":1,"id":"v","op":"providers.save","data":{
        "id":"resp","name":"resp","implementation":"openai","api":"responses",
        "endpoint":format!("http://{b}/v1"),"auth_source":{"kind":"none"}}})
    .to_string();
    assert_eq!(ui_in(dir.path(), &req).status.code(), Some(0));
    let req = serde_json::json!({"v":1,"id":"m","op":"models.list","data":{"id":"resp","revision":1,"limit":10}}).to_string();
    let out = ui_in(dir.path(), &req);
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(one(&out)["error"]["code"], "unsupported_listing");
}

#[test]
fn models_list_named_key_auth_reports_presence_only_and_401_is_typed() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || loop {
        let Ok((mut stream, _)) = listener.accept() else {
            return;
        };
        let mut buf = [0u8; 2048];
        let _ = stream.read(&mut buf);
        let text = String::from_utf8_lossy(&buf);
        assert!(
            !text.contains("synthetic-secret-452"),
            "secret must not be sent when unset"
        );
        let body = "{}";
        let _ = write!(stream, "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body);
    });
    let dir = tempfile::tempdir().unwrap();
    let req = serde_json::json!({"v":1,"id":"s","op":"providers.save","data":{
        "id":"keyed","name":"keyed","implementation":"openai-compatible","api":"chat",
        "endpoint":format!("http://{addr}/v1"),"auth_source":{"kind":"named-key","ref":"ui-test-452"}}}).to_string();
    assert_eq!(ui_in(dir.path(), &req).status.code(), Some(0));
    let req = serde_json::json!({"v":1,"id":"m","op":"models.list","data":{"id":"keyed","revision":1,"limit":10}}).to_string();
    let out = ui_in(dir.path(), &req);
    assert_eq!(out.status.code(), Some(2));
    let v = one(&out);
    assert_eq!(v["error"]["code"], "auth_required");
    assert!(!v.to_string().contains("synthetic"));
    let out = ui_in(
        dir.path(),
        r#"{"v":1,"id":"a","op":"auth.status","data":{"id":"keyed"}}"#,
    );
    let v = one(&out);
    assert_eq!(v["ok"], true);
    assert_eq!(v["data"]["kind"], "named-key");
    assert_eq!(v["data"]["ref"], "ui-test-452");
    assert!(v["data"]["present"].is_boolean());
}

#[test]
fn profile_validate_get_save_revision_bound_and_dispatch_binding() {
    let dir = tempfile::tempdir().unwrap();
    let saved = save_conn(
        dir.path(),
        "http://127.0.0.1:9/v1",
        serde_json::json!({"kind":"none"}),
    );
    assert_eq!(saved["ok"], true);
    let req = serde_json::json!({"v":1,"id":"v","op":"profiles.validate","data":{
        "base_revision":0,"patch":{"name":"trial","connection":"local-one","model":"m-1",
        "temperature":0.5,"top_p":0.9,"max_output":1024,"context_limit":8192,
        "thinking_effort":"low","streaming":true}}})
    .to_string();
    let out = ui_in(dir.path(), &req);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let v = one(&out);
    assert_eq!(v["data"]["model"], "m-1");
    assert_eq!(
        v["data"]["editable_fields"],
        serde_json::json!([
            "model",
            "temperature",
            "top_p",
            "max_output",
            "context_limit",
            "thinking_effort",
            "streaming"
        ])
    );
    let bad = serde_json::json!({"v":1,"id":"v","op":"profiles.validate","data":{
        "base_revision":0,"patch":{"name":"trial","connection":"local-one","model":"m-1",
        "temperature":-1.0}}})
    .to_string();
    let out = ui_in(dir.path(), &bad);
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(one(&out)["error"]["code"], "invalid_patch");
    let save = |name: &str, rev: u64, model: &str| {
        let req = serde_json::json!({"v":1,"id":"p","op":"profiles.save","data":{
            "base_revision":rev,"patch":{"name":name,"connection":"local-one","model":model,
            "temperature":0.5}}})
        .to_string();
        ui_in(dir.path(), &req)
    };
    let out = save("trial", 0, "m-1");
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert_eq!(one(&out)["data"]["revision"], 1);
    let out = save("trial", 0, "m-2");
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(one(&out)["error"]["code"], "stale_revision");
    let out = save("trial", 1, "m-2");
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(one(&out)["data"]["model"], "m-2");
    let path = dir.path().join("profiles").join("trial.json");
    let doc: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(doc["model"], "m-2");
    assert_eq!(doc["provider"], "openai-compatible");
    assert_eq!(
        doc["ephemeralSettings"]["base-url"],
        "http://127.0.0.1:9/v1"
    );
    assert!(doc.to_string().contains("llxprt-connection"));
    let out = ui_in(
        dir.path(),
        r#"{"v":1,"id":"g","op":"profiles.get","data":{"name":"trial"}}"#,
    );
    let v = one(&out);
    assert_eq!(v["data"]["model"], "m-2");
    assert_eq!(v["data"]["connection"], "local-one");
    assert!(v["data"].get("ephemeralSettings").is_none());
    let out = ui_in(
        dir.path(),
        r#"{"v":1,"id":"t","op":"turn.run","profile":"trial","profile_revision":99,"cwd":"/tmp","prompt":"hi","tools":"none","session":"ui-452-binding"}"#,
    );
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(one(&out)["error"]["code"], "stale_revision");
}

fn ui_in_env(root: &std::path::Path, input: &str, envs: &[(&str, String)]) -> Output {
    let mut cmd = bin();
    cmd.arg("ui")
        .arg("--api-version")
        .arg("1")
        .env("LLXPRT_CONFIG_HOME", root);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

type RecordingServer = (
    std::net::SocketAddr,
    Arc<std::sync::Mutex<Vec<String>>>,
    Arc<std::sync::Mutex<Vec<Value>>>,
);

fn spawn_recording() -> RecordingServer {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let targets = Arc::new(std::sync::Mutex::new(Vec::new()));
    let bodies = Arc::new(std::sync::Mutex::new(Vec::new()));
    let t2 = targets.clone();
    let b2 = bodies.clone();
    std::thread::spawn(move || {
        for _ in 0..4 {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
            let mut target = String::new();
            let mut len = 0usize;
            let mut chunked = false;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).is_err() || line.is_empty() {
                    break;
                }
                if target.is_empty() {
                    target = line.split_whitespace().nth(1).unwrap_or("").to_string();
                }
                if let Some((k, v)) = line.split_once(':') {
                    if k.eq_ignore_ascii_case("content-length") {
                        len = v.trim().parse().unwrap_or(0);
                    } else if k.eq_ignore_ascii_case("transfer-encoding")
                        && v.trim().eq_ignore_ascii_case("chunked")
                    {
                        chunked = true;
                    }
                }
                if line == "\r\n" {
                    break;
                }
            }
            let body: Vec<u8> = if chunked {
                let mut out = Vec::new();
                loop {
                    let mut size_line = String::new();
                    if reader.read_line(&mut size_line).is_err() || size_line.is_empty() {
                        break;
                    }
                    let size = usize::from_str_radix(
                        size_line.split(';').next().unwrap_or("0").trim(),
                        16,
                    )
                    .unwrap_or(0);
                    if size == 0 {
                        break;
                    }
                    let mut chunk = vec![0u8; size];
                    if reader.read_exact(&mut chunk).is_err() {
                        break;
                    }
                    out.extend_from_slice(&chunk);
                    let mut term = [0u8; 2];
                    let _ = reader.read_exact(&mut term);
                }
                out
            } else {
                let mut body = vec![0u8; len];
                if len > 0 {
                    let _ = reader.read_exact(&mut body);
                }
                body
            };
            t2.lock().unwrap().push(target);
            if let Ok(v) = serde_json::from_slice::<Value>(&body) {
                b2.lock().unwrap().push(v);
            }
            let reply = serde_json::json!({"id":"r","object":"chat.completion","created":1,
                "model":"fixture","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},
                "finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}})
                .to_string();
            let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", reply.len(), reply);
        }
    });
    (addr, targets, bodies)
}

fn wait_bodies(bodies: &Arc<std::sync::Mutex<Vec<Value>>>) -> bool {
    for _ in 0..50 {
        if !bodies.lock().unwrap().is_empty() {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    false
}

fn save_second(root: &std::path::Path, addr: std::net::SocketAddr) {
    let req = serde_json::json!({"v":1,"id":"s2","op":"providers.save","data":{
        "id":"second","name":"second","implementation":"openai-compatible","api":"chat",
        "endpoint":format!("http://{addr}/v1"),"auth_source":{"kind":"none"}}})
    .to_string();
    assert_eq!(ui_in(root, &req).status.code(), Some(0));
}

fn save_trial(root: &std::path::Path) {
    let req = serde_json::json!({"v":1,"id":"p","op":"profiles.save","data":{
        "base_revision":0,"patch":{"name":"trial","connection":"local-one","model":"saved-model",
        "temperature":0.1,"max_output":111,"context_limit":8192}}})
    .to_string();
    let out = ui_in(root, &req);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert_eq!(one(&out)["data"]["revision"], 1);
}

type TwoEndpoints = (
    tempfile::TempDir,
    Arc<std::sync::Mutex<Vec<Value>>>,
    Arc<std::sync::Mutex<Vec<Value>>>,
);

fn setup_two_endpoints() -> TwoEndpoints {
    let (a, _ta, bodies_a) = spawn_recording();
    let (b, _tb, bodies_b) = spawn_recording();
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("work")).unwrap();
    save_conn(
        dir.path(),
        &format!("http://{a}/v1"),
        serde_json::json!({"kind":"none"}),
    );
    save_second(dir.path(), b);
    save_trial(dir.path());
    (dir, bodies_a, bodies_b)
}

fn turn_req(dir: &std::path::Path, data: Option<Value>, session: &str) -> String {
    let mut req = serde_json::json!({"v":1,"id":"t","op":"turn.run","profile":"trial",
        "profile_revision":1,"cwd":dir.join("work").to_str().unwrap(),
        "prompt":"hello","tools":"none","session":session});
    if let Some(d) = data {
        req["data"] = d;
    }
    req.to_string()
}

#[test]
fn turn_run_use_local_applies_target_and_overrides_to_actual_request() {
    let (dir, bodies_a, bodies_b) = setup_two_endpoints();
    let req = turn_req(
        dir.path(),
        Some(serde_json::json!({"use_local":true,
            "target":{"connection":"second","revision":1},
            "overrides":{"model":"override-model","temperature":0.7,"max_output":777,"context_limit":8192}})),
        "turn-use-local",
    );
    let (decoy, _dt, decoy_bodies) = spawn_recording();
    let out = ui_in_env(
        dir.path(),
        &req,
        &[("LLXPRT_BASE_URL", format!("http://{decoy}/v1"))],
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert_eq!(
        decoy_bodies.lock().unwrap().len(),
        0,
        "env endpoint must receive nothing"
    );
    assert!(
        wait_bodies(&bodies_b),
        "target endpoint must receive the request"
    );
    assert_eq!(
        bodies_a.lock().unwrap().len(),
        0,
        "saved endpoint must receive nothing"
    );
    assert_eq!(bodies_b.lock().unwrap().len(), 1);
    assert_eq!(bodies_b.lock().unwrap()[0]["model"], "override-model");
    assert_eq!(bodies_b.lock().unwrap()[0]["temperature"], 0.7);
    assert_eq!(bodies_b.lock().unwrap()[0]["max_tokens"], 777);
    let doc: Value = serde_json::from_str(
        &std::fs::read_to_string(dir.path().join("profiles").join("trial.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(doc["model"], "saved-model");
    assert_eq!(doc["modelParams"]["temperature"], 0.1);
}

#[test]
fn turn_run_saved_target_without_use_local_uses_saved_connection() {
    let (dir, bodies_a, bodies_b) = setup_two_endpoints();
    let out = ui_in(dir.path(), &turn_req(dir.path(), None, "turn-saved"));
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(wait_bodies(&bodies_a));
    assert_eq!(bodies_a.lock().unwrap().len(), 1);
    assert_eq!(bodies_a.lock().unwrap()[0]["model"], "saved-model");
    assert_eq!(bodies_b.lock().unwrap().len(), 0);
}

#[test]
fn turn_run_stale_connection_revision_refuses_before_network() {
    let (dir, bodies_a, bodies_b) = setup_two_endpoints();
    let req = turn_req(
        dir.path(),
        Some(serde_json::json!({"use_local":true,
            "target":{"connection":"second","revision":99},
            "overrides":{"model":"override-model"}})),
        "turn-stale-conn",
    );
    let out = ui_in(dir.path(), &req);
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(one(&out)["error"]["code"], "stale_revision");
    assert_eq!(bodies_a.lock().unwrap().len(), 0);
    assert_eq!(bodies_b.lock().unwrap().len(), 0);
}

#[test]
fn turn_run_target_mismatch_without_use_local_and_invalid_override_refuse() {
    let (dir, bodies_a, bodies_b) = setup_two_endpoints();
    let req = turn_req(
        dir.path(),
        Some(
            serde_json::json!({"target":{"connection":"second","revision":1},
            "overrides":{"model":"override-model"}}),
        ),
        "turn-mismatch",
    );
    let out = ui_in(dir.path(), &req);
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(one(&out)["error"]["code"], "target_mismatch");
    let req = turn_req(
        dir.path(),
        Some(serde_json::json!({"use_local":true,
            "target":{"connection":"second","revision":1},
            "overrides":{"model":"override-model","temperature":3.0}})),
        "turn-bad-override",
    );
    let out = ui_in(dir.path(), &req);
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(one(&out)["error"]["code"], "invalid_patch");
    assert_eq!(bodies_a.lock().unwrap().len(), 0);
    assert_eq!(bodies_b.lock().unwrap().len(), 0);
}

#[test]
fn models_list_missing_connection_and_bad_limit_are_typed() {
    let dir = tempfile::tempdir().unwrap();
    let req = serde_json::json!({"v":1,"id":"m","op":"models.list","data":{"id":"nope","revision":1,"limit":10}}).to_string();
    let out = ui_in(dir.path(), &req);
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(one(&out)["error"]["code"], "connection_not_found");
    let saved = save_conn(
        dir.path(),
        "http://127.0.0.1:9/v1",
        serde_json::json!({"kind":"none"}),
    );
    assert_eq!(saved["ok"], true);
    let req = serde_json::json!({"v":1,"id":"m","op":"models.list","data":{"id":"local-one","revision":1,"limit":0}}).to_string();
    let out = ui_in(dir.path(), &req);
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(one(&out)["error"]["code"], "invalid_limit");
}

#[test]
fn profiles_save_base_zero_refuses_to_clobber_unmanaged_profile_bytes() {
    let dir = tempfile::tempdir().unwrap();
    save_conn(
        dir.path(),
        "http://127.0.0.1:9/v1",
        serde_json::json!({"kind":"none"}),
    );
    let profiles = dir.path().join("profiles");
    std::fs::create_dir_all(&profiles).unwrap();
    let path = profiles.join("handwritten.json");
    let original = br#"{ "provider":"openai-compatible", "model":"keep-me" }"#;
    std::fs::write(&path, original).unwrap();
    let req = serde_json::json!({"v":1,"id":"p","op":"profiles.save","data":{
        "base_revision":0,"patch":{"name":"handwritten","connection":"local-one","model":"replace-me"}}})
        .to_string();
    let out = ui_in(dir.path(), &req);
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(one(&out)["error"]["code"], "stale_revision");
    assert_eq!(std::fs::read(&path).unwrap(), original);
}

#[test]
fn concurrent_profile_creates_have_one_winner_and_never_clobber_revision() {
    let dir = tempfile::tempdir().unwrap();
    save_conn(
        dir.path(),
        "http://127.0.0.1:9/v1",
        serde_json::json!({"kind":"none"}),
    );
    let root_a = dir.path().to_path_buf();
    let root_b = root_a.clone();
    let root_check = root_a.clone();
    let save = |root: std::path::PathBuf| {
        let req = r#"{"v":1,"id":"p","op":"profiles.save","data":{"base_revision":0,"patch":{"name":"race","connection":"local-one","model":"winner"}}}"#;
        ui_in(&root, req).status.code()
    };
    let first = std::thread::spawn(move || save(root_a));
    let second = std::thread::spawn(move || save(root_b));
    let statuses = [first.join().unwrap(), second.join().unwrap()];
    assert_eq!(
        statuses.iter().filter(|status| **status == Some(0)).count(),
        1
    );
    assert_eq!(
        statuses.iter().filter(|status| **status == Some(2)).count(),
        1
    );
    let doc: Value =
        serde_json::from_slice(&std::fs::read(root_check.join("profiles/race.json")).unwrap())
            .unwrap();
    assert_eq!(doc["llxprt-revision"], 1);
    assert_eq!(doc["model"], "winner");
}

#[test]
fn unsupported_profile_settings_are_refused_before_write() {
    let dir = tempfile::tempdir().unwrap();
    save_conn(
        dir.path(),
        "http://127.0.0.1:9/v1",
        serde_json::json!({"kind":"none"}),
    );
    let req = r#"{"v":1,"id":"p","op":"profiles.save","data":{"base_revision":0,"patch":{"name":"reject","connection":"local-one","model":"m","provider":"codex"}}}"#;
    let out = ui_in(dir.path(), req);
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(one(&out)["error"]["code"], "invalid_patch");
    assert!(!dir.path().join("profiles/reject.json").exists());
}

#[test]
fn keychain_connection_auth_is_used_by_turn_through_named_key_abstraction() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (request_tx, request_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut bytes = [0u8; 4096];
        let read = stream.read(&mut bytes).unwrap();
        request_tx
            .send(String::from_utf8_lossy(&bytes[..read]).into_owned())
            .unwrap();
        let body = r#"{"id":"r","object":"chat.completion","created":1,"model":"fixture","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}"#;
        let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body);
    });
    let dir = tempfile::tempdir().unwrap();
    let saved = save_conn(
        dir.path(),
        &format!("http://{addr}/v1"),
        serde_json::json!({"kind":"keychain","ref":"ui-synthetic-keychain-453"}),
    );
    assert_eq!(saved["ok"], true, "{saved}");
    let profile = r#"{"v":1,"id":"p","op":"profiles.save","data":{"base_revision":0,"patch":{"name":"keyed","connection":"local-one","model":"synthetic-model"}}}"#;
    assert_eq!(ui_in(dir.path(), profile).status.code(), Some(0));
    let cwd = dir.path().join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let request = serde_json::json!({"v":1,"id":"t","op":"turn.run","profile":"keyed","profile_revision":1,"cwd":cwd,"prompt":"hello","tools":"none","session":"turn-keychain-synthetic"}).to_string();
    let out = ui_in_env(
        dir.path(),
        &request,
        &[(
            "LLXPRT_PROVIDER_KEY_UI_SYNTHETIC_KEYCHAIN_453",
            "synthetic-auth-453".into(),
        )],
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let wire = request_rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .unwrap();
    assert!(wire
        .to_ascii_lowercase()
        .contains("authorization: bearer synthetic-auth-453"));
}
