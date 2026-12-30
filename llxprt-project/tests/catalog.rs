use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    os::unix::fs::{MetadataExt, symlink},
    os::unix::process::CommandExt,
    path::Path,
    process::{Command, Stdio},
    sync::Barrier,
    thread,
};
fn call(root: &Path, mut request: Value, code: i32) -> Value {
    if request["v"].is_null() {
        request["v"] = json!(1);
    }
    raw(root, request.to_string().as_bytes(), code)
}
fn raw(root: &Path, input: &[u8], code: i32) -> Value {
    let (actual, response) = invoke_with(root, input, &[]);
    assert_eq!(actual, code);
    response
}
fn invoke_with(root: &Path, input: &[u8], vars: &[(&str, &Path)]) -> (i32, Value) {
    client_request(root, input, vars, None)
}
fn client_request(
    root: &Path,
    input: &[u8],
    vars: &[(&str, &Path)],
    ready: Option<&Barrier>,
) -> (i32, Value) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_llxprt-project"))
        .args(["request", "--json"])
        .process_group(0)
        .env_clear()
        .envs(vars.iter().copied())
        .env("LLXPRT_PROJECT_TEST_ROOT", root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start catalog CLI");
    if let Some(ready) = ready {
        ready.wait();
    }
    child.stdin.take().unwrap().write_all(input).unwrap();
    let group = i32::try_from(child.id()).unwrap();
    let out = child.wait_with_output().unwrap();
    // SAFETY: signal zero probes existence only; never signal a reaped PID.
    assert_eq!(unsafe { libc::killpg(group, 0) }, -1);
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ESRCH)
    );
    if !out.status.success() {
        assert!(!out.stdout.windows(6).any(|s| s == b"canary"));
    }
    assert!(out.stderr.is_empty());
    let response: Value = serde_json::from_slice(&out.stdout).unwrap();
    let code = out.status.code().unwrap();
    assert_eq!(response["ok"], code == 0);
    assert_eq!(response["v"], 1);
    (code, response)
}
fn create(root: &Path, key: &str) -> Value {
    call(
        root,
        json!({"op":"project.create","name":key,"workspace":root,"key":key}),
        0,
    )
}
#[test]
fn demo_restart_order_and_stale_write() {
    let tmp = tempfile::tempdir_in(".").unwrap();
    let root = tmp.path();
    let checkout = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .canonicalize()
        .unwrap();
    let new_project = |name: &str| {
        call(
            root,
            json!({"op":"project.create","workspace":checkout,"name":name,"key":name}),
            0,
        )
    };
    let a = new_project("alpha");
    let b = new_project("beta");
    assert_eq!(a["rank"], 0);
    assert_eq!(b["rank"], 1);
    assert_ne!(a["project"], b["project"]);
    let moved = call(
        root,
        json!({"op":"project.move","key":"move","project":b["project"],"rank":0,"expected_rev":2}),
        0,
    );
    assert_eq!(moved["catalog_rev"], 3);
    let lookup = call(root, json!({"op":"project.get","project":a["project"]}), 0);
    assert_eq!(lookup["project"], a["project"]);
    assert_eq!(lookup["coordinator"], a["session"]);
    assert_eq!(lookup["name"], "alpha");
    assert_eq!(lookup["rank"], 1);
    let stale = call(
        root,
        json!({"op":"project.move","key":"late","project":a["project"],"rank":0,"expected_rev":2}),
        3,
    );
    assert_eq!(stale["error"], "stale_revision");
    let list = call(root, json!({"op":"project.list"}), 0);
    assert_eq!(list["catalog_rev"], 3);
    let projects = list["projects"].as_array().unwrap();
    assert_eq!(projects.len(), 2);
    assert_eq!(projects[0]["project"], b["project"]);
    assert_eq!(
        projects[1],
        json!({"project":a["project"],"name":"alpha","coordinator":a["session"],"rank":1,"workspace":checkout,"defaults":{"project":null,"coordinator":null}})
    );
    assert_eq!(projects[0]["workspace"], projects[1]["workspace"]);
    let bytes = root
        .join(".llxprt-project/catalog.db")
        .metadata()
        .unwrap()
        .len();
    tmp.close().unwrap();
    println!("alpha,beta -> beta,alpha; restart: alpha ID and coordinator unchanged, rank 1");
    println!(
        "stale_revision (exit 3), still revision 3; 6 clients reaped, 0 live client groups; {bytes} database bytes; fixture removed"
    );
}

