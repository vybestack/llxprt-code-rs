//! Publication faults: a writer killed between the generation renames, and a failure
//! after the final rename. The reader always sees one complete generation.
use super::*;
use crate::session::context_persist::ContextState;

const SOCKET: &str = "LLXPRT_TEST_PREFIX_CRASH_SOCKET";
const ROOT: &str = "LLXPRT_TEST_PREFIX_CRASH_ROOT";
const MODE: &str = "LLXPRT_TEST_PREFIX_CRASH_MODE";
const CHILD: &str = "session::prefix::tests::faults::crash_child";
const BRANCH: &str = "crash-branch";

fn reserved_for(branch: &str) -> ReservedRequest {
    ReservedRequest {
        branch_id: branch.into(),
        turn: 1,
        attempt: 1,
        replay: false,
        retry: false,
        round_count: 0,
        summary: String::new(),
        prompt: "prompt".into(),
        history: Default::default(),
        owner: "owner".into(),
    }
}

fn open(root: &Path) -> SessionStore {
    let id = SessionId::parse("prefix-crash").unwrap();
    let store = SessionStore::load_at(&id, root).unwrap();
    store.locked(|| store.read().map(|_| ())).unwrap();
    store
}

/// The writer process: seals three records, arms the crash point, then appends or
/// checkpoints and is killed by the parent between the generation renames.
#[test]
fn crash_child() {
    let Some(root) = std::env::var_os(ROOT) else {
        return;
    };
    let store = open(Path::new(&root));
    let reserved = reserved_for(BRANCH);
    let list = requests(3);
    store.record_request_prefix(&reserved, &list, None).unwrap();
    std::fs::write(store.session_dir.join("prefix-crash-armed"), b"").unwrap();
    match std::env::var(MODE).unwrap().as_str() {
        "append" => {
            let mut more = list.clone();
            more.push(user("appended by the killed writer"));
            store.record_request_prefix(&reserved, &more, None).unwrap();
        }
        _ => {
            let mut changed = list.clone();
            changed[1] = user("rewritten by the killed writer");
            store
                .record_request_prefix(&reserved, &changed, Some(CutTrigger::ExplicitRequest))
                .unwrap();
        }
    }
    panic!("the writer was not stopped at the publication point");
}

fn kill_writer(root: &Path, mode: &str) {
    use std::io::Read as _;
    use std::os::fd::AsRawFd as _;
    let socket = root.join("crash.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", CHILD])
        .env(SOCKET, &socket)
        .env(ROOT, root)
        .env(MODE, mode)
        .spawn()
        .unwrap();
    let mut ready = libc::pollfd {
        fd: listener.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    if unsafe { libc::poll(&mut ready, 1, 30_000) } != 1 {
        let _ = child.kill();
        let status = child.wait().unwrap();
        panic!("the writer did not reach the publication point: {status}");
    }
    let (mut peer, _) = listener.accept().unwrap();
    peer.set_read_timeout(Some(std::time::Duration::from_secs(5)))
        .unwrap();
    let mut signal = [0];
    peer.read_exact(&mut signal).unwrap();
    assert_eq!(signal, *b"!");
    child.kill().unwrap();
    assert!(!child.wait().unwrap().success());
}

fn first_nonce(pack: &Path) -> [u8; 12] {
    std::fs::read(pack).unwrap()[56..68].try_into().unwrap()
}

#[test]
fn a_writer_killed_between_the_renames_leaves_the_complete_old_view_for_append_and_checkpoint() {
    for mode in ["append", "checkpoint"] {
        let root = tempfile::tempdir().unwrap();
        kill_writer(root.path(), mode);
        let store = open(root.path());
        let context = store.session_dir.join("context");
        assert!(!context.join("committed").exists(), "{mode}");
        assert!(context.join(".prev").is_dir(), "{mode}");
        let crashed = context.join(".stage/prefix-data-1.bin");
        assert!(crashed.is_file(), "{mode}: the new pack reached the stage");
        let crashed_nonce = first_nonce(&crashed);

        // Reopening selects the old generation: three records, no mixture.
        let state: ContextState =
            crate::session::context_recover::recover_context_state(&store).unwrap();
        let pinned = state.prefix.pin_current(BRANCH).unwrap().unwrap();
        let mut old = Vec::new();
        let mut cursor = pinned.records();
        while let Some(request) = cursor.next_record().unwrap() {
            old.push(request.clone());
        }
        // The writer ran in another process, so the requests carry its own timestamps.
        let texts: Vec<String> = old
            .iter()
            .map(|request| {
                serde_json::to_value(request).unwrap()["parts"][0]["content"]
                    .as_str()
                    .unwrap()
                    .to_string()
            })
            .collect();
        assert_eq!(
            texts,
            ["record 0000", "record 0001", "record 0002"],
            "{mode}"
        );
        drop(state);

        // The abandoned stage is ignored even when it is damaged, and its counters are
        // never issued again.
        std::fs::OpenOptions::new()
            .write(true)
            .open(&crashed)
            .unwrap()
            .set_len(7)
            .unwrap();
        let mut list = old;
        list.push(user("after the crash"));
        store
            .record_request_prefix(&reserved_for(BRANCH), &list, None)
            .unwrap();
        let next = first_nonce(
            &store
                .session_dir
                .join("context/committed/prefix-data-1.bin"),
        );
        assert_ne!(
            next, crashed_nonce,
            "{mode}: a crashed counter was reissued"
        );
        let reopened = open(root.path());
        let pinned = reopened.pin_current_prefix(BRANCH).unwrap().unwrap();
        assert_eq!(pinned.len(), 4, "{mode}");
    }
}

#[test]
fn a_failure_after_the_final_rename_reopens_to_the_new_view_and_a_retry_is_idempotent() {
    let fx = fixture("prefix-after-rename");
    let list = requests(3);
    fx.record(&list);
    let mut more = list.clone();
    more.push(user("committed before the error"));
    crate::session::context_publish::fail_after_final_rename_once();
    let error = fx
        .store
        .record_request_prefix(&fx.reserved, &more, None)
        .unwrap_err()
        .to_string();
    assert!(error.contains("durability unknown"), "{error}");
    // The live context was invalidated: the next call reopens the committed generation,
    // which already holds the new record, and the same list is a plain retry.
    fx.store
        .record_request_prefix(&fx.reserved, &more, None)
        .unwrap();
    assert_eq!(encoded(&fx.saved()), encoded(&more));
    fx.with_prefix(|prefix| assert_eq!(prefix.record_count(), 4));
}

#[test]
fn a_failed_publication_installs_nothing_and_leaves_the_saved_prefix_unchanged() {
    let fx = fixture("prefix-failed-publication");
    let list = requests(3);
    fx.record(&list);
    let mut more = list.clone();
    more.push(user("never published"));
    // An oversized request is refused before anything is installed.
    more.push(request_of_len(RECORD_JSON_MAX + 1));
    assert!(fx
        .store
        .record_request_prefix(&fx.reserved, &more, None)
        .is_err());
    assert_eq!(encoded(&fx.saved()), encoded(&list));
    assert!(!fx.store.session_dir.join("context/.stage").exists());
    fx.with_prefix(|prefix| assert_eq!(prefix.record_count(), 3));
}
