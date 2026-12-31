use super::*;
use std::{fs, os::unix::fs::OpenOptionsExt};

pub(super) fn inventory(root: &Path, network: bool) {
    let pool = root.join(".config/llxprt-env");
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&pool)
        .unwrap();
    let tree = root.join("tree");
    fs::create_dir(&tree).unwrap();
    let policy = json!({
        "names":["blue","green"],"workspace":tree,"generation":1,
        "grant":"write_file","backend":"seatbelt","network":network,
        "cpu_seconds":2,"reserved_ram_mib":64,"file_bytes":4096,"git":null,
        "memory":"fixed_payload",
        "capacity":{"cpu_seconds":2,"ram_mib":64,"file_bytes":4096,"writers":1,"environments":1}
    });
    for (file, content) in [
        (tree.join("result.txt"), String::new()),
        (pool.join("attachment"), String::new()),
        (pool.join("writer.inventory"), policy.to_string()),
    ] {
        let mut file = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(file)
            .unwrap();
        file.write_all(content.as_bytes()).unwrap();
    }
}
pub(super) fn writer(root: &Path, name: &str, class: &str) -> Value {
    let p = call(
        root,
        json!({"op":"project.create","key":name,"workspace":root.join("tree"),"name":name,"profile":"trial"}),
    );
    call(
        root,
        json!({"op":"session.submit","session":p["session"],"project":p["project"],"key":format!("run-{name}"),"prompt":"canary prompt","tools":class,"wall_ms":20000}),
    )
}
#[test]
fn containment_refused_before_send() {
    let tmp = tempfile::tempdir_in(".").unwrap();
    let root = tmp.path();
    let l = fixture(root);
    inventory(root, true);
    let run = writer(root, "one", "writer:blue");
    assert_eq!(
        end(root, &run)["snapshot"]["reason"],
        "containment_required"
    );
    idle(root);
    assert!(l.accept().is_err());
}
#[test]
#[cfg(target_os = "macos")]
fn writer_alias_contention() {
    let tmp = tempfile::tempdir_in(".").unwrap();
    let root = tmp.path();
    let l = fixture(root);
    inventory(root, false);
    let a = writer(root, "one", "writer:blue");
    let (s, body) = read_body(wait(|| l.accept().ok()).0);
    assert_eq!(body["tools"].as_array().unwrap().len(), 1);
    let inventory = call(root, json!({"op":"resources.list"}));
    assert_eq!(inventory["writer"]["allocation"]["run"], a["run"]);
    assert_eq!(inventory["writer"]["names"], json!(["blue", "green"]));
    assert_eq!(inventory["gpu"], json!([]));
    assert_eq!(inventory["writer"]["used"], inventory["writer"]["capacity"]);
    let claim: Value =
        serde_json::from_slice(&fs::read(root.join(".config/llxprt-env/writer.claim")).unwrap())
            .unwrap();
    assert_eq!(claim["pin"]["charge"], inventory["writer"]["used"]);
    let tree = fs::metadata(root.join("tree")).unwrap();
    println!("Inventory: {}", inventory["writer"]);
    let b = writer(root, "two", "writer:green");
    assert_eq!(end(root, &b)["snapshot"]["reason"], "writer_busy");
    assert!(l.accept().is_err());
    answer(s);
    let v = end(root, &a);
    assert_eq!(v["state"], "succeeded", "{v}");
    idle(root);
    assert_eq!(v["snapshot"]["cleanup"], "released");
    let retry = call(
        root,
        json!({"op":"session.submit","key":"explicit","project":b["project"],"session":b["session"],"tools":"writer:green","prompt":"canary prompt","wall_ms":20000}),
    );
    let (s, _) = read_body(wait(|| l.accept().ok()).0);
    answer(s);
    assert_eq!(end(root, &retry)["state"], "succeeded");
    idle(root);
    assert!(!root.join(".config/llxprt-env/writer.claim").exists());
    assert_eq!(fs::read_dir(root.join("tree")).unwrap().count(), 1);
    use std::os::unix::fs::MetadataExt;
    assert_eq!(tree.ino(), fs::metadata(root.join("tree")).unwrap().ino());
    assert_eq!(
        call(root, json!({"op":"resources.list"}))["writer"]["reserved"],
        false
    );
    println!("blue and green: 1 tree before/after, writer_busy then explicit retry succeeded");
}
#[cfg(target_os = "macos")]
pub(super) fn tool(mut s: TcpStream, path: &str) {
    let args = json!({"path":path,"content":"from sandbox"});
    let body=json!({"id":"x","object":"chat.completion","created":1,"model":"saved-model","choices":[{"index":0,"message":{"role":"assistant","content":null,"tool_calls":[{"id":"call-one","type":"function","function":{"name":"write_file","arguments":args.to_string()}}]},"finish_reason":"tool_calls"}]}).to_string();
    write!(s,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).unwrap();
}
#[cfg(target_os = "macos")]
pub(super) fn live(root: &Path, a: &Value) -> Value {
    wait(|| {
        let v = get(root, a);
        (v["snapshot"]["sandbox"].is_u64()).then_some(v)
    })
}
#[cfg(target_os = "macos")]
pub(super) fn gone(v: &Value) {
    let pid = v["snapshot"]["sandbox"].as_i64().unwrap() as i32;
    assert!(pid > 1);
    // SAFETY: signal zero probes only the sandbox reported by this turn.
    assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ESRCH)
    );
}
#[test]
#[cfg(target_os = "macos")]
fn isolated_live_nudge() {
    let tmp = tempfile::tempdir_in(".").unwrap();
    let root = tmp.path();
    let l = fixture(root);
    inventory(root, false);
    let a = writer(root, "one", "writer:blue");
    let (s, first) = read_body(wait(|| l.accept().ok()).0);
    let v = live(root, &a);
    assert_eq!(first["tools"][0]["function"]["name"], "write_file");
    assert!(!first.to_string().contains("canary steer"));
    let q = json!({"op":"run.nudge","key":"steer","run":a["run"],"epoch":v["epoch"],"text":"canary steer"});
    call(root, q.clone());
    call(root, q);
    wait(|| (get(root, &a)["controls"][0]["status"] == "received").then_some(()));
    tool(s, "result.txt");
    let (s, next) = read_body(
        wait(|| {
            let view = get(root, &a);
            assert_eq!(view["state"], "running", "{view}");
            l.accept().ok()
        })
        .0,
    );
    answer(s);
    let result = end(root, &a);
    idle(root);
    gone(&v);
    assert_eq!(
        fs::read(root.join("tree/result.txt")).unwrap(),
        b"from sandbox"
    );
    assert_eq!(
        next["messages"].to_string().matches("canary steer").count(),
        1
    );
    assert!(next["messages"].to_string().contains("Wrote result.txt"));
    assert_eq!(result["controls"][0]["status"], "sent");
    assert_eq!(result["state"], "succeeded", "{result}");
    assert_eq!(result["snapshot"]["cleanup"], "released");
    assert!(l.accept().is_err());
    println!(
        "Seatbelt: 2 POSTs, 1 isolated write, duplicate nudge received once on POST 2; sandbox reaped, lease released"
    );
}
#[test]
#[cfg(target_os = "macos")]
fn targeted_cancel_reaps_only_writer() {
    let tmp = tempfile::tempdir_in(".").unwrap();
    let root = tmp.path();
    let l = fixture(root);
    inventory(root, false);
    let a = writer(root, "one", "writer:blue");
    let (mut s, _) = read_body(wait(|| l.accept().ok()).0);
    let v = live(root, &a);
    let b = call(root, submit(root, "discussion"));
    let other = accept(&l);
    call(
        root,
        json!({"op":"run.cancel","run":a["run"],"key":"stop","epoch":v["epoch"]}),
    );
    assert_eq!(s.read(&mut [0]).unwrap(), 0);
    let stopped = end(root, &a);
    gone(&v);
    assert_eq!(get(root, &b)["state"], "running");
    answer(other);
    assert_eq!(end(root, &b)["state"], "succeeded");
    idle(root);
    assert_eq!(stopped["state"], "cancelled", "{stopped}");
    assert_eq!(stopped["snapshot"]["cleanup"], "released");
    assert!(fs::read(root.join("tree/result.txt")).unwrap().is_empty());
    println!("target cancelled; child ESRCH before peer reply, discussion succeeded");
}
#[test]
#[cfg(target_os = "macos")]
fn lost_sandbox_quarantined() {
    let tmp = tempfile::tempdir_in(".").unwrap();
    let root = tmp.path();
    let l = fixture(root);
    inventory(root, false);
    let a = writer(root, "one", "writer:blue");
    let (s, _) = read_body(wait(|| l.accept().ok()).0);
    let v = live(root, &a);
    let pid = v["snapshot"]["sandbox"].as_i64().unwrap() as i32;
    assert!(pid > 1);
    // SAFETY: only the live sandbox in this test's private detached session,
    // while its owning worker is still blocked on our loopback response.
    unsafe {
        assert_eq!(libc::getsid(pid), owner(root));
        assert_eq!(libc::kill(pid, libc::SIGKILL), 0);
    }
    tool(s, "result.txt");
    let result = end(root, &a);
    idle(root);
    gone(&v);
    assert_eq!(result["state"], "interrupted");
    assert_eq!(result["snapshot"]["cleanup"], "quarantined");
    assert!(fs::read(root.join("tree/result.txt")).unwrap().is_empty());
    let b = writer(root, "two", "writer:green");
    assert_eq!(end(root, &b)["snapshot"]["reason"], "quarantined");
    idle(root);
    let gpu = writer(root, "gpu", "gpu-test");
    assert_eq!(end(root, &gpu)["snapshot"]["reason"], "gpu_unavailable");
    idle(root);
    assert!(l.accept().is_err());
    let other = call(root, submit(root, "discussion"));
    answer(accept(&l));
    assert_eq!(end(root, &other)["state"], "succeeded");
    idle(root);
    assert!(root.join(".config/llxprt-env/writer.quarantine").exists());
    println!(
        "lost sandbox: interrupted, no write; alias quarantined across restart, GPU unavailable, discussion succeeded"
    );
}
#[test]
#[cfg(target_os = "macos")]
fn crash_after_reserve_before_dispatch() {
    let tmp = tempfile::tempdir_in(".").unwrap();
    let root = tmp.path();
    let l = fixture(root);
    inventory(root, false);
    fs::write(root.join("hold-before-launch"), []).unwrap();
    let a = writer(root, "one", "writer:blue");
    let claim = root.join(".config/llxprt-env/writer.claim");
    wait(|| claim.exists().then_some(()));
    kill_at_boundary(root);
    let view = end(root, &a);
    idle(root);
    assert_eq!(view["snapshot"]["cleanup"], "released", "{view}");
    assert!(!claim.exists());
    assert!(l.accept().is_err());
}
#[test]
#[cfg(target_os = "macos")]
fn busy_attachment_and_stale_generation() {
    let tmp = tempfile::tempdir_in(".").unwrap();
    let root = tmp.path();
    let l = fixture(root);
    inventory(root, false);
    let pool = root.join(".config/llxprt-env");
    let lock = fs::File::open(pool.join("attachment")).unwrap();
    lock.try_lock().unwrap();
    let a = writer(root, "one", "writer:blue");
    let result = end(root, &a);
    idle(root);
    assert_eq!(result["snapshot"]["reason"], "attachment_busy", "{result}");
    lock.unlock().unwrap();
    drop(lock);
    fs::write(root.join("hold-before-write"), []).unwrap();
    let b = writer(root, "two", "writer:green");
    wait(|| root.join("at-boundary").exists().then_some(()));
    let path = pool.join("writer.inventory");
    let mut policy: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    policy["generation"] = json!(2);
    fs::write(path, policy.to_string()).unwrap();
    fs::write(root.join("release-boundary"), []).unwrap();
    let v = end(root, &b);
    idle(root);
    assert_eq!(v["snapshot"]["cleanup"], "quarantined");
    assert!(l.accept().is_err());
}

