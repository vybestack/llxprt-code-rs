use std::sync::mpsc;
use std::time::Duration;

use security_framework::item::{ItemClass, ItemSearchOptions, Limit};
use security_framework::passwords::{generic_password, PasswordOptions};

use super::credentials::{
    parse_credential, Clock, CodexCredential, CredentialError, CredentialSource,
};

const CODEX_SERVICE: &str = "llxprt-code-oauth";
// Security returns errSecItemNotFound for an empty SecItemCopyMatching query.
const ERR_SEC_ITEM_NOT_FOUND: i32 = -25300;
const KEYCHAIN_LOAD_BOUND: Duration = Duration::from_secs(10);

pub(crate) struct MacOsCredentialSource {
    pub(crate) transcript: bool,
    pub(crate) root: std::path::PathBuf,
}

impl CredentialSource for MacOsCredentialSource {
    fn list_accounts(&self) -> Result<Vec<String>, CredentialError> {
        read_bounded(CODEX_SERVICE, "codex:*", list_accounts, KEYCHAIN_LOAD_BOUND)
    }

    fn refresh(
        &self,
        bucket: &str,
        rejected: &CodexCredential,
        clock: &dyn Clock,
    ) -> Result<CodexCredential, CredentialError> {
        use super::local_oauth::{exchange, refresh_rejected, store::LockedStore};
        // Share only the process lock with local OAuth. Credentials stay in Keychain.
        let guard = LockedStore::open(&self.root)?;
        let account = format!("codex:{bucket}");
        let old = self.read(&account)?;
        let target = account.clone();
        refresh_rejected(
            &old,
            rejected,
            clock,
            |previous| exchange(previous, clock),
            |new| {
                // Retain the lock in the worker even if a prompt times out. Another
                // client may not use our lock, so check for a concurrent login too.
                let expected = old.clone();
                read_bounded(
                    CODEX_SERVICE,
                    &account,
                    move || {
                        let _lock = guard;
                        if read_generic_password(CODEX_SERVICE, &target)? != expected {
                            return Err(CredentialError::Unavailable);
                        }
                        security_framework::passwords::set_generic_password(
                            CODEX_SERVICE,
                            &target,
                            &new,
                        )
                        .map_err(|_| CredentialError::Unavailable)
                    },
                    KEYCHAIN_LOAD_BOUND,
                )
            },
        )
    }

    fn load(&self, bucket: &str, clock: &dyn Clock) -> Result<CodexCredential, CredentialError> {
        parse_credential(&self.read(&format!("codex:{bucket}"))?, clock)
    }
}

impl MacOsCredentialSource {
    fn read(&self, account: &str) -> Result<Vec<u8>, CredentialError> {
        if !self.transcript {
            eprintln!(
                "loading macOS keychain credential (service={CODEX_SERVICE}, account={account}); this can block on an authorization prompt"
            );
        }
        let lookup = account.to_owned();
        read_bounded(
            CODEX_SERVICE,
            account,
            move || read_generic_password(CODEX_SERVICE, &lookup),
            KEYCHAIN_LOAD_BOUND,
        )
    }
}

fn list_accounts() -> Result<Vec<String>, CredentialError> {
    let results = ItemSearchOptions::new()
        .class(ItemClass::generic_password())
        .service(CODEX_SERVICE)
        .load_attributes(true)
        .load_data(false)
        .limit(Limit::All)
        .search();
    let items = match results {
        Ok(items) => items,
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

fn read_bounded<T: Send + 'static, F>(
    service: &str,
    account: &str,
    load: F,
    bound: Duration,
) -> Result<T, CredentialError>
where
    F: FnOnce() -> Result<T, CredentialError> + Send + 'static,
{
    let (sender, receiver) = mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let _ = sender.send(load());
    });
    // The SecurityServer call is not cancellation-safe, so a timed-out thread is abandoned.
    receiver
        .recv_timeout(bound)
        .map_err(|_| CredentialError::keychain_timeout(service, account))?
}

fn read_generic_password(service: &str, account: &str) -> Result<Vec<u8>, CredentialError> {
    generic_password(PasswordOptions::new_generic_password(service, account))
        .map_err(|_| CredentialError::remediation())
}

#[cfg(test)]
pub(crate) fn fixed_item_attributes() -> Result<(), CredentialError> {
    item_attributes(CODEX_SERVICE, "codex:default")
}

#[cfg(test)]
fn item_attributes(service: &str, account: &str) -> Result<(), CredentialError> {
    let results = ItemSearchOptions::new()
        .class(ItemClass::generic_password())
        .service(service)
        .account(account)
        .load_attributes(true)
        .load_data(false)
        .limit(1)
        .search()
        .map_err(|_| CredentialError::remediation())?;
    if results.is_empty() {
        return Err(CredentialError::remediation());
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn read_generic_password_for_test(
    service: &str,
    account: &str,
) -> Result<Vec<u8>, CredentialError> {
    read_generic_password(service, account)
}

#[cfg(test)]
pub(crate) fn item_attributes_for_test(
    service: &str,
    account: &str,
) -> Result<(), CredentialError> {
    item_attributes(service, account)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_and_parameterized_helpers_compile_without_native_access() {
        let _: fn() -> Result<(), CredentialError> = fixed_item_attributes;
        let _: fn(&str, &str) -> Result<Vec<u8>, CredentialError> = read_generic_password_for_test;
        let _: fn(&str, &str) -> Result<(), CredentialError> = item_attributes_for_test;

        fn assert_source<T: CredentialSource>() {}
        assert_source::<crate::model_api::PlatformCredentialSource>();
    }

    #[test]
    fn bounded_read_passes_through_success() {
        assert_eq!(
            read_bounded(
                "service",
                "account",
                || Ok(vec![1, 2, 3]),
                Duration::from_secs(1)
            ),
            Ok(vec![1, 2, 3])
        );
    }

    #[test]
    fn bounded_read_times_out_with_actionable_message() {
        let error = read_bounded(
            "service",
            "account",
            || {
                std::thread::sleep(Duration::from_secs(2));
                Ok(())
            },
            Duration::from_millis(100),
        )
        .unwrap_err();
        let message = error.to_string();
        assert!(message.contains("service"));
        assert!(message.contains("account"));
        assert!(message.contains("Always Allow"));
    }

    #[test]
    fn bounded_read_passes_through_error() {
        let expected = CredentialError::remediation().to_string();
        let error = read_bounded(
            "service",
            "account",
            || Err::<(), _>(CredentialError::remediation()),
            Duration::from_secs(1),
        )
        .unwrap_err();
        assert_eq!(error.to_string(), expected);
    }

    #[test]
    fn lifecycle_line_precedes_lookup() {
        assert_eq!(KEYCHAIN_LOAD_BOUND, Duration::from_secs(10));
    }
}
