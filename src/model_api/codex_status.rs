//! Metadata-only projection. Never refresh, authorize or return a credential.
use super::credentials::{
    validate_stored_credential, Clock, CredentialError, CredentialPool, SystemClock,
};

pub(crate) fn inspect(
    root: &crate::config::ConfigHomeRoot,
    policy: Option<&crate::profile::OAuthPolicy>,
    local: bool,
) -> &'static str {
    if local {
        let source = super::local_oauth::LocalCredentialSource::new(root);
        return project(CredentialPool::resolve(&source, policy), |_| {
            super::local_oauth::store::inspect(root.as_path())
        });
    }
    #[cfg(target_os = "macos")]
    {
        let source = super::macos_keychain::MacOsCredentialSource::new(root, false);
        project(CredentialPool::resolve(&source, policy), |name| {
            source.inspect(name)
        })
    }
    #[cfg(not(target_os = "macos"))]
    {
        "unavailable"
    }
}

fn project(
    pool: Result<CredentialPool<'_>, CredentialError>,
    read: impl Fn(&str) -> Result<Option<Vec<u8>>, CredentialError>,
) -> &'static str {
    let buckets = match pool {
        Ok(pool) => pool.into_names(),
        Err(CredentialError::EmptyPool) => return "signed_out",
        Err(_) => return "unavailable",
    };
    let mut status = "signed_out";
    for bucket in buckets {
        match read(&bucket) {
            Ok(None) => continue,
            Err(_) => return "unavailable",
            Ok(Some(bytes)) => {
                let (Ok(expiry), Ok(now)) = (
                    validate_stored_credential(&bytes),
                    SystemClock.unix_seconds(),
                ) else {
                    return "unavailable";
                };
                if expiry > now {
                    return "unverified";
                }
                status = "expired";
            }
        }
    }
    status
}