#[test]
fn unsupported_or_missing_authority_never_sends() {
    let tmp = tempfile::tempdir_in(".").unwrap();
    let root = tmp.path();
    let l = fixture(root);
    inventory(root, false);
    let path = root.join(".config/llxprt-env/writer.inventory");
    let original: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    for (field, value) in [
        ("backend", json!("host")),
        ("cpu_seconds", json!(0)),
        ("memory", json!("process_rss")),
        ("reserved_ram_mib", json!(1)),
        ("file_bytes", json!(1)),
        ("grant", json!("run_shell_command")),
        (
            "git",
            json!({"branch":"trial","common":root.join("tree/.git"),"head":"0".repeat(40)}),
        ),
    ] {
        let mut changed = original.clone();
        changed[field] = value;
        fs::write(&path, changed.to_string()).unwrap();
        let run = writer(root, field, "writer:blue");
        assert_eq!(
            end(root, &run)["snapshot"]["reason"],
            "containment_required"
        );
    }
    fs::remove_file(path).unwrap();
    let run = writer(root, "missing", "writer:blue");
    assert_eq!(
        end(root, &run)["snapshot"]["reason"],
        "containment_required"
    );
    idle(root);
    assert!(l.accept().is_err());
    assert!(!root.join(".config/llxprt-env/writer.claim").exists());
}
#[test]
#[cfg(target_os = "macos")]
fn refuse_model_path_and_changed_binding() {
    let tmp = tempfile::tempdir_in(".").unwrap();
    let root = tmp.path();
    let l = fixture(root);
    inventory(root, false);
    let a = writer(root, "one", "writer:blue");
    let (s, _) = read_body(wait(|| l.accept().ok()).0);
    tool(s, "../outside");
    let (s, next) = read_body(wait(|| l.accept().ok()).0);
    answer(s);
    assert_eq!(end(root, &a)["state"], "succeeded");
    idle(root);
    assert!(next["messages"].to_string().contains("Only result.txt"));
    assert!(!root.join("outside").exists());
    assert!(fs::read(root.join("tree/result.txt")).unwrap().is_empty());
    let path = root.join(".config/llxprt-env/writer.inventory");
    let mut changed: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    changed["generation"] = json!(2);
    fs::write(path, changed.to_string()).unwrap();
    let v = exec(
        root,
        false,
        json!({"op":"session.submit","key":"again","project":a["project"],"session":a["session"],"tools":"writer:blue","prompt":"canary prompt"}),
    );
    assert_eq!(v["error"], "identity_mismatch");
    assert!(l.accept().is_err());
}

