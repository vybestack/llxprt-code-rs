//! Lifecycle journeys run identically against each engine.

use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::UnixListener;
use std::time::Duration;

use super::common::Harness;

pub fn replaced_volume(h: &Harness) {
    let name = h.name("replaced");
    h.create(&name, &[]);
    let rec = h.record(&name);
    let volume = rec["mounts"][0]["volume_id"].as_str().unwrap();
    h.rt_ok(&["rm", &h.id(&name)]);
    h.rt_ok(&["volume", "rm", volume]);
    h.rt_ok(&["volume", "create", volume]);
    let preview = h.env(&["clean", &name]);
    let confirm = h.env(&["clean", &name, "--yes"]);
    assert!(h.rt(&["volume", "inspect", volume]).status.success());
    for out in [preview, confirm] {
        assert_eq!(out.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&out.stderr).contains("ownership"));
    }
    assert_eq!(h.record(&name), rec);
    h.rt_ok(&["volume", "rm", volume]);
    h.ok(&["clean", &name, "--yes"]);
}

fn force_partial(h: &Harness, owned: &str, record: &serde_json::Value, volume: &str) {
    let holder = format!("llxprt-env-{owned}-holder");
    h.rt_ok(&[
        "create",
        "--name",
        &holder,
        "--network",
        "none",
        "--mount",
        &format!("type=volume,source={volume},target=/held"),
        record["image_digest"].as_str().unwrap(),
        "sleep",
        "infinity",
    ]);
    let failed = h.env(&["clean", owned, "--yes"]);
    println!("initial clean={}", failed.status);
    assert_eq!(failed.status.code(), Some(1));
    let partial = h.record(owned);
    assert_eq!(partial["partial"], serde_json::json!([volume]));
    assert!(h.rt(&["volume", "inspect", volume]).status.success());

    h.rt_ok(&["rm", &holder]);
}

pub fn replaced_pending_volume(h: &Harness) {
    let name = h.name("pending");
    h.create(&name, &[]);
    let rec = h.record(&name);
    let volume = rec["mounts"][0]["volume_id"].as_str().unwrap();
    force_partial(h, &name, &rec, volume);
    let partial = h.record(&name);
    h.rt_ok(&["volume", "rm", volume]);
    let label = format!("llxprt.generation={}", rec["generation"].as_str().unwrap());
    h.rt_ok(&["volume", "create", "--label", &label, volume]);
    let preview = h.env(&["clean", &name]);
    let confirm = h.env(&["clean", &name, "--yes"]);
    let inspect = h.rt(&["volume", "inspect", volume]);
    println!(
        "preview={} confirm={} inspect={}",
        preview.status, confirm.status, inspect.status
    );
    assert!(
        inspect.status.success(),
        "removed a replacement with copied labels"
    );
    for out in [preview, confirm] {
        assert_eq!(out.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&out.stderr).contains("ownership"));
    }
    assert_eq!(h.record(&name), partial);
    h.rt_ok(&["volume", "rm", volume]);
    h.ok(&["clean", &name, "--yes"]);
}

