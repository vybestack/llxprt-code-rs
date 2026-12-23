#![cfg(unix)]
#[allow(dead_code)]
mod journal_probe;
use journal_probe::{counter, loopback, read_events, wire, Fixture};
use serde_json::Value;
use std::{
    fs,
    io::{BufReader, Write},
    os::unix::{fs::PermissionsExt, process::ExitStatusExt},
    path::Path,
    time::{Duration, Instant},
};

fn inventory(home: &Path, generation: u64) {
    let root = home.join("code-rs-sessions");
    let mut expected = vec![".key".to_owned()];
    for n in 1..=generation {
        expected.push(format!("journal.{n:04}.log"));
    }
    let mut names = Vec::new();
    for entry in fs::read_dir(&root).unwrap() {
        let entry = entry.unwrap();
        assert!(entry.file_type().unwrap().is_file());
        let meta = entry.metadata().unwrap();
        assert_eq!(meta.permissions().mode() & 0o7777, 0o600);
        names.push(entry.file_name().into_string().unwrap());
        if entry.file_name() == ".key" {
            assert_eq!(meta.len(), 32);
            continue;
        }
        let bytes = fs::read(entry.path()).unwrap();
        assert_eq!(&bytes[..10], b"LLXSLOG\0\x11\0");
        let n = u64::from_le_bytes(bytes[32..40].try_into().unwrap());
        assert_eq!(
            entry.file_name().to_str().unwrap(),
            format!("journal.{n:04}.log")
        );
        let mut pos = 64;
        let mut records = 0;
        let mut payload = 0;
        while pos < bytes.len() {
            let len = u32::from_le_bytes(bytes[pos..pos + 4].try_into().unwrap()) as usize;
            let end = pos + 52 + len;
            assert!(end <= bytes.len());
            assert_eq!(bytes[pos..pos + 4], bytes[end - 8..end - 4]);
            assert_eq!(&bytes[end - 4..end], b"SL17");
            records += 1;
            payload += len;
            pos = end;
        }
        assert!(records > 0);
        assert_eq!(meta.len(), (64 + 52 * records + payload) as u64);
        println!("generation={n} frames={records} encrypted_body_bytes={payload}");
    }
    names.sort();
    assert_eq!(names, expected);
}

#[test]
fn cli_keeps_every_generation_across_three_cuts() {
    let f = Fixture::new("layout", "openai", 256);
    let home = f.seed(262144);
    let home = home.path();
    for (turn, id) in [
        (1, "one"),
        (2, "two"),
        (3, "three"),
        (2, "replacement"),
        (3, "restart"),
    ] {
        let sample = f.run(home, Some(turn), id, "done", None);
        inventory(home, 1);
        if id == "restart" {
            let post = std::str::from_utf8(&sample.posts[0]).unwrap();
            assert!(post.contains("report replacement."));
            assert!(!post.contains("report two."));
            assert!(!post.contains("report three."));
        }
    }
    for cycle in 1..=3 {
        f.window(home, 262144);
        for i in 0..if cycle == 1 { 4 } else { 2 } {
            f.run(home, None, &format!("add-{cycle}-{i}"), "done", None);
            inventory(home, cycle);
        }
        // Cuts keep the retained request bounded, so one window must cut every cycle.
        f.window(home, 16384);
        f.run(home, None, &format!("cut-{cycle}"), "done", None);
        inventory(home, cycle + 1);
        llxprt_code_rs::session::log_file::verify(&home.join("code-rs-sessions"), "journal")
            .unwrap();
    }
}

fn syncs(io: &Value, expected: u64) {
    assert_eq!(counter(io, "sync_attempts"), expected);
    assert_eq!(counter(io, "syncs"), expected);
}

#[test]
fn only_durable_turn_boundaries_sync() {
    let f = Fixture::new("sync", "openai", 256);
    let home = f.seed(262144);
    let home = home.path();
    // Account for file publication separately from an ordinary resumed turn.
    f.run(home, Some(1), "create", "ok", None);
    for tools in [false, true] {
        let path = home.join(format!("sync-{tools}.jsonl"));
        let mut cmd = f.command(home, &format!("probe tools={tools}"));
        cmd.arg("--mem-profile").arg(&path);
        let mut replies = vec![];
        if tools {
            replies.push(wire::reply("openai", "sync", true, "reading"));
        }
        replies.push(wire::reply("openai", "sync", false, "answer"));
        let (output, served) =
            loopback::run_listener(f.listener.try_clone().unwrap(), &mut cmd, |peer, _| {
                wire::serve(peer, "openai", home, None, &replies)
            })
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(served.posts.len(), replies.len());
        assert!(served.summaries.is_empty());
        let events = read_events(&path);
        let calls: Vec<_> = events
            .iter()
            .filter(|e| e["phase"] == "model_call_after")
            .collect();
        assert_eq!(calls.len(), replies.len());
        for (i, call) in calls.iter().enumerate() {
            let before = &call["provider_wait_before"];
            let after = &call["provider_wait_after"];
            syncs(before, 1 + 3 * i as u64);
            syncs(after, 1 + 3 * i as u64);
            assert_eq!(
                counter(before, "total_written_bytes"),
                counter(after, "total_written_bytes")
            );
        }
        let final_event = events.last().unwrap();
        assert_eq!(final_event["phase"], "profile_complete");
        syncs(&final_event["journal_io"], if tools { 5 } else { 2 });
    }
}

#[test]
fn busy_cli_sends_nothing_and_lock_dies_with_owner() {
    for kill in [false, true] {
        let f = Fixture::new(if kill { "kill" } else { "exit" }, "openai", 256);
        let home = f.seed(262144);
        let home = home.path();
        let mut owner = f.command(home, "hold");
        let (out, ()) = loopback::run_listener(f.listener.try_clone().unwrap(), &mut owner, |peer,pid| {
            peer.keep_framing.set(true);
            let mut conn = BufReader::new(peer.accept().unwrap().0);
            wire::receive(&mut conn,"openai",||{});
            let log = home.join("code-rs-sessions/journal.0001.log");
            let before = fs::read(&log).unwrap();
            let mut contender = f.command(home,"contend");
            let start = Instant::now();
            let (busy,()) = loopback::run_listener(f.listener.try_clone().unwrap(), &mut contender, |other,_| other.expect_no_more_requests()).unwrap();
            assert!(start.elapsed() < Duration::from_secs(2));
            assert_eq!(busy.status.code(),Some(4),"{busy:?}");
            let error: Value = serde_json::from_slice(&busy.stdout).unwrap();
            assert_eq!(error["error"]["message"],"session busy");
            assert_eq!(fs::read(log).unwrap(),before);
            inventory(home,1);
            if kill {
                // SAFETY: the supervised CLI is still blocked on our response.
                assert_eq!(unsafe {libc::kill(pid as libc::pid_t, libc::SIGKILL)},0);
            } else {
                let reply = wire::reply("openai","held",false,"done").to_string();
                write!(conn.get_mut(),"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",reply.len()).unwrap();
            }
            peer.expect_no_more_requests();
        }).unwrap();
        if kill {
            assert_eq!(out.status.signal(), Some(libc::SIGKILL));
        } else {
            assert!(out.status.success(), "{out:?}");
        }
        f.run(home, None, "reopened", "ok", None);
        inventory(home, 1);
    }
}