#[test]
#[cfg(target_os = "macos")]
fn attachment_lifetime_and_stale_release() {
    use llxprt_env_primitives::writer::{Reservation, pin};
    let tmp = tempfile::tempdir_in(".").unwrap();
    let root = tmp.path();
    inventory(root, false);
    let pool = root.join(".config/llxprt-env");
    let tree = root.join("tree");
    let pinned = pin(&pool, &tree, "blue").unwrap();
    let first = Reservation::reserve(&pool, "blue", pinned.clone(), "first", 1).unwrap();
    let lock = fs::File::open(pool.join("attachment")).unwrap();
    lock.try_lock().unwrap();
    assert_eq!(first.attach(&pool, &tree).err(), Some("attachment_busy"));
    lock.unlock().unwrap();
    drop(lock);
    let (guard, _out) = first.attach(&pool, &tree).unwrap();
    assert!(
        fs::File::open(pool.join("attachment"))
            .unwrap()
            .try_lock()
            .is_err()
    );
    drop(guard);
    first.release(&pool).unwrap();
    first.release(&pool).unwrap();
    let next = Reservation::reserve(&pool, "blue", pinned, "second", 2).unwrap();
    assert!(first.release(&pool).is_err());
    next.verify(&pool).unwrap();
    next.release(&pool).unwrap();
    let third = pin(&pool, &tree, "blue").unwrap();
    fs::rename(tree.join("result.txt"), tree.join("previous")).unwrap();
    fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(tree.join("result.txt"))
        .unwrap();
    assert_eq!(
        Reservation::reserve(&pool, "blue", third, "third", 3).err(),
        Some("stale_inventory")
    );
    assert!(!pool.join("writer.claim").exists());
}

