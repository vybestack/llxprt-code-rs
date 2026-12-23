use super::*;

#[test]
fn service_is_not_the_one_llxprt_code_uses() {
    assert_eq!(CODEX_SERVICE, "llxprt-code-rs-oauth");
    assert_ne!(CODEX_SERVICE, "llxprt-code-oauth");
}

#[test]
fn lock_names_are_distinct_plain_file_names() {
    let names = ["default", "work", "../../escape", "a/b"].map(lock_name);
    for (index, name) in names.iter().enumerate() {
        assert!(!name.contains('/'), "{name}");
        assert!(!name.contains(".."), "{name}");
        assert!(!names[..index].contains(name));
    }
}

#[test]
fn buckets_lock_independently_inside_the_private_directory() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().canonicalize().unwrap();
    let store = KeychainStore::new(&path, "unused");
    let _first = store.lock("../work").unwrap();
    let _second = store.lock("default").unwrap();
    assert_eq!(std::fs::read_dir(path.join("oauth")).unwrap().count(), 2);
    assert_eq!(std::fs::read_dir(&path).unwrap().count(), 1);
}

#[test]
fn refusal_names_the_item_to_remove_and_other_codes_do_not() {
    for code in [ERR_SEC_AUTH_FAILED, ERR_SEC_USER_CANCELED] {
        let message = access_error(code, "service", "it's").to_string();
        assert!(message.contains(r"security delete-generic-password -s service -a 'codex:it'\''s'"));
        assert!(message.contains("--oauth-login"));
    }
    let blocked = access_error(ERR_SEC_INTERACTION_NOT_ALLOWED, "service", "default").to_string();
    assert!(blocked.contains("unlock-keychain"));
    assert!(!blocked.contains("delete"));
    assert!(access_error(-50, "service", "default")
        .to_string()
        .contains("-50"));
}

#[test]
fn bounded_call_returns_results_and_times_out() {
    let value = bounded(Duration::from_secs(5), || Ok(7));
    assert_eq!(value, Ok(7));
    let missing: Result<(), _> =
        bounded(Duration::from_secs(5), || Err(CredentialError::Unavailable));
    assert_eq!(missing, Err(CredentialError::Unavailable));
    let (release, wait) = mpsc::channel::<()>();
    let error = bounded(Duration::from_millis(20), move || {
        let _ = wait.recv();
        Ok(())
    })
    .unwrap_err();
    drop(release);
    assert!(error.to_string().contains("Always Allow"));
}

/// Writes to the login keychain, so run it by hand:
/// `cargo test --lib disposable_item_round_trip -- --ignored`
#[test]
#[ignore = "uses the real login keychain"]
fn disposable_item_round_trip() {
    const SERVICE: &str = "llxprt-code-rs-oauth-test";
    let root = tempfile::tempdir().unwrap();
    let store = KeychainStore::new(&root.path().canonicalize().unwrap(), SERVICE);
    assert_eq!(store.read_item("round/trip").unwrap(), None);
    for value in [b"first".as_slice(), b"second"] {
        let lock = store.lock("round/trip").unwrap();
        store.write(lock, "round/trip", value).unwrap();
        assert_eq!(store.read_item("round/trip").unwrap().unwrap(), value);
    }
    let listed = list_accounts(SERVICE);
    security_framework::passwords::delete_generic_password(SERVICE, "codex:round/trip").unwrap();
    assert_eq!(listed.unwrap(), ["codex:round/trip"]);
    assert_eq!(store.read_item("round/trip").unwrap(), None);
}
