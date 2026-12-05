//! Regression coverage at the public session and agent boundary.
use super::*;
use std::process::Command;

#[path = "child.rs"]
mod child;
#[path = "delegation.rs"]
pub(super) mod delegation;

const CHILD_CASE: &str = "LLXPRT_CTXREC_ISOLATION_CASE";

fn trace(store: &SessionStore, config: &Path, cwd: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let metadata = std::fs::metadata(cwd).unwrap();
        eprintln!(
            "session={} config={} workspace={} dev={} ino={} store={} handle={:p}",
            store.session_id,
            config.display(),
            cwd.display(),
            metadata.dev(),
            metadata.ino(),
            store.session_dir.display(),
            store
        );
    }
}

#[test]
fn concurrent_fixtures_keep_fixed_sessions_independent() {
    let barrier = std::sync::Barrier::new(8);
    let roots = std::thread::scope(|scope| {
        let threads: Vec<_> = (0..8)
            .map(|_| {
                scope.spawn(|| {
                    barrier.wait();
                    let cwd = workspace();
                    let config = root();
                    let sid = SessionId::parse("same-session").unwrap();
                    let store = SessionStore::load_at(&sid, &config).unwrap();
                    trace(&store, &config, &cwd);
                    run_bulk_turn(&store, &cwd, "bulk.txt", "c0");
                    let reopened = reopen(&store);
                    let wrong = cwd.join("wrong");
                    std::fs::create_dir(&wrong).unwrap();
                    let error = match reserved(&reopened, None, None, "wrong", &wrong) {
                        Err(error) => error,
                        Ok(_) => panic!("a genuinely wrong workspace must fail"),
                    };
                    assert!(error.to_string().contains("session is pinned"), "{error}");
                    let request = reserved(&reopened, None, None, "continue", &cwd).unwrap();
                    let output = agent(Box::new(MockBackend::new(vec![result("done")])), &cwd)
                        .run(&reopened, &request)
                        .expect("authenticated recovery in the original workspace");
                    assert_eq!(output.status, "ok");
                    config
                })
            })
            .collect();
        threads
            .into_iter()
            .map(|thread| thread.join().unwrap())
            .collect::<Vec<_>>()
    });
    let unique: std::collections::HashSet<_> = roots.iter().collect();
    assert_eq!(unique.len(), 8);
    assert!(
        roots.iter().all(|root| !root.exists()),
        "fixture roots are cleaned up"
    );
}

// A new executable resets the fixture counters. Seed precisely the namespace
// that a recycled PID would find, without relying on the OS to recycle a PID.
#[test]
fn reused_process_root_child() {
    let Ok(case) = std::env::var(CHILD_CASE) else {
        return;
    };
    let stale = std::env::temp_dir().join(format!("llxprt-rs-ctxrec-{}", std::process::id()));
    let old_workspace = stale.join(if case == "checkpoint-history" {
        "ws-0"
    } else {
        "ws-previous-run"
    });
    std::fs::create_dir_all(&old_workspace).unwrap();
    let id = match case.as_str() {
        "checkpoint" | "checkpoint-history" => "checkpoint-digest-0",
        "symlink" => "symlink-vault-0",
        "entropy" => "vault-key-public-seed-a",
        _ => panic!("unknown child case"),
    };
    let sid = SessionId::parse(id).unwrap();
    let store = SessionStore::load_at(&sid, &stale).unwrap();
    eprintln!("seed case={case}");
    trace(&store, &stale, &old_workspace);
    let request = reserved(&store, None, None, "old run", &old_workspace).unwrap();
    let output = agent(
        Box::new(MockBackend::new(vec![result("done")])),
        &old_workspace,
    )
    .run(&store, &request)
    .unwrap();
    assert_eq!(output.status, "ok");
    drop(store);
    if case == "checkpoint-history" {
        // A second ordinary no-tool turn through a fresh handle preserves the
        // first empty-spine checkpoint. No artifact or event injection: this
        // models persisted history at the same still-existing ws-0 identity.
        let store = SessionStore::load_at(&sid, &stale).unwrap();
        trace(&store, &stale, &old_workspace);
        let request = reserved(&store, None, None, "old continuation", &old_workspace).unwrap();
        assert!(!request.replay);
        let output = agent(
            Box::new(MockBackend::new(vec![result("done")])),
            &old_workspace,
        )
        .run(&store, &request)
        .unwrap();
        assert_eq!(output.status, "ok");
        assert_eq!(checkpoint_positions(&store), vec![0, 0]);
    }
    delegation::arm(id);
    match case.as_str() {
        "checkpoint" | "checkpoint-history" => {
            checkpoint_digests_cover_exactly_the_content_they_name()
        }
        "symlink" => symlinked_vault_artifact_fails_recovery(),
        "entropy" => vault_key_is_private_entropy_not_a_function_of_public_state(),
        _ => unreachable!(),
    }
    delegation::finish();
    assert_ne!(root(), stale, "a fresh run must not adopt stale sessions");
    eprintln!("completed delegated case={case}");
}