#[test]
#[cfg(target_os = "macos")]
fn live_attachment_fences_release() {
    use llxprt_env_primitives::writer::{Reservation, pin};
    let tmp = tempfile::tempdir_in(".").unwrap();
    let root = tmp.path();
    inventory(root, false);
    let pool = root.join(".config/llxprt-env");
    let tree = root.join("tree");
    let pinned = pin(&pool, &tree, "blue").unwrap();
    let token = Reservation::reserve(&pool, "blue", pinned, "first", 1).unwrap();
    let attached = token.attach(&pool, &tree).unwrap();
    assert!(token.release(&pool).is_err());
    token.verify(&pool).unwrap();
    drop(attached);
    token.release(&pool).unwrap();
}

#[test]
#[cfg(target_os = "macos")]
fn concurrent_output_change_stops_dispatch() {
    let tmp = tempfile::tempdir_in(".").unwrap();
    let root = tmp.path();
    let l = fixture(root);
    inventory(root, false);
    let a = writer(root, "one", "writer:blue");
    let (s, _) = read_body(wait(|| l.accept().ok()).0);
    let v = live(root, &a);
    let output = root.join("tree/result.txt");
    fs::write(&output, b"independent edit").unwrap();
    tool(s, "result.txt");
    let mut extra = false;
    let result = wait(|| {
        if let Ok((s, _)) = l.accept() {
            extra = true;
            answer(read_body(s).0);
        }
        let v = get(root, &a);
        (v["state"] != "running").then_some(v)
    });
    idle(root);
    gone(&v);
    assert_eq!(fs::read_to_string(output).unwrap(), "independent edit");
    assert!(!extra);
    assert_eq!(result["snapshot"]["cleanup"], "quarantined");
}

