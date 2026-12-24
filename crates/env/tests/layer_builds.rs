//! Opt-in layer and cache tests (#463): composed Rust, Python and Node
//! layers on each engine, built offline inside the guest. Caches and
//! outputs must survive a restart.

#[allow(dead_code)] // each test binary uses part of the harness
mod common;

use common::Harness;

const PROJECT: &str = r#"set -e
cd /workspace
mkdir -p src dep/src pylib/pylib-1.0.dist-info pylib/pylib nodedep
printf '[package]\nname="demo"\nversion="0.1.0"\nedition="2021"\n[dependencies]\ndep={path="dep"}\n' > Cargo.toml
printf '[package]\nname="dep"\nversion="0.1.0"\nedition="2021"\n' > dep/Cargo.toml
printf 'pub fn value() -> u32 { 42 }\n' > dep/src/lib.rs
printf 'fn main() { println!("rust={}", dep::value()); }\n#[test]\nfn value() { assert_eq!(dep::value(), 42); }\n' > src/main.rs
printf 'VALUE = 42\n' > pylib/pylib/__init__.py
printf 'Metadata-Version: 2.1\nName: pylib\nVersion: 1.0\n' > pylib/pylib-1.0.dist-info/METADATA
printf 'Wheel-Version: 1.0\nRoot-Is-Purelib: true\nTag: py3-none-any\n' > pylib/pylib-1.0.dist-info/WHEEL
printf 'pylib/__init__.py,,\npylib-1.0.dist-info/METADATA,,\npylib-1.0.dist-info/WHEEL,,\npylib-1.0.dist-info/RECORD,,\n' > pylib/pylib-1.0.dist-info/RECORD
(cd pylib && python3 -m zipfile -c ../pylib-1.0-py3-none-any.whl pylib pylib-1.0.dist-info)
printf '{"name":"nodedep","version":"1.0.0","main":"index.js"}' > nodedep/package.json
printf 'module.exports = 42;\n' > nodedep/index.js
npm pack ./nodedep >/dev/null"#;

const BUILD: &str = r#"set -e
cd /workspace
cargo build --offline 2>&1
cargo test --offline 2>&1
/build/target/debug/demo
python3 -m venv /deps/venv
/deps/venv/bin/pip install --no-index ./pylib-1.0-py3-none-any.whl 2>&1
/deps/venv/bin/python -c 'import pylib; print("python=%d" % pylib.VALUE)'
npm install --offline --prefix /deps ./nodedep-1.0.0.tgz 2>&1
node -e 'console.log("node=" + require("nodedep"))'"#;

const CACHED: &str = r#"set -e
cd /workspace
cargo build --offline 2>&1
/build/target/debug/demo
/deps/venv/bin/python -c 'import pylib; print("python=%d" % pylib.VALUE)'
node -e 'console.log("node=" + require("nodedep"))'
ls /deps /deps/npm /build /build/target /build/pycache"#;

const LAYERS: &[&str] = &[
    "--layer",
    "rust",
    "--layer",
    "python",
    "--layer",
    "node",
    "--env",
    "CARGO_BUILD_JOBS=2",
];

fn expect(output: &str, needles: &[&str]) {
    for needle in needles {
        assert!(output.contains(needle), "missing {needle:?} in:\n{output}");
    }
}

fn private_volumes(h: &Harness) {
    let name = h.name("mixed");
    h.create(&name, LAYERS);
    h.ok(&["start", &name]);
    let id = h.id(&name);
    let env = h.exec_ok(
        &id,
        "cargo --version; rustc --version; python3 --version; node --version; \
         echo $CARGO_HOME $CARGO_TARGET_DIR $CARGO_BUILD_JOBS; npm config get cache; \
         /usr/bin/python3 -m pip cache dir",
    );
    println!("{env}");
    expect(
        &env,
        &["/deps/cargo /build/target 2", "/deps/npm", "/deps/pip"],
    );
    h.exec_ok(&id, PROJECT);
    let first = h.exec_ok(&id, BUILD);
    println!("first build:\n{first}");
    expect(
        &first,
        &[
            "Compiling demo",
            "test result: ok",
            "rust=42",
            "python=42",
            "node=42",
        ],
    );

    h.ok(&["stop", &name]);
    h.ok(&["start", &name]);
    let cached = h.exec_ok(&id, CACHED);
    println!("after restart:\n{cached}");
    expect(&cached, &["Finished", "rust=42", "python=42", "node=42"]);
    assert!(
        !cached.contains("Compiling"),
        "target cache lost:\n{cached}"
    );

    let usage = h.json("usage", &name);
    for volume in usage["volumes"].as_array().unwrap() {
        assert!(volume["bytes"].as_u64().unwrap() > 4096, "{volume}");
    }
    h.ok(&["stop", &name]);
    h.ok(&["clean", &name, "--yes"]);
}

