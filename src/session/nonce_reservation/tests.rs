use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Fault {
    BeforeFileSync,
    AfterFileSync,
    AfterRename,
    AfterDirectorySync,
}

thread_local! {
    static FAULT: std::cell::Cell<Option<Fault>> = const { std::cell::Cell::new(None) };
}

pub(super) fn check_fault(point: Fault) -> std::io::Result<()> {
    if FAULT.get() == Some(point) {
        FAULT.set(None);
        return Err(std::io::Error::other(
            "injected reservation publication failure",
        ));
    }
    Ok(())
}

fn counter(nonce: [u8; 12]) -> u64 {
    assert_eq!(&nonce[..4], b"V11\0");
    u64::from_be_bytes(nonce[4..].try_into().unwrap())
}

#[test]
fn durability_failures_withhold_counters_and_retry_from_disk() {
    for (fault, published) in [
        (Fault::BeforeFileSync, false),
        (Fault::AfterFileSync, false),
        (Fault::AfterRename, true),
        (Fault::AfterDirectorySync, true),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let dir = openat::Dir::open(temp.path()).unwrap();
        initialize(&dir).unwrap();
        let root = existing_root(&dir).unwrap();
        let mut reservation = NonceReservation::open(&dir, root).unwrap();
        FAULT.set(Some(fault));
        assert!(reservation.next_nonce().is_err());
        let start = if published { BATCH } else { 0 };
        assert_eq!(read_mark(&dir, &mark_key(&root)).unwrap(), start);
        assert_eq!(counter(reservation.next_nonce().unwrap()), start);
        let expected = start + BATCH;
        drop(reservation);
        let mut reopened = NonceReservation::open(&dir, root).unwrap();
        assert_eq!(counter(reopened.next_nonce().unwrap()), expected);
    }
}

#[test]
fn incomplete_initialization_cannot_reset_a_frontier() {
    let temp = tempfile::tempdir().unwrap();
    let dir = openat::Dir::open(temp.path()).unwrap();
    initialize(&dir).unwrap();
    let root = existing_root(&dir).unwrap();
    initialize(&dir).unwrap();
    assert_eq!(root, existing_root(&dir).unwrap());
    NonceReservation::open(&dir, root)
        .unwrap()
        .next_nonce()
        .unwrap();
    assert!(initialize(&dir).is_err());
    dir.remove_file(MARK).unwrap();
    assert!(initialize(&dir).is_err());
    assert_eq!(root, existing_root(&dir).unwrap());
    assert!(!temp.path().join(MARK).exists());
}

#[test]
fn invalid_high_water_refuses_reservations() {
    let temp = tempfile::tempdir().unwrap();
    let dir = openat::Dir::open(temp.path()).unwrap();
    initialize(&dir).unwrap();
    let root = existing_root(&dir).unwrap();
    let path = temp.path().join(MARK);
    let mut reservation = NonceReservation::open(&dir, root).unwrap();
    let mut tampered = encode(&mark_key(&root), BATCH);
    tampered[12] ^= 1;
    for bytes in [
        tampered,
        encode(&mark_key(&[1; 32]), BATCH),
        encode(&mark_key(&root), u64::MAX),
        encode(&mark_key(&root), CAP),
    ] {
        std::fs::write(&path, bytes).unwrap();
        assert!(reservation.next_nonce().is_err());
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
    }
    let target = temp.path().join("saved-mark");
    std::fs::rename(&path, &target).unwrap();
    std::os::unix::fs::symlink(&target, &path).unwrap();
    assert!(reservation.next_nonce().is_err());
    assert!(path.is_symlink());
}

fn session() -> (tempfile::TempDir, openat::Dir, [u8; 32]) {
    let temp = tempfile::tempdir().unwrap();
    let dir = openat::Dir::open(temp.path()).unwrap();
    initialize(&dir).unwrap();
    let root = existing_root(&dir).unwrap();
    (temp, dir, root)
}

fn issue(dir: &openat::Dir, root: [u8; 32]) -> u64 {
    counter(
        NonceReservation::open(dir, root)
            .unwrap()
            .next_nonce()
            .unwrap(),
    )
}

fn mark(dir: &openat::Dir, root: &[u8; 32]) -> u64 {
    read_mark(dir, &mark_key(root)).unwrap()
}

#[test]
fn lent_ranges_are_shared_returned_and_revalidated() {
    let (temp, dir, root) = session();
    let initial = std::fs::read(temp.path().join(MARK)).unwrap();
    let mut reserved = Reserved::default();
    let first = lend(&mut reserved, || {
        let mut a = NonceReservation::open(&dir, root).unwrap();
        let mut b = NonceReservation::open(&dir, root).unwrap();
        [a.next_nonce(), b.next_nonce(), a.next_nonce()].map(|n| counter(n.unwrap()))
    });
    assert_eq!(first, [0, 1, 2]);
    assert_eq!(mark(&dir, &root), BATCH);
    // An unlent writer publishes its own range past the lent one.
    assert_eq!(issue(&dir, root), BATCH);
    assert_eq!(lend(&mut reserved, || issue(&dir, root)), 3);
    assert_eq!(mark(&dir, &root), 2 * BATCH);
    // A frontier restored below a lent range is refused, not reused.
    std::fs::write(temp.path().join(MARK), initial).unwrap();
    let refused = lend(&mut reserved, || {
        NonceReservation::open(&dir, root).unwrap().next_nonce()
    });
    assert!(matches!(refused, Err(StoreError::Corrupt(_))));
}