#[test]
#[cfg(not(target_os = "macos"))]
fn seatbelt_unavailable_before_send() {
    let tmp = tempfile::tempdir_in(".").unwrap();
    let root = tmp.path();
    let l = fixture(root);
    inventory(root, false);
    let a = writer(root, "one", "writer:blue");
    assert_eq!(end(root, &a)["snapshot"]["reason"], "containment_required");
    idle(root);
    assert!(l.accept().is_err());
    assert!(!root.join(".config/llxprt-env/writer.claim").exists());
}

#[test]
#[cfg(target_os = "macos")]
fn release_survives_concurrent_inventory_check() {
    use llxprt_env_primitives::writer::{Reservation, pin};
    let tmp = tempfile::tempdir_in(".").unwrap();
    let root = tmp.path();
    inventory(root, false);
    let pool = root.join(".config/llxprt-env");
    let tree = root.join("tree");
    let pinned = pin(&pool, &tree, "blue").unwrap();
    let token = Reservation::reserve(&pool, "blue", pinned, "first", 1).unwrap();
    let manager = fs::File::open(&pool).unwrap();
    manager.try_lock().unwrap();
    thread::scope(|scope| {
        scope.spawn(move || {
            thread::sleep(Duration::from_millis(20));
            manager.unlock().unwrap();
        });
        token.release(&pool).unwrap();
    });
    assert!(!pool.join("writer.claim").exists());
}

