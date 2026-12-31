use serde_json::{Value, json};
use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    path::Path,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};
const PROJECT: &str = env!("CARGO_BIN_EXE_llxprt-project");
fn exec(root: &Path, ui: bool, q: Value) -> Value {
    exec_bin(root, ui, q, Path::new(PROJECT))
}
fn exec_bin(root: &Path, ui: bool, mut q: Value, exe: &Path) -> Value {
    q["v"] = json!(1);
    let mut c = if ui {
        q["id"] = json!("test");
        let mut c = Command::new(Path::new(PROJECT).with_file_name("llxprt-code-rs"));
        c.args(["ui", "--api-version", "1"]);
        c
    } else {
        let mut c = Command::new(exe);
        c.args(["request", "--json"]);
        c
    };
    let mut child = c
        .env_clear()
        .env("HOME", root)
        .env("LLXPRT_CONFIG_HOME", root)
        .env("LLXPRT_PROJECT_TEST_ROOT", root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    write!(child.stdin.take().unwrap(), "{q}").unwrap();
    let out = child.wait_with_output().unwrap();
    serde_json::from_slice(&out.stdout).unwrap()
}
fn call(root: &Path, q: Value) -> Value {
    let v = exec(root, false, q);
    assert_eq!(v["ok"], true, "{v}");
    v
}
fn fixture(root: &Path) -> TcpListener {
    setup(root, false)
}
fn setup(root: &Path, streaming: bool) -> TcpListener {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    l.set_nonblocking(true).unwrap();
    for q in [
        json!({"op":"providers.save","data":{"name":"local-one","implementation":"openai-compatible","api":"chat","endpoint":format!("http://{}/v1",l.local_addr().unwrap()),"auth_source":{"kind":"none"}}}),
        json!({"op":"profiles.save","data":{"base_revision":0,"patch":{"name":"trial","connection":"local-one","model":"saved-model","streaming":streaming,"temperature":0.1,"max_output":111,"context_limit":8192}}}),
    ] {
        let v = exec(root, true, q);
        assert_eq!(v["ok"], true, "{v}");
    }
    call(
        root,
        json!({"op":"profiles.set","expected_rev":0,"key":"profiles","profiles":{"trial":"1"}}),
    );
    l
}
fn submit(root: &Path, name: &str) -> Value {
    let p = call(
        root,
        json!({"op":"project.create","key":name,"workspace":root,"name":name,"profile":"trial"}),
    );
    json!({"op":"session.submit","session":p["session"],"project":p["project"],"key":format!("run-{name}"),"prompt":"canary prompt","tools":"none","wall_ms":20000})
}
fn wait<T>(mut check: impl FnMut() -> Option<T>) -> T {
    let start = Instant::now();
    loop {
        if let Some(x) = check() {
            return x;
        }
        assert!(start.elapsed() < Duration::from_secs(12));
        thread::sleep(Duration::from_millis(25));
    }
}
fn accept(l: &TcpListener) -> TcpStream {
    read_request(wait(|| l.accept().ok()).0)
}
fn read_request(mut s: TcpStream) -> TcpStream {
    use std::io::{BufRead, BufReader};
    s.set_nonblocking(false).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(4))).unwrap();
    let mut reader = BufReader::new(&mut s);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    assert!(line.starts_with("POST /v1/chat/completions "));
    let mut length = None;
    loop {
        line.clear();
        assert!(reader.read_line(&mut line).unwrap() > 0);
        if line == "\r\n" {
            break;
        }
        if let Some((key, val)) = line.split_once(':')
            && key.eq_ignore_ascii_case("content-length")
        {
            length = Some(val.trim().parse::<usize>().unwrap());
        }
    }
    let mut buf = Vec::new();
    if let Some(n) = length {
        buf.resize(n, 0);
        reader.read_exact(&mut buf).unwrap();
    } else {
        loop {
            line.clear();
            reader.read_line(&mut line).unwrap();
            let n = usize::from_str_radix(line.trim(), 16).unwrap();
            let offset = buf.len();
            buf.resize(offset + n, 0);
            reader.read_exact(&mut buf[offset..]).unwrap();
            let mut crlf = [0; 2];
            reader.read_exact(&mut crlf).unwrap();
            assert_eq!(&crlf, b"\r\n");
            if n == 0 {
                break;
            }
        }
    }
    let body: Value = serde_json::from_slice(&buf).unwrap();
    assert_eq!(body["model"], "saved-model");
    assert!(body["tools"].is_null() || body["tools"] == json!([]));
    assert!(body["messages"].to_string().contains("canary prompt"));
    s
}
fn answer(mut s: TcpStream) {
    let body = r#"{"id":"x","object":"chat.completion","created":1,"model":"saved-model","choices":[{"index":0,"message":{"role":"assistant","content":"canary reply"},"finish_reason":"stop"}]}"#;
    write!(s,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).unwrap();
}
fn get(root: &Path, r: &Value) -> Value {
    call(root, json!({"op":"run.get","run":r["run"]}))
}
#[test]
fn negotiated_worker() {
    let tmp = tempfile::tempdir_in(".").unwrap();
    let v = exec(tmp.path(), true, json!({"op":"capabilities"}));
    assert_eq!(v["data"]["managed_jsonl"], 1);
}
#[test]
fn demo_detach() {
    let tmp = tempfile::tempdir_in(".").unwrap();
    let root = tmp.path();
    let l = fixture(root);
    let a = submit(root, "a");
    let b = submit(root, "b");
    let db = root.join(".llxprt-project/catalog.db");
    let before = db.metadata().unwrap().len();
    let (x, y) = thread::scope(|scope| {
        let c = scope.spawn(|| call(root, a.clone()));
        let d = call(root, b);
        (c.join().unwrap(), d)
    });
    assert_ne!(x["run"], y["run"]);
    let s = accept(&l);
    let t = accept(&l);
    let live = wait(|| {
        let live = get(root, &x);
        (live["snapshot"]["kind"] == "started").then_some(live)
    });
    assert_eq!(live["snapshot"]["prompt"], "canary prompt");
    assert!(matches!(x["wake"].as_str(), Some("active" | "started")));
    assert_ne!(x["wake"], y["wake"]);
    assert_private(root);
    assert_eq!(live["state"], "running");
    assert_eq!(live["epoch"], get(root, &y)["epoch"]);
    assert_eq!(call(root, a)["run"], x["run"]);
    answer(s);
    answer(t);
    for r in [x, y] {
        let v = wait(|| {
            let v = get(root, &r);
            (v["state"] != "running").then_some(v)
        });
        assert_eq!(v["state"], "succeeded", "{v}");
        let history = exec(
            root,
            true,
            json!({"op":"history.page","mode":"tail","session":r["session"],"cwd":root}),
        );
        assert!(history.to_string().contains("canary reply"), "{history}");
        assert_eq!(history["data"], v["snapshot"]["history"]);
        assert_eq!(history["data"]["journal"], v["snapshot"]["head"]["journal"]);
        for field in ["branch", "attempt", "turn"] {
            assert_eq!(history["data"]["slices"][0][field], v["snapshot"][field]);
        }
        println!(
            "epoch={} run={} session={} branch={} journal={} turn={} attempt={} succeeded",
            live["epoch"],
            r["run"],
            r["session"],
            v["snapshot"]["branch"],
            history["data"]["journal"],
            v["snapshot"]["turn"],
            v["snapshot"]["attempt"]
        );
        assert!(
            history
                .to_string()
                .contains(v["snapshot"]["branch"].as_str().unwrap())
        );
    }
    idle(root);
    println!(
        "catalog bytes: registered={before} completed={}; fixture process group gone",
        db.metadata().unwrap().len()
    );
    assert_private(root);
    assert!(l.accept().is_err());
}
fn owner(root: &Path) -> i32 {
    std::fs::read_to_string(root.join(".llxprt-project/owner"))
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}
fn idle(root: &Path) {
    let pid = owner(root);
    let lock = std::fs::File::open(root.join(".llxprt-project")).unwrap();
    wait(|| lock.try_lock().ok());
    // SAFETY: signal zero checks the fixture's private session group only.
    wait(|| {
        (unsafe { libc::killpg(pid, 0) } == -1
            && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH))
        .then_some(())
    });
}
fn assert_private(root: &Path) {
    for file in std::fs::read_dir(root.join(".llxprt-project")).unwrap() {
        let bytes = std::fs::read(file.unwrap().path()).unwrap();
        assert!(!bytes.windows(6).any(|w| w == b"canary"));
    }
}
fn end(root: &Path, r: &Value) -> Value {
    wait(|| {
        let v = get(root, r);
        (!matches!(v["state"].as_str(), Some("queued" | "running"))).then_some(v)
    })
}
#[test]
fn loss_eof_and_no_replay() {
    let tmp = tempfile::tempdir_in(".").unwrap();
    let root = tmp.path();
    let l = fixture(root);
    let a = submit(root, "a");
    let x = call(root, a.clone());
    let y = call(root, submit(root, "b"));
    let mut s = accept(&l);
    let mut t = accept(&l);
    let pid = owner(root);
    // SAFETY: only kill this test's live detached session leader, while the
    // loopback turn is held open and the lifetime lock is held.
    assert!(pid > 1);
    assert!(
        std::fs::File::open(root.join(".llxprt-project"))
            .unwrap()
            .try_lock()
            .is_err()
    );
    unsafe {
        assert_eq!(libc::getsid(pid), pid);
        assert_eq!(libc::kill(pid, libc::SIGKILL), 0);
    }
    let mut bytes = vec![];
    s.read_to_end(&mut bytes).unwrap();
    t.read_to_end(&mut bytes).unwrap();
    assert!(bytes.is_empty());
    idle(root);
    let v = get(root, &x);
    assert_eq!(get(root, &y)["state"], "interrupted");
    assert_eq!(v["state"], "interrupted", "{v}");
    assert_eq!(v["snapshot"]["reason"], "owner_lost");
    assert_eq!(call(root, a)["run"], x["run"]);
    idle(root);
    assert!(l.accept().is_err());
}
#[test]
fn capacity_and_writer_exclusion() {
    let tmp = tempfile::tempdir_in(".").unwrap();
    let root = tmp.path();
    let l = fixture(root);
    let mut runs = vec![];
    for i in 0..5 {
        let mut q = submit(root, &format!("p{i}"));
        runs.push(call(root, q.clone()));
        q["key"] = json!(format!("extra{i}"));
        assert_eq!(exec(root, false, q)["error"], "managed_active");
    }
    let mut held: Vec<_> = (0..4).map(|_| accept(&l)).collect();
    assert!(l.accept().is_err());
    assert_eq!(
        runs.iter()
            .filter(|r| get(root, r)["state"] == "queued")
            .count(),
        1
    );
    answer(held.pop().unwrap());
    held.push(accept(&l));
    for s in held {
        answer(s)
    }
    for r in runs {
        assert_eq!(end(root, &r)["state"], "succeeded");
    }
    idle(root);
    assert!(l.accept().is_err());
}
#[test]
fn idle_exit_race() {
    let tmp = tempfile::tempdir_in(".").unwrap();
    let root = tmp.path();
    let l = fixture(root);
    let requests: Vec<_> = (0..8).map(|i| submit(root, &format!("p{i}"))).collect();
    let mut runs = vec![];
    for q in requests {
        runs.push(call(root, q));
        answer(accept(&l));
        thread::sleep(Duration::from_millis(15));
    }
    for r in runs {
        assert_eq!(end(root, &r)["state"], "succeeded");
    }
    idle(root);
    assert!(l.accept().is_err());
}
#[test]
fn failed_startup_and_incompatible_worker() {
    let tmp = tempfile::tempdir_in(".").unwrap();
    let root = tmp.path();
    let l = fixture(root);
    let mut q = submit(root, "a");
    q["tools"] = json!("native");
    assert_eq!(exec(root, false, q.clone())["error"], "invalid_request");
    q["tools"] = json!("none");
    let client = root.join("client");
    std::fs::copy(PROJECT, &client).unwrap();
    let r = exec_bin(root, false, q.clone(), &client);
    assert_eq!(r["wake"], "wake_failed", "{r}");
    assert_eq!(r["state"], "queued");
    assert_eq!(
        exec_bin(root, false, json!({"op":"run.get","run":r["run"]}), &client)["state"],
        "queued"
    );
    std::fs::copy(PROJECT, root.join("llxprt-project")).unwrap();
    std::fs::copy(PROJECT, root.join("llxprt-code-rs")).unwrap();
    let again = exec_bin(root, false, q, &client);
    assert_eq!(again["run"], r["run"]);
    assert_eq!(again["wake"], "started");
    assert_eq!(end(root, &r)["snapshot"]["reason"], "unsupported_worker");
    idle(root);
    assert!(l.accept().is_err());
}
#[test]
fn stderr_overflow_then_final() {
    let tmp = tempfile::tempdir_in(".").unwrap();
    let root = tmp.path();
    let l = setup(root, true);
    let r = call(root, submit(root, "a"));
    let mut s = accept(&l);
    s.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n")
        .unwrap();
    for i in 0..120 {
        let chunk = json!({"id":"x","object":"chat.completion.chunk","created":1,"model":"saved-model","choices":[{"index":0,"delta":{"content":"canary".repeat(64)},"finish_reason":if i==119{Some("stop")}else{None}}]});
        write!(s, "data: {chunk}\n\n").unwrap();
    }
    s.write_all(b"data: [DONE]\n\n").unwrap();
    drop(s);
    let v = end(root, &r);
    assert_eq!(v["state"], "succeeded", "{v}");
    let ev = call(
        root,
        json!({"op":"run.events","run":r["run"],"after_seq":0}),
    );
    assert_eq!(ev["gap"], true);
    assert!(ev.to_string().len() < 65536);
    let events = ev["events"].as_array().unwrap();
    assert!(events.len() <= 32);
    assert!(
        events
            .windows(2)
            .all(|p| p[0]["seq"].as_u64().unwrap() + 1 == p[1]["seq"])
    );
    println!(
        "stderr overflow: gap={}, retained={}, bytes={}, seq={}",
        ev["gap"],
        events.len(),
        ev.to_string().len(),
        ev["seq"]
    );
    idle(root);
    assert_private(root);
}
#[test]
fn external_busy_and_head_mismatch() {
    let tmp = tempfile::tempdir_in(".").unwrap();
    let root = tmp.path();
    let l = fixture(root);
    let mut q = submit(root, "a");
    let external = json!({"op":"turn.run","tools":"none","session":q["session"],"cwd":root,"profile":"trial","profile_revision":1,"prompt":"canary prompt"});
    thread::scope(|scope| {
        let cli = scope.spawn(|| exec(root, true, external));
        let s = accept(&l);
        let x = call(root, q.clone());
        let busy = end(root, &x);
        answer(s);
        assert_eq!(cli.join().unwrap()["ok"], true);
        assert_eq!(busy["state"], "external_busy", "{busy}");
        idle(root);
    });
    q["key"] = json!("stale");
    let r = call(root, q);
    let v = end(root, &r);
    assert_eq!(v["state"], "failed", "{v}");
    assert_eq!(v["snapshot"]["reason"], "managed_mismatch");
    idle(root);
    assert!(l.accept().is_err());
}
#[test]
fn deliberate_next_turn_checks_native_cursor() {
    let tmp = tempfile::tempdir_in(".").unwrap();
    let root = tmp.path();
    let l = fixture(root);
    let mut q = submit(root, "a");
    let x = call(root, q.clone());
    answer(accept(&l));
    let v = end(root, &x);
    assert_eq!(v["state"], "succeeded");
    idle(root);
    q["key"] = json!("another");
    let y = call(root, q);
    let s = accept(&l);
    let live = wait(|| {
        let v = get(root, &y);
        (v["snapshot"]["kind"] == "started").then_some(v)
    });
    assert_eq!(live["snapshot"]["history"], v["snapshot"]["history"]);
    answer(s);
    let w = end(root, &y);
    assert_eq!(w["state"], "succeeded", "{w}");
    assert_eq!(w["snapshot"]["turn"], 2);
    assert!(w["epoch"].as_u64() > v["epoch"].as_u64());
    idle(root);
}
#[test]
fn stale_profile_and_deadline() {
    let tmp = tempfile::tempdir_in(".").unwrap();
    let root = tmp.path();
    let l = fixture(root);
    let mut q = submit(root, "a");
    q["wall_ms"] = json!(0);
    assert_eq!(exec(root, false, q.clone())["error"], "invalid_request");
    q["wall_ms"] = json!(2000);
    let r = call(root, q);
    let mut s = accept(&l);
    let mut bytes = vec![];
    s.read_to_end(&mut bytes).unwrap();
    let v = end(root, &r);
    assert_ne!(v["state"], "succeeded");
    idle(root);
    let q = submit(root, "b");
    let patch = exec(
        root,
        true,
        json!({"op":"profiles.save","data":{"base_revision":1,"patch":{"name":"trial","connection":"local-one","model":"saved-model","temperature":0.2,"max_output":111,"context_limit":8192}}}),
    );
    assert_eq!(patch["ok"], true, "{patch}");
    let r = call(root, q);
    let v = end(root, &r);
    assert_eq!(v["state"], "failed", "{v}");
    assert_eq!(v["snapshot"]["reason"], "stale_revision");
    idle(root);
    assert!(l.accept().is_err());
}
#[test]
fn partial_stream_is_not_success() {
    let tmp = tempfile::tempdir_in(".").unwrap();
    let root = tmp.path();
    let l = setup(root, true);
    let mut q = submit(root, "partial");
    q["wall_ms"] = json!(2500);
    let r = call(root, q.clone());
    let mut s = accept(&l);
    s.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n")
        .unwrap();
    let chunk = json!({"id":"x","object":"chat.completion.chunk","created":1,"model":"saved-model","choices":[{"index":0,"delta":{"content":"partial canary"},"finish_reason":null}]});
    write!(s, "data: {chunk}\n\n").unwrap();
    wait(|| {
        call(root, json!({"op":"run.events","run":r["run"]}))
            .to_string()
            .contains("partial canary")
            .then_some(())
    });
    let v = end(root, &r);
    assert_eq!(v["state"], "interrupted", "{v}");
    assert_eq!(v["snapshot"]["reason"], "deadline");
    q["prompt"] = json!("changed");
    assert_eq!(exec(root, false, q)["error"], "operation_conflict");
    idle(root);
    assert_private(root);
    assert!(l.accept().is_err());
}