fn external_caches(h: &Harness) {
    let project = h.source("proj");
    std::fs::create_dir_all(project.join("src")).unwrap();
    std::fs::write(
        project.join("Cargo.toml"),
        "[package]\nname=\"broken\"\nversion=\"0.1.0\"\nedition=\"2021\"\n\
         [dependencies]\nllxprt-absent-crate=\"9.9\"\n",
    )
    .unwrap();
    std::fs::write(project.join("src/main.rs"), "fn main() {}\n").unwrap();
    let deps = h.source("deps");
    let build = h.source("build");
    let name = h.name("ext");
    let mounts = [
        format!("{}:/workspace", project.display()),
        format!("{}:/deps:rw", deps.display()),
        format!("{}:/build:rw", build.display()),
    ];
    let mut args: Vec<&str> = vec!["--layer", "rust"];
    for mount in &mounts {
        args.extend_from_slice(&["--mount", mount]);
    }
    h.create(&name, &args);
    h.ok(&["start", &name]);
    let id = h.id(&name);

    let missing = h.exec(&id, "cd /workspace && cargo build --offline 2>&1");
    let text = String::from_utf8_lossy(&missing.stdout);
    println!("missing dependency:\n{text}");
    assert_eq!(missing.status.code(), Some(101), "{text}");
    expect(&text, &["llxprt-absent-crate"]);
    assert!(!h.exec(&id, "touch /workspace/no").status.success());

    h.exec_ok(
        &id,
        "cd /tmp && cargo new --offline --quiet ok && cd ok && cargo build --offline 2>&1 && \
         cargo install --offline --path . 2>&1",
    );
    h.ok(&["stop", &name]);
    h.ok(&["start", &name]);
    h.exec_ok(&id, "/deps/cargo/bin/ok");
    h.ok(&["stop", &name]);
    h.ok(&["clean", &name, "--yes"]);
    assert!(deps.join("cargo/bin/ok").is_file(), "bind cache kept");
    assert!(build.join("target").is_dir(), "bind output kept");
}

fn dependency_journey(h: &Harness) {
    let project = h.source("dependency-project");
    std::fs::create_dir_all(project.join("src")).unwrap();
    std::fs::write(
        project.join("Cargo.toml"),
        "[package]\nname=\"dependency-journey\"\nversion=\"0.1.0\"\nedition=\"2021\"\n\
         [dependencies]\nitoa=\"=1.0.15\"\n",
    )
    .unwrap();
    std::fs::write(
        project.join("src/main.rs"),
        "fn main() { println!(\"value={}\", itoa::Buffer::new().format(463)); }\n",
    )
    .unwrap();
    let deps = h.source("dependency-cache");
    let build = h.source("dependency-build");
    let name = h.name("dependency-journey");
    let mounts = [
        format!("{}:/workspace:rw", project.display()),
        format!("{}:/deps:rw", deps.display()),
        format!("{}:/build:rw", build.display()),
    ];
    let mut args: Vec<&str> = vec!["--layer", "rust", "--network", "on"];
    for mount in &mounts {
        args.extend_from_slice(&["--mount", mount]);
    }
    h.create(&name, &args);
    h.ok(&["start", &name]);
    let id = h.id(&name);

    let fetched = h.exec_ok(
        &id,
        "cd /workspace && cargo build 2>&1 && /build/target/debug/dependency-journey",
    );
    println!("network-enabled dependency fetch:\n{fetched}");
    expect(&fetched, &["Downloaded itoa v1.0.15", "value=463"]);

    h.ok(&["stop", &name]);
    h.ok(&["start", &name]);
    let cached = h.exec_ok(
        &id,
        "cd /workspace && cargo build --offline 2>&1 && /build/target/debug/dependency-journey",
    );
    println!("offline dependency reuse after restart:\n{cached}");
    expect(&cached, &["Finished", "value=463"]);
    assert!(
        !cached.contains("Compiling"),
        "target cache lost after restart:\n{cached}"
    );

    h.ok(&["stop", &name]);
    h.ok(&["clean", &name, "--yes"]);
    assert!(deps.join("cargo/registry/src").is_dir(), "crate cache kept");
    assert!(build.join("target").is_dir(), "build cache kept");
}

#[test]
fn docker_layers_private_volumes() {
    if let Some(h) = Harness::new("docker", "m") {
        private_volumes(&h);
    }
}

#[test]
fn docker_layers_external_caches() {
    if let Some(h) = Harness::new("docker", "x") {
        external_caches(&h);
    }
}

#[test]
fn podman_layers_private_volumes() {
    if let Some(h) = Harness::new("podman", "m") {
        private_volumes(&h);
    }
}

#[test]
fn podman_layers_external_caches() {
    if let Some(h) = Harness::new("podman", "x") {
        external_caches(&h);
    }
}

#[test]
fn docker_dependency_fetch_and_offline_restart() {
    if let Some(h) = Harness::new("docker", "dep") {
        dependency_journey(&h);
    }
}

#[test]
fn podman_dependency_fetch_and_offline_restart() {
    if let Some(h) = Harness::new("podman", "dep") {
        dependency_journey(&h);
    }
}

