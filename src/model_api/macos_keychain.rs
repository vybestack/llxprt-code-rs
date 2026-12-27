//! This CLI's own Codex OAuth items in the macOS keychain. It never reads the
//! items that belong to llxprt-code.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use security_framework::item::{ItemClass, ItemSearchOptions, Limit};
use security_framework::passwords::{generic_password, set_generic_password, PasswordOptions};
use sha2::{Digest as _, Sha256};

use super::credentials::{
    parse_credential, Clock, CodexCredential, CredentialError, CredentialSource, SystemClock,
};
use super::local_oauth::store::open_locked;
use super::oauth_store::{self, TokenStore};

const CODEX_SERVICE: &str = "llxprt-code-rs-oauth";
const ERR_SEC_ITEM_NOT_FOUND: i32 = -25300;
const ERR_SEC_AUTH_FAILED: i32 = -25293;
const ERR_SEC_USER_CANCELED: i32 = -128;
const ERR_SEC_INTERACTION_NOT_ALLOWED: i32 = -25308;
const KEYCHAIN_BOUND: Duration = Duration::from_secs(10);

pub(crate) struct MacOsCredentialSource {
    transcript: bool,
    store: KeychainStore,
}

impl MacOsCredentialSource {
    pub(super) fn inspect(&self, bucket: &str) -> Result<Option<Vec<u8>>, CredentialError> {
        self.store.read_item(bucket)
    }
    pub(crate) fn new(root: &crate::config::ConfigHomeRoot, transcript: bool) -> Self {
        Self {
            transcript,
            store: KeychainStore::new(root.as_path(), CODEX_SERVICE),
        }
    }
}

impl CredentialSource for MacOsCredentialSource {
    fn list_accounts(&self) -> Result<Vec<String>, CredentialError> {
        let service = self.store.service;
        bounded(KEYCHAIN_BOUND, move || list_accounts(service))
    }

    fn load(&self, bucket: &str, clock: &dyn Clock) -> Result<CodexCredential, CredentialError> {
        if !self.transcript {
            eprintln!(
                "loading macOS keychain credential (service={CODEX_SERVICE}, account={}); this can block on an authorization prompt",
                account(bucket)
            );
        }
        // Read without the lock first, so workers waiting on a prompt do not queue
        // behind each other. Only an expired token needs the lock.
        let bytes = self
            .store
            .read_item(bucket)?
            .ok_or_else(|| self.store.missing())?;
        match parse_credential(&bytes, clock) {
            Err(CredentialError::Expired) => {
                oauth_store::load(&self.store, bucket, clock, |previous| {
                    oauth_store::exchange(previous, clock)
                })
            }
            result => result,
        }
    }

    fn recover_rejected(
        &self,
        bucket: &str,
        rejected: &CodexCredential,
        clock: &dyn Clock,
    ) -> Result<CodexCredential, CredentialError> {
        oauth_store::recover(&self.store, bucket, rejected, clock, |previous| {
            oauth_store::exchange(previous, clock)
        })
    }
}

pub(crate) fn login(bucket: &str) -> Result<(), String> {
    let root = crate::config::ConfigHomeRoot::discover()?;
    let store = KeychainStore::new(root.as_path(), CODEX_SERVICE);
    oauth_store::login(&store, bucket, &SystemClock, || {
        oauth_store::authorize(&SystemClock)
    })
    .map_err(|error| error.to_string())
}

struct KeychainStore {
    root: PathBuf,
    service: &'static str,
}

impl KeychainStore {
    fn new(root: &Path, service: &'static str) -> Self {
        Self {
            root: root.to_owned(),
            service,
        }
    }