#[test]
fn review_replaced_owner_lock_cannot_fence_live_owner() {
    let tmp = tempfile::tempdir_in(".").unwrap();
    let root = tmp.path();
    let l = fixture(root);
    let r = call(root, submit(root, "first"));
    let stream = accept(&l);
    let path = root.join(".llxprt-project/owner");
    let saved = path.with_extension("saved");
    std::fs::rename(&path, &saved).unwrap();
    let check = exec(root, false, json!({"op":"run.get","run":r["run"]}));
    std::fs::rename(&saved, &path).unwrap();
    answer(stream);
    idle(root);
    assert_eq!(check["state"], "running", "{check}");
    assert_eq!(check["wake"], "active");
    let done = get(root, &r);
    assert_eq!(done["epoch"], check["epoch"]);
    assert_eq!(done["state"], "succeeded");
}

#[test]
fn review_missing_event_tail_is_not_a_clean_page() {
    let tmp = tempfile::tempdir_in(".").unwrap();
    let root = tmp.path();
    let l = fixture(root);
    let r = call(root, submit(root, "first"));
    answer(accept(&l));
    let v = end(root, &r);
    idle(root);
    let db = rusqlite::Connection::open(root.join(".llxprt-project/catalog.db")).unwrap();
    db.execute(
        "DELETE FROM event WHERE seq=?",
        [v["seq"].as_u64().unwrap()],
    )
    .unwrap();
    drop(db);
    let page = exec(root, false, json!({"op":"run.events","run":r["run"]}));
    assert_eq!(
        page["error"], "protected_state",
        "gap={} next={} seq={}",
        page["gap"], page["next_seq"], page["seq"]
    );
}

