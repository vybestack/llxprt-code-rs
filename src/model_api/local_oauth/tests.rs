use super::*;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

struct FixedClock;
impl Clock for FixedClock {
    fn unix_seconds(&self) -> Result<i64, CredentialError> {
        Ok(1_000)
    }
}

fn token(access: &str, expiry: i64) -> Vec<u8> {
    serde_json::to_vec(
        &serde_json::json!({"access_token": access, "account_id": "account", "expiry": expiry,
        "token_type": "Bearer", "refresh_token": "refresh-secret"}),
    )
    .unwrap()
}

#[test]
fn local_source_loads_without_native_keychain() {
    let temp = tempfile::tempdir().unwrap();
    let root = ConfigHomeRoot::for_test(temp.path().canonicalize().unwrap()).unwrap();
    let source = LocalCredentialSource::new(&root);
    let error = source.load("default", &FixedClock).unwrap_err().to_string();
    assert!(error.contains("--localoauth --oauth-login"));
    assert!(!error.contains("keychain"));
    store::LockedStore::open(root.as_path())
        .unwrap()
        .write(&token("synthetic-token", 2_000))
        .unwrap();
    let credential = source.load("default", &FixedClock).unwrap();
    assert_eq!(credential.access_token(), "synthetic-token");
    assert!(!format!("{credential:?}").contains("synthetic-token"));
}

#[test]
fn load_refreshes_and_waiters_reuse_the_update() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().canonicalize().unwrap();
    store::LockedStore::open(&path)
        .unwrap()
        .write(&token("old", 1_000))
        .unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let mut workers = Vec::new();
    for _ in 0..4 {
        let path = path.clone();
        let calls = calls.clone();
        workers.push(std::thread::spawn(move || {
            let adapter = FileStore(&path);
            oauth_store::load(&adapter, "default", &FixedClock, |previous| {
                assert_eq!(previous["refresh_token"], "refresh-secret");
                calls.fetch_add(1, Ordering::SeqCst);
                std::thread::sleep(std::time::Duration::from_millis(20));
                Ok(token("new", 2_000))
            })
            .unwrap()
            .access_token()
            .to_owned()
        }));
    }
    for worker in workers {
        assert_eq!(worker.join().unwrap(), "new");
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[test]
fn failed_refresh_preserves_exact_old_token() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().canonicalize().unwrap();
    let original = token("old", 1_000);
    store::LockedStore::open(&path)
        .unwrap()
        .write(&original)
        .unwrap();
    let error = oauth_store::load(&FileStore(&path), "default", &FixedClock, |_| {
        Err(CredentialError::oauth("HTTP failure"))
    })
    .unwrap_err();
    assert_eq!(error.to_string(), "Codex OAuth: HTTP failure");
    let stored = store::LockedStore::open(&path).unwrap().read().unwrap();
    assert_eq!(stored.unwrap(), original);
}

#[test]
fn separate_processes_refresh_only_once() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().canonicalize().unwrap();
    store::LockedStore::open(&path)
        .unwrap()
        .write(&token("old", 1_000))
        .unwrap();
    std::fs::write(path.join("refresh-count"), "0").unwrap();
    let mut children = Vec::new();
    for _ in 0..4 {
        children.push(
            std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "model_api::local_oauth::tests::child_refresh"])
                .env("LLXPRT_TEST_OAUTH_REFRESH", &path)
                .stdout(std::process::Stdio::null())
                .spawn()
                .unwrap(),
        );
    }
    for mut child in children {
        assert!(child.wait().unwrap().success());
    }
    assert_eq!(
        std::fs::read_to_string(path.join("refresh-count")).unwrap(),
        "1"
    );
}

#[test]
fn child_refresh() {
    let Some(path) = std::env::var_os("LLXPRT_TEST_OAUTH_REFRESH") else {
        return;
    };
    let path = std::path::Path::new(&path);
    let adapter = FileStore(path);
    let result = oauth_store::load(&adapter, "default", &FixedClock, |_| {
        let counter = path.join("refresh-count");
        let count: u32 = std::fs::read_to_string(&counter).unwrap().parse().unwrap();
        std::fs::write(&counter, (count + 1).to_string()).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(30));
        Ok(token("new", 2_000))
    });
    assert_eq!(result.unwrap().access_token(), "new");
}

#[test]
fn login_releases_the_lock_and_cannot_overwrite_a_newer_refresh() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().canonicalize().unwrap();
    let write = |bytes: &[u8]| store::LockedStore::open(&path).unwrap().write(bytes);
    let read = || store::LockedStore::open(&path).unwrap().read().unwrap();
    let refreshed = token("newer", 3_000);
    write(&token("old", 2_000)).unwrap();
    let login = |during: Option<&[u8]>| {
        oauth_store::login(&FileStore(&path), "default", &FixedClock, || {
            if let Some(bytes) = during {
                write(bytes)?;
            }
            Ok(token("login", 4_000))
        })
    };
    assert!(login(Some(&refreshed)).is_err());
    assert_eq!(read().unwrap(), refreshed);
    login(None).unwrap();
    assert_eq!(read().unwrap(), token("login", 4_000));
}

#[test]
fn invalid_stored_shapes_never_trigger_refresh() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().canonicalize().unwrap();
    let adapter = FileStore(&path);
    for bytes in [b"{}".as_slice(), b"{\"expiry\":1000,\"expiry\":2000}"] {
        store::LockedStore::open(&path)
            .unwrap()
            .write(bytes)
            .unwrap();
        let error = oauth_store::load(&adapter, "default", &FixedClock, |_| {
            panic!("must not refresh invalid credentials")
        })
        .unwrap_err();
        assert!(!error.to_string().contains("keychain"));
    }
}