#[cfg(target_os = "macos")]
#[test]
fn bounded_backend() {
    let tmp = tempfile::tempdir_in(".").unwrap();
    let exe = project(tmp.path()).with_file_name("llxprt-code-rs");
    for n in [4096, 4097] {
        let mut child = Command::new(&exe)
            .env_clear()
            .current_dir(tmp.path())
            .arg("--isolated-writer-v1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut ready = [0; 4];
        child
            .stderr
            .as_mut()
            .unwrap()
            .read_exact(&mut ready[..1])
            .unwrap();
        if ready[0] == b'F' {
            child
                .stderr
                .as_mut()
                .unwrap()
                .read_exact(&mut ready[1..])
                .unwrap();
        }
        child.stdin.take().unwrap().write_all(&vec![42; n]).unwrap();
        let result = child.wait_with_output().unwrap();
        assert_eq!(ready, *b"FIX2");
        assert_eq!(result.status.success(), n == 4096);
        assert_eq!(result.stdout, if n == 4096 { vec![42; n] } else { vec![] });
    }
}
#[cfg(target_os = "macos")]
#[test]
fn insufficient_set_before_post() {
    let tmp = tempfile::tempdir_in(".").unwrap();
    let root = tmp.path();
    let l = fixture(root);
    inventory(root, false);
    let pool = root.join(".config/llxprt-env");
    let path = pool.join("writer.inventory");
    let mut policy: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let full = json!({"cpu_seconds":2,"ram_mib":64,"file_bytes":4096,"writers":1,"environments":1});
    for field in full.as_object().unwrap().keys() {
        policy["capacity"] = full.clone();
        policy["capacity"][field] = json!(0);
        fs::write(&path, policy.to_string()).unwrap();
        let run = writer(root, field, "writer:blue");
        let v = end(root, &run);
        idle(root);
        assert_eq!(v["snapshot"]["reason"], "capacity_insufficient");
        assert!(!pool.join("writer.claim").exists());
        assert!(l.accept().is_err());
    }
}
#[cfg(target_os = "macos")]
#[test]
fn crash_quarantine_after_post() {
    let tmp = tempfile::tempdir_in(".").unwrap();
    let root = tmp.path();
    let l = fixture(root);
    inventory(root, false);
    fs::write(root.join("hold-after-write"), []).unwrap();
    let a = writer(root, "one", "writer:blue");
    let (mut s, _) = read_body(wait(|| l.accept().ok()).0);
    kill_at_boundary(root);
    assert_eq!(s.read(&mut [0]).unwrap(), 0);
    let view = end(root, &a);
    idle(root);
    assert_eq!(view["snapshot"]["cleanup"], "quarantined", "{view}");
    let inv = call(root, json!({"op":"resources.list"}));
    assert_eq!(inv["writer"]["quarantined"], true);
    assert_eq!(inv["writer"]["used"]["writers"], 1);
    let pool = root.join(".config/llxprt-env");
    let allocation = &inv["writer"]["allocation"];
    assert_eq!(allocation["run"], a["run"]);
    llxprt_env_primitives::writer::clear_quarantine(
        &pool,
        allocation["run"].as_str().unwrap(),
        allocation["epoch"].as_u64().unwrap(),
    )
    .unwrap();
    let free = call(root, json!({"op":"resources.list"}));
    assert_eq!(free["writer"]["remaining"], inv["writer"]["capacity"]);
    assert_eq!(free["writer"]["reserved"], false);
    assert!(l.accept().is_err());
}

#[cfg(target_os = "macos")]
#[test]
fn changed_branch_policy_before_post() {
    let tmp = tempfile::tempdir_in(".").unwrap();
    let root = tmp.path();
    let l = fixture(root);
    inventory(root, false);
    fs::write(root.join("hold-before-write"), []).unwrap();
    let run = writer(root, "one", "writer:blue");
    wait(|| root.join("at-boundary").exists().then_some(()));
    let path = root.join(".config/llxprt-env/writer.inventory");
    let mut policy: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    policy["git"] = json!({"common":root.join("tree/.git"),"branch":"runtime/r4","head":"26895b7b583281f1a336ee985fc407e5b188dcde"});
    fs::write(path, policy.to_string()).unwrap();
    fs::write(root.join("release-boundary"), []).unwrap();
    let v = end(root, &run);
    idle(root);
    assert_eq!(v["snapshot"]["cleanup"], "quarantined");
    assert!(l.accept().is_err());
}
