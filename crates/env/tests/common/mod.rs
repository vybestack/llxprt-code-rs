//! Opt-in harness shared by the real-runtime tests. Set
//! `LLXPRT_ENV_<RUNTIME>_TESTS=1` and `LLXPRT_WORKER_BIN` to a Linux
//! worker build. Cleanup touches only names carrying this harness's
//! prefix; images are shared and preserved.

use std::path::PathBuf;
use std::process::{Command, Output};

use serde_json::Value;

pub struct Harness {
    pub runtime: &'static str,
    /// Canonical, so bind sources have no symlink components.
    pub dir: PathBuf,
    pub registry: PathBuf,
    prefix: String,
}

impl Harness {
    /// `None` when this runtime's tests are not enabled.
    pub fn new(runtime: &'static str, tag: &str) -> Option<Self> {
        let flag = format!("LLXPRT_ENV_{}_TESTS", runtime.to_ascii_uppercase());
        if std::env::var_os(flag).is_none_or(|v| v != "1") {
            return None;
        }
        let prefix = format!("i463-{}{}-{tag}", &runtime[..1], std::process::id());
        let dir = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("llxprt-env-{prefix}"));
        let registry = dir.join("reg");
        std::fs::create_dir_all(&dir).unwrap();
        Some(Self {
            runtime,
            dir,
            registry,
            prefix,
        })
    }

    pub fn name(&self, suffix: &str) -> String {
        format!("{}-{suffix}", self.prefix)
    }

    pub fn source(&self, name: &str) -> PathBuf {
        let path = self.dir.join(name);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    pub fn env_command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_llxprt-env"));
        cmd.args(args).env("LLXPRT_ENV_DIR", &self.registry);
        cmd
    }

    pub fn env(&self, args: &[&str]) -> Output {
        self.env_command(args).output().expect("spawn llxprt-env")
    }

    /// Run a management command that must succeed; return its stdout.
    pub fn ok(&self, args: &[&str]) -> String {
        checked(&format!("llxprt-env {args:?}"), &self.env(args))
    }

    pub fn create(&self, name: &str, extra: &[&str]) {
        let mut args = vec!["create", name, "--runtime", self.runtime];
        args.extend_from_slice(extra);
        self.ok(&args);
    }

    /// Run a management command that must fail with a diagnostic
    /// containing `needle`.
    pub fn refused(&self, args: &[&str], code: i32, needle: &str) {
        let out = self.env(args);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(code), "{args:?}: {stderr}");
        assert!(stderr.contains(needle), "{args:?}: {stderr}");
        println!("refused {args:?}: {}", stderr.lines().next().unwrap_or(""));
    }

    pub fn json(&self, command: &str, name: &str) -> Value {
        let text = self.ok(&[command, name]);
        println!("{command} {name}: {text}");
        serde_json::from_str(&text).unwrap()
    }

    pub fn rt(&self, args: &[&str]) -> Output {
        Command::new(self.runtime)
            .args(args)
            .output()
            .unwrap_or_else(|e| panic!("{}: {e}", self.runtime))
    }

    pub fn rt_ok(&self, args: &[&str]) -> String {
        checked(&format!("{} {args:?}", self.runtime), &self.rt(args))
    }

    pub fn record(&self, name: &str) -> Value {
        let text = std::fs::read_to_string(self.registry.join(format!("{name}.json"))).unwrap();
        serde_json::from_str(&text).unwrap()
    }

    pub fn id(&self, name: &str) -> String {
        self.record(name)["container_id"]
            .as_str()
            .unwrap()
            .to_string()
    }

    pub fn exec(&self, id: &str, script: &str) -> Output {
        self.rt(&["exec", "--user", "agent", id, "sh", "-c", script])
    }

    pub fn exec_ok(&self, id: &str, script: &str) -> String {
        checked(script, &self.exec(id, script))
    }

    pub fn detach(&self, id: &str, script: &str) {
        self.rt_ok(&["exec", "-d", "--user", "agent", id, "sh", "-c", script]);
    }
}

pub fn checked(what: &str, out: &Output) -> String {
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    assert!(
        out.status.success(),
        "{what} failed ({}): stdout={stdout} stderr={}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    stdout
}

impl Drop for Harness {
    fn drop(&mut self) {
        let owned = format!("llxprt-env-{}-", self.prefix);
        let containers = self.rt(&["ps", "-a", "--format", "{{.Names}}"]);
        for name in String::from_utf8_lossy(&containers.stdout).split_whitespace() {
            if name.starts_with(&owned) {
                self.rt(&["rm", "-f", name]);
            }
        }
        let volumes = self.rt(&["volume", "ls", "-q"]);
        for name in String::from_utf8_lossy(&volumes.stdout).split_whitespace() {
            if name.starts_with(&owned) {
                self.rt(&["volume", "rm", name]);
            }
        }
        if let Err(e) = std::fs::remove_dir_all(&self.dir) {
            eprintln!("cleanup of {}: {e}", self.dir.display());
        }
    }
}
