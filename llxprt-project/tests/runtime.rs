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
// Default Cargo builds put these independent workspaces in different target
// trees. Stage a private installation for tests only; never broaden production
// executable lookup. An explicit shared target always takes precedence.
fn project(root: &Path) -> std::path::PathBuf {
    let project = Path::new(PROJECT);
    let profile = project.parent().unwrap().file_name().unwrap();
    let checkout = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let worker = checkout.join("target").join(profile).join("llxprt-code-rs");
    if std::env::var_os("CARGO_TARGET_DIR").is_some() || !worker.is_file() {
        return project.to_owned();
    }
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    for path in [project, &worker] {
        let dest = bin.join(path.file_name().unwrap());
        if let Err(e) = std::fs::hard_link(path, dest) {
            assert_eq!(e.kind(), std::io::ErrorKind::AlreadyExists, "{e}");
        }
    }
    bin.join("llxprt-project")
}
// Keep the negative fixtures in private sibling layouts, but reuse the
// already executable inode. Parallel cold copies on macOS can consume the
// runner ACK and worker probe budgets before the fixture exchanges a frame.
fn stage_project(dest: impl AsRef<Path>) {
    if let Err(e) = std::fs::hard_link(PROJECT, &dest) {
        assert_eq!(e.kind(), std::io::ErrorKind::CrossesDevices, "{e}");
        std::fs::copy(PROJECT, dest).unwrap();
    }
}
fn exec(root: &Path, ui: bool, q: Value) -> Value {
    exec_bin(root, ui, q, &project(root))
}
fn exec_bin(root: &Path, ui: bool, mut q: Value, exe: &Path) -> Value {
    q["v"] = json!(1);
    let mut c = if ui {
        q["id"] = json!("test");
        let mut c = Command::new(project(root).with_file_name("llxprt-code-rs"));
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
fn read_body(mut s: TcpStream) -> (TcpStream, Value) {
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
    (s, body)
}
fn read_request(s: TcpStream) -> TcpStream {
    let (s, body) = read_body(s);
    assert!(body["tools"].is_null() || body["tools"] == json!([]));
    assert!(body["messages"].to_string().contains("canary prompt"));
    assert!(!body["messages"].to_string().contains("canary steer"));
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
    assert_eq!(v["data"]["managed_controls"], 1);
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
    // A parallel fixture can fork while we hold the election probe. Don't
    // let its inherited descriptor suppress the next recovery election.
    lock.unlock().unwrap();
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
    stage_project(&client);
    let r = exec_bin(root, false, q.clone(), &client);
    assert_eq!(r["wake"], "wake_failed", "{r}");
    assert_eq!(r["state"], "queued");
    assert_eq!(
        exec_bin(root, false, json!({"op":"run.get","run":r["run"]}), &client)["state"],
        "queued"
    );
    stage_project(root.join("llxprt-project"));
    stage_project(root.join("llxprt-code-rs"));
    let again = exec_bin(root, false, q, &client);
    assert_eq!(again["run"], r["run"]);
    assert_eq!(again["wake"], "started", "{again}");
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
    stage_project(&client);
    let r = exec_bin(root, false, submit(root, "pending"), &client);
    assert_eq!(r["wake"], "wake_failed");
    let dir = root.join(".llxprt-project");
    let db = rusqlite::Connection::open(dir.join("catalog.db")).unwrap();
    db.execute_batch("BEGIN IMMEDIATE").unwrap();
    let mut cmd = Command::new(project(root));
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
        let mut child = Command::new(project(root).with_file_name("llxprt-code-rs"))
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
    stage_project(&client);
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
    stage_project(&client);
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

fn queue(root: &Path, mut q: Value, predecessor: &Value, key: &str) -> Value {
    q["key"] = json!(key);
    q["predecessor"] = predecessor["run"].clone();
    call(root, q)
}
#[test]
fn r4_demo_epoch_queue_and_cancel() {
    let tmp = tempfile::tempdir_in(".").unwrap();
    let root = tmp.path();
    let l = fixture(root);
    let q = submit(root, "a");
    let a = call(root, q.clone());
    let s = accept(&l);
    let b = call(root, submit(root, "b"));
    let mut t = accept(&l);
    let a2 = queue(root, q, &a, "a2");
    assert_eq!(get(root, &a2)["state"], "queued");
    let live = wait(|| {
        let v = get(root, &a);
        (v["snapshot"]["kind"] == "started").then_some(v)
    });
    let epoch = &live["epoch"];
    let mut n =
        json!({"op":"run.nudge","key":"steer","run":a["run"],"epoch":999,"text":"canary steer"});
    assert_eq!(exec(root, false, n.clone())["error"], "stale_revision");
    n["epoch"] = epoch.clone();
    for _ in 0..2 {
        assert_eq!(call(root, n.clone())["status"], "pending");
    }
    wait(|| (get(root, &a)["controls"][0]["status"] == "received").then_some(()));
    let mut cancel = json!({"op":"run.cancel","key":"stop","run":b["run"],"epoch":epoch});
    call(root, cancel.clone());
    assert_eq!(t.read(&mut [0]).unwrap(), 0);
    let stopped = end(root, &b);
    assert_eq!(stopped["state"], "cancelled");
    assert_eq!(stopped["controls"], json!([]));
    assert!(l.accept().is_err());
    answer(s);
    let v = end(root, &a);
    assert_eq!(v["state"], "succeeded", "{v}");
    assert_eq!(v["controls"][0]["status"], "unsent");
    assert_eq!(v["controls"].as_array().unwrap().len(), 1);
    cancel["run"] = a["run"].clone();
    cancel["key"] = json!("late");
    assert_eq!(call(root, cancel)["state"], "succeeded");
    n["key"] = json!("late-nudge");
    assert_eq!(exec(root, false, n)["ok"], false);
    answer(accept(&l));
    let next = end(root, &a2);
    assert_eq!(next["snapshot"]["turn"], 2);
    assert_eq!(next["controls"], json!([]));
    idle(root);
    assert_private(root);
    let draft = call(
        root,
        json!({"op":"run.get","run":a["run"],"control":v["controls"][0]["id"]}),
    );
    assert_eq!(draft["text"], "canary steer");
    assert!(l.accept().is_err());
    println!(
        "epoch {epoch}: A received -> unsent, succeeded; B cancelled; A2 turn 2; three provider requests; idle"
    );
}
#[test]
fn r4_key_outage_stops_worker() {
    let tmp = tempfile::tempdir_in(".").unwrap();
    let root = tmp.path();
    let l = fixture(root);
    let q = submit(root, "a");
    let a = call(root, q.clone());
    let mut s = accept(&l);
    wait(|| (get(root, &a)["snapshot"]["kind"] == "started").then_some(()));
    let key = root.join(".llxprt-project/catalog.key");
    let saved = root.join("saved");
    std::fs::rename(&key, &saved).unwrap();
    let eof = s.read(&mut [0]);
    std::fs::rename(saved, key).unwrap();
    if eof.is_err() {
        answer(s);
        idle(root);
    }
    assert_eq!(eof.unwrap(), 0);
    idle(root);
    assert_eq!(get(root, &a)["state"], "interrupted");
    call(root, q);
    idle(root);
    assert!(l.accept().is_err());
}

fn kill_at_boundary(root: &Path) {
    wait(|| root.join("at-boundary").is_file().then_some(()));
    let pid = owner(root);
    assert!(
        pid > 1
            && std::fs::File::open(root.join(".llxprt-project"))
                .unwrap()
                .try_lock()
                .is_err()
    );
    // SAFETY: the held fixture's isolated session leader owns the lifetime lock.
    unsafe {
        assert_eq!(libc::getsid(pid), pid);
        assert_eq!(libc::kill(pid, libc::SIGKILL), 0);
    }
    idle(root);
}
#[test]
fn r4_crash_at_dispatch_no_replay_and_resume() {
    for point in ["before-launch", "before-write", "after-write", "terminal"] {
        let tmp = tempfile::tempdir_in(".").unwrap();
        let root = tmp.path();
        let l = fixture(root);
        let hold = root.join(format!("hold-{point}"));
        std::fs::write(&hold, []).unwrap();
        let q = submit(root, "a");
        let a = call(root, q.clone());
        let mut next = q.clone();
        next["prompt"] = json!("canary prompt two");
        let a2 = queue(root, next, &a, "next");
        let live = get(root, &a);
        if point == "terminal" {
            std::fs::write(root.join("lose-disposition"), []).unwrap();
            let s = accept(&l);
            wait(|| (get(root, &a)["snapshot"]["nudges"] == true).then_some(()));
            call(
                root,
                json!({"op":"run.nudge","run":a["run"],"epoch":live["epoch"],"text":"canary steer","key":"steer"}),
            );
            wait(|| (get(root, &a)["controls"][0]["status"] == "received").then_some(()));
            answer(s);
            wait(|| root.join("at-boundary").is_file().then_some(()));
            assert_eq!(get(root, &a)["controls"][0]["status"], "received");
        } else if point == "after-write" {
            let _s = accept(&l);
            kill_at_boundary(root);
        }
        if point != "after-write" {
            kill_at_boundary(root);
        }
        std::fs::remove_file(hold).unwrap();
        let lost = get(root, &a);
        assert_eq!(lost["state"], "interrupted", "{lost}");
        assert_eq!(get(root, &a2)["state"], "paused");
        assert_eq!(call(root, q)["run"], a["run"]);
        idle(root);
        assert!(l.accept().is_err());
        println!(
            "{point}: provider requests={}, interrupted, successor paused; no replay",
            usize::from(matches!(point, "after-write" | "terminal"))
        );
        if point == "terminal" {
            assert_eq!(lost["controls"][0]["status"], "unsent", "{lost}");
            assert!(
                lost["snapshot"]["recovered_history"]
                    .to_string()
                    .contains("canary reply")
            );
        }
        if point != "after-write" {
            let resume =
                json!({"op":"queue.resume","key":"resume","run":a2["run"],"predecessor":a["run"]});
            call(root, resume.clone());
            call(root, resume);
            answer(accept(&l));
            let done = end(root, &a2);
            assert_eq!(done["state"], "succeeded", "{done}");
            assert!(done["epoch"].as_u64() > live["epoch"].as_u64());
            idle(root);
            assert!(l.accept().is_err());
        }
    }
}

#[test]
fn r4_controlled_round_trip() {
    controlled_peer("", false);
}
#[test]
fn r4_sent_survives_late_ack() {
    controlled_peer("too_late", false);
}
#[test]
fn r4_sent_survives_duplicate_ack_batch() {
    controlled_peer(
        "unknown received incorporated sent full unsupported duplicate",
        false,
    );
}
#[test]
fn r4_sent_survives_repeated_wire_sequence() {
    controlled_peer("repeat-seq", false);
}
#[test]
fn r4_unconfirmed_survives_late_cancel() {
    controlled_peer("", true);
}
fn controlled_peer(late: &str, cancel: bool) {
    // A deterministic pipe peer, not a tool-capable discussion. It reports
    // dispatch only after capturing the input once in a second simulated batch.
    use std::os::unix::fs::OpenOptionsExt;
    let tmp = tempfile::tempdir_in(".").unwrap();
    let root = tmp.path();
    let l = fixture(root);
    std::fs::write(root.join("late"), late).unwrap();
    if cancel {
        std::fs::write(root.join("hold-terminal"), []).unwrap();
    }
    let client = root.join("llxprt-project");
    stage_project(&client);
    let mut file = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o700)
        .open(root.join("llxprt-code-rs"))
        .unwrap();
    file.write_all(br#"#!/bin/sh
set -eu
IFS= read -r frame
id=${frame#*'"id":"'}; id=${id%%\"*}
case "$frame" in
 *capabilities*) echo "{\"v\":1,\"id\":\"$id\",\"ok\":true,\"data\":{\"api_version\":1,\"managed_jsonl\":1,\"managed_controls\":1,\"ops\":[\"turn.run\"],\"tools_policies\":[\"none\"]}}"; exit;;
 *'"tools":"none"'*) ;;
 *) exit 1;;
esac
session=${frame#*'"session":"'}; session=${session%%\"*}
echo "{\"kind\":\"started\",\"epoch\":1,\"id\":\"$id\",\"session\":\"$session\",\"turn\":1,\"attempt\":1,\"branch\":\"b1\",\"journal\":\"fixture\",\"nudges\":true}"
for i in 1 2; do
 IFS= read -r frame
 n=${frame#*'"id":"'}; n=${n%%\"*}
 ack(){ echo "{\"v\":1,\"run\":\"$id\",\"epoch\":1,\"seq\":$1,\"kind\":\"nudge.ack\",\"id\":\"$n\",\"status\":\"$2\"}"; }
 ack $((3*i-2)) received
 ack $((3*i-1)) incorporated
 printf '%s\n' "$frame" >> "$HOME/batches"
 ack $((3*i)) sent
 if test "$i" = 1; then first=$n; fi
done
if test "$(cat "$HOME/late")" = repeat-seq; then
 ack 6 sent
 exit
fi
n=$first
seq=7
for status in $(cat "$HOME/late"); do
 ack "$seq" "$status"
 seq=$((seq+1))
done
"#).unwrap();
    drop(file);
    let a = exec_bin(root, false, submit(root, "transport"), &client);
    assert_eq!(a["wake"], "started", "{a}");
    wait(|| {
        let view = get(root, &a);
        assert!(
            matches!(view["state"].as_str(), Some("running" | "queued")),
            "{view}"
        );
        (view["snapshot"]["nudges"] == true).then_some(())
    });
    for key in ["one", "two"] {
        // Only release the second batch after observing the first delivery.
        if key == "two" {
            wait(|| (get(root, &a)["controls"][0]["status"] == "sent").then_some(()));
        }
        let q = json!({"op":"run.nudge","key":key,"run":a["run"],"epoch":1,"text":key});
        let r = call(root, q.clone());
        assert_eq!(call(root, q)["id"], r["id"]);
    }
    if cancel {
        wait(|| root.join("at-boundary").is_file().then_some(()));
        call(
            root,
            json!({"op":"run.cancel","key":"late","run":a["run"],"epoch":1}),
        );
        std::fs::write(root.join("release-boundary"), []).unwrap();
    }
    let done = end(root, &a);
    assert_eq!(done["state"], "interrupted", "no final, no success");
    assert_eq!(done["snapshot"]["reason"], "unconfirmed");
    assert_eq!(done["cancel_requested"], cancel);
    let draft = exec(
        root,
        false,
        json!({"op":"run.get","run":a["run"],"control":done["controls"][0]["id"]}),
    );
    assert_eq!(draft["error"], "not_found");
    let frames: Vec<Value> = std::fs::read_to_string(root.join("batches"))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(frames.len(), 2);
    for (i, f) in frames.iter().enumerate() {
        assert_eq!(f["seq"], i + 1);
        assert_eq!(f["run"], a["run"]);
        assert_eq!(f["epoch"], 1);
        assert_eq!(f["nudge"], ["one", "two"][i]);
        assert_eq!(f["id"], done["controls"][i]["id"]);
        assert_eq!(done["controls"][i]["status"], "sent");
    }
    idle(root);
    assert!(l.accept().is_err());
}

#[test]
fn r4_waiting_limits_and_cancel_before_launch() {
    let tmp = tempfile::tempdir_in(".").unwrap();
    let root = tmp.path();
    let l = fixture(root);
    let client = root.join("client");
    stage_project(&client);
    let mut first = Value::Null;
    for session in 0..5 {
        let mut q = submit(root, &format!("s{session}"));
        for i in 0..9 {
            q["key"] = json!(format!("item-{session}-{i}"));
            let r = exec_bin(root, false, q.clone(), &client);
            if session == 4 || i == 8 {
                assert_eq!(r["error"], "capacity", "{r}");
                break;
            }
            if session == 0 && i == 0 {
                first = r.clone();
            }
            assert_eq!(r["wake"], "wake_failed", "{r}");
            q["predecessor"] = r["run"].clone();
        }
    }
    let cancel = json!({"op":"run.cancel","key":"cancel","run":first["run"],"epoch":0});
    assert_eq!(exec_bin(root, false, cancel, &client)["state"], "cancelled");
    assert!(l.accept().is_err());
}
#[test]
fn r4_storage_outage_before_dispatch() {
    let tmp = tempfile::tempdir_in(".").unwrap();
    let root = tmp.path();
    let l = fixture(root);
    let client = root.join("client");
    stage_project(&client);
    let q = submit(root, "a");
    let r = exec_bin(root, false, q.clone(), &client);
    assert_eq!(r["wake"], "wake_failed");
    for file in ["catalog.db", "catalog.key"] {
        let path = root.join(".llxprt-project").join(file);
        let saved = root.join("saved");
        std::fs::rename(&path, &saved).unwrap();
        let v = exec(root, false, q.clone());
        assert_eq!(v["ok"], false);
        assert!(!path.exists());
        assert!(l.accept().is_err());
        std::fs::rename(saved, path).unwrap();
    }
    assert_eq!(call(root, q)["run"], r["run"]);
    answer(accept(&l));
    idle(root);
    assert_eq!(get(root, &r)["state"], "succeeded");
    assert!(l.accept().is_err());
}

#[test]
fn r4_real_managed_epoch_and_sequence() {
    use std::{
        io::{BufRead, BufReader},
        os::unix::fs::MetadataExt,
    };
    let tmp = tempfile::tempdir_in(".").unwrap();
    let root = tmp.path();
    let l = fixture(root);
    let m = root.metadata().unwrap();
    let identity = [m.dev(), m.ino()];
    let q = json!({"v":1,"id":"real","op":"turn.run","session":"wire","cwd":root,"profile":"trial","profile_revision":1,"tools":"none","prompt":"canary prompt","data":{"managed":{"epoch":42,"config_identity":identity,"cwd_identity":identity,"expected_head":null,"environment":"discussion","limits":{"tool_calls":0,"wall_ms":10000}}}});
    let mut child = Command::new(project(root).with_file_name("llxprt-code-rs"))
        .env_clear()
        .env("HOME", root)
        .env("LLXPRT_CONFIG_HOME", root)
        .args(["ui", "--api-version", "1", "--jsonl"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut read = || serde_json::from_str::<Value>(&lines.next().unwrap().unwrap()).unwrap();
    writeln!(input, "{q}").unwrap();
    assert_eq!(read()["nudges"], true);
    let stream = accept(&l);
    for (i, (run, epoch, seq)) in [
        ("real", 41, 1),
        ("wrong", 42, 1),
        ("real", 42, 2),
        ("real", 42, 1),
    ]
    .into_iter()
    .enumerate()
    {
        let frame =
            json!({"v":1,"run":run,"epoch":epoch,"seq":seq,"id":"steer","nudge":"canary steer"});
        writeln!(input, "{frame}").unwrap();
        let v = read();
        assert_eq!(v["epoch"], 42);
        assert_eq!(v["run"], "real");
        assert_eq!(v["seq"], i + 1);
        assert_eq!(v["status"], if i == 3 { "received" } else { "rejected" });
    }
    let bad = json!({"v":1,"run":"real","epoch":42,"seq":2,"id":"bad","nudge":"x".repeat(8193)});
    writeln!(input, "{bad}").unwrap();
    let rejected = read();
    answer(stream);
    assert_eq!(rejected["status"], "rejected");
    assert_eq!(read()["status"], "too_late");
    assert_eq!(read()["result"]["ok"], true);
    assert!(child.wait().unwrap().success());
    assert!(l.accept().is_err());
}
#[test]
fn r4_waiting_byte_limits() {
    let tmp = tempfile::tempdir_in(".").unwrap();
    let root = tmp.path();
    let l = fixture(root);
    let client = root.join("client");
    stage_project(&client);
    for session in 0..5 {
        let mut q = submit(root, &format!("s{session}"));
        for i in 0..5 {
            q["key"] = json!(format!("item-{session}-{i}"));
            q["prompt"] = json!(if i == 4 || session == 4 {
                "x".into()
            } else {
                "x".repeat(512 * 1024)
            });
            let r = exec_bin(root, false, q.clone(), &client);
            if session == 4 || i == 4 {
                assert_eq!(r["error"], "capacity", "{r}");
                break;
            }
            assert_eq!(r["wake"], "wake_failed", "{r}");
            q["predecessor"] = r["run"].clone();
        }
    }
    assert!(l.accept().is_err());
}
#[test]
fn r4_stopped_owner_not_replaced() {
    let tmp = tempfile::tempdir_in(".").unwrap();
    let root = tmp.path();
    let l = fixture(root);
    let q = submit(root, "a");
    let a = call(root, q.clone());
    let stream = accept(&l);
    let active = get(root, &a);
    let pid = owner(root);
    assert!(
        pid > 1
            && std::fs::File::open(root.join(".llxprt-project"))
                .unwrap()
                .try_lock()
                .is_err()
    );
    // Keep the writer slot while stopping the owner. Otherwise SIGSTOP can
    // freeze a write transaction and block receipt lookup, not election.
    let db = rusqlite::Connection::open(root.join(".llxprt-project/catalog.db")).unwrap();
    db.execute_batch("BEGIN IMMEDIATE").unwrap();
    // SAFETY: signal only this fixture's detached leader with the request held.
    unsafe {
        assert_eq!(libc::getsid(pid), pid);
        assert_eq!(libc::kill(pid, libc::SIGSTOP), 0);
    }
    thread::sleep(Duration::from_millis(3200));
    db.execute_batch("ROLLBACK").unwrap();
    drop(db);
    let retry = exec(root, false, q);
    let view = exec(root, false, json!({"op":"run.get","run":a["run"]}));
    // SAFETY: resume the same stopped leader.
    unsafe {
        assert_eq!(libc::kill(pid, libc::SIGCONT), 0);
    }
    answer(stream);
    idle(root);
    assert_eq!(owner(root), pid);
    assert_eq!(retry["wake"], "active");
    assert_eq!(active["epoch"], view["epoch"]);
    assert_eq!(get(root, &a)["state"], "succeeded");
    assert!(l.accept().is_err());
}

#[test]
fn r4_resume_across_cancelled_middle_uses_successful_ancestor() {
    let tmp = tempfile::tempdir_in(".").unwrap();
    let root = tmp.path();
    let l = fixture(root);
    let q = submit(root, "ancestor");
    let a = call(root, q.clone());
    let stream = accept(&l);
    let middle = queue(root, q.clone(), &a, "middle");
    let last = queue(root, q, &middle, "last");
    call(
        root,
        json!({"op":"run.cancel","key":"skip","run":middle["run"],"epoch":0}),
    );
    let resume =
        json!({"op":"queue.resume","key":"resume","run":last["run"],"predecessor":middle["run"]});
    assert_eq!(exec(root, false, resume.clone())["ok"], false);
    answer(stream);
    idle(root);
    assert_eq!(get(root, &a)["state"], "succeeded");
    assert_eq!(get(root, &last)["state"], "paused");
    assert!(l.accept().is_err());
    call(root, resume);
    let done = wait(|| {
        if let Ok((s, _)) = l.accept() {
            answer(read_request(s));
        }
        let v = get(root, &last);
        (!matches!(v["state"].as_str(), Some("queued" | "running"))).then_some(v)
    });
    idle(root);
    assert_eq!(done["state"], "succeeded", "{}", done["snapshot"]["reason"]);
    assert_eq!(done["snapshot"]["turn"], 2);
}

#[test]
fn r4_final_and_exit_win_cancel_before_settlement() {
    late_cancel("succeeded");
}
#[test]
fn r4_failure_wins_late_cancel() {
    late_cancel("failed");
}
fn late_cancel(expected: &str) {
    let tmp = tempfile::tempdir_in(".").unwrap();
    let root = tmp.path();
    let l = fixture(root);
    std::fs::write(root.join("hold-terminal"), []).unwrap();
    let a = call(root, submit(root, "final"));
    let mut stream = accept(&l);
    if expected == "failed" {
        stream
            .write_all(
                b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .unwrap();
        drop(stream);
    } else {
        answer(stream);
    }
    wait(|| root.join("at-boundary").is_file().then_some(()));
    let epoch = get(root, &a)["epoch"].clone();
    let intent = call(
        root,
        json!({"op":"run.cancel","run":a["run"],"epoch":epoch,"key":"late"}),
    );
    std::fs::write(root.join("release-boundary"), []).unwrap();
    idle(root);
    assert_eq!(intent["state"], "stopping");
    let final_view = get(root, &a);
    assert_eq!(final_view["cancel_requested"], true);
    assert_eq!(
        final_view["state"], expected,
        "{}",
        final_view["snapshot"]["reason"]
    );
    if expected == "failed" {
        assert_eq!(final_view["snapshot"]["reason"], "model-permanent");
    }
    assert!(l.accept().is_err());
}

#[test]
fn r4_stale_binding_pauses_only_one_chain() {
    let tmp = tempfile::tempdir_in(".").unwrap();
    let root = tmp.path();
    let l = fixture(root);
    let q = submit(root, "a");
    let a = call(root, q.clone());
    let stream = accept(&l);
    let middle = queue(root, q.clone(), &a, "middle");
    let last = queue(root, q.clone(), &middle, "last");
    let mut wrong = q.clone();
    wrong["key"] = json!("wrong-tail");
    wrong["predecessor"] = a["run"].clone();
    assert_eq!(exec(root, false, wrong)["error"], "stale_revision");
    call(
        root,
        json!({"op":"session.bind","session":q["session"],"project":q["project"],"profile":null,"expected_rev":last["catalog_rev"],"key":"unbind"}),
    );
    answer(stream);
    idle(root);
    assert_eq!(get(root, &a)["state"], "succeeded");
    assert_eq!(get(root, &middle)["snapshot"]["reason"], "binding_changed");
    assert_eq!(get(root, &last)["state"], "paused");
    let resume =
        json!({"op":"queue.resume","run":last["run"],"predecessor":middle["run"],"key":"resume"});
    assert_eq!(exec(root, false, resume)["ok"], false);
    assert!(l.accept().is_err());
    let b = call(root, submit(root, "b"));
    answer(accept(&l));
    idle(root);
    assert_eq!(get(root, &b)["state"], "succeeded");
    assert_eq!(get(root, &last)["state"], "paused");
    assert!(l.accept().is_err());
}

#[test]
fn r4_foreign_head_cannot_advance_frozen_queue() {
    let tmp = tempfile::tempdir_in(".").unwrap();
    let root = tmp.path();
    let l = fixture(root);
    let client = root.join("client");
    stage_project(&client);
    let mut q = submit(root, "foreign");
    let a = exec_bin(root, false, q.clone(), &client);
    assert_eq!(a["wake"], "wake_failed");
    q["key"] = json!("next");
    q["predecessor"] = a["run"].clone();
    let next = exec_bin(root, false, q.clone(), &client);
    assert_eq!(next["wake"], "wake_failed");
    let external = json!({"op":"turn.run","tools":"none","session":q["session"],"cwd":root,"profile":"trial","profile_revision":1,"prompt":"canary prompt"});
    thread::scope(|scope| {
        let cli = scope.spawn(|| exec(root, true, external));
        answer(accept(&l));
        assert_eq!(cli.join().unwrap()["ok"], true);
    });
    assert_eq!(end(root, &a)["snapshot"]["reason"], "managed_mismatch");
    idle(root);
    assert_eq!(get(root, &next)["state"], "paused");
    assert!(l.accept().is_err());
}

#[test]
fn r4_nudge_limits_conflicts_and_stale_cancel() {
    let tmp = tempfile::tempdir_in(".").unwrap();
    let root = tmp.path();
    let l = fixture(root);
    let a = call(root, submit(root, "limits"));
    let stream = accept(&l);
    let v = wait(|| {
        let v = get(root, &a);
        (v["snapshot"]["nudges"] == true).then_some(v)
    });
    let cancel = json!({"op":"run.cancel","run":a["run"],"epoch":0,"key":"stale"});
    assert_eq!(exec(root, false, cancel)["error"], "stale_revision");
    let mut n = json!({"op":"run.nudge","run":a["run"],"epoch":v["epoch"],"key":"large","text":"x".repeat(8193)});
    assert_eq!(exec(root, false, n.clone())["error"], "invalid_request");
    n["text"] = json!("x".repeat(8192));
    call(root, n.clone());
    n["text"] = json!("canary steer");
    assert_eq!(exec(root, false, n.clone())["error"], "operation_conflict");
    for i in 1..8 {
        n["key"] = json!(format!("n{i}"));
        call(root, n.clone());
    }
    n["key"] = json!("full");
    assert_eq!(exec(root, false, n)["error"], "capacity");
    answer(stream);
    idle(root);
    let done = get(root, &a);
    assert_eq!(done["state"], "succeeded");
    let controls = done["controls"].as_array().unwrap();
    assert_eq!(controls.len(), 8);
    assert!(
        controls.iter().all(|c| c["status"] == "unsent"),
        "{controls:?}"
    );
    assert_private(root);
    assert!(l.accept().is_err());
}

#[test]
fn r4_cancel_at_first_write_prevents_dispatch() {
    let tmp = tempfile::tempdir_in(".").unwrap();
    let root = tmp.path();
    let l = fixture(root);
    std::fs::write(root.join("hold-before-write"), []).unwrap();
    let a = call(root, submit(root, "a"));
    wait(|| root.join("at-boundary").is_file().then_some(()));
    let epoch = get(root, &a)["epoch"].clone();
    call(
        root,
        json!({"op":"run.cancel","key":"stop","run":a["run"],"epoch":epoch}),
    );
    std::fs::write(root.join("release-boundary"), []).unwrap();
    idle(root);
    assert_eq!(get(root, &a)["state"], "cancelled");
    assert!(l.accept().is_err(), "cancelled prompt reached provider");
}

#[test]
fn r4_queue_after_lost_reply_requires_explicit_resume() {
    lost_reply(false);
}
#[test]
fn r4_cancel_does_not_resolve_owner_loss() {
    lost_reply(true);
}
fn lost_reply(cancel: bool) {
    let tmp = tempfile::tempdir_in(".").unwrap();
    let root = tmp.path();
    let l = fixture(root);
    std::fs::write(root.join("hold-terminal"), []).unwrap();
    let q = submit(root, "a");
    let a = call(root, q.clone());
    let stream = accept(&l);
    wait(|| (get(root, &a)["snapshot"]["kind"] == "started").then_some(()));
    answer(stream);
    if cancel {
        wait(|| root.join("at-boundary").is_file().then_some(()));
        let epoch = get(root, &a)["epoch"].clone();
        call(
            root,
            json!({"op":"run.cancel","key":"stop","run":a["run"],"epoch":epoch}),
        );
    }
    kill_at_boundary(root);
    std::fs::remove_file(root.join("hold-terminal")).unwrap();
    let lost = get(root, &a);
    idle(root);
    assert_eq!(lost["state"], "interrupted");
    assert_eq!(lost["cancel_requested"], cancel);
    assert_eq!(lost["snapshot"]["reason"], "owner_lost");
    assert!(lost["snapshot"]["recovered_head"].is_object());
    let next = queue(root, q, &a, "next");
    assert_eq!(get(root, &next)["state"], "paused");
    assert!(l.accept().is_err());
    call(
        root,
        json!({"op":"queue.resume","key":"resume","run":next["run"],"predecessor":a["run"]}),
    );
    answer(accept(&l));
    idle(root);
    assert_eq!(get(root, &next)["snapshot"]["turn"], 2);
    assert!(l.accept().is_err());
}

#[test]
fn r4_wait_does_not_reset_deadline() {
    let tmp = tempfile::tempdir_in(".").unwrap();
    let root = tmp.path();
    let l = fixture(root);
    let q = submit(root, "deadline");
    let a = call(root, q.clone());
    let stream = accept(&l);
    let mut short = q.clone();
    short["wall_ms"] = json!(1000);
    let b = queue(root, short, &a, "short");
    let c = queue(root, q, &b, "next");
    thread::sleep(Duration::from_millis(1100));
    answer(stream);
    idle(root);
    assert!(l.accept().is_err(), "expired successor reached provider");
    assert_eq!(get(root, &b)["snapshot"]["reason"], "deadline");
    assert_eq!(get(root, &c)["state"], "paused");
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

#[path = "runtime/delegation.rs"]
mod delegation;
#[path = "runtime/resources.rs"]
mod resources;

#[cfg(target_os = "macos")]
#[path = "runtime/footprint.rs"]
mod footprint;
