//! A single serial peer and workspace, independent configuration roots, and one
//! new CLI process per turn. Never reopen a fixture under a different binary.
#[path = "../../src/test_loopback.rs"]
mod loopback;
mod wire;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::TempDir;

pub fn require_release() {
    assert!(std::env::current_exe()
        .unwrap()
        .components()
        .any(|c| c.as_os_str() == "release"));
}

pub fn read_events(path: &Path) -> Vec<Value> {
    fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

pub struct Sample {
    pub events: Vec<Value>,
    pub telemetry: Value,
    pub posts: Vec<Vec<u8>>,
}

pub type Pair = (Sample, Sample);

impl Sample {
    pub fn phase(&self, name: &str) -> Vec<&Value> {
        self.events
            .iter()
            .filter(|event| event["phase"] == name)
            .collect()
    }

    fn validate(&self) {
        assert_eq!(self.telemetry["model_calls"], 2);
        assert_eq!(self.telemetry["dropped_records"], 0);
        assert_eq!(self.events[0]["phase"], "startup_observed");
        assert_eq!(self.events.last().unwrap()["phase"], "profile_complete");
        assert_eq!(self.events.last().unwrap()["outcome"], "ok");
        for (i, e) in self.events.iter().enumerate() {
            assert_eq!(e["seq"], i + 1);
            for key in [
                "heap_live_bytes",
                "heap_peak_live_bytes",
                "heap_interval_peak_live_bytes",
                "heap_phase_peak_live_bytes",
                "heap_alloc_count",
                "heap_free_count",
                "heap_realloc_count",
            ] {
                assert!(e[key].is_u64(), "missing {key}");
            }
        }
        let mut phases = self.events.iter().map(|e| e["phase"].as_str().unwrap());
        for phase in [
            "session_store_opened",
            "reservation_complete",
            "session_read",
            "requests_materialized",
            "model_call_before",
            "model_call_after",
            "tool_exec_before",
            "tool_exec_after",
            "session_written",
            "model_call_before",
            "model_call_after",
            "session_written",
            "pre_exit",
        ] {
            assert!(phases.any(|p| p == phase), "missing {phase}");
        }
        for name in ["model_call_before", "model_call_after"] {
            let calls = self.phase(name);
            assert_eq!(calls.len(), 2);
            for (i, c) in calls.iter().enumerate() {
                assert_eq!(c["call_index"], i);
            }
        }
    }
}

pub struct Fixture {
    provider: &'static str,
    listener: TcpListener,
    workspace: TempDir,
    output: PathBuf,
}

fn copy_tree(source: &Path, dest: &Path) {
    for entry in fs::read_dir(source).unwrap() {
        let entry = entry.unwrap();
        let path = dest.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            fs::create_dir(&path).unwrap();
            fs::set_permissions(&path, entry.metadata().unwrap().permissions()).unwrap();
            copy_tree(&entry.path(), &path);
        } else {
            assert!(entry.file_type().unwrap().is_file());
            fs::copy(entry.path(), path).unwrap();
        }
    }
}

pub fn duplicate(home: &Path) -> TempDir {
    let temp = tempfile::tempdir().unwrap();
    copy_tree(home, temp.path());
    temp
}

impl Fixture {
    pub fn new(name: &str, provider: &'static str, bytes: usize) -> Self {
        let workspace = tempfile::tempdir().unwrap();
        let output = std::env::var_os("JOURNAL_OUTPUT")
            .map(PathBuf::from)
            .unwrap_or_else(|| workspace.path().to_owned())
            .join(name);
        fs::create_dir(&output).unwrap();
        fs::write(workspace.path().join("fixture.txt"), "x".repeat(bytes)).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        Self {
            workspace,
            listener,
            output,
            provider,
        }
    }

    pub fn seed(&self, window: u64) -> TempDir {
        let home = tempfile::tempdir().unwrap();
        self.window(home.path(), window);
        home
    }

    pub fn window(&self, home: &Path, window: u64) {
        let base = format!("http://{}", self.listener.local_addr().unwrap());
        let url = match self.provider {
            "anthropic" => base,
            "openai-responses" => format!("{base}/v1/responses"),
            _ => format!("{base}/v1"),
        };
        fs::create_dir_all(home.join("profiles")).unwrap();
        let profile = json!({"provider":self.provider,"model":"fixture","ephemeralSettings":{
            "base-url":url,"auth-key":"synthetic-loopback","context-limit":window,"maxOutputTokens":4096}});
        fs::write(home.join("profiles/probe.json"), profile.to_string()).unwrap();
    }

