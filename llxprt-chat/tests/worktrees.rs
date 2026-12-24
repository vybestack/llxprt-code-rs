//! #458: inspection of real disposable repositories and the removal dry run.

mod fixture;

use fixture::{git, write, Repo};
use llxprt_chat::chat::chat_registry;
use llxprt_chat::chat::reduce_worktrees::TreeAction;
use llxprt_chat::chat::reducer::{reduce, Action};
use llxprt_chat::chat::state::Effect;
use llxprt_chat::driver::Driver;
use llxprt_chat::probe::command::Cancel;
use llxprt_chat::ui::keys::{Key, KeyKind};
use llxprt_chat::worktrees::{recheck, Inspector, Inventory, Outcome, Usage, WorktreeFacts};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::time::Duration;

fn no_sessions() -> serde_json::Value {
    json!({"items": [], "states": [], "next_cursor": null})
}

fn inspect(repo: &Repo, sessions: &serde_json::Value, usage: &Usage) -> Result<Inventory, String> {
    Inspector::new(repo.worker(sessions)).inspect(&repo.main, usage, &Cancel::default())
}

fn tree<'a>(inventory: &'a Inventory, path: &Path) -> &'a WorktreeFacts {
    inventory
        .trees
        .iter()
        .find(|t| t.path == path)
        .unwrap_or_else(|| panic!("no tree {path:?}"))
}

fn reasons(inventory: &Inventory, path: &Path) -> String {
    tree(inventory, path).blockers().join("; ")
}