#[test]
fn review_detach_before_ack_still_drains_committed_work() {
    use std::os::unix::process::CommandExt;
    let tmp = tempfile::tempdir_in(".").unwrap();
    let root = tmp.path();
    let l = fixture(root);
    let client = root.join("client");
    std::fs::copy(PROJECT, &client).unwrap();
    let r = exec_bin(root, false, submit(root, "pending"), &client);
    assert_eq!(r["wake"], "wake_failed");
    let dir = root.join(".llxprt-project");
    let db = rusqlite::Connection::open(dir.join("catalog.db")).unwrap();
    db.execute_batch("BEGIN IMMEDIATE").unwrap();
    let mut cmd = Command::new(PROJECT);
    cmd.env_clear()
        .env("HOME", root)
        .env("LLXPRT_CONFIG_HOME", root)
        .env("LLXPRT_PROJECT_TEST_ROOT", root)
        .current_dir(&dir)
        .arg("runner")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    // SAFETY: setsid is async-signal-safe and affects only the test child.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() < 0 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
    let mut runner = cmd.spawn().unwrap();
    drop(runner.stdout.take());
    db.execute_batch("COMMIT").unwrap();
    drop(db);
    let stream = wait(|| {
        l.accept()
            .ok()
            .map(|p| Some(p.0))
            .or_else(|| runner.try_wait().unwrap().map(|_| None))
    });
    if let Some(s) = stream {
        answer(read_request(s));
    }
    assert!(
        runner.wait().unwrap().success(),
        "owner abandoned queued receipt on broken ACK"
    );
    assert_eq!(get(root, &r)["state"], "succeeded");
    idle(root);
    assert!(l.accept().is_err());
}

