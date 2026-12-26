use super::*;
use crate::config::ConfigHomeRoot;
use crate::model_api::local_oauth::LocalCredentialSource;
use crate::profile::OAuthPolicy;
use std::sync::Mutex;

#[derive(Default)]
struct FakeKeychain {
    accounts: Option<Vec<String>>,
    reads: Mutex<Vec<String>>,
}

impl CredentialSource for FakeKeychain {
    fn list_accounts(&self) -> Result<Vec<String>, CredentialError> {
        self.accounts.clone().ok_or(CredentialError::ListingFailed)
    }

    fn load(&self, bucket: &str, clock: &dyn Clock) -> Result<CodexCredential, CredentialError> {
        self.reads.lock().unwrap().push(bucket.to_owned());
        let mut value = valid_value();
        match bucket {
            "missing" => return Err(CredentialError::remediation()),
            "expired" => value["expiry"] = 900.into(),
            "timeout" => return Err(CredentialError::Diagnostic("timeout".into())),
            "stale" => return Err(CredentialError::RefreshFailed("HTTP 401".into())),
            _ => {}
        }
        parse_credential(&serde_json::to_vec(&value).unwrap(), clock)
    }
}

fn strings(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| name.to_string()).collect()
}

#[test]
fn all_filters_sorts_and_deduplicates_attributes_only() {
    let mut source = FakeKeychain {
        accounts: Some(strings(&[
            "codex:é",
            "codex:b",
            "other:a",
            "codex:A",
            "codex:default",
            "codex:b",
            "codex:",
            "codex:x:y",
            "codex:{a}",
        ])),
        ..Default::default()
    };
    let all = Some(&OAuthPolicy::All);
    let pool = CredentialPool::resolve(&source, all).unwrap();
    assert_eq!(pool.buckets, ["default", "A", "b", "é"]);
    source.accounts = Some(strings(&["codex:z", "codex:a"]));
    let pool = CredentialPool::resolve(&source, all).unwrap();
    assert_eq!(pool.buckets, ["a", "z"]);
    assert!(source.reads.lock().unwrap().is_empty());
}

#[test]
fn empty_and_unreadable_listings_stop_before_any_reads() {
    let mut source = FakeKeychain::default();
    let all = Some(&OAuthPolicy::All);
    assert!(matches!(
        CredentialPool::resolve(&source, all),
        Err(CredentialError::ListingFailed)
    ));
    for accounts in [vec![], strings(&["other:default"])] {
        source.accounts = Some(accounts);
        assert!(matches!(
            CredentialPool::resolve(&source, all),
            Err(CredentialError::EmptyPool)
        ));
    }
    assert!(source.reads.lock().unwrap().is_empty());
}

#[test]
fn explicit_order_skips_missing_and_expired_and_stops_at_first_success() {
    let source = FakeKeychain::default();
    let names = strings(&["missing", "expired", "z", "default"]);
    let policy = OAuthPolicy::Buckets(names.clone());
    let pool = CredentialPool::resolve(&source, Some(&policy)).unwrap();
    assert_eq!(pool.buckets, names);
    let (bucket, _) = pool.first_usable(&FixedClock(1_000)).unwrap();
    assert_eq!(bucket, "z");
    assert_eq!(*source.reads.lock().unwrap(), names[..3]);
}

#[test]
fn exhausted_pool_names_each_failed_bucket() {
    let source = FakeKeychain::default();
    let policy = OAuthPolicy::Buckets(strings(&["missing", "expired"]));
    let pool = CredentialPool::resolve(&source, Some(&policy)).unwrap();
    let error = pool
        .first_usable(&FixedClock(1_000))
        .unwrap_err()
        .to_string();
    assert!(error.contains("missing"));
    assert!(error.contains("expired"));
    assert!(!error.contains("token-value"));
    assert!(!error.contains("account-value"));
}

#[test]
fn absent_policy_uses_only_default_without_listing() {
    let source = FakeKeychain::default();
    let pool = CredentialPool::resolve(&source, None).unwrap();
    assert_eq!(pool.first_usable(&FixedClock(1_000)).unwrap().0, "default");
    assert_eq!(*source.reads.lock().unwrap(), ["default"]);
}

#[test]
fn local_oauth_all_resolves_the_file_store_default_without_opening_it() {
    let dir = tempfile::tempdir().unwrap();
    let home = ConfigHomeRoot::for_test(dir.path().canonicalize().unwrap()).unwrap();
    let source = LocalCredentialSource::new(&home);
    let default = OAuthPolicy::Buckets(strings(&["default"]));
    assert_eq!(
        CredentialPool::resolve(&source, None).unwrap().buckets,
        ["default"]
    );
    assert_eq!(
        CredentialPool::resolve(&source, Some(&default))
            .unwrap()
            .buckets,
        ["default"]
    );
    let all = CredentialPool::resolve(&source, Some(&OAuthPolicy::All)).unwrap();
    assert_eq!(all.buckets, ["default"]);

    for policy in [
        OAuthPolicy::Buckets(strings(&["a"])),
        OAuthPolicy::Buckets(strings(&["default", "a"])),
    ] {
        let error = CredentialPool::resolve(&source, Some(&policy))
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("--localoauth"));
        assert!(error.contains("default"));
    }
    assert!(!home.as_path().join("oauth").exists());
}

