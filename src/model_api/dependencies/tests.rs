#[test]
fn explicit_local_source_failure_does_not_load_native_keychain() {
    let root = tempfile::tempdir().unwrap();
    let home = ConfigHomeRoot::for_test(root.path().canonicalize().unwrap()).unwrap();
    let error = select_credential_source(&home, true, false)
        .load("default", &FixedClock(1_000))
        .unwrap_err();
    assert!(error.to_string().contains("--localoauth --oauth-login"));
    assert!(!error.to_string().contains("keychain"));
    assert!(home.as_path().join("oauth/codex.lock").exists());
}

#[test]
fn selecting_default_source_does_not_initialize_filesystem_store() {
    let root = tempfile::tempdir().unwrap();
    let home = ConfigHomeRoot::for_test(root.path().canonicalize().unwrap()).unwrap();
    let _source = select_credential_source(&home, false, false);
    assert!(!home.as_path().join("oauth").exists());
}

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;
use crate::config::ConfigHomeRoot;
use crate::model_api::credentials::{CodexCredential, CredentialError};

struct FixedClock(i64);

impl Clock for FixedClock {
    fn unix_seconds(&self) -> Result<i64, CredentialError> {
        Ok(self.0)
    }
}

struct InMemorySource {
    calls: AtomicUsize,
}

impl CredentialSource for InMemorySource {
    fn load(&self, _bucket: &str, _clock: &dyn Clock) -> Result<CodexCredential, CredentialError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Err(CredentialError::remediation())
    }
}

fn dependencies(
    registrations: &'static [ModelRegistration],
) -> (RuntimeDependencies, tempfile::TempDir) {
    let root = tempfile::tempdir().unwrap();
    let config_home = ConfigHomeRoot::for_test(root.path().to_path_buf()).unwrap();
    let source = Arc::new(InMemorySource {
        calls: AtomicUsize::new(0),
    });
    let dependencies = RuntimeDependencies::for_test(
        source,
        Arc::new(FixedClock(1_000)),
        config_home,
        registrations,
    );
    (dependencies, root)
}

#[test]
fn production_registration_slice_is_exact_and_typed() {
    let root = tempfile::tempdir().unwrap();
    let dependencies = RuntimeDependencies::new(
        Arc::new(InMemorySource {
            calls: AtomicUsize::new(0),
        }),
        Arc::new(FixedClock(1_000)),
        ConfigHomeRoot::for_test(root.path().to_path_buf()).unwrap(),
    );
    let targets = dependencies
        .registrations()
        .iter()
        .map(|registration| registration.target)
        .collect::<Vec<_>>();
    assert_eq!(targets.len(), 10);
    assert!(targets.contains(&ModelTarget {
        provider: ProviderId::Anthropic,
        api: ModelApi::AnthropicMessages,
        transport: TransportKind::Http,
    }));
    assert!(targets.contains(&ModelTarget {
        provider: ProviderId::Codex,
        api: ModelApi::Responses,
        transport: TransportKind::Http,
    }));
    for provider in [
        ProviderId::OpenRouter,
        ProviderId::LmStudio,
        ProviderId::Fireworks,
    ] {
        assert!(targets.contains(&ModelTarget {
            provider,
            api: ModelApi::ChatCompletions,
            transport: TransportKind::Http,
        }));
    }
    assert!(targets.contains(&ModelTarget {
        provider: ProviderId::OpenAiResponses,
        api: ModelApi::Responses,
        transport: TransportKind::Http,
    }));
    assert!(targets.contains(&ModelTarget {
        provider: ProviderId::OpenAi,
        api: ModelApi::Responses,
        transport: TransportKind::Http,
    }));
}

#[test]
fn test_constructor_injects_all_dependencies_and_one_root() {
    static TEST_REGISTRATIONS: &[ModelRegistration] = &[ModelRegistration {
        target: ModelTarget {
            provider: ProviderId::OpenAi,
            api: ModelApi::ChatCompletions,
            transport: TransportKind::Http,
        },
        constructor: ConstructorKind::OpenAiChat,
    }];
    let (dependencies, root) = dependencies(TEST_REGISTRATIONS);

    assert_eq!(dependencies.clock().unix_seconds().unwrap(), 1_000);
    assert_eq!(dependencies.config_home().as_path(), root.path());
    assert_eq!(dependencies.registrations(), TEST_REGISTRATIONS);
    assert!(dependencies
        .credential_source()
        .load("default", dependencies.clock())
        .is_err());
}

#[test]
fn config_home_rejects_relative_and_empty_paths() {
    assert!(ConfigHomeRoot::for_test(PathBuf::new()).is_err());
    assert!(ConfigHomeRoot::for_test(PathBuf::from("relative/path")).is_err());
}