struct Trees {
    repo: Repo,
    merged: PathBuf,
    cases: Vec<(PathBuf, &'static str)>,
}

fn trees() -> Trees {
    let repo = Repo::new();
    let merged = repo.add("wt merged é\n;$x", &["-b", "merged"]);
    let mut cases = vec![(repo.main.clone(), "main worktree")];
    let locked = repo.add("locked", &["-b", "locked"]);
    git(
        &repo.main,
        &[
            "worktree",
            "lock",
            "--reason",
            "usb",
            locked.to_str().unwrap(),
        ],
    );
    cases.push((locked, "locked: usb"));
    cases.push((repo.add("detached", &["--detach"]), "detached HEAD"));
    let dirty = repo.add("dirty", &["-b", "dirty"]);
    write(&dirty.join("tracked.txt"), "two\n");
    cases.push((dirty, "1 tracked change"));
    let untracked = repo.add("untracked", &["-b", "untracked"]);
    write(&untracked.join("new"), "x");
    cases.push((untracked, "1 untracked"));
    let ignored = repo.add("ignored", &["-b", "ignored"]);
    write(&ignored.join("secret.log"), "x");
    cases.push((ignored, "1 ignored"));
    let hidden = repo.add("hidden", &["-b", "hidden"]);
    git(
        &hidden,
        &["update-index", "--assume-unchanged", "tracked.txt"],
    );
    write(&hidden.join("tracked.txt"), "hidden edit\n");
    cases.push((hidden, "index hides"));
    let pushed = repo.add("pushed", &["-b", "pushed"]);
    repo.commit(&pushed, "work", "unmerged");
    git(&repo.main, &["branch", "published", "pushed"]);
    git(
        &repo.main,
        &["branch", "--set-upstream-to=published", "pushed"],
    );
    cases.push((pushed, "not merged into main"));
    Trees {
        repo,
        merged,
        cases,
    }
}

/// Paths that differ between two inventories.
fn changed(before: &[(PathBuf, Vec<u8>)], after: &[(PathBuf, Vec<u8>)]) -> Vec<PathBuf> {
    let differs = |a: &[(PathBuf, Vec<u8>)], b: &[(PathBuf, Vec<u8>)]| {
        a.iter()
            .filter(|entry| !b.contains(entry))
            .map(|entry| entry.0.clone())
            .collect::<Vec<_>>()
    };
    let mut paths = differs(before, after);
    paths.extend(differs(after, before));
    paths.sort();
    paths.dedup();
    paths
}

#[test]
fn real_trees_carry_their_blockers_and_nothing_changes() {
    let t = trees();
    let before = t.repo.inventory();
    let found = inspect(&t.repo, &no_sessions(), &Usage::default()).expect("inventory");
    assert_eq!(found.trees.len(), t.cases.len() + 1);
    for (path, reason) in &t.cases {
        let all = reasons(&found, path);
        assert!(all.contains(reason), "{path:?}: {all}");
    }
    assert!(reasons(&found, &t.repo.main).contains("current worktree"));
    assert_eq!(reasons(&found, &t.merged), "");
    assert_eq!(
        recheck(tree(&found, &t.merged), &Ok(found.clone())),
        Outcome::Passed
    );
    let pushed = tree(&found, &t.cases.last().unwrap().0);
    let detail = pushed.details().join("\n");
    assert!(detail.contains("upstream published (local, may be stale): 0 ahead"));
    assert!(detail.contains("created: unknown"), "{detail}");
    assert_eq!(changed(&before, &t.repo.inventory()), Vec::<PathBuf>::new());
}

#[test]
fn repository_filters_are_never_run() {
    let repo = Repo::new();
    let tree_path = repo.add("filtered", &["-b", "filtered"]);
    let sentinel = repo.root().join("helper-ran");
    let helper = format!("sh -c 'touch {}; cat'", sentinel.display());
    git(&repo.main, &["config", "filter.spy.clean", &helper]);
    git(&repo.main, &["config", "core.fsmonitor", &helper]);
    write(
        &repo.main.join(".git/info/attributes"),
        "*.txt filter=spy\n",
    );
    write(&tree_path.join("tracked.txt"), "one\n");
    let found = inspect(&repo, &no_sessions(), &Usage::default()).expect("inventory");
    assert_eq!(found.trees.len(), 2);
    assert!(!sentinel.exists(), "a configured helper ran");
}

#[test]
fn sessions_queue_and_unknown_ownership_block() {
    let repo = Repo::new();
    let used = repo.add("used", &["-b", "used"]);
    let session = |lifecycle: &str| {
        json!({"items": [{"id": "s1", "pinned_cwd": used.to_str().unwrap(), "revision": "1:0",
            "branch_heads": [{"lifecycle": lifecycle}]}], "states": [], "next_cursor": null})
    };
    let idle = inspect(&repo, &session("completed"), &Usage::default()).unwrap();
    assert_eq!(reasons(&idle, &used), "");
    assert!(tree(&idle, &used)
        .details()
        .join("\n")
        .contains("session s1"));
    let detail = tree(&idle, &used).details().join("\n");
    assert!(detail.contains("last used: unknown"), "{detail}");
    let active = inspect(&repo, &session("pending"), &Usage::default()).unwrap();
    assert!(reasons(&active, &used).contains("active session s1"));
    let queued = Usage {
        queued: vec![Some("s1".into())],
        ..Usage::default()
    };
    let queued = inspect(&repo, &session("completed"), &queued).unwrap();
    assert!(reasons(&queued, &used).contains("1 queued"));
    // Eligible at preview, blocked after the queue changes.
    let Outcome::Refused(why) = recheck(tree(&idle, &used), &Ok(queued)) else {
        panic!("queued work must refuse");
    };
    assert!(why
        .iter()
        .any(|w| w.contains("changed since preview: queue")));
    let busy = json!({"items": [], "states": [{"id": "x", "status": "busy"}], "next_cursor": null});
    let unknown = inspect(&repo, &busy, &Usage::default()).unwrap();
    assert!(reasons(&unknown, &used).contains("ownership unknown"));
}

#[test]
fn paused_and_running_work_counts_as_use() {
    let registry = chat_registry().unwrap();
    let mut state = llxprt_chat::chat::plugins::build_app_state(&registry, "p");
    let started = Action::TurnStarted {
        request_id: "r1".into(),
        prompt: "first".into(),
    };
    reduce(&mut state, &registry, started);
    state.chat.editor.insert("second");
    reduce(&mut state, &registry, Action::Submit);
    reduce(&mut state, &registry, Action::QueuePauseToggle);
    let used = llxprt_chat::chat::reduce_worktrees::usage(&state.chat);
    assert_eq!((used.queued.len(), used.running.is_some()), (1, true));
}

#[test]
fn every_change_after_preview_refuses() {
    type Change = fn(&Repo, &Path);
    let changes: [(&str, Change); 4] = [
        ("branch tip", |repo, tree| {
            repo.commit(tree, "later", "later")
        }),
        ("target", |repo, _| {
            repo.commit(&repo.main, "moved", "moved")
        }),
        ("files", |_, tree| write(&tree.join("late"), "late")),
        ("path identity", |repo, tree| {
            let aside = repo.root().join("aside");
            std::fs::rename(tree, &aside).unwrap();
            std::fs::create_dir(tree).unwrap();
            for name in [".git", ".gitignore", "tracked.txt"] {
                std::fs::copy(aside.join(name), tree.join(name)).unwrap();
            }
        }),
    ];
    for (what, change) in changes {
        let repo = Repo::new();
        let path = repo.add("candidate", &["-b", "candidate"]);
        let preview = inspect(&repo, &no_sessions(), &Usage::default()).unwrap();
        assert_eq!(reasons(&preview, &path), "");
        change(&repo, &path);
        let before = repo.inventory();
        let now = inspect(&repo, &no_sessions(), &Usage::default());
        let Outcome::Refused(why) = recheck(tree(&preview, &path), &now) else {
            panic!("{what} passed");
        };
        assert!(
            why.iter()
                .any(|w| w.starts_with("changed since preview") && w.contains(what)),
            "{what}: {why:?}"
        );
        assert_eq!(repo.inventory(), before);
    }
}

#[test]
fn stale_previews_and_unreadable_repositories_refuse() {
    let repo = Repo::new();
    let path = repo.add("candidate", &["-b", "candidate"]);
    let found = inspect(&repo, &no_sessions(), &Usage::default()).unwrap();
    let mut old = tree(&found, &path).clone();
    old.observed_at = old
        .observed_at
        .checked_sub(Duration::from_secs(600))
        .unwrap();
    assert!(
        matches!(recheck(&old, &Ok(found.clone())), Outcome::Refused(w) if w[0].contains("stale"))
    );
    assert!(matches!(
        recheck(tree(&found, &path), &Err("gone".into())),
        Outcome::Refused(_)
    ));
    // Git must not discover a parent checkout via a workspace-local TMPDIR.
    let outside = tempfile::tempdir_in("/tmp").unwrap();
    let error = Inspector::new(repo.worker(&no_sessions()))
        .inspect(outside.path(), &Usage::default(), &Cancel::default())
        .unwrap_err();
    assert!(error.contains("not a git repository"), "{error}");
}

fn typed(driver: &mut Driver, text: &str) {
    for c in text.chars() {
        driver.key(Key::char(c));
    }
}

#[test]
fn keyboard_reaches_a_cancel_first_dry_run_at_every_size() {
    let t = trees();
    let found = inspect(&t.repo, &no_sessions(), &Usage::default()).unwrap();
    for (w, h) in [(120, 40), (80, 24), (40, 12)] {
        let mut d = Driver::new(chat_registry().unwrap(), w, h);
        d.key(Key::ctrl('k'));
        typed(&mut d, "worktrees");
        d.key(Key::plain(KeyKind::Enter));
        let generation = d.last_ticket();
        assert!(d.effects.contains(&Effect::LoadWorktrees { generation }));
        let loaded = Action::Trees(TreeAction::Loaded {
            generation,
            result: Ok(found.clone()),
        });
        reduce(&mut d.state, &d.registry, loaded);
        typed(&mut d, "branch merged");
        assert!(d.frame_text().contains("1 of 9"), "{}", d.frame_text());
        d.key(Key::plain(KeyKind::Enter));
        let frame = d.frame_text();
        assert!(frame.contains("Removal dry run"), "{frame}");
        assert!(frame.contains("[Cancel]"), "Cancel first:\n{frame}");
        d.key(Key::plain(KeyKind::Enter));
        assert!(!d.frame_text().contains("Removal dry run"));
        d.key(Key::plain(KeyKind::Enter));
        d.key(Key::plain(KeyKind::Tab));
        d.effects.clear();
        d.key(Key::plain(KeyKind::Enter));
        assert!(
            matches!(d.effects.as_slice(), [Effect::RecheckWorktree { .. }]),
            "{:?}",
            d.effects
        );
    }
}