    fn read_item(&self, bucket: &str) -> Result<Option<Vec<u8>>, CredentialError> {
        let (service, name) = (self.service, bucket.to_owned());
        bounded(KEYCHAIN_BOUND, move || {
            let options = PasswordOptions::new_generic_password(service, &account(&name));
            match generic_password(options) {
                Ok(bytes) => Ok(Some(bytes)),
                Err(error) if error.code() == ERR_SEC_ITEM_NOT_FOUND => Ok(None),
                Err(error) => Err(access_error(error.code(), service, &name)),
            }
        })
    }
}

impl TokenStore for KeychainStore {
    type Lock = File;

    fn lock(&self, bucket: &str) -> Result<File, CredentialError> {
        open_locked(&self.root, &lock_name(bucket)).map(|(_, lock)| lock)
    }

    fn read(&self, _lock: &File, bucket: &str) -> Result<Option<Vec<u8>>, CredentialError> {
        self.read_item(bucket)
    }

    fn write(&self, lock: File, bucket: &str, bytes: &[u8]) -> Result<(), CredentialError> {
        let (service, name, bytes) = (self.service, bucket.to_owned(), bytes.to_vec());
        bounded(KEYCHAIN_BOUND, move || {
            // An abandoned write can still land, so it keeps the lock until it ends.
            let _lock = lock;
            set_generic_password(service, &account(&name), &bytes)
                .map_err(|error| access_error(error.code(), service, &name))
        })
    }
}

fn account(bucket: &str) -> String {
    format!("codex:{bucket}")
}

/// Bucket names may contain path separators, so the file name uses a digest.
fn lock_name(bucket: &str) -> String {
    format!("keychain-{:x}.lock", Sha256::digest(bucket.as_bytes()))
}

fn access_error(code: i32, service: &str, bucket: &str) -> CredentialError {
    CredentialError::Diagnostic(match code {
        ERR_SEC_AUTH_FAILED | ERR_SEC_USER_CANCELED => {
            let account = account(bucket).replace('\'', r"'\''");
            format!(
                "macOS refused this binary access to its Codex OAuth keychain item, which happens after a rebuild. Choose Always Allow when macOS asks, or remove the item with: security delete-generic-password -s {service} -a '{account}' and sign in again with --oauth-login"
            )
        }
        ERR_SEC_INTERACTION_NOT_ALLOWED => "the macOS keychain is locked or cannot show a prompt in this session; run security unlock-keychain, or use --localoauth".to_owned(),
        _ => format!("macOS keychain access failed with status {code}; --localoauth uses file storage instead"),
    })
}

fn list_accounts(service: &str) -> Result<Vec<String>, CredentialError> {
    let results = ItemSearchOptions::new()
        .class(ItemClass::generic_password())
        .service(service)
        .load_attributes(true)
        .load_data(false)
        .limit(Limit::All)
        .search();
    let items = match results {
        Ok(items) => items,
        // Security reports an empty result as errSecItemNotFound.
        Err(error) if error.code() == ERR_SEC_ITEM_NOT_FOUND => return Ok(Vec::new()),
        Err(_) => return Err(CredentialError::ListingFailed),
    };
    items
        .iter()
        .map(|item| {
            // The Security dictionary key for kSecAttrAccount is "acct".
            item.simplify_dict()
                .and_then(|mut attributes| attributes.remove("acct"))
                .ok_or(CredentialError::ListingFailed)
        })
        .collect()
}

fn bounded<T: Send + 'static>(
    bound: Duration,
    call: impl FnOnce() -> Result<T, CredentialError> + Send + 'static,
) -> Result<T, CredentialError> {
    let (sender, receiver) = mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let _ = sender.send(call());
    });
    // The SecurityServer call is not cancellation-safe, so a timed-out thread is abandoned.
    receiver.recv_timeout(bound).map_err(|_| {
        CredentialError::Diagnostic(format!(
            "the macOS keychain did not answer within {}s, usually because a permission prompt is waiting. Run once from an interactive Terminal and click Always Allow, or use --localoauth",
            bound.as_secs()
        ))
    })?
}

#[cfg(test)]
mod tests;