fn race(root: &Path, mut message: Value) -> Value {
    message["v"] = json!(1);
    let input = message.to_string();
    let start = Barrier::new(2);
    thread::scope(|scope| {
        let client = || {
            let (code, answer) = client_request(root, input.as_bytes(), &[], Some(&start));
            assert_eq!(code, 0);
            answer
        };
        let other = scope.spawn(client);
        let one = client();
        assert_eq!(one, other.join().unwrap());
        one
    })
}
#[test]
fn concurrent_replay_readers_and_conflict() {
    let tmp = tempfile::tempdir_in(".").unwrap();
    let r = tmp.path();
    let req =
        json!({"op":"project.create","key":"retry","workspace":r,"name":"same","expected_rev":0});
    let a = race(r, req.clone());
    assert_eq!(a["catalog_rev"], 1);
    let b = create(r, "second");
    assert_eq!(call(r, req.clone(), 0), a);
    let mut changed = req;
    changed["name"] = json!("different");
    assert_eq!(call(r, changed, 2)["error"], "operation_conflict");
    let list = race(r, json!({"op":"project.list"}));
    assert_eq!(list["catalog_rev"], 2);
    assert_eq!(list["projects"][1]["project"], b["project"]);
    let m = race(
        r,
        json!({"op":"session.register","name":"one","project":a["project"],"key":"r"}),
    );
    assert_eq!(m["catalog_rev"], 3);
    assert_eq!(
        race(r, json!({"op":"session.list","project":a["project"]}))["sessions"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
}
#[test]
fn unique_membership_designation_archive_and_search() {
    let tmp = tempfile::tempdir_in(".").unwrap();
    let r = tmp.path();
    let p = create(r, "first");
    let q = create(r, "second");
    let reg = |project: &Value| json!({"op":"session.register","project":project,"name":"Find Me","session":"saved-1","key":project});
    call(r, reg(&p["project"]), 0);
    assert_eq!(
        call(r, reg(&q["project"]), 2)["error"],
        "membership_conflict"
    );
    let archive = json!({"op":"session.archive","archived":true,"session":p["session"],"project":p["project"],"expected_rev":3,"key":"a"});
    assert_eq!(call(r, archive.clone(), 2)["error"], "coordinator_required");
    call(
        r,
        json!({"op":"session.designate","project":p["project"],"session":"saved-1","expected_rev":3,"key":"b"}),
        0,
    );
    let mut retry = archive;
    retry["expected_rev"] = json!(4);
    call(r, retry, 0);
    let list = call(r, json!({"op":"session.list","project":p["project"]}), 0);
    assert_eq!(
        list["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|s| s["coordinator"] == true)
            .count(),
        1
    );
    let item = call(
        r,
        json!({"op":"session.list","project":p["project"],"archived":false,"search":"find"}),
        0,
    );
    assert_eq!(item["sessions"][0]["session"], "saved-1");
    assert_eq!(item["sessions"][0]["coordinator"], true);
    assert_eq!(
        call(r, json!({"op":"project.list","search":"first"}), 0)["projects"][0]["rank"],
        0
    );
}
#[test]
fn binding_precedence_freeze_stale_and_explicit_rebind() {
    let tmp = tempfile::tempdir_in(".").unwrap();
    let r = tmp.path();
    call(
        r,
        json!({"op":"profiles.set","key":"seed","expected_rev":0,"profiles":{"coord":"c1","proj":"p1","explicit":"e1","launch":"l1"}}),
        0,
    );
    let defaults = json!({"coordinator":"coord","project":"proj"});
    let make = |key: &str, profile: Value| {
        call(
            r,
            json!({"op":"project.create","workspace":r,"name":key,"key":key,"profile":profile,"defaults":defaults,"launch":"launch"}),
            0,
        )
    };
    let a = make("a", json!("explicit"));
    let p = make("p", Value::Null);
    let inspect = |m: &Value| {
        call(
            r,
            json!({"op":"session.get","project":m["project"],"session":m["session"]}),
            0,
        )
    };
    assert_eq!(inspect(&a)["revision"], "e1");
    assert_eq!(inspect(&p)["revision"], "c1");
    let add = |key: &str, profile: Value| {
        call(
            r,
            json!({"op":"session.register","key":key,"name":key,"project":p["project"],"profile":profile,"launch":"launch"}),
            0,
        )
    };
    let member = add("m", Value::Null);
    let missing = add("n", json!("missing"));
    assert_eq!(inspect(&member)["revision"], "p1");
    assert_eq!(inspect(&missing)["binding"], "unbound");
    call(
        r,
        json!({"op":"project.defaults","key":"clear","expected_rev":5,"project":p["project"],"defaults":{}}),
        0,
    );
    assert_eq!(inspect(&add("fallback", Value::Null))["revision"], "l1");
    assert_eq!(inspect(&member)["revision"], "p1");
    call(
        r,
        json!({"op":"profiles.set","key":"change","expected_rev":7,"profiles":{"proj":"p2","missing":"now"}}),
        0,
    );
    assert_eq!(inspect(&p)["binding"], "stale");
    assert_eq!(inspect(&missing)["binding"], "unbound");
    assert_eq!(inspect(&member)["binding"], "stale");
    assert_eq!(inspect(&member)["revision"], "p1");
    call(
        r,
        json!({"op":"session.bind","key":"rebind","expected_rev":8,"project":p["project"],"session":member["session"],"profile":"proj"}),
        0,
    );
    assert_eq!(inspect(&member)["revision"], "p2");
}
#[test]
fn private_modes_and_no_plaintext_in_wal_or_errors() {
    let tmp = tempfile::tempdir_in(".").unwrap();
    let r = tmp.path();
    let dir = r.join(".llxprt-project");
    let ws = r.join("path-canary");
    fs::create_dir(&ws).unwrap();
    let seed = json!({"op":"profiles.set","profiles":{"profile-canary":"revision-canary"},"key":"key-canary","expected_rev":0});
    call(r, seed, 0);
    let db = rusqlite::Connection::open(dir.join("catalog.db")).unwrap();
    db.execute_batch("BEGIN; SELECT * FROM catalog;").unwrap();
    let mut request = json!({"op":"project.create","name":"label-canary","workspace":ws,"profile":"profile-canary","key":"another-canary"});
    let p = call(r, request.clone(), 0);
    call(
        r,
        json!({"op":"session.register","project":p["project"],"name":"member-canary","key":"registration-canary","launch":"profile-canary"}),
        0,
    );
    let mut changed = request.clone();
    changed["name"] = json!("conflict-canary");
    assert_eq!(call(r, changed, 2)["error"], "operation_conflict");
    request["credential"] = json!("secret-canary");
    assert!(!call(r, request, 2).to_string().contains("canary"));
    raw(r,br#"{"v":1,"op":"profiles.set","key":"bad","expected_rev":3,"profiles":{"test":{"apiKey":"secret-canary"}}}"#,2);
    assert_eq!(dir.metadata().unwrap().mode() & 0o777, 0o700);
    for name in [
        "catalog.db",
        "catalog.db-shm",
        "catalog.db-wal",
        "catalog.key",
    ] {
        let f = dir.join(name);
        let meta = f.metadata().unwrap();
        assert_eq!(meta.mode() & 0o777, 0o600);
        assert_eq!(meta.uid(), r.metadata().unwrap().uid());
        assert!(meta.len() > 0);
        assert!(!fs::read(f).unwrap().windows(6).any(|b| b == b"canary"));
    }
    drop(db);
    for file in fs::read_dir(dir).unwrap() {
        assert!(
            !fs::read(file.unwrap().path())
                .unwrap()
                .windows(6)
                .any(|s| s == b"canary")
        );
    }
}
#[test]
fn workspace_replacement_and_unknown_version() {
    let tmp = tempfile::tempdir_in(".").unwrap();
    let r = tmp.path();
    let ws = r.join("checkout");
    fs::create_dir(&ws).unwrap();
    let mut req = json!({"v":2,"op":"project.create","workspace":ws,"name":"name","key":"k"});
    assert_eq!(call(r, req.clone(), 2)["error"], "unsupported_version");
    assert!(!r.join(".llxprt-project").exists());
    req["v"] = json!(1);
    let p = call(r, req, 0);
    fs::rename(&ws, r.join("old")).unwrap();
    fs::create_dir(&ws).unwrap();
    assert_eq!(
        call(
            r,
            json!({"op":"session.register","project":p["project"],"key":"new","name":"member"}),
            4
        )["error"],
        "identity_mismatch"
    );
}
#[test]
fn fail_closed_without_reset() {
    for kind in [
        "version",
        "ciphertext",
        "missing_key",
        "wrong_key",
        "missing_db",
        "corrupt_db",
        "sidecar_link",
        "key_link",
        "hardlink",
        "permissions",
        "db_mode",
        "wal_mode",
        "shm_mode",
        "journal_mode",
        "binding",
    ] {
        let tmp = tempfile::tempdir_in(".").unwrap();
        let r = tmp.path();
        let dir = r.join(".llxprt-project");
        let db = dir.join("catalog.db");
        let key = dir.join("catalog.key");
        let p = create(r, "initial");
        match kind {
            "version" => rusqlite::Connection::open(&db)
                .unwrap()
                .pragma_update(None, "user_version", 99)
                .unwrap(),
            "ciphertext" => rusqlite::Connection::open(&db)
                .unwrap()
                .execute_batch("UPDATE project SET config=zeroblob(80)")
                .unwrap(),
            "missing_key" => fs::remove_file(&key).unwrap(),
            "wrong_key" => fs::write(&key, [42; 64]).unwrap(),
            "missing_db" => fs::remove_file(&db).unwrap(),
            "corrupt_db" => fs::write(&db, b"bad").unwrap(),
            "sidecar_link" => symlink(&key, dir.join("catalog.db-wal")).unwrap(),
            "key_link" => {
                fs::rename(&key, r.join("moved")).unwrap();
                symlink(r.join("moved"), &key).unwrap()
            }
            "hardlink" => fs::hard_link(&db, r.join("copy")).unwrap(),
            "binding" => rusqlite::Connection::open(&db)
                .unwrap()
                .execute_batch("UPDATE member SET binding=zeroblob(80)")
                .unwrap(),
            "db_mode" | "wal_mode" | "shm_mode" | "journal_mode" => {
                use std::os::unix::fs::PermissionsExt;
                let suffix = kind.strip_suffix("_mode").unwrap();
                let file = if suffix == "db" {
                    db.clone()
                } else {
                    let path = dir.join(format!("catalog.db-{suffix}"));
                    fs::File::create_new(&path).unwrap();
                    path
                };
                fs::set_permissions(file, fs::Permissions::from_mode(0o400)).unwrap();
            }
            "permissions" => {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&key, fs::Permissions::from_mode(0o400)).unwrap()
            }
            _ => unreachable!(),
        }
        let before = (fs::read(&db).ok(), fs::read(&key).ok());
        let err = call(r, json!({"op":"project.get","project":p["project"]}), 4);
        if kind == "version" {
            assert_eq!(err["error"], "unsupported_format")
        }
        call(
            r,
            json!({"op":"project.create","key":"later","name":"later","workspace":r}),
            4,
        );
        assert!(
            before == (fs::read(&db).ok(), fs::read(&key).ok()),
            "{kind}"
        );
    }
}
#[test]
fn five_hundred_saved_sessions_without_histories() {
    use llxprt_project::{Catalog, Request};
    let tmp = tempfile::tempdir_in(".").unwrap();
    let r = tmp.path();
    let p = create(r, "paged");
    let catalog = Catalog::fixture(r.into());
    let start = std::time::Instant::now();
    for i in 1..500 {
        let id = format!("saved-{i:03}");
        let req = json!({"v":1,"op":"session.register","session":id,"name":id,"project":p["project"],"key":id});
        catalog
            .execute(Request::parse(req.to_string().as_bytes()).unwrap())
            .unwrap();
    }
    let paging = std::time::Instant::now();
    let mut ids = std::collections::BTreeSet::new();
    for offset in (0..500).step_by(100) {
        let page = call(
            r,
            json!({"op":"session.list","project":p["project"],"limit":100,"offset":offset,"expected_rev":500}),
            0,
        );
        assert_eq!(page["sessions"].as_array().unwrap().len(), 100);
        for m in page["sessions"].as_array().unwrap() {
            assert!(ids.insert(m["session"].as_str().unwrap().to_owned()));
        }
        assert_eq!(
            page["next_offset"],
            if offset == 400 {
                Value::Null
            } else {
                json!(offset + 100)
            }
        );
    }
    assert_eq!(ids.len(), 500);
    assert_eq!(fs::read_dir(r).unwrap().count(), 1);
    eprintln!(
        "500 members / 5 pages: {:?} total, {:?} paging, {} database bytes",
        start.elapsed(),
        paging.elapsed(),
        r.join(".llxprt-project/catalog.db")
            .metadata()
            .unwrap()
            .len()
    );
}

#[test]
fn damaged_receipts_cannot_duplicate_mutations() {
    for kind in ["missing", "corrupt", "mac", "token"] {
        let tmp = tempfile::tempdir_in(".").unwrap();
        let r = tmp.path();
        let dir = r.join(".llxprt-project");
        create(r, "original");
        let db = rusqlite::Connection::open(dir.join("catalog.db")).unwrap();
        match kind {
            "token" => db
                .execute_batch("UPDATE receipt SET token=zeroblob(32)")
                .unwrap(),
            "missing" => db.execute_batch("DELETE FROM receipt").unwrap(),
            "corrupt" => db
                .execute_batch("UPDATE receipt SET value=zeroblob(30)")
                .unwrap(),
            _ => {
                let key = dir.join("catalog.key");
                let mut bytes = fs::read(&key).unwrap();
                bytes[63] ^= 1;
                fs::write(key, bytes).unwrap();
            }
        }
        call(
            r,
            json!({"op":"project.create","workspace":r,"key":"original","name":"original"}),
            4,
        );
        assert_eq!(
            db.query_one("SELECT count(*) FROM project", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            1
        );
    }
}
#[test]
fn pinned_configuration_and_symlinked_root() {
    let tmp = tempfile::tempdir_in(".").unwrap();
    let r = tmp.path();
    let parent = r.join("config");
    fs::create_dir(&parent).unwrap();
    create(&parent, "p");
    let storage = parent.join(".llxprt-project");
    let saved = r.join("saved");
    fs::rename(&storage, &saved).unwrap();
    symlink(&saved, &storage).unwrap();
    call(&parent, json!({"op":"project.list"}), 4);
    fs::remove_file(&storage).unwrap();
    fs::rename(&parent, r.join("prior")).unwrap();
    fs::create_dir(&parent).unwrap();
    fs::rename(saved, &storage).unwrap();
    assert_eq!(
        call(&parent, json!({"op":"project.list"}), 4)["error"],
        "identity_mismatch"
    );
}

#[test]
fn ambiguous_protocol_cannot_initialize_catalog() {
    let tmp = tempfile::tempdir_in(".").unwrap();
    raw(
        tmp.path(),
        br#"{"v":9,"v":1,"op":"profiles.set","expected_rev":0,"key":"bad","profiles":{}}"#,
        2,
    );
    assert!(!tmp.path().join(".llxprt-project").exists());
}

#[test]
fn competing_writers_only_one_revision_wins() {
    let tmp = tempfile::tempdir_in(".").unwrap();
    let r = tmp.path();
    let p = create(r, "one");
    let q = create(r, "two");
    let start = Barrier::new(2);
    let mut results = thread::scope(|scope| {
        let client = |id: &Value| {
            let request =
                json!({"v":1,"op":"project.move","project":id,"key":id,"rank":0,"expected_rev":2});
            client_request(r, request.to_string().as_bytes(), &[], Some(&start))
        };
        let other = scope.spawn(move || client(&q["project"]));
        [client(&p["project"]), other.join().unwrap()]
    });
    results.sort_by_key(|r| r.0);
    assert_eq!(results[0].0, 0);
    assert_eq!(results[1].0, 3);
    assert_eq!(results[1].1["error"], "stale_revision");
    let snapshot = call(r, json!({"op":"project.list"}), 0);
    assert_eq!(snapshot["catalog_rev"], 3);
    assert_eq!(snapshot["projects"][0]["project"], results[0].1["project"]);
}

#[test]
fn duplicate_profile_alias_cannot_initialize() {
    let tmp = tempfile::tempdir_in(".").unwrap();
    raw(tmp.path(), br#"{"v":1,"op":"profiles.set","key":"seed","expected_rev":0,"profiles":{"dev":"one","dev":"two"}}"#, 2);
    assert!(!tmp.path().join(".llxprt-project").exists());
}

#[test]
fn only_worker_compatible_profile_aliases() {
    let tmp = tempfile::tempdir_in(".").unwrap();
    let r = tmp.path();
    for alias in ["bad.name", "bad:name", "../bad"] {
        call(
            r,
            json!({"op":"profiles.set","key":"seed","profiles":{(alias):"v1"},"expected_rev":0}),
            2,
        );
        call(
            r,
            json!({"op":"project.create","key":"a","workspace":r,"name":"a","launch":alias}),
            2,
        );
    }
    assert!(!r.join(".llxprt-project").exists());
}

#[test]
fn omitted_binding_is_not_an_explicit_clear() {
    let tmp = tempfile::tempdir_in(".").unwrap();
    let r = tmp.path();
    call(
        r,
        json!({"op":"profiles.set","key":"seed","profiles":{"dev_alias-1":"sha256:1"},"expected_rev":0}),
        0,
    );
    let p = call(
        r,
        json!({"op":"project.create","key":"p","name":"test","workspace":r,"launch":"dev_alias-1"}),
        0,
    );
    let get = json!({"op":"session.get","project":p["project"],"session":p["session"]});
    let mut bind = json!({"op":"session.bind","project":p["project"],"session":p["session"],"expected_rev":2,"key":"clear"});
    call(r, bind.clone(), 2);
    assert_eq!(call(r, get.clone(), 0)["binding"], "bound");
    bind["profile"] = Value::Null;
    call(r, bind, 0);
    assert_eq!(call(r, get, 0)["binding"], "unbound");
}

#[test]
fn cli_config_aliases_share_one_pinned_identity() {
    let tmp = tempfile::tempdir_in(".").unwrap();
    let r = tmp.path();
    let config = r.join("config");
    fs::create_dir(&config).unwrap();
    let seed = json!({"v":1,"op":"project.create","workspace":r,"name":"p","key":"seed"});
    let main = "LLXPRT_CONFIG_HOME";
    let legacy = "LLXPRT_CONFIG_DIR";
    assert_eq!(
        invoke_with(r, seed.to_string().as_bytes(), &[(legacy, &config)]).0,
        0
    );
    let list = br#"{"v":1,"op":"project.list"}"#;
    assert_eq!(invoke_with(r, list, &[(main, &config), (legacy, r)]).0, 0);
    let (code, err) = invoke_with(r, list, &[(main, r), (legacy, &config)]);
    assert_eq!(code, 4);
    assert_eq!(err["error"], "identity_mismatch");
}

#[test]
fn restored_profile_requires_explicit_rebind() {
    let tmp = tempfile::tempdir_in(".").unwrap();
    let r = tmp.path();
    let inventory = |rev: u64, profiles: Value| {
        call(
            r,
            json!({"op":"profiles.set","key":rev.to_string(),"expected_rev":rev,"profiles":profiles}),
            0,
        )
    };
    inventory(0, json!({"dev":"one"}));
    let p = call(
        r,
        json!({"op":"project.create","name":"p","key":"p","workspace":r,"profile":"dev"}),
        0,
    );
    let inspect = || {
        call(
            r,
            json!({"op":"session.get","project":p["project"],"session":p["session"]}),
            0,
        )
    };
    inventory(2, json!({"dev":"one","other":"two"}));
    assert_eq!(inspect()["binding"], "bound");
    inventory(3, json!({}));
    assert_eq!(inspect()["binding"], "stale");
    inventory(4, json!({"dev":"one"}));
    assert_eq!(inspect()["binding"], "stale");
    call(
        r,
        json!({"op":"session.bind","key":"rebind","expected_rev":5,"session":p["session"],"project":p["project"],"profile":"dev"}),
        0,
    );
    assert_eq!(inspect()["binding"], "bound");
}

#[test]
fn racing_changed_payload_conflicts_before_staleness() {
    let tmp = tempfile::tempdir_in(".").unwrap();
    let r = tmp.path();
    let start = Barrier::new(2);
    let client = |name: &str| {
        let input=json!({"v":1,"op":"project.create","name":name,"key":"same","expected_rev":0,"workspace":r}).to_string();
        client_request(r, input.as_bytes(), &[], Some(&start))
    };
    let mut results = thread::scope(|scope| {
        let other = scope.spawn(|| client("one"));
        [client("two"), other.join().unwrap()]
    });
    results.sort_by_key(|r| r.0);
    assert_eq!((results[0].0, results[1].0), (0, 2));
    assert_eq!(results[1].1["error"], "operation_conflict");
    let list = call(r, json!({"op":"project.list"}), 0);
    assert_eq!(list["catalog_rev"], 1);
    assert_eq!(list["projects"].as_array().unwrap().len(), 1);
    assert_eq!(list["projects"][0]["project"], results[0].1["project"]);
}

#[test]
fn changed_worker_config_home_cannot_redirect_catalog() {
    let tmp = tempfile::tempdir_in(".").unwrap();
    let r = tmp.path();
    let worker_home = r.join("client");
    let config = worker_home.join(if cfg!(target_os = "macos") {
        "Library/Application Support/llxprt-code-rs"
    } else {
        ".config/llxprt-code-rs"
    });
    fs::create_dir_all(&config).unwrap();
    let seed = json!({"v":1,"op":"project.create","workspace":r,"name":"p","key":"seed"});
    assert_eq!(
        invoke_with(r, seed.to_string().as_bytes(), &[("HOME", &worker_home)]).0,
        0
    );
    let list = br#"{"v":1,"op":"project.list"}"#;
    assert_eq!(
        invoke_with(r, list, &[("LLXPRT_CONFIG_HOME", &config)]).0,
        0
    );
    assert_eq!(invoke_with(r, list, &[("HOME", r)]).0, 4);
    assert!(r.join(".llxprt-project/catalog.db").is_file());
    assert!(!worker_home.join(".llxprt-project").exists());
}