    pub fn run(
        &self,
        home: &Path,
        turn: Option<usize>,
        id: &str,
        answer: &str,
        label: Option<&str>,
    ) -> Sample {
        let dest = label.map(|name| self.output.join(name));
        let prompt = format!("Read fixture.txt and report {id}.");
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_llxprt-code-rs"));
        cmd.env_clear()
            .env("HOME", home)
            .env("LLXPRT_CONFIG_HOME", home)
            .env("NO_PROXY", "127.0.0.1")
            .args(["--profile", "probe", "--session", "journal", "--cwd"])
            .arg(self.workspace.path())
            .arg("-p")
            .arg(&prompt);
        if let Some(n) = turn {
            cmd.arg("--turn").arg(n.to_string());
        }
        if let Some(path) = &dest {
            fs::create_dir(path).unwrap();
            cmd.arg("--mem-profile").arg(path.join("memory.jsonl"));
            fs::write(path.join("command"), format!("{cmd:?}")).unwrap();
            fs::copy(home.join("profiles/probe.json"), path.join("profile.json")).unwrap();
            wire::inventory(home, &path.join("before.json"));
        }
        let replies = [
            wire::reply(self.provider, id, true, answer),
            wire::reply(self.provider, id, false, answer),
        ];
        let (output, posts) =
            loopback::run_listener(self.listener.try_clone().unwrap(), &mut cmd, |peer, _| {
                wire::serve(peer, self.provider, home, dest.as_deref(), &replies)
            })
            .unwrap();
        let mut events = Vec::new();
        if let Some(path) = &dest {
            fs::write(path.join("stdout.json"), &output.stdout).unwrap();
            fs::write(path.join("stderr"), &output.stderr).unwrap();
            fs::write(path.join("status"), output.status.to_string()).unwrap();
            wire::inventory(home, &path.join("exit.json"));
            events = read_events(&path.join("memory.jsonl"));
        }
        assert!(output.status.success(), "{output:?}");
        let envelope: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(envelope["status"], "ok");
        assert_eq!(posts.len(), 2);
        assert_eq!(envelope["terminal_outcome"], "wrap_up");
        assert_eq!(envelope["replayed"], false);
        assert_eq!(envelope["tool_calls"], 1);
        let telemetry = envelope["telemetry"].clone();
        assert_eq!(telemetry["tools"][0]["truncated"], false);
        let fixture = fs::read_to_string(self.workspace.path().join("fixture.txt")).unwrap();
        assert!(
            std::str::from_utf8(&posts[1])
                .unwrap()
                .matches(&fixture)
                .count()
                > std::str::from_utf8(&posts[0])
                    .unwrap()
                    .matches(&fixture)
                    .count(),
            "missing tool payload"
        );
        let sample = Sample {
            events,
            telemetry,
            posts,
        };
        if dest.is_some() {
            sample.validate();
        }
        sample
    }

    pub fn probe(&self, home: &Path, turn: Option<usize>, label: &str) -> Sample {
        let copy = duplicate(home);
        self.run(copy.path(), turn, "selected", "done", Some(label))
    }
}

pub fn identical(first: &Sample, second: &Sample) {
    assert_eq!(first.posts.len(), 2);
    assert_eq!(second.posts.len(), 2);
    for (a, b) in first.posts.iter().zip(&second.posts) {
        assert_eq!(wire::digest(a), wire::digest(b));
        assert!(a == b, "dechunked POST differs");
    }
}

pub fn fixed_pairs(name: &str, depths: &[usize], repeats: usize, check: impl Fn(usize, &[Pair])) {
    let f = Fixture::new(name, "openai", 8192);
    let zero = f.seed(262144);
    let answer = "a".repeat(8192);
    for n in 1..=4 {
        f.run(zero.path(), Some(n), &format!("active-{n}"), &answer, None);
    }
    let retained = duplicate(zero.path());
    let mut count = 0;
    let mut matrix = Vec::new();
    for &depth in depths {
        for n in count..depth {
            // Unique prompts force independent turn-5 siblings, never replay.
            f.run(
                retained.path(),
                Some(5),
                &format!("inactive-{n}"),
                &answer,
                None,
            );
        }
        count = depth;
        let mut pairs: Vec<Pair> = Vec::new();
        for i in 0..repeats {
            let short = || f.probe(zero.path(), Some(5), &format!("{depth}-{i}-zero"));
            let long = || f.probe(retained.path(), Some(5), &format!("{depth}-{i}-retained"));
            let pair = if i % 2 == 0 {
                (short(), long())
            } else {
                let b = long();
                (short(), b)
            };
            identical(&pair.0, &pair.1);
            check_pin(&f, &pair.0);
            if let Some((prior, _)) = pairs.first() {
                identical(prior, &pair.0);
            }
            for (s, n) in [(&pair.0, 0), (&pair.1, depth)] {
                assert_eq!(s.phase("reservation_complete")[0]["branch_count"], 5 + n);
            }
            let body = std::str::from_utf8(&pair.0.posts[0]).unwrap();
            for n in 1..=4 {
                assert!(body.contains(&format!("active-{n}")));
            }
            assert!(!body.contains("inactive-"));
            pairs.push(pair);
        }
        matrix.push((depth, pairs));
    }
    for (depth, pairs) in &matrix {
        check(*depth, pairs);
    }
}

// Stage 5b, native four-turn Chat control. The only substitution permitted
// across workspaces is the one in wire_identity. Pairs above are always raw.
fn check_pin(f: &Fixture, sample: &Sample) {
    let cwd = f.workspace.path().canonicalize().unwrap();
    let cwd = cwd.to_str().unwrap();
    for (post, pin) in sample.posts.iter().zip([
        "d25c6d69605c88249a68d9181d4286c05b1b8198949530170847380c5088f1a1",
        "86dee7e748306201e4da0c6cf00e48db42892376869a0cca70c5261897ecb2f9",
    ]) {
        let text = std::str::from_utf8(post).unwrap();
        assert_eq!(text.matches(cwd).count(), 1);
        assert_eq!(
            wire::digest(text.replace(cwd, "<WIRE_IDENTITY_CWD>").as_bytes()),
            pin
        );
    }
}
