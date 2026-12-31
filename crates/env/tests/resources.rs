//! Inventory inspection must not provision an absent registry.
#[test]
fn resources_does_not_provision() {
    let home = tempfile::tempdir_in(".").unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_llxprt-env"))
        .env_clear()
        .env("HOME", home.path())
        .arg("resources")
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap(),
        serde_json::json!({"writer":null,"gpu":[]})
    );
    assert_eq!(home.path().read_dir().unwrap().count(), 0);
}

#[cfg(target_os = "macos")]
#[test]
fn clear_only_matching_quarantine_after_last_output_descriptor() {
    use llxprt_env_primitives::writer::{inventory, pin, Reservation};
    use std::{
        fs,
        io::Write,
        os::unix::fs::{DirBuilderExt, OpenOptionsExt},
        process::Command,
    };
    let tmp = tempfile::tempdir_in(".").unwrap();
    let root = tmp.path();
    let pool = root.join("pool");
    let tree = root.join("tree");
    fs::DirBuilder::new().mode(0o700).create(&pool).unwrap();
    fs::create_dir(&tree).unwrap();
    let policy = serde_json::json!({"workspace":tree,"names":["blue"],"generation":1,"backend":"seatbelt","network":false,"grant":"write_file","memory":"fixed_payload","cpu_seconds":2,"reserved_ram_mib":64,"file_bytes":4096,"capacity":{"cpu_seconds":2,"ram_mib":64,"file_bytes":4096,"writers":1,"environments":1}});
    let output = tree.join("result.txt");
    for (path, content) in [
        (pool.join("writer.inventory"), policy.to_string()),
        (pool.join("attachment"), String::new()),
        (output.clone(), String::new()),
    ] {
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .unwrap()
            .write_all(content.as_bytes())
            .unwrap();
    }
    let clear = |epoch: &str| {
        Command::new(env!("CARGO_BIN_EXE_llxprt-env"))
            .env_clear()
            .env("LLXPRT_ENV_DIR", &pool)
            .args(["clear-quarantine", "trial", epoch])
            .output()
            .unwrap()
            .status
            .success()
    };
    let pinned = pin(&pool, &tree, "blue").unwrap();
    let token = Reservation::reserve(&pool, "blue", pinned.clone(), "trial", 7).unwrap();
    assert!(!clear("7"));
    let (guard, stdout) = token.attach(&pool, &tree).unwrap();
    token.quarantine(&pool).unwrap();
    assert!(!clear("7"));
    drop(guard);
    assert!(!clear("7"));
    drop(stdout);
    assert!(!clear("6"));
    assert_eq!(
        Reservation::reserve(&pool, "blue", pinned, "other", 7).err(),
        Some("quarantined")
    );
    fs::write(&output, b"retain").unwrap();
    assert!(!clear("7"));
    assert_eq!(fs::read(&output).unwrap(), b"retain");
    fs::write(&output, []).unwrap();
    assert!(clear("7"));
    let view = inventory(&pool);
    assert_eq!(view["writer"]["reserved"], false);
    assert_eq!(view["writer"]["remaining"], policy["capacity"]);
    assert!(output.exists());
    assert!(pool.join("attachment").exists());
}
