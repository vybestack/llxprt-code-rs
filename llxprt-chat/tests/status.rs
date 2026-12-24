//! #457: scoped sources, what the bar shows, and the layout editor.

mod fixture;

use fixture::{git, Repo};
use llxprt_chat::chat::chat_registry;
use llxprt_chat::chat::reduce_status::StatusAction;
use llxprt_chat::chat::reducer::{reduce, Action};
use llxprt_chat::chat::state::Effect;
use llxprt_chat::driver::Driver;
use llxprt_chat::probe::command::Cancel;
use llxprt_chat::status::{
    builtin, Catalog, Field, Key as SourceKey, Monitor, Policy, Reading, Scope, Source, SourceId,
};
use llxprt_chat::ui::keys::{Key, KeyKind, Mod};
use std::fs::Permissions;
use std::os::unix::fs::PermissionsExt;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const NUMBER: SourceId<u64> = SourceId::new("number");

/// Holds each read until the test releases one result for its workspace.
struct Held(Vec<(&'static str, Mutex<Receiver<Reading<u64>>>)>);

impl Source<u64> for Held {
    fn key(&self, scope: &Scope) -> SourceKey {
        SourceKey {
            identity: scope.cwd.display().to_string(),
            revision: scope.turn_mark.clone(),
        }
    }
    fn policy(&self) -> Policy {
        Policy {
            every: Duration::from_secs(10),
            debounce: Duration::ZERO,
        }
    }
    fn read(&self, scope: &Scope, cancel: &Cancel) -> Reading<u64> {
        let gate = &self.0.iter().find(|g| scope.cwd.ends_with(g.0)).unwrap().1;
        while !cancel.is_cancelled() {
            match gate.lock().unwrap().recv_timeout(Duration::from_millis(5)) {
                Ok(reading) => return reading,
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        Reading::Unknown("cancelled".into())
    }
}

struct Bench {
    monitor: Monitor,
    one: Sender<Reading<u64>>,
    two: Sender<Reading<u64>>,
    driver: Driver,
}

fn bench() -> Bench {
    let (one, first) = std::sync::mpsc::channel();
    let (two, second) = std::sync::mpsc::channel();
    let mut catalog = Catalog::default();
    catalog.add_source(
        NUMBER,
        Held(vec![
            ("one", Mutex::new(first)),
            ("two", Mutex::new(second)),
        ]),
    );
    for (id, show) in [
        ("plain", (|n| format!("n={n}")) as fn(&u64) -> String),
        ("double", |n| format!("2n={}", n * 2)),
    ] {
        catalog.add_field(Field {
            id,
            label: id,
            short: id,
            source: NUMBER,
            show,
            detail: |n| format!("number {n}"),
        });
    }
    Bench {
        monitor: Monitor::new(catalog).expect("valid catalog"),
        one,
        two,
        driver: Driver::new(chat_registry().unwrap(), 80, 24),
    }
}

impl Bench {
    /// Poll until the bar row shows `want`.
    fn until(&mut self, scope: &Scope, now: Instant, want: &str) -> String {
        let wanted = ["plain".to_string(), "double".to_string()];
        self.driver.state.status.layout = wanted.to_vec();
        for _ in 0..400 {
            let cells = self.monitor.poll(now, scope, &wanted, &self.driver.state);
            self.driver.state.status.cells = cells;
            let text = self.driver.frame_text();
            let bar = text.lines().last().unwrap().to_string();
            if bar.contains(want) {
                return bar;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("never showed {want}:\n{}", self.driver.frame_text());
    }
}

fn scope(dir: &str, turn: &str) -> Scope {
    Scope {
        cwd: dir.into(),
        turn_mark: turn.into(),
        ..Scope::default()
    }
}

#[test]
fn one_read_feeds_both_fields_and_late_results_are_dropped() {
    let mut b = bench();
    let now = Instant::now();
    b.until(&scope("/x/one", "1"), now, "plain …");
    b.one.send(Reading::Value(7)).unwrap();
    assert_eq!(b.until(&scope("/x/one", "1"), now, "n=7"), "n=7 · 2n=14");
    // Switching workspaces drops the value at once; the old read's
    // late answer never appears.
    let bar = b.until(&scope("/x/two", "1"), now, "plain …");
    assert!(!bar.contains('7'), "{bar}");
    let _ = b.one.send(Reading::Value(99));
    b.two.send(Reading::Value(3)).unwrap();
    assert_eq!(b.until(&scope("/x/two", "1"), now, "n=3"), "n=3 · 2n=6");
}

#[test]
fn stale_failed_denied_and_unknown_are_told_apart() {
    let mut b = bench();
    let s = scope("/x/one", "1");
    let start = Instant::now();
    b.until(&s, start, "plain …");
    b.one.send(Reading::Value(5)).unwrap();
    b.until(&s, start, "n=5");
    let later = start + Duration::from_secs(12);
    b.until(&s, later, "n=5");
    b.one.send(Reading::Failed("boom".into())).unwrap();
    b.until(&s, later, "n=5 (stale 12s)");
    let denied = later + Duration::from_secs(11);
    b.until(&s, denied, "n=5");
    b.one.send(Reading::Denied).unwrap();
    let bar = b.until(&s, denied, "plain denied");
    assert!(!bar.contains('5'), "denied keeps no old value: {bar}");
    let unknown = denied + Duration::from_secs(11);
    b.until(&s, unknown, "denied");
    b.one.send(Reading::Unknown("no data".into())).unwrap();
    b.until(&s, unknown, "plain ?");
}

fn pinned(cwd: &std::path::Path) -> Scope {
    let mut scope = Scope {
        cwd: cwd.to_path_buf(),
        ..Scope::default()
    };
    scope.pin_identity();
    scope
}

fn bar_for(cwd: &std::path::Path, want: &str) -> String {
    bar_in(&pinned(cwd), want)
}

fn bar_in(s: &Scope, want: &str) -> String {
    let catalog = builtin(std::path::PathBuf::from("/nonexistent-worker"));
    let mut monitor = Monitor::new(catalog).expect("builtins validate");
    let driver = Driver::new(chat_registry().unwrap(), 120, 24);
    let wanted: Vec<String> = ["directory", "branch", "disk", "volume", "memory", "trees"]
        .map(String::from)
        .to_vec();
    for _ in 0..800 {
        let cells = monitor.poll(Instant::now(), s, &wanted, &driver.state);
        let bar = wanted
            .iter()
            .map(|id| cells[id].text.clone())
            .collect::<Vec<_>>()
            .join(" · ");
        if !bar.contains('…') {
            assert!(bar.contains(want), "{bar}");
            return bar;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("sources never answered");
}

/// A directory this user may name but not read.
fn unreadable_dir() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), Permissions::from_mode(0o000)).unwrap();
    dir
}

#[test]
fn readings_match_independent_observation() {
    let repo = Repo::new();
    repo.add("other", &["-b", "other"]);
    let bar = bar_for(&repo.main, "repo · main · disk ");
    assert!(bar.ends_with("2 trees"), "{bar}");
    assert!(bar.contains("GiB free · volume ") && bar.contains("RAM "));
    let free = fs2::available_space(&repo.main).unwrap() as f64 / (1u64 << 30) as f64;
    let shown: f64 = bar
        .split("disk ")
        .nth(1)
        .and_then(|t| t.split(' ').next())
        .unwrap()
        .parse()
        .unwrap();
    assert!((free - shown).abs() < 2.0, "{free} {shown}");
    git(&repo.main, &["checkout", "-q", "--detach"]);
    bar_for(&repo.main, "detached @");
    git(
        &repo.main,
        &["symbolic-ref", "HEAD", "refs/heads/nothing-yet"],
    );
    bar_for(&repo.main, "nothing-yet (unborn)");
    let locked = unreadable_dir();
    let denied = bar_for(locked.path(), "git denied");
    assert!(denied.ends_with("trees denied"), "{denied}");
    std::fs::set_permissions(locked.path(), Permissions::from_mode(0o700)).unwrap();
    // TMPDIR can be inside the checkout, where Git finds the parent repository.
    let plain = tempfile::tempdir_in("/tmp").unwrap();
    let outside = bar_for(plain.path(), "not a repository");
    assert!(outside.ends_with("trees ?"), "{outside}");
}

#[test]
fn a_replaced_workspace_is_not_read_as_the_verified_one() {
    let repo = Repo::new();
    let scope = pinned(&repo.main);
    std::fs::rename(&repo.main, repo.root().join("moved")).unwrap();
    std::fs::create_dir(&repo.main).unwrap();
    let bar = bar_in(&scope, "RAM ");
    assert!(
        bar.starts_with("dir ? · git ? · disk ? · volume ? · RAM "),
        "{bar}"
    );
    assert!(bar.ends_with("trees ?"), "{bar}");
}

fn editor(d: &mut Driver) {
    d.key(Key::ctrl('k'));
    for c in "configure status".chars() {
        d.key(Key::char(c));
    }
    d.effects.clear();
    d.key(Key::plain(KeyKind::Enter));
    assert_eq!(d.effects, vec![Effect::LoadLayout]);
    let loaded = Action::Status(StatusAction::Loaded {
        order: d.state.status.layout.clone(),
        revision: 4,
    });
    reduce(&mut d.state, &d.registry, loaded);
}

fn editor_driver(w: u16, h: u16) -> Driver {
    let mut d = Driver::new(chat_registry().unwrap(), w, h);
    let monitor = Monitor::new(builtin("/nonexistent-worker".into())).unwrap();
    d.state.status.fields = monitor.fields();
    d.state.status.layout = llxprt_chat::status::default_layout();
    d
}

#[test]
fn editor_toggles_reorders_resets_and_saves_with_its_revision() {
    for (w, h) in [(120, 40), (80, 24), (40, 12)] {
        let mut d = editor_driver(w, h);
        editor(&mut d);
        let start = d.state.status.layout.clone();
        assert!(
            d.frame_text().contains("> [x] Directory"),
            "{}",
            d.frame_text()
        );
        d.key(Key::char(' '));
        d.key(Key::plain(KeyKind::Escape));
        assert_eq!(d.state.status.layout, start, "escape discards");
        d.key(Key::plain(KeyKind::Escape));
        editor(&mut d);
        d.key(Key::plain(KeyKind::Down));
        d.key(Key::with_mods(KeyKind::Up, Mod::SHIFT));
        d.key(Key::char('d'));
        d.key(Key::char('r'));
        d.key(Key::plain(KeyKind::Down));
        d.key(Key::with_mods(KeyKind::Up, Mod::CTRL));
        d.effects.clear();
        d.key(Key::plain(KeyKind::Enter));
        let mut order = start.clone();
        order.swap(0, 1);
        assert_eq!(d.effects, vec![Effect::SaveLayout { order, revision: 4 }]);
    }
}

#[test]
fn unregistered_saved_fields_stay_identifiable() {
    let mut d = editor_driver(80, 30);
    d.state.status.layout = vec!["gone".into(), "branch".into()];
    let mut monitor = Monitor::new(builtin("/nonexistent-worker".into())).unwrap();
    let cells = monitor.poll(
        Instant::now(),
        &Scope::default(),
        &d.state.status.layout,
        &d.state,
    );
    assert_eq!(cells["gone"].text, "gone unavailable");
    editor(&mut d);
    assert!(d.frame_text().contains("[x] gone (unavailable)"));
}

#[test]
fn a_wrapped_bar_never_hides_the_composer() {
    let mut d = editor_driver(20, 8);
    d.state.status.layout = (0..12).map(|i| format!("field-number-{i}")).collect();
    d.key(Key::char('q'));
    let frame = d.frame_text();
    assert!(frame.contains("> q"), "{frame}");
    assert!(
        frame.contains("more"),
        "hidden fields are counted:\n{frame}"
    );
}