fn checkpoint_positions(store: &SessionStore) -> Vec<u64> {
    let bytes = artifact(store, "checkpoints");
    let positions = bytes
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| {
            serde_json::from_slice::<serde_json::Value>(line).unwrap()["applied"]
                .as_u64()
                .unwrap()
        })
        .collect::<Vec<_>>();
    eprintln!(
        "checkpoint session={} positions={positions:?}",
        store.session_id
    );
    positions
}

#[test]
#[ignore = "lazy-context regression: child scenario invokes the ignored symlink-recovery assertion"]
fn repeated_executables_reject_stale_pid_identity() {
    let parent = tempfile::tempdir().unwrap();
    for round in 0..2 {
        for case in ["checkpoint", "checkpoint-history", "symlink", "entropy"] {
            let mut command = Command::new(std::env::current_exe().unwrap());
            command
                .args([
                    "--exact",
                    "isolation::reused_process_root_child",
                    "--nocapture",
                ])
                .env(CHILD_CASE, case)
                .env("TMPDIR", parent.path())
                .env("TMP", parent.path())
                .env("TEMP", parent.path());
            // No live CLI/provider child: all stores use load_at. Preserve any
            // native supplied LLXPRT_CONFIG_HOME rather than replacing it.
            let output = child::run(command, case, round);
            eprintln!(
                "round={round} case={case}\n{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(
                output.status.success(),
                "child {case} round {round}: {}",
                output.status
            );
            child::assert_executed(&output, case);
        }
    }
}

// A delegated reopen is the same fixture, not an independent worker fixture.
// Keep the owning test thread alive until the worker releases its store handle.
#[test]
fn delegated_reopen_preserves_authenticated_session_identity() {
    let cwd = workspace();
    let config = root();
    let store = store("delegated-recovery");
    run_bulk_turn(&store, &cwd, "bulk.txt", "c0");
    let initial = reopen(&store);
    initial.set_digest_size_floor(1024).unwrap();
    let expected_spine = page_text(&initial);
    assert!(!expected_spine.is_empty());
    let expected_key = std::fs::read(store.session_dir.join("context-vault-key")).unwrap();
    let expected_dir = store.session_dir.clone();

    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                assert_ne!(root(), config, "worker owns an independent fixture root");
                let recovered = reopen(&store);
                assert_eq!(
                    recovered.session_dir, expected_dir,
                    "reopen retains its source root"
                );
                recovered.set_digest_size_floor(1024).unwrap();
                assert_eq!(
                    page_text(&recovered),
                    expected_spine,
                    "authenticated spine survives delegation"
                );
                assert_eq!(
                    std::fs::read(recovered.session_dir.join("context-vault-key")).unwrap(),
                    expected_key,
                    "delegation must not mint another vault key"
                );
                let wrong = workspace();
                let error = match reserved(&recovered, None, None, "wrong", &wrong) {
                    Err(error) => error,
                    Ok(_) => panic!("delegation must retain the original workspace pin"),
                };
                assert!(error.to_string().contains("session is pinned"), "{error}");
                let request = reserved(&recovered, None, None, "continue", &cwd).unwrap();
                assert_eq!(
                    request.turn, 2,
                    "delegation continues, rather than creating turn one"
                );
                let output = agent(Box::new(MockBackend::new(vec![result("done")])), &cwd)
                    .run(&recovered, &request)
                    .expect("authenticated continuation on the owning workspace");
                assert_eq!(output.status, "ok");
            })
            .join()
            .unwrap();
    });
    assert!(config.exists(), "the caller retains fixture ownership");
    let final_store = reopen(&store);
    final_store.set_digest_size_floor(1024).unwrap();
    assert_eq!(page_text(&final_store), expected_spine);
}
