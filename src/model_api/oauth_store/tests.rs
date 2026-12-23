use super::*;
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;

struct FixedClock;
impl Clock for FixedClock {
    fn unix_seconds(&self) -> Result<i64, CredentialError> {
        Ok(1_000)
    }
}

fn token(access: &str, expiry: i64) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "access_token": access, "account_id": "account", "expiry": expiry,
        "token_type": "Bearer", "refresh_token": "refresh-secret"
    }))
    .unwrap()
}

#[derive(Default)]
struct FakeStore {
    items: RefCell<BTreeMap<String, Vec<u8>>>,
    refused: Cell<bool>,
}

impl FakeStore {
    fn with(bucket: &str, bytes: Vec<u8>) -> Self {
        let store = Self::default();
        store.set(bucket, bytes);
        store
    }
    fn set(&self, bucket: &str, bytes: Vec<u8>) {
        self.items.borrow_mut().insert(bucket.to_owned(), bytes);
    }
    fn get(&self, bucket: &str) -> Option<Vec<u8>> {
        self.items.borrow().get(bucket).cloned()
    }
}

impl TokenStore for FakeStore {
    type Lock = ();
    fn lock(&self, _bucket: &str) -> Result<(), CredentialError> {
        Ok(())
    }
    fn read(&self, _lock: &(), bucket: &str) -> Result<Option<Vec<u8>>, CredentialError> {
        if self.refused.get() {
            return Err(CredentialError::Diagnostic("access refused".into()));
        }
        Ok(self.get(bucket))
    }
    fn write(&self, _lock: (), bucket: &str, bytes: &[u8]) -> Result<(), CredentialError> {
        self.set(bucket, bytes.to_vec());
        Ok(())
    }
}

#[test]
fn load_refreshes_only_the_expired_bucket() {
    let store = FakeStore::with("work", token("old", 1_000));
    store.set("default", token("fresh", 2_000));
    let fresh = load(&store, "default", &FixedClock, |_| panic!("token is fresh")).unwrap();
    assert_eq!(fresh.access_token(), "fresh");
    let updated = load(&store, "work", &FixedClock, |previous| {
        assert_eq!(previous["refresh_token"], "refresh-secret");
        Ok(token("new", 2_000))
    })
    .unwrap();
    assert_eq!(updated.access_token(), "new");
    assert_eq!(store.get("work").unwrap(), token("new", 2_000));
    assert_eq!(store.get("default").unwrap(), token("fresh", 2_000));
}

#[test]
fn load_keeps_missing_refused_and_failed_refresh_apart() {
    let store = FakeStore::with("default", token("old", 1_000));
    assert_eq!(
        load(&store, "absent", &FixedClock, |_| unreachable!()),
        Err(CredentialError::Unavailable)
    );
    assert_eq!(
        load(&store, "default", &FixedClock, |_| Err(
            CredentialError::oauth("token refresh returned HTTP 503")
        )),
        Err(CredentialError::RefreshFailed(
            "Codex OAuth: token refresh returned HTTP 503".into()
        ))
    );
    assert_eq!(store.get("default").unwrap(), token("old", 1_000));
    store.refused.set(true);
    assert_eq!(
        load(&store, "default", &FixedClock, |_| unreachable!()),
        Err(CredentialError::Diagnostic("access refused".into()))
    );
}

#[test]
fn recover_uses_a_concurrent_update_before_refreshing() {
    let rejected = parse_credential(&token("first", 3_000), &FixedClock).unwrap();
    let store = FakeStore::with("default", token("second", 4_000));
    let current = recover(&store, "default", &rejected, &FixedClock, |_| {
        panic!("another process already refreshed")
    })
    .unwrap();
    assert_eq!(current.access_token(), "second");
    let next = recover(&store, "default", &current, &FixedClock, |_| {
        Ok(token("third", 5_000))
    })
    .unwrap();
    assert_eq!(next.access_token(), "third");
    assert_eq!(store.get("default").unwrap(), token("third", 5_000));
}

#[test]
fn login_keeps_a_token_written_while_the_browser_was_open() {
    let store = FakeStore::with("work", token("old", 2_000));
    let error = login(&store, "work", &FixedClock, || {
        store.set("work", token("newer", 3_000));
        Ok(token("login", 4_000))
    })
    .unwrap_err();
    assert!(error.to_string().contains("concurrent update retained"));
    assert_eq!(store.get("work").unwrap(), token("newer", 3_000));
    login(&store, "work", &FixedClock, || Ok(token("login", 4_000))).unwrap();
    assert_eq!(store.get("work").unwrap(), token("login", 4_000));
}

#[test]
fn login_stops_before_the_browser_when_the_item_is_unreadable() {
    let store = FakeStore::with("default", token("old", 2_000));
    store.refused.set(true);
    let error = login(&store, "default", &FixedClock, || {
        panic!("must not open device authorization")
    })
    .unwrap_err();
    assert_eq!(error, CredentialError::Diagnostic("access refused".into()));
    assert_eq!(store.get("default").unwrap(), token("old", 2_000));
}

#[test]
fn invalid_exchanges_are_never_stored() {
    let expired = token("old", 1_000);
    let store = FakeStore::with("default", expired.clone());
    let invalid = || Ok(token("new", 1_000));
    assert!(load(&store, "default", &FixedClock, |_| invalid()).is_err());
    assert_eq!(store.get("default").unwrap(), expired);
    let valid = token("current", 2_000);
    store.set("default", valid.clone());
    let rejected = parse_credential(&valid, &FixedClock).unwrap();
    assert!(recover(&store, "default", &rejected, &FixedClock, |_| invalid()).is_err());
    assert!(login(&store, "default", &FixedClock, invalid).is_err());
    assert_eq!(store.get("default").unwrap(), valid);
}