fn python_example(h: &Harness) {
    let name = h.name("python");
    h.create(&name, &["--layer", "python"]);
    h.ok(&["start", &name]);
    let id = h.id(&name);
    let output = h.exec_ok(&id, "cd /workspace && printf 'print(\"python-opt-in=463\")\\n' > example.py && python3 example.py");
    expect(&output, &["python-opt-in=463"]);
    h.ok(&["stop", &name]);
    h.ok(&["clean", &name, "--yes"]);
}

fn node_example(h: &Harness) {
    let name = h.name("node");
    h.create(&name, &["--layer", "node"]);
    h.ok(&["start", &name]);
    let id = h.id(&name);
    let output = h.exec_ok(&id, "cd /workspace && printf 'console.log(\"node-opt-in=463\")\\n' > example.js && node example.js");
    expect(&output, &["node-opt-in=463"]);
    h.ok(&["stop", &name]);
    h.ok(&["clean", &name, "--yes"]);
}

fn recipe_and_environment(h: &Harness) {
    let config = h.dir.join("recipe-equivalence.json");
    std::fs::write(
        &config,
        serde_json::json!({
            "version": 1,
            "runtime": h.runtime,
            "layers": ["rust"],
            "env": {"CARGO_BUILD_JOBS": "2", "RUST_BACKTRACE": "full"},
        })
        .to_string(),
    )
    .unwrap();
    let cfg_name = h.name("recipe-config");
    h.ok(&["create", &cfg_name, "--config", config.to_str().unwrap()]);
    let inline_name = h.name("recipe-inline");
    let mut inline_create = h.env_command(&[
        "create",
        &inline_name,
        "--runtime",
        h.runtime,
        "--layer",
        "rust",
        "--env",
        "CARGO_BUILD_JOBS=2",
        "--env",
        "RUST_BACKTRACE=full",
    ]);
    let inline_output = inline_create
        .env("HOST_ONLY_SECRET", "must-not-enter-guest")
        .output()
        .unwrap();
    common::checked("create explicit-env recipe", &inline_output);
    for name in [&cfg_name, &inline_name] {
        let record = h.record(name);
        assert_eq!(record["runtime"], h.runtime);
        assert_eq!(record["layers"], serde_json::json!(["rust"]));
        assert_eq!(
            record["env"],
            serde_json::json!({"CARGO_BUILD_JOBS":"2", "RUST_BACKTRACE": "full"})
        );
        let mut start = h.env_command(&["start", name]);
        let started = start
            .env("HOST_ONLY_SECRET", "must-not-enter-guest")
            .output()
            .unwrap();
        common::checked("start explicit-env recipe", &started);
        let id = h.id(name);
        let guest_env = h.exec_ok(&id, "env | sort");
        expect(&guest_env, &["CARGO_BUILD_JOBS=2", "RUST_BACKTRACE=full"]);
        assert!(!guest_env.contains("HOST_ONLY_SECRET"), "{guest_env}");
        let initial = h.exec_ok(
            &id,
            "env | sort | grep -E '^(CARGO_BUILD_JOBS|RUST_BACKTRACE)='",
        );
        h.ok(&["stop", name]);
        h.ok(&["start", name]);
        let restarted = h.exec_ok(
            &id,
            "env | sort | grep -E '^(CARGO_BUILD_JOBS|RUST_BACKTRACE)='",
        );
        assert_eq!(restarted, initial, "environment changed after restart");
        h.ok(&["stop", name]);
        h.ok(&["clean", name, "--yes"]);
    }

    for (args, diagnostic) in [
        (vec!["--env", "RUST_BACKTRACE=bad"], "RUST_BACKTRACE"),
        (vec!["--env", "HOME=/tmp"], "not configurable"),
        (
            vec!["--env", "CARGO_BUILD_JOBS=2"],
            "requires the rust layer",
        ),
        (vec!["--env", "CARGO_BUILD_JOBS=$HOST"], "literal string"),
    ] {
        let mut create = vec!["create", "i463-invalid-env", "--runtime", h.runtime];
        create.extend(args);
        let out = h.env(&create);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{create:?}: {stderr}");
        assert!(stderr.contains(diagnostic), "{create:?}: {stderr}");
    }
}

#[test]
fn docker_python_opt_in_example() {
    if let Some(h) = Harness::new("docker", "py") {
        python_example(&h);
    }
}

#[test]
fn podman_python_opt_in_example() {
    if let Some(h) = Harness::new("podman", "py") {
        python_example(&h);
    }
}

#[test]
fn docker_node_opt_in_example() {
    if let Some(h) = Harness::new("docker", "node") {
        node_example(&h);
    }
}

#[test]
fn podman_node_opt_in_example() {
    if let Some(h) = Harness::new("podman", "node") {
        node_example(&h);
    }
}

#[test]
fn docker_recipe_environment_restarts_and_rejections() {
    if let Some(h) = Harness::new("docker", "recipe") {
        recipe_and_environment(&h);
    }
}

#[test]
fn podman_recipe_environment_restarts_and_rejections() {
    if let Some(h) = Harness::new("podman", "recipe") {
        recipe_and_environment(&h);
    }
}
