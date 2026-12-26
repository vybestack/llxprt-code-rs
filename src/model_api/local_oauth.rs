use super::credentials::{Clock, CodexCredential, CredentialError, CredentialSource, SystemClock};
use super::oauth_store::{self, TokenStore};
use crate::config::ConfigHomeRoot;
use std::path::{Path, PathBuf};

pub(super) mod protocol;
pub(super) mod store;

pub(crate) struct LocalCredentialSource {
    root: PathBuf,
}

impl LocalCredentialSource {
    pub(crate) fn new(root: &ConfigHomeRoot) -> Self {
        Self {
            root: root.as_path().to_owned(),
        }
    }
}

impl CredentialSource for LocalCredentialSource {
    fn validate_policy(&self, policy: &crate::profile::OAuthPolicy) -> Result<(), CredentialError> {
        match policy {
            crate::profile::OAuthPolicy::All => Ok(()),
            crate::profile::OAuthPolicy::Buckets(names) if names == &["default"] => Ok(()),
            _ => Err(CredentialError::oauth(
                "--localoauth supports only the single 'default' bucket; omit auth, use auth.bucketSelector 'all', or set auth.buckets to [\"default\"]",
            )),
        }
    }

    fn list_accounts(&self) -> Result<Vec<String>, CredentialError> {
        Ok(vec!["codex:default".to_owned()])
    }

    fn recover_rejected(
        &self,
        bucket: &str,
        rejected: &CodexCredential,
        clock: &dyn Clock,
    ) -> Result<CodexCredential, CredentialError> {
        oauth_store::recover(&FileStore(&self.root), bucket, rejected, clock, |old| {
            oauth_store::exchange(old, clock)
        })
    }

    fn load(&self, bucket: &str, clock: &dyn Clock) -> Result<CodexCredential, CredentialError> {
        oauth_store::load(&FileStore(&self.root), bucket, clock, |old| {
            oauth_store::exchange(old, clock)
        })
    }
}

pub(crate) fn login() -> Result<(), String> {
    let root = ConfigHomeRoot::discover()?;
    oauth_store::login(&FileStore(root.as_path()), "default", &SystemClock, || {
        oauth_store::authorize(&SystemClock)
    })
    .map_err(|error| error.to_string())
}

pub(crate) fn local_presence(root: &std::path::Path) -> Result<bool, String> {
    store::presence(root).map_err(|error| error.to_string())
}

pub(crate) fn logout(root: &std::path::Path) -> Result<bool, String> {
    store::LockedStore::open(root)
        .and_then(|store| store.remove())
        .map_err(|error| error.to_string())
}

/// One token file. `validate_policy` admits only the 'default' bucket, so the
/// bucket name does not select anything here.
struct FileStore<'a>(&'a Path);

impl TokenStore for FileStore<'_> {
    type Lock = store::LockedStore;

    fn lock(&self, _bucket: &str) -> Result<Self::Lock, CredentialError> {
        store::LockedStore::open(self.0)
    }

    fn read(&self, lock: &Self::Lock, _bucket: &str) -> Result<Option<Vec<u8>>, CredentialError> {
        lock.read()
    }

    fn write(&self, lock: Self::Lock, _bucket: &str, bytes: &[u8]) -> Result<(), CredentialError> {
        lock.write(bytes)
    }

    fn missing(&self) -> CredentialError {
        CredentialError::oauth("no token file; run --localoauth --oauth-login to sign in")
    }

    fn invalid(&self) -> CredentialError {
        CredentialError::oauth(
            "invalid token file; run --localoauth --oauth-login to sign in again",
        )
    }
}

#[cfg(test)]
mod tests;
