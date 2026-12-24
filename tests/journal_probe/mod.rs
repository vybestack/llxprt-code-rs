//! A single serial peer and workspace, independent configuration roots, and one
//! new CLI process per turn. Never reopen a fixture under a different binary.
#[path = "../log_fixture/mod.rs"]
mod log_fixture;
#[path = "../../src/test_loopback.rs"]
pub(crate) mod loopback;
pub(crate) mod wire;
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
    pub elapsed: std::time::Duration,
    pub events: Vec<Value>,
    pub telemetry: Value,
    pub posts: Vec<Vec<u8>>,
    pub summaries: Vec<Vec<u8>>,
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
        let summaries = self.summaries.len();
        assert_eq!(self.telemetry["model_calls"], 2 + summaries);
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
                assert_eq!(c["call_index"], i + summaries);
            }
        }
    }
}

pub struct Fixture {
    provider: &'static str,
    pub(crate) listener: TcpListener,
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

    pub fn command(&self, home: &Path, prompt: &str) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_llxprt-code-rs"));
        cmd.env_clear()
            .env("HOME", home)
            .env("LLXPRT_CONFIG_HOME", home)
            .env("NO_PROXY", "127.0.0.1")
            .args(["--profile", "probe", "--session", "journal", "--cwd"])
            .arg(self.workspace.path())
            .arg("-p")
            .arg(prompt);
        cmd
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
        let mut cmd = self.command(home, &prompt);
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
        let start = std::time::Instant::now();
        let (output, wire::Served { posts, summaries }) =
            loopback::run_listener(self.listener.try_clone().unwrap(), &mut cmd, |peer, _| {
                wire::serve(peer, self.provider, home, dest.as_deref(), &replies)
            })
            .unwrap();
        let elapsed = start.elapsed();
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
            elapsed,
            events,
            telemetry,
            posts,
            summaries,
        };
        if dest.is_some() {
            sample.validate();
        }
        sample
    }

    pub fn probe(&self, home: &Path, turn: Option<usize>, label: &str) -> Sample {
        let copy = duplicate(home);
        let sample = self.run(copy.path(), turn, "selected", "done", Some(label));
        check_files(copy.path());
        if turn == Some(5) {
            check_turn_cost(home, copy.path(), &sample);
        }
        sample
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

pub const DEPTHS: &[usize] = &[1, 40, 80, 161, 310, 640];

pub fn check_files(home: &Path) -> u64 {
    let root = home.join("code-rs-sessions");
    assert_eq!(llxprt_code_rs::session::STORE_VERSION, 18);
    let logs = llxprt_code_rs::session::log_file::discover(&root, "journal").unwrap();
    assert!(!logs.is_empty());
    assert!(root.join(".key").is_file());
    assert_eq!(fs::read_dir(root).unwrap().count(), logs.len() + 1);
    *logs.last().unwrap()
}

fn seed_siblings(home: &Path, cwd: &Path, range: std::ops::Range<usize>, answer: &str) {
    use llxprt_code_rs::session::{RoundRecord, SessionId, SessionStore, ToolCallRecord};
    use log_fixture::Fixture as _;
    let store = SessionStore::load_at(&SessionId::parse("journal").unwrap(), home).unwrap();
    for n in range {
        let id = format!("inactive-{n}");
        let prompt = format!("Read fixture.txt and report {id}.");
        let r = store.start_request(Some(5), None, &prompt, cwd).unwrap();
        assert!(!r.replay);
        assert_eq!(r.history.len(), 4);
        let round = |text: &str, calls| RoundRecord {
            assistant: text.into(),
            thinking: String::new(),
            continuation: None,
            calls,
        };
        let call = ToolCallRecord {
            id,
            name: "read_file".into(),
            args: json!({"path":"fixture.txt","max_output_bytes":16384}).to_string(),
            ok: true,
            refused: false,
            result: "x".repeat(8192),
            result_live: "x".repeat(8192),
        };
        store
            .finish(
                &r,
                answer,
                &[round("Reading.", vec![call]), round(answer, vec![])],
            )
            .unwrap();
    }
}

pub fn counter(io: &Value, name: &str) -> u64 {
    io[name]
        .as_u64()
        .unwrap_or_else(|| panic!("missing journal_io.{name}: {io}"))
}

// Reconstruct the encoded inputs from the selected links, not the size of the
// generation. Count each Message once per send that needs it. Charge *all*
// actual payload reads against this budget, not just selected Message reads.
fn check_turn_cost(original: &Path, copy: &Path, sample: &Sample) {
    use llxprt_code_rs::session::log_file::{LogFile, RecordKind};
    let file = "code-rs-sessions/journal.0001.log";
    let old = fs::read(original.join(file)).unwrap();
    let bytes = fs::read(copy.join(file)).unwrap();
    assert!(bytes.starts_with(&old));
    let io = &sample.events.last().unwrap()["journal_io"];
    assert_eq!(
        counter(io, "total_written_bytes"),
        (bytes.len() - old.len()) as u64
    );
    let log = LogFile::open_read_only(&copy.join("code-rs-sessions"), "journal", 1).unwrap();
    let mut frame = log.last().unwrap().unwrap();
    let mut selected = [0u64; 2];
    let mut posts = 0;
    let mut new = 0;
    let mut appended = 0;
    loop {
        let fresh = frame.offset.get() >= old.len() as u64;
        if fresh {
            appended += 1;
        }
        if fresh && frame.kind == RecordKind::SendIntent {
            posts += 1;
        }
        if frame.kind == RecordKind::Message {
            let len = frame.body.len() as u64;
            for sum in &mut selected[..posts] {
                *sum += len;
            }
            if fresh {
                new += len;
            }
        }
        let Some(back) = frame.back else { break };
        frame = log.read_at(back).unwrap();
    }
    assert_eq!(posts, 2);
    assert_eq!(appended, counter(io, "records_written"));
    let a = selected.iter().sum::<u64>();
    let read = counter(io, "payload_read_bytes");
    let written = counter(io, "total_written_bytes");
    println!("encoded selected={selected:?} new={new} reads={read} writes={written}");
    assert!(selected[0] > selected[1] && selected[1] > 0 && new > 0);
    assert!(read <= 3 * a + 64 * 1024, "payload reads {read}, A={a}");
    assert!(written <= 3 * new + 256 * 1024);
}

fn compare_io(a: &Sample, b: &Sample) {
    let zero = &a.events.last().unwrap()["journal_io"];
    let retained = &b.events.last().unwrap()["journal_io"];
    println!(
        "zero={zero} retained={retained} wall={:?}/{:?}",
        a.elapsed, b.elapsed
    );
    for field in ["syncs", "sync_attempts"] {
        assert_eq!(counter(zero, field), 5);
        assert_eq!(counter(retained, field), 5);
    }
    let reads = counter(zero, "records_read");
    assert!(reads > 0);
    assert_eq!(reads, counter(retained, "records_read"));
    for field in [
        "metadata_read_bytes",
        "payload_read_bytes",
        "total_written_bytes",
    ] {
        assert!(
            counter(retained, field) <= counter(zero, field) + 128 * 1024,
            "{field}"
        );
    }
}

// A read of even one abandoned body would now fail authentication. Preserve
// tags (physical links) and the final Head. Never time the damaged copy.
fn check_inactive(f: &Fixture, zero: &Path, retained: &Path, depth: usize, control: &Sample) {
    use llxprt_code_rs::session::log_file::{self, RecordKind};
    let copy = duplicate(retained);
    let file = "code-rs-sessions/journal.0001.log";
    let mut pos = fs::metadata(zero.join(file)).unwrap().len() as usize;
    let path = copy.path().join(file);
    let mut bytes = fs::read(&path).unwrap();
    let mut siblings = 0;
    while pos < bytes.len() {
        let len = u32::from_le_bytes(bytes[pos..pos + 4].try_into().unwrap()) as usize;
        let kind = RecordKind::try_from(bytes[pos + 4]).unwrap();
        siblings += usize::from(kind == RecordKind::TurnStart);
        let end = pos + 52 + len;
        if end == bytes.len() {
            assert_eq!(kind, RecordKind::Head);
        } else {
            assert!(len > 0);
            bytes[pos + 28] ^= 1;
        }
        pos = end;
    }
    assert_eq!(siblings, depth);
    fs::write(path, bytes).unwrap();
    assert!(log_file::verify(&copy.path().join("code-rs-sessions"), "journal").is_err());
    let sample = f.probe(copy.path(), Some(5), &format!("{depth}-damaged"));
    identical(control, &sample);
    compare_io(control, &sample);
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
        seed_siblings(retained.path(), f.workspace.path(), count..depth, &answer);
        check_files(retained.path());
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
            compare_io(&pair.0, &pair.1);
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
        let mut delta: Vec<_> = pairs
            .iter()
            .map(|(a, b)| b.elapsed.as_micros() as i128 - a.elapsed.as_micros() as i128)
            .collect();
        delta.sort_unstable();
        println!(
            "siblings={depth} paired median wall delta={} us",
            delta[repeats / 2]
        );
        check_inactive(&f, zero.path(), retained.path(), depth, &pairs[0].0);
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