#[test]
fn two_handles_on_one_session_never_share_counters() {
    let (_temp, dir, root) = session();
    let (mut a, mut b) = (Reserved::default(), Reserved::default());
    let mut seen = std::collections::BTreeSet::new();
    for round in 0..3 * BATCH {
        let handle = if round % 3 == 0 { &mut b } else { &mut a };
        let counters = lend(handle, || [issue(&dir, root), issue(&dir, root)]);
        for counter in counters {
            assert!(seen.insert(counter), "counter {counter} issued twice");
        }
    }
    // Every issued counter lies below the durable frontier.
    assert!(seen.last().unwrap() < &mark(&dir, &root));
}

#[test]
fn a_reservation_used_in_and_out_of_a_lend_keeps_no_lent_copy() {
    let (_temp, dir, root) = session();
    let mut reserved = Reserved::default();
    // Like the context vault's reservation, this one outlives the locked operation.
    let mut long_lived = NonceReservation::open(&dir, root).unwrap();
    let inside = lend(&mut reserved, || counter(long_lived.next_nonce().unwrap()));
    assert_eq!(inside, 0);
    // Outside the lend it must not continue the range the handle took back.
    assert_eq!(counter(long_lived.next_nonce().unwrap()), BATCH);
    assert_eq!(counter(long_lived.next_nonce().unwrap()), BATCH + 1);
    assert_eq!(lend(&mut reserved, || issue(&dir, root)), 1);
    // Back inside a lend it discards its own range for the lent one.
    let back = lend(&mut reserved, || counter(long_lived.next_nonce().unwrap()));
    assert_eq!(back, 2);
    assert_eq!(mark(&dir, &root), 2 * BATCH);
}

#[test]
fn nested_lends_restore_each_handles_ranges_even_on_panic() {
    let (_temp, dir, root) = session();
    let (mut outer, mut inner) = (Reserved::default(), Reserved::default());
    let issued = lend(&mut outer, || {
        let before = issue(&dir, root);
        let nested = lend(&mut inner, || issue(&dir, root));
        [before, nested, issue(&dir, root)]
    });
    assert_eq!(issued, [0, BATCH, 1]);
    let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        lend(&mut inner, || {
            assert_eq!(issue(&dir, root), BATCH + 1);
            panic!("operation failed after a seal");
        })
    }));
    assert!(unwound.is_err());
    assert!(LENT.with(|slot| slot.borrow().is_none()));
    assert_eq!(lend(&mut inner, || issue(&dir, root)), BATCH + 2);
    assert_eq!(lend(&mut outer, || issue(&dir, root)), 2);
}

#[test]
fn reopening_after_an_abandoned_lent_range_never_reuses_counters() {
    let (temp, _dir, root) = session();
    let mut crashed = Reserved::default();
    let dir = openat::Dir::open(temp.path()).unwrap();
    assert_eq!(lend(&mut crashed, || issue(&dir, root)), 0);
    // The handle dies holding 1..BATCH; a fresh process starts at the durable frontier.
    drop(crashed);
    let reopened = openat::Dir::open(temp.path()).unwrap();
    let mut fresh = Reserved::default();
    assert_eq!(lend(&mut fresh, || issue(&reopened, root)), BATCH);
    assert_eq!(mark(&reopened, &root), 2 * BATCH);
}

#[test]
fn ranges_never_cross_session_directories() {
    let (_a_temp, a, a_root) = session();
    let (_b_temp, b, b_root) = session();
    let mut reserved = Reserved::default();
    let issued = lend(&mut reserved, || {
        [issue(&a, a_root), issue(&b, b_root), issue(&a, a_root)]
    });
    assert_eq!(issued, [0, 0, 1]);
    assert_eq!((mark(&a, &a_root), mark(&b, &b_root)), (BATCH, BATCH));
}

const PROCESS_TEST: &str =
    "session::nonce_reservation::tests::cold_processes_reserve_disjoint_ranges";
const PROCESS_ROOT: &str = "LLXPRT_TEST_RESERVATION_ROOT";

#[test]
fn cold_processes_reserve_disjoint_ranges() {
    use std::io::{Read as _, Write as _};
    if let Some(root) = std::env::var_os(PROCESS_ROOT) {
        let mut gate = [0];
        std::io::stdin().read_exact(&mut gate).unwrap();
        let store = super::super::SessionStore::load_at(
            &super::super::SessionId::parse("concurrent").unwrap(),
            std::path::Path::new(&root),
        )
        .unwrap();
        store.locked(|| store.read().map(|_| ())).unwrap();
        let root = existing_root(&store.dir).unwrap();
        let mut reservation = NonceReservation::open(&store.dir, root).unwrap();
        let start = counter(reservation.next_nonce().unwrap());
        assert_eq!(counter(reservation.next_nonce().unwrap()), start + 1);
        println!("reservation:{start}");
        return;
    }
    let root = tempfile::tempdir().unwrap();
    // Install the session lock inode without publishing the manifest or provisioning state.
    super::super::SessionStore::load_at(
        &super::super::SessionId::parse("concurrent").unwrap(),
        root.path(),
    )
    .unwrap();
    let mut children: Vec<_> = (0..4)
        .map(|_| {
            use std::process::{Command, Stdio};
            Command::new(std::env::current_exe().unwrap())
                .args(["--exact", PROCESS_TEST, "--nocapture"])
                .env(PROCESS_ROOT, root.path())
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    for child in &mut children {
        child.stdin.take().unwrap().write_all(b"!").unwrap();
    }
    let mut starts: Vec<_> = children
        .into_iter()
        .map(|child| {
            let output = child.wait_with_output().unwrap();
            let text = String::from_utf8(output.stdout).unwrap();
            assert!(output.status.success(), "{text}");
            text.lines()
                .find_map(|line| line.strip_prefix("reservation:"))
                .unwrap()
                .parse::<u64>()
                .unwrap()
        })
        .collect();
    starts.sort_unstable();
    assert_eq!(starts, [0, BATCH, BATCH * 2, BATCH * 3]);
}