#[test]
fn review_invalid_config_or_missing_native_head_creates_no_journal() {
    use std::os::unix::fs::MetadataExt;
    let tmp = tempfile::tempdir_in(".").unwrap();
    let root = tmp.path();
    let l = fixture(root);
    let m = root.metadata().unwrap();
    let id = json!([m.dev(), m.ino()]);
    for (config, head) in [(json!([0, 0]), Value::Null), (id.clone(), json!({"tip":1}))] {
        let q = json!({"v":1,"id":"run-test","op":"turn.run","session":"untouched","cwd":root,"profile":"trial","profile_revision":1,"tools":"none","prompt":"canary prompt","data":{"managed":{"epoch":1,"config_identity":config,"cwd_identity":id,"expected_head":head,"environment":"discussion","limits":{"tool_calls":0,"wall_ms":1000}}}});
        let mut child = Command::new(Path::new(PROJECT).with_file_name("llxprt-code-rs"))
            .env_clear()
            .env("HOME", root)
            .env("LLXPRT_CONFIG_HOME", root)
            .args(["ui", "--api-version", "1", "--jsonl"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        writeln!(input, "{q}").unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(!out.status.success());
        assert!(l.accept().is_err());
        assert!(
            !root.join("code-rs-sessions").exists(),
            "invalid grant mutated native storage"
        );
    }
}

#[test]
fn queued_workspace_replacement_blocks_only_that_run() {
    let tmp = tempfile::tempdir_in(".").unwrap();
    let root = tmp.path();
    let listener = fixture(root);
    let workspace = root.join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let p = call(
        root,
        json!({"op":"project.create","key":"p","name":"p","workspace":workspace,"profile":"trial"}),
    );
    let client = root.join("client");
    std::fs::copy(PROJECT, &client).unwrap();
    let queued = exec_bin(
        root,
        false,
        json!({"op":"session.submit","key":"queued","session":p["session"],"project":p["project"],"tools":"none","prompt":"canary prompt","wall_ms":5000}),
        &client,
    );
    assert_eq!(queued["wake"], "wake_failed");
    let other = submit(root, "other");
    std::fs::rename(&workspace, root.join("saved")).unwrap();
    std::fs::create_dir(&workspace).unwrap();
    let r = call(root, other);
    answer(accept(&listener));
    assert_eq!(end(root, &r)["state"], "succeeded");
    let blocked = end(root, &queued);
    assert_eq!(blocked["state"], "failed");
    assert_eq!(blocked["snapshot"]["reason"], "binding_changed");
    idle(root);
    assert!(listener.accept().is_err());
}

#[test]
fn simultaneous_attach_and_retry_wake_one_queued_receipt() {
    let tmp = tempfile::tempdir_in(".").unwrap();
    let root = tmp.path();
    let l = fixture(root);
    let client = root.join("client");
    std::fs::copy(PROJECT, &client).unwrap();
    let request = submit(root, "waiting");
    let receipt = exec_bin(root, false, request.clone(), &client);
    assert_eq!(receipt["wake"], "wake_failed");
    assert!(l.accept().is_err());
    let (view, retry) = thread::scope(|scope| {
        let pending = scope.spawn(|| get(root, &receipt));
        let retry = call(root, request);
        (pending.join().unwrap(), retry)
    });
    assert_eq!(retry["run"], receipt["run"]);
    assert_eq!(view["run"], receipt["run"]);
    let mut statuses = [
        view["wake"].as_str().unwrap(),
        retry["wake"].as_str().unwrap(),
    ];
    statuses.sort();
    assert_eq!(statuses, ["active", "started"]);
    answer(accept(&l));
    idle(root);
    let done = get(root, &receipt);
    assert_eq!(done["epoch"], 1);
    assert_eq!(done["state"], "succeeded");
    assert!(l.accept().is_err());
}

#[test]
fn managed_active_during_catalog_reads() {
    use llxprt_project::{Catalog, Error, Request};
    let tmp = tempfile::tempdir_in(".").unwrap();
    let root = tmp.path();
    let l = fixture(root);
    let mut q = submit(root, "busy");
    let run = call(root, q.clone());
    let held = accept(&l);
    q["v"] = json!(1);
    q["key"] = json!("extra");
    let catalog = Catalog::fixture(root.into());
    thread::scope(|scope| {
        scope.spawn(|| {
            for _ in 0..500 {
                call(root, json!({"op":"project.list"}));
            }
        });
        for _ in 0..3000 {
            let request = Request::parse(q.to_string().as_bytes()).unwrap();
            let err = catalog.execute(request).unwrap_err();
            assert!(matches!(err, Error::Active), "{err:?}");
        }
    });
    answer(held);
    assert_eq!(end(root, &run)["state"], "succeeded");
    idle(root);
    assert!(l.accept().is_err());
}
