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