#[test]
fn worker_constructs_local_all_profile_with_only_default_bucket() {
    use crate::model_api::{dependencies::RuntimeDependencies, registry::construct_backend};
    use std::sync::Arc;

    let mut value: Value = serde_json::from_str(include_str!(
        "../../../../tests/fixtures/profiles/gpt56solhigh.json"
    ))
    .unwrap();
    value["auth"] = serde_json::json!({"type":"oauth", "bucketSelector":"all"});
    let profile = crate::profile::parse_profile_value(&value, "test").unwrap();
    assert_eq!(profile.auth, Some(OAuthPolicy::All));
    let dir = tempfile::tempdir().unwrap();
    let home = ConfigHomeRoot::for_test(dir.path().canonicalize().unwrap()).unwrap();
    let deps = RuntimeDependencies::new(
        Arc::new(LocalCredentialSource::new(&home)),
        Arc::new(FixedClock(1_000)),
        home,
    );
    let constructed = construct_backend(
        &profile,
        &crate::session::SessionId::parse("local-all-binding").unwrap(),
        &deps,
        true,
        false,
        crate::settings::ModelParamsMode::default(),
    )
    .unwrap();
    assert!(constructed.backend.buckets().is_some());
}

#[test]
fn registry_binds_the_first_usable_listed_bucket() {
    use crate::model_api::{dependencies::RuntimeDependencies, registry::construct_backend};
    use std::sync::Arc;

    let mut value: Value = serde_json::from_str(include_str!(
        "../../../../tests/fixtures/profiles/gpt56solhigh.json"
    ))
    .unwrap();
    value["auth"] = serde_json::json!({"type":"oauth", "bucketSelector":"all"});
    let profile = crate::profile::parse_profile_value(&value, "test").unwrap();
    let dir = tempfile::tempdir().unwrap();
    let source = Arc::new(FakeKeychain {
        accounts: Some(strings(&["codex:z", "codex:expired", "codex:missing"])),
        ..Default::default()
    });
    let deps = RuntimeDependencies::new(
        source.clone(),
        Arc::new(FixedClock(1_000)),
        ConfigHomeRoot::for_test(dir.path().to_path_buf()).unwrap(),
    );
    let constructed = construct_backend(
        &profile,
        &crate::session::SessionId::parse("binding").unwrap(),
        &deps,
        true,
        false,
        crate::settings::ModelParamsMode::default(),
    )
    .unwrap();
    assert!(source.reads.lock().unwrap().is_empty());
    let pool = constructed.backend.buckets().unwrap();
    pool.begin(None).unwrap();
    assert_eq!(*source.reads.lock().unwrap(), ["expired", "missing", "z"]);
    assert_eq!(pool.serving().name, "z");
    assert_eq!(
        pool.serving().failed.to_string(),
        "expired: expired, missing: missing"
    );
    source.reads.lock().unwrap().clear();
    pool.begin(Some("z")).unwrap();
    assert_eq!(*source.reads.lock().unwrap(), ["z"]);
}

#[test]
fn fatal_source_errors_stop_the_search() {
    let source = FakeKeychain::default();
    let policy = OAuthPolicy::Buckets(strings(&["timeout", "default"]));
    let pool = CredentialPool::resolve(&source, Some(&policy)).unwrap();
    let error = pool.first_usable(&FixedClock(1_000)).unwrap_err();
    assert_eq!(error.to_string(), "timeout");
    assert_eq!(*source.reads.lock().unwrap(), ["timeout"]);
}

#[test]
fn request_binding_stops_on_a_source_failure() {
    use crate::adapter::buckets::{BucketControl, SelectionError};
    use std::sync::Arc;
    let source = Arc::new(FakeKeychain::default());
    let pool = crate::model_api::failover::Buckets::new(
        source.clone(),
        Arc::new(FixedClock(1_000)),
        strings(&["timeout", "default"]),
    );
    let error = pool.begin(None).unwrap_err();
    assert!(matches!(error, SelectionError::Source(_)));
    assert_eq!(*source.reads.lock().unwrap(), ["timeout"]);
}

#[test]
fn failed_refresh_moves_to_the_next_bucket_but_is_reported_for_a_single_one() {
    use crate::adapter::buckets::{BucketControl, SelectionError};
    use std::sync::Arc;
    let source = Arc::new(FakeKeychain::default());
    let bind = |names: &[&str]| {
        crate::model_api::failover::Buckets::new(
            source.clone(),
            Arc::new(FixedClock(1_000)),
            strings(names),
        )
    };
    let first_usable = |names: &[&str]| {
        let policy = OAuthPolicy::Buckets(strings(names));
        CredentialPool::resolve(source.as_ref(), Some(&policy))
            .unwrap()
            .first_usable(&FixedClock(1_000))
            .map(|(bucket, _)| bucket.to_owned())
    };
    assert_eq!(first_usable(&["stale", "default"]).unwrap(), "default");
    assert_eq!(
        first_usable(&["stale"]).unwrap_err().to_string(),
        "HTTP 401"
    );
    let pool = bind(&["stale", "default"]);
    pool.begin(None).unwrap();
    assert_eq!(pool.serving().name, "default");
    assert_eq!(pool.serving().failed.to_string(), "stale: expired");
    let Err(SelectionError::Source(message)) = bind(&["stale"]).begin(None) else {
        panic!("a single bucket must report its refresh failure");
    };
    assert_eq!(message, "HTTP 401");
}