pub fn partial_cleanup_retry(h: &Harness) {
    let owned = h.name("retry");
    let other = h.name("other");
    let bind = h.source("retry-bind");
    std::fs::write(bind.join("host-marker"), "preserve-bind").unwrap();
    h.create(&owned, &[]);
    h.create(
        &other,
        &["--mount", &format!("{}:/workspace", bind.display())],
    );
    h.ok(&["start", &other]);
    h.exec_ok(&h.id(&other), "echo keep-other > /deps/marker");
    h.ok(&["stop", &other]);
    h.ok(&["start", &owned]);
    h.exec_ok(&h.id(&owned), "echo preserve-env > /deps/marker");
    h.ok(&["stop", &owned]);

    let record = h.record(&owned);
    let volume = record["mounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|mount| mount["dest"] == "/deps")
        .unwrap()["volume_id"]
        .as_str()
        .unwrap();
    force_partial(h, &owned, &record, volume);
    assert_eq!(
        std::fs::read_to_string(bind.join("host-marker")).unwrap(),
        "preserve-bind"
    );
    assert_eq!(h.record(&other)["name"], other);
    // An unrelated volume can reuse a name that the first clean already released.
    let released = record["mounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|mount| mount["dest"] == "/build")
        .unwrap()["volume_id"]
        .as_str()
        .unwrap();
    assert!(!h.rt(&["volume", "inspect", released]).status.success());
    h.rt_ok(&[
        "volume",
        "create",
        "--label",
        "fixture=replacement",
        released,
    ]);
    let preview = h.ok(&["clean", &owned]);
    h.ok(&["clean", &owned, "--yes"]);
    let info: serde_json::Value =
        serde_json::from_str(&h.rt_ok(&["volume", "inspect", released])).unwrap();
    assert_eq!(info[0]["Labels"]["fixture"], "replacement");
    assert!(!h.rt(&["volume", "inspect", volume]).status.success());
    h.rt_ok(&["volume", "rm", released]);
    assert!(
        preview.contains(volume) && !preview.contains(released),
        "{preview}"
    );
    assert!(!h.registry.join(format!("{owned}.json")).exists());
    assert!(bind.join("host-marker").exists());
    assert!(h.registry.join(format!("{other}.json")).exists());
    h.ok(&["start", &other]);
    assert_eq!(h.exec_ok(&h.id(&other), "cat /deps/marker"), "keep-other");
    h.ok(&["stop", &other]);
    h.ok(&["clean", &other, "--yes"]);
}

pub fn lifecycle(h: &Harness) {
    let name = h.name("life");
    h.create(&name, &["--grant", "list_directory"]);
    let id = h.id(&name);
    let created = h.json("inspect", &name);
    assert_eq!(created["observed_running"], false);
    assert_eq!(created["isolation"], "verified");
    let stopped = h.json("usage", &name);
    for field in ["cpu_percent", "memory_bytes", "pids"] {
        assert!(stopped[field].is_null(), "stopped {field}: {stopped}");
    }

    h.ok(&["start", &name]);
    h.ok(&["start", &name]);
    let uid = h.exec_ok(
        &id,
        "echo keep > /deps/marker; echo ws > /workspace/m; echo b > /build/m; id -u",
    );
    assert_eq!(uid, "10001");
    h.ok(&["stop", &name]);
    h.ok(&["stop", &name]);
    h.ok(&["start", &name]);
    assert_eq!(
        h.exec_ok(&id, "cat /deps/marker /workspace/m /build/m"),
        "keep\nws\nb"
    );

    h.refused(&["clean", &name, "--yes"], 1, "running");
    h.ok(&["stop", &name]);
    println!("{}", h.ok(&["clean", &name]));
    let record = h.record(&name);
    h.ok(&["clean", &name, "--yes"]);
    assert!(!h.registry.join(format!("{name}.json")).exists());
    assert!(!h.rt(&["inspect", &id]).status.success());
    for mount in record["mounts"].as_array().unwrap() {
        let volume = mount["volume_id"].as_str().unwrap();
        assert!(!h.rt(&["volume", "inspect", volume]).status.success());
    }
}

/// Load the guest and compare `usage` with what was started, then push
/// past each limit and observe the kernel refusing.
pub fn usage_and_limits(h: &Harness) {
    let name = h.name("usage");
    h.create(&name, &[]);
    h.ok(&["start", &name]);
    let id = h.id(&name);
    let before = h.json("usage", &name);

    h.exec_ok(
        &id,
        "dd if=/dev/zero of=/deps/blob bs=1M count=20 2>/dev/null; \
         dd if=/dev/zero of=/tmp/blob bs=1M count=200 2>/dev/null",
    );
    for _ in 0..4 {
        h.detach(&id, "while :; do :; done");
    }
    for _ in 0..10 {
        h.detach(&id, "sleep 120");
    }
    std::thread::sleep(Duration::from_secs(5));
    let loaded = h.json("usage", &name);
    let cpu = loaded["cpu_percent"].as_f64().unwrap();
    // Four spinning processes under a 2 CPU quota.
    assert!((100.0..=230.0).contains(&cpu), "cpu {cpu}");
    assert!(loaded["memory_bytes"].as_u64().unwrap() >= 200 << 20);
    assert!(loaded["pids"].as_u64().unwrap() >= before["pids"].as_u64().unwrap() + 14);
    let deps = loaded["volumes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["dest"] == "/deps")
        .unwrap();
    assert!(deps["bytes"].as_u64().unwrap() >= 20 << 20, "{deps}");

    let full = h.exec(&id, "dd if=/dev/zero of=/tmp/over bs=1M count=100 2>&1");
    let text = String::from_utf8_lossy(&full.stdout);
    assert!(text.contains("No space left"), "tmpfs cap: {text}");

    // Restart to drop the load before probing the hard limits.
    h.ok(&["stop", &name]);
    h.ok(&["start", &name]);
    let spawned = h.exec(
        &id,
        "i=0; while [ $i -lt 300 ]; do sleep 5 & i=$((i+1)); done; wait",
    );
    let diagnostics = String::from_utf8_lossy(&spawned.stderr);
    assert!(diagnostics.contains("fork"), "pids cap: {diagnostics}");
    std::thread::sleep(Duration::from_secs(8));
    let events = h.exec_ok(
        &id,
        "cat /sys/fs/cgroup/pids.events /sys/fs/cgroup/pids.peak",
    );
    println!("pids limit probe: {events:?}");
    assert!(!events.starts_with("max 0"), "{events}");
    assert!(events.ends_with("256"), "{events}");

    h.ok(&["stop", &name]);
    h.ok(&["start", &name]);
    let oom = h.exec(
        &id,
        "tail /dev/zero; echo exit=$?; cat /sys/fs/cgroup/memory.events",
    );
    let events = String::from_utf8_lossy(&oom.stdout);
    println!("memory limit probe: {events}");
    assert!(events.contains("exit=137"), "{events}");
    assert!(
        events
            .lines()
            .any(|l| l.starts_with("oom_kill ") && l != "oom_kill 0"),
        "{events}"
    );
    h.ok(&["stop", &name]);
    h.ok(&["clean", &name, "--yes"]);
}

/// Change a real container behind the manager's back; start must refuse.
pub fn drift(h: &Harness) {
    let name = h.name("drift");
    h.create(&name, &[]);
    let id = h.id(&name);
    for (change, restore, needle) in [
        (
            ["--memory=2g", "--memory-swap=2g"],
            ["--memory=4g", "--memory-swap=4g"],
            "Memory",
        ),
        (
            ["--pids-limit=128", "--cpus=2"],
            ["--pids-limit=256", "--cpus=2"],
            "PidsLimit",
        ),
        (
            ["--cpus=4", "--pids-limit=256"],
            ["--cpus=2", "--pids-limit=256"],
            "NanoCpus",
        ),
    ] {
        // Changed while stopped: start refuses and leaves it stopped.
        // Podman may not report the change until the container starts.
        h.rt_ok(&["update", change[0], change[1], &id]);
        h.refused(&["start", &name], 1, needle);
        assert_eq!(h.json("inspect", &name)["observed_running"], false);
        h.rt_ok(&["start", &id]);
        h.rt_ok(&["update", restore[0], restore[1], &id]);
        h.ok(&["start", &name]);

        // Changed while running: inspect and start both report it.
        h.rt_ok(&["update", change[0], change[1], &id]);
        let report = h.json("inspect", &name);
        assert_ne!(report["isolation"], "verified", "{change:?}");
        h.refused(&["start", &name], 1, needle);
        h.rt_ok(&["update", restore[0], restore[1], &id]);
        h.ok(&["start", &name]);
        h.ok(&["stop", &name]);
    }

    let record = h.registry.join(format!("{name}.json"));
    let mode = |bits| {
        std::fs::set_permissions(&record, std::fs::Permissions::from_mode(bits)).unwrap();
    };
    mode(0o644);
    h.refused(&["start", &name], 1, "owner-only");
    mode(0o600);

    let alias = h.name("alias");
    let mut copy = h.record(&name);
    copy["name"] = alias.clone().into();
    let alias_path = h.registry.join(format!("{alias}.json"));
    std::fs::copy(&record, &alias_path).unwrap();
    std::fs::write(&alias_path, copy.to_string()).unwrap();
    h.refused(&["start", &alias], 1, "duplicates");
    std::fs::remove_file(&alias_path).unwrap();

    let marker = h.registry.join(format!("{name}.active"));
    std::fs::write(&marker, "stale").unwrap();
    h.refused(&["start", &name], 1, "quarantined");
    h.refused(&["clean", &name, "--yes"], 1, "quarantined");
    h.ok(&["stop", &name]);
    assert!(!marker.exists(), "verified stop clears quarantine");
    h.ok(&["clean", &name, "--yes"]);
}

pub fn invalid_inputs(h: &Harness) {
    for bad in ["Bad", "1abc", "-abc", "a b", ""] {
        h.refused(&["create", bad], 2, "invalid environment name");
    }
    let name = h.name("bad");
    h.refused(&["create", &name, "--grant", "not_a_tool"], 2, "grant");

    let socket_dir = h.source("sock");
    // Unix socket paths are length limited; bind under /tmp and move.
    let short = std::path::PathBuf::from(format!("/tmp/i463-{}.s", std::process::id()));
    let _listener = UnixListener::bind(&short).unwrap();
    std::fs::rename(&short, socket_dir.join("s")).unwrap();
    let spec = format!("{}:/workspace", socket_dir.display());
    h.refused(
        &["create", &name, "--runtime", h.runtime, "--mount", &spec],
        1,
        "socket",
    );

    let home = std::env::var("HOME").unwrap();
    for source in [home.clone(), format!("{home}/.docker")] {
        let spec = format!("{source}:/workspace");
        h.refused(
            &["create", &name, "--runtime", h.runtime, "--mount", &spec],
            1,
            "unsafe path",
        );
    }

    let src = h.source("src");
    for (spec, needle) in [
        (format!("{}:/deps", src.display()), "rw"),
        (format!("{}:/etc", src.display()), "destination"),
        (format!("{},x:/workspace", src.display()), "comma"),
    ] {
        let out = h.env(&["create", &name, "--mount", &spec]);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success() && stderr.contains(needle), "{stderr}");
    }

    let cfg = h.dir.join("dup.json");
    for text in [
        r#"{"version":1,"version":1}"#,
        r#"{"version":1,"layers":["rust"],"env":{"RUST_BACKTRACE":"1","RUST_BACKTRACE":"0"}}"#,
        r#"{"version":1,"image":"x"}"#,
    ] {
        std::fs::write(&cfg, text).unwrap();
        let out = h.env(&["create", &name, "--config", cfg.to_str().unwrap()]);
        assert_eq!(out.status.code(), Some(2), "{text}");
    }
    assert!(!h.registry.join(format!("{name}.json")).exists());
}

pub fn binds_and_config(h: &Harness) {
    let src = h.source("src");
    std::fs::write(src.join("note"), "red").unwrap();
    let deps = h.source("deps");
    let input = h.source("input");
    std::fs::write(input.join("data"), "in").unwrap();
    let name = h.name("bind");
    let workspace = format!("{}:/workspace", src.display());
    let deps_spec = format!("{}:/deps:rw", deps.display());
    let input_spec = format!("{}:/inputs/data", input.display());
    h.create(
        &name,
        &[
            "--mount",
            &workspace,
            "--mount",
            &deps_spec,
            "--mount",
            &input_spec,
        ],
    );
    h.refused(&["create", &name], 1, "already exists");
    h.ok(&["start", &name]);
    let id = h.id(&name);
    assert_eq!(
        h.exec_ok(&id, "cat /workspace/note /inputs/data/data"),
        "redin"
    );
    assert!(!h.exec(&id, "touch /workspace/no").status.success());
    assert!(!h.exec(&id, "touch /inputs/data/no").status.success());
    assert!(!h.exec(&id, "touch /usr/no /home/agent/no").status.success());
    h.exec_ok(&id, "echo out > /deps/from-guest");
    assert_eq!(
        std::fs::read_to_string(deps.join("from-guest")).unwrap(),
        "out\n"
    );
    let usage = h.json("usage", &name);
    assert_eq!(usage["binds"].as_array().unwrap().len(), 3);
    assert_eq!(usage["volumes"].as_array().unwrap().len(), 1);
    println!(
        "mounts: {}",
        h.exec_ok(
            &id,
            "grep -E ' /(workspace|deps|build|inputs)' /proc/mounts"
        )
    );
    h.ok(&["stop", &name]);

    // A replaced source directory is a different tree.
    let moved = h.dir.join("src-old");
    std::fs::rename(&src, &moved).unwrap();
    std::fs::create_dir(&src).unwrap();
    h.refused(&["start", &name], 1, "identity drift");
    std::fs::remove_dir(&src).unwrap();
    std::fs::rename(&moved, &src).unwrap();
    h.ok(&["start", &name]);
    h.ok(&["stop", &name]);
    h.ok(&["clean", &name, "--yes"]);
    assert!(src.join("note").exists() && deps.join("from-guest").exists());

    let cfg = h.dir.join("recipe.json");
    std::fs::write(
        &cfg,
        serde_json::json!({
            "version": 1,
            "runtime": h.runtime,
            "mounts": [workspace],
            "grants": ["read_file"],
        })
        .to_string(),
    )
    .unwrap();
    let cfg_path = cfg.to_str().unwrap();
    let name = h.name("cfg");
    h.ok(&["create", &name, "--config", cfg_path]);
    assert_eq!(h.json("inspect", &name)["grants"][0], "read_file");
    h.refused(
        &["create", &name, "--config", cfg_path, "--network", "on"],
        2,
        "combined",
    );
    h.ok(&["clean", &name, "--yes"]);
}

/// Proxies and credentials offered through the environment and the
/// runtime client's own configuration never reach the guest.
pub fn no_host_inheritance(h: &Harness) {
    const PROXY: &str = "http://proxy.invalid:3128";
    let home = h.source("home");
    let real_home = std::path::PathBuf::from(std::env::var("HOME").unwrap());
    if h.runtime == "docker" {
        let config = home.join(".docker");
        std::fs::create_dir_all(&config).unwrap();
        for shared in ["contexts", "cli-plugins"] {
            std::os::unix::fs::symlink(real_home.join(".docker").join(shared), config.join(shared))
                .unwrap();
        }
        std::fs::write(
            config.join("config.json"),
            serde_json::json!({
                "currentContext": h.rt_ok(&["context", "show"]),
                "proxies": {"default": {"httpProxy": PROXY, "httpsProxy": PROXY, "noProxy": "x"}},
            })
            .to_string(),
        )
        .unwrap();
    } else {
        let config = home.join(".config/containers");
        std::fs::create_dir_all(&config).unwrap();
        std::fs::copy(
            real_home.join(".config/containers/podman-connections.json"),
            config.join("podman-connections.json"),
        )
        .unwrap();
        std::fs::write(
            config.join("containers.conf"),
            format!("[containers]\nenv=[\"HTTP_PROXY={PROXY}\"]\n"),
        )
        .unwrap();
    }
    let hostile = |cmd: &mut std::process::Command| {
        cmd.env("HOME", &home)
            .env("HTTP_PROXY", PROXY)
            .env("https_proxy", PROXY)
            .env("Ftp_Proxy", PROXY)
            .env("AWS_SECRET_ACCESS_KEY", "host-credential");
    };

    // Control: the ordinary client with this configuration does inject.
    // Podman Machine's remote client forwards neither, so there is
    // nothing to prove it against there.
    let mut control = std::process::Command::new(h.runtime);
    control.args([
        "run",
        "--rm",
        "--network",
        "none",
        "debian:bookworm-slim",
        "env",
    ]);
    hostile(&mut control);
    let control = super::common::checked("control run", &control.output().unwrap());
    println!("unmanaged client environment:\n{control}");
    if h.runtime == "docker" {
        assert!(control.contains("proxy.invalid"), "{control}");
    }

    let name = h.name("inherit");
    for args in [
        vec!["create", &name, "--runtime", h.runtime, "--network", "on"],
        vec!["start", &name],
    ] {
        let mut cmd = h.env_command(&args);
        hostile(&mut cmd);
        super::common::checked("hostile host", &cmd.output().unwrap());
    }
    let id = h.id(&name);
    let env = h.exec_ok(&id, "env");
    println!("guest env:\n{env}");
    assert!(!env.to_ascii_lowercase().contains("proxy"), "{env}");
    assert!(!env.contains("host-credential"), "{env}");
    assert!(env.contains("HOME=/home/agent"), "{env}");
    println!("{}", h.rt_ok(&["inspect", &id]));

    // Network on attaches an interface without publishing ports.
    assert!(h.exec_ok(&id, "ls /sys/class/net").contains("eth0"));
    h.ok(&["stop", &name]);
    h.ok(&["clean", &name, "--yes"]);
    let off = h.name("netoff");
    h.create(&off, &[]);
    h.ok(&["start", &off]);
    let interfaces = h.exec_ok(&h.id(&off), "ls /sys/class/net");
    assert!(!interfaces.contains("eth0"), "{interfaces}");
    h.ok(&["stop", &off]);
    h.ok(&["clean", &off, "--yes"]);
}
