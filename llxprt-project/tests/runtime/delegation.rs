use super::*;
#[test]
fn coordinator_only_start() {
    let tmp = tempfile::tempdir_in(".").unwrap();
    let root = tmp.path();
    let l = fixture(root);
    let mut q = submit(root, "lead");
    q["tools"] = json!("delegate");
    let r = call(root, q);
    let (s, b) = read_body(
        wait(|| {
            let v = get(root, &r);
            assert!(
                matches!(v["state"].as_str(), Some("running" | "queued")),
                "{v}"
            );
            l.accept().ok()
        })
        .0,
    );
    assert_eq!(b["tools"].as_array().unwrap().len(), 1);
    assert_eq!(b["tools"][0]["function"]["name"], "session_start");
    answer(s);
    let v = end(root, &r);
    assert_eq!(v["state"], "succeeded", "{v}");
    idle(root);
}
fn post(l: &TcpListener) -> (TcpStream, Value) {
    read_body(wait(|| l.accept().ok()).0)
}
fn job(name: &str, class: &str) -> Value {
    json!({"name":name,"resource":class,"instruction":format!("canary prompt for {name}"),"profile":"same"})
}
fn invoke(s: TcpStream, calls: &[Value]) {
    send_tools(
        s,
        &calls
            .iter()
            .map(|v| ("session_start", v.clone()))
            .collect::<Vec<_>>(),
    );
}
fn send_tools(s: TcpStream, calls: &[(&str, Value)]) {
    send_round(s, calls, "call");
}
fn send_round(mut s: TcpStream, calls: &[(&str, Value)], prefix: &str) {
    let calls:Vec<_>=calls.iter().enumerate().map(|(i,(name,v))|{
        json!({"id":format!("{prefix}-{i}"),"type":"function","function":{"name":name,"arguments":v.to_string()}})
    }).collect();
    let body=json!({"id":"x","object":"chat.completion","created":1,"model":"saved-model","choices":[{"index":0,"message":{"role":"assistant","content":null,"tool_calls":calls},"finish_reason":"tool_calls"}]}).to_string();
    write!(s,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).unwrap();
}
fn receipts(b: &Value) -> Vec<Value> {
    b["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "tool")
        .map(|m| {
            let content = m["content"].as_str().unwrap();
            let envelope: Value = serde_json::from_str(content).unwrap();
            serde_json::Deserializer::from_str(envelope["quoted_data"].as_str().unwrap())
                .into_iter::<Value>()
                .next()
                .unwrap()
                .unwrap_or_else(|_| panic!("{content}"))
        })
        .collect()
}
fn delegate(root: &Path) -> Value {
    let mut q = submit(root, "lead");
    q["tools"] = json!("delegate");
    call(root, q)
}
#[test]
fn full_capacity_receipt() {
    let tmp = tempfile::tempdir_in(".").unwrap();
    let root = tmp.path();
    let l = fixture(root);
    let mut peers = vec![];
    for i in 0..3 {
        let p = call(root, submit(root, &format!("peer{i}")));
        peers.push((p, accept(&l)));
    }
    let lead = delegate(root);
    invoke(post(&l).0, &[job("review", "discussion")]);
    let (s, b) = post(&l);
    let child = receipts(&b).remove(0);
    assert_eq!(child["project"], lead["project"], "{child}");
    let v = get(root, &child);
    assert_eq!(v["state"], "queued");
    assert_eq!(v["epoch"], 0);
    assert!(l.accept().is_err());
    answer(s);
    assert_eq!(end(root, &lead)["state"], "succeeded");
    answer(accept(&l));
    for (p, s) in peers {
        answer(s);
        assert_eq!(end(root, &p)["state"], "succeeded");
    }
    assert_eq!(end(root, &child)["state"], "succeeded");
    idle(root);
    assert!(l.accept().is_err());
    println!(
        "3 held peers + coordinator; queued receipt epoch 0, parent finished before child reply; idle"
    );
}
// The parent and children race after each commit. Identify requests by the
// actual model transcript, not by assuming a particular admission order.
fn collect(l: &TcpListener, count: usize) -> (Vec<Value>, Vec<(TcpStream, Value)>) {
    let mut children = vec![];
    let mut ids = vec![];
    for _ in 0..=count {
        let (s, b) = post(l);
        let results = receipts(&b);
        if results.is_empty() {
            children.push((s, b));
        } else {
            ids = results;
            answer(s);
        }
    }
    assert_eq!(children.len(), count);
    assert_eq!(ids.len(), 2, "{ids:?}");
    (ids, children)
}
#[cfg(target_os = "macos")]
#[test]
fn two_named_jobs() {
    named_jobs("canary steer", false);
}
#[cfg(target_os = "macos")]
#[test]
fn operator_trial() {
    let mode = std::env::var("LLXPRT_R6_TRIAL").unwrap_or_default();
    let interactive = mode == "interactive";
    let nudge = if interactive || mode == "stdin" {
        if interactive {
            println!("Enter one non-sensitive nudge for patch (1–256 UTF-8 bytes):");
        }
        let mut line = String::new();
        std::io::stdin().read_line(&mut line).unwrap();
        if line.ends_with('\n') {
            line.pop();
        }
        assert!(
            !line.trim().is_empty() && line.len() <= 256 && !line.chars().any(char::is_control),
            "Expected a short nonblank line without control characters"
        );
        line
    } else {
        r#"Check the "patch" twice ✓"#.to_owned()
    };
    println!("\n1/3  Submit lead with session_start only · scripted loopback provider");
    named_jobs(&nudge, interactive);
    println!("\n2/3  Request GPU work alongside an independent review");
    no_gpu();
    println!("     train: gpu_unavailable · review and lead succeeded · idle");
    println!("\n3/3  Stop the private owner with two discussions in flight");
    delegated_owner_loss();
    println!("     plan + review: interrupted (owner_lost) · both sockets closed · no replay");
    println!("R6 trial complete: fixture groups gone, scratch removed.");
}

#[cfg(target_os = "macos")]
fn confirm_cancel() {
    println!("Type cancel and press Return to stop audit (automatic after 10s or EOF):");
    let (tx, rx) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let mut line = String::new();
        let confirmed = std::io::stdin().read_line(&mut line).is_ok() && line.trim() == "cancel";
        let _ = tx.send(confirmed);
    });
    if rx.recv_timeout(Duration::from_secs(10)) == Ok(true) {
        println!("     Operator requested cancellation");
    } else {
        println!("     No confirmation; cancelling automatically");
    }
}
#[cfg(target_os = "macos")]
fn named_jobs(nudge: &str, interactive: bool) {
    use resources::*;
    use std::fs;
    use std::os::unix::fs::MetadataExt;
    let tmp = tempfile::tempdir_in(".").unwrap();
    let root = tmp.path();
    let l = fixture(root);
    inventory(root, false);
    let tree = root.join("tree");
    let inode = tree.metadata().unwrap().ino();
    let lead = writer(root, "lead", "delegate:blue");
    let (s, b) = post(&l);
    assert_eq!(b["tools"][0]["function"]["name"], "session_start");
    invoke(s, &[job("patch", "writer"), job("audit", "discussion")]);
    let (ids, mut children) = collect(&l, 2);
    let [patch, audit] = ids.as_slice() else {
        unreachable!()
    };
    assert_eq!(end(root, &lead)["state"], "succeeded");
    println!("     Lead succeeded; clients detached. Reconnecting with run.get and run.events …");
    // Every project client has exited. Observe through fresh clients only.
    let observed = get(root, &lead);
    let members = observed["children"].as_array().unwrap();
    assert_eq!(members.len(), 2);
    let mut starts = vec![];
    for (r, name) in [(patch, "patch"), (audit, "audit")] {
        assert_eq!(r["project"], lead["project"]);
        assert!(
            members
                .iter()
                .any(|m| m["run"] == r["run"] && m["session"] == r["session"])
        );
        let member = call(
            root,
            json!({"op":"session.get","project":lead["project"],"session":r["session"]}),
        );
        assert_eq!(member["name"], name);
        assert_eq!(member["coordinator"], false);
        let v = wait(|| {
            let v = call(
                root,
                json!({"op":"run.events","run":r["run"],"after_seq":0}),
            );
            (v["snapshot"]["kind"] == "started").then_some(v)
        });
        assert_eq!(v["session"], r["session"]);
        assert_eq!(v["snapshot"]["session"], r["session"]);
        assert!(v["events"].as_array().unwrap().len() <= 32);
        let live = get(root, r);
        assert_eq!(live["state"], "running");
        assert_eq!(live["epoch"], v["epoch"]);
        println!(
            "     {name:5}  running  {}  epoch {}  turn {}",
            r["run"], v["epoch"], v["snapshot"]["turn"]
        );
        starts.push(v);
    }
    let i = children
        .iter()
        .position(|(_, b)| b["messages"].to_string().contains("for patch"))
        .unwrap();
    let (w, first) = children.remove(i);
    let (mut other, b) = children.remove(0);
    assert_eq!(first["tools"].as_array().unwrap().len(), 1);
    assert_eq!(first["tools"][0]["function"]["name"], "write_file");
    assert!(b["tools"].is_null() || b["tools"] == json!([]));
    assert!(b["messages"].to_string().contains("for audit"));
    for body in [&first, &b] {
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages.iter().filter(|m| m["role"] == "user").count(), 1);
    }
    println!("     run.nudge → patch ({} bytes)", nudge.len());
    call(
        root,
        json!({"op":"run.nudge","key":"nudge","run":patch["run"],"epoch":starts[0]["epoch"],"text":nudge}),
    );
    wait(|| (get(root, patch)["controls"][0]["status"] == "received").then_some(()));
    println!("     patch: received · audit still in flight");
    if interactive {
        confirm_cancel();
    }
    println!("     run.cancel → audit");
    call(
        root,
        json!({"op":"run.cancel","key":"cancel","run":audit["run"],"epoch":starts[1]["epoch"]}),
    );
    assert_eq!(other.read(&mut [0]).unwrap(), 0);
    println!("     audit: provider EOF · releasing patch write_file in Seatbelt");
    tool(w, "result.txt");
    let (s, next) = post(&l);
    answer(s);

    // Compare decoded messages, not substrings: the input may contain quotes,
    // repeat the original prompt, or coincide with a tool or system word.
    let messages = next["messages"].as_array().unwrap();
    let write = messages
        .iter()
        .position(|m| {
            m["role"] == "tool"
                && m["content"]
                    .as_str()
                    .is_some_and(|s| s.contains("Wrote result.txt"))
        })
        .unwrap();
    let mut added = messages[write + 1..].iter().filter(|m| m["role"] == "user");
    assert!(
        added.next().is_some_and(|m| m["content"] == nudge),
        "expected exact nudge after write result"
    );
    assert!(added.next().is_none(), "unexpected second user message");
    let done = end(root, patch);
    let stopped = end(root, audit);
    idle(root);
    gone(&starts[0]);
    assert_eq!(done["controls"][0]["status"], "sent");
    assert_eq!(done["state"], "succeeded", "{done}");
    assert_eq!(stopped["state"], "cancelled", "{stopped}");
    println!("     patch: succeeded · nudge sent (exact user message ×1) · audit: cancelled");
    for (id, start) in ids.iter().zip(&starts) {
        let evidence = exec(
            root,
            true,
            json!({"op":"sessions.get","session":id["session"],"cwd":tree,"data":{"managed_evidence":1}}),
        );
        let data = &evidence["data"];
        assert_eq!(
            data["head"]["file"], start["snapshot"]["file"],
            "{evidence}"
        );
        for k in ["session", "branch", "turn", "attempt"] {
            assert_eq!(data[k], start["snapshot"][k]);
        }
    }
    assert_eq!(fs::read(tree.join("result.txt")).unwrap(), b"from sandbox");
    assert_eq!(tree.metadata().unwrap().ino(), inode);
    assert_eq!(
        call(root, json!({"op":"resources.list"}))["writer"]["reserved"],
        false
    );
    assert!(l.accept().is_err());
    assert_private(root);
    tmp.close().unwrap();
    println!("     result.txt: from sandbox");
    println!(
        "     5 POSTs: lead 2, patch 2 (steer once), audit 1 (cancelled); journals matched, sandbox and group gone, writer released"
    );
}
#[test]
fn no_gpu() {
    let tmp = tempfile::tempdir_in(".").unwrap();
    let root = tmp.path();
    let l = fixture(root);
    let lead = delegate(root);
    invoke(
        post(&l).0,
        &[job("train", "gpu-test"), job("review", "discussion")],
    );
    let (ids, children) = collect(&l, 1);
    for (s, _) in children {
        answer(s)
    }
    assert_eq!(end(root, &lead)["state"], "succeeded");
    assert_eq!(end(root, &ids[0])["snapshot"]["reason"], "gpu_unavailable");
    assert_eq!(end(root, &ids[1])["state"], "succeeded");
    idle(root);
    assert!(l.accept().is_err());
    tmp.close().unwrap();
}
#[test]
fn delegated_owner_loss() {
    let tmp = tempfile::tempdir_in(".").unwrap();
    let root = tmp.path();
    let l = fixture(root);
    let lead = delegate(root);
    invoke(
        post(&l).0,
        &[job("plan", "discussion"), job("review", "discussion")],
    );
    let (ids, children) = collect(&l, 2);
    assert_eq!(end(root, &lead)["state"], "succeeded");
    let pid = owner(root);
    assert!(
        pid > 1
            && std::fs::File::open(root.join(".llxprt-project"))
                .unwrap()
                .try_lock()
                .is_err()
    );
    // SAFETY: only the isolated fixture's live session leader with both POSTs held.
    unsafe {
        assert_eq!(libc::getsid(pid), pid);
        assert_eq!(libc::kill(pid, libc::SIGKILL), 0);
    }
    for (mut s, _) in children {
        assert_eq!(s.read(&mut [0]).unwrap(), 0);
    }
    idle(root);
    for id in ids {
        let v = end(root, &id);
        assert_eq!(v["state"], "interrupted");
        assert_eq!(v["snapshot"]["reason"], "owner_lost");
    }
    idle(root);
    assert!(l.accept().is_err());
    tmp.close().unwrap();
}
#[test]
fn refuse_unauthorized_member_and_direct_start() {
    let tmp = tempfile::tempdir_in(".").unwrap();
    let root = tmp.path();
    let l = fixture(root);
    let mut q = submit(root, "lead");
    let member = call(
        root,
        json!({"op":"session.register","key":"peer","project":q["project"],"profile":"trial","name":"peer"}),
    );
    q["session"] = member["session"].clone();
    q["tools"] = json!("delegate");
    assert_eq!(exec(root, false, q)["error"], "coordinator_required");
    assert_eq!(
        exec(
            root,
            false,
            json!({"op":"session.start","key":"start","name":"peer"})
        )["ok"],
        false
    );
    assert!(l.accept().is_err());
}
#[test]
fn no_native_fallback_or_grant_injection() {
    let tmp = tempfile::tempdir_in(".").unwrap();
    let root = tmp.path();
    let l = fixture(root);
    let lead = delegate(root);
    let mut injected = job("fake", "discussion");
    injected["cwd"] = json!(root);
    send_tools(
        post(&l).0,
        &[
            ("run_shell_command", json!({"command":"echo refused"})),
            ("session_start", injected),
            ("session_start", job("fake", "writer")),
        ],
    );
    let (s, b) = post(&l);
    answer(s);
    let messages = b["messages"].to_string();
    assert!(messages.contains("operation denied"), "{messages}");
    assert_eq!(messages.matches("invalid_request").count(), 2);
    let v = end(root, &lead);
    assert_eq!(v["state"], "succeeded", "{v}");
    assert!(v["children"].is_null());
    idle(root);
    assert!(l.accept().is_err());
}
#[test]
#[cfg(target_os = "macos")]
fn changed_writer_template_rolls_back_membership() {
    use std::fs;
    let tmp = tempfile::tempdir_in(".").unwrap();
    let root = tmp.path();
    let l = fixture(root);
    resources::inventory(root, false);
    let lead = resources::writer(root, "lead", "delegate:blue");
    let (s, _) = post(&l);
    let path = root.join(".config/llxprt-env/writer.inventory");
    let mut policy: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    policy["generation"] = json!(2);
    fs::write(path, policy.to_string()).unwrap();
    invoke(s, &[job("stale", "writer")]);
    let (s, b) = post(&l);
    answer(s);
    assert!(b["messages"].to_string().contains("stale_revision"), "{b}");
    assert_eq!(end(root, &lead)["state"], "succeeded");
    let v = call(root, json!({"op":"session.list","project":lead["project"]}));
    assert_eq!(v["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(v["catalog_rev"], lead["catalog_rev"]);
    idle(root);
    assert!(l.accept().is_err());
    assert!(!root.join(".config/llxprt-env/writer.claim").exists());
}

#[test]
fn lost_reply_preserves_one_child() {
    let tmp = tempfile::tempdir_in(".").unwrap();
    let root = tmp.path();
    let l = fixture(root);
    std::fs::write(root.join("hold-start-commit"), []).unwrap();
    // Keep the child queued until the owner dies after commit, before reply.
    let mut peers = vec![];
    for i in 0..3 {
        call(root, submit(root, &format!("peer{i}")));
        peers.push(accept(&l));
    }
    let lead = delegate(root);
    invoke(post(&l).0, &[job("review", "discussion")]);
    kill_at_boundary(root);
    for mut peer in peers {
        assert_eq!(peer.read(&mut [0]).unwrap(), 0);
    }
    let view = end(root, &lead);
    assert_eq!(view["state"], "interrupted");
    let children = view["children"].as_array().unwrap();
    assert_eq!(children.len(), 1);
    let (s, b) = post(&l);
    assert!(b["messages"].to_string().contains("for review"));
    answer(s);
    assert_eq!(end(root, &children[0])["state"], "succeeded");
    idle(root);
    assert!(l.accept().is_err());
}

mod receipt_budget;
