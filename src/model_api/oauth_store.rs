//! Load, refresh, recovery and login shared by both Codex OAuth stores.
//!
//! A store supplies a per-bucket lock and the bytes of one bucket. The lock is
//! held from the read through the token exchange and the write, so cooperating
//! processes never send the same refresh token twice.

use serde_json::Value;

use super::credentials::{
    parse_credential, validate_stored_credential, Clock, CodexCredential, CredentialError,
    CREDENTIAL_EXPIRY_SKEW_SECONDS,
};
use super::local_oauth::protocol::Protocol;

pub(super) trait TokenStore {
    type Lock;
    fn lock(&self, bucket: &str) -> Result<Self::Lock, CredentialError>;
    fn read(&self, lock: &Self::Lock, bucket: &str) -> Result<Option<Vec<u8>>, CredentialError>;
    /// Consumes the lock so a store can hold it until the write really ends.
    fn write(&self, lock: Self::Lock, bucket: &str, bytes: &[u8]) -> Result<(), CredentialError>;
    fn missing(&self) -> CredentialError {
        CredentialError::Unavailable
    }
    fn invalid(&self) -> CredentialError {
        CredentialError::Unavailable
    }
}

pub(super) fn load<S: TokenStore>(
    store: &S,
    bucket: &str,
    clock: &dyn Clock,
    refresh: impl FnOnce(&Value) -> Result<Vec<u8>, CredentialError>,
) -> Result<CodexCredential, CredentialError> {
    let lock = store.lock(bucket)?;
    let bytes = store.read(&lock, bucket)?.ok_or_else(|| store.missing())?;
    // Validate the complete stored shape before allowing an expired token to be refreshed.
    let expiry = validate_stored_credential(&bytes).map_err(|_| store.invalid())?;
    let minimum = clock
        .unix_seconds()?
        .checked_add(CREDENTIAL_EXPIRY_SKEW_SECONDS)
        .ok_or_else(|| CredentialError::oauth("clock overflow"))?;
    if expiry > minimum {
        return parse_credential(&bytes, clock).map_err(|_| store.invalid());
    }
    let previous: Value = serde_json::from_slice(&bytes).map_err(|_| store.invalid())?;
    let updated =
        refresh(&previous).map_err(|error| CredentialError::RefreshFailed(error.to_string()))?;
    let credential = parse_credential(&updated, clock)
        .map_err(|_| CredentialError::oauth("invalid refreshed token"))?;
    store.write(lock, bucket, &updated)?;
    Ok(credential)
}

/// Replace a pair the provider rejected. If the stored pair already differs, a
/// concurrent refresh or login won and its pair is used as is.
pub(super) fn recover<S: TokenStore>(
    store: &S,
    bucket: &str,
    rejected: &CodexCredential,
    clock: &dyn Clock,
    refresh: impl FnOnce(&Value) -> Result<Vec<u8>, CredentialError>,
) -> Result<CodexCredential, CredentialError> {
    let lock = store.lock(bucket)?;
    let bytes = store.read(&lock, bucket)?.ok_or_else(|| store.missing())?;
    match parse_credential(&bytes, clock) {
        Ok(current) if current != *rejected => return Ok(current),
        Ok(_) | Err(CredentialError::Expired) => (),
        Err(error) => return Err(error),
    }
    let previous: Value = serde_json::from_slice(&bytes).map_err(|_| store.invalid())?;
    let updated = refresh(&previous)?;
    let credential = parse_credential(&updated, clock)?;
    store.write(lock, bucket, &updated)?;
    Ok(credential)
}

/// The lock is not held while the user authorizes in the browser. A store that
/// cannot read its current item fails here, before the browser step.
pub(super) fn login<S: TokenStore>(
    store: &S,
    bucket: &str,
    clock: &dyn Clock,
    authorize: impl FnOnce() -> Result<Vec<u8>, CredentialError>,
) -> Result<(), CredentialError> {
    let before = store.read(&store.lock(bucket)?, bucket)?;
    let bytes = authorize()?;
    parse_credential(&bytes, clock).map_err(|_| CredentialError::oauth("invalid login token"))?;
    let lock = store.lock(bucket)?;
    if store.read(&lock, bucket)? != before {
        return Err(CredentialError::oauth(
            "token changed during login; concurrent update retained, start login again if needed",
        ));
    }
    store.write(lock, bucket, &bytes)
}

pub(super) fn exchange(previous: &Value, clock: &dyn Clock) -> Result<Vec<u8>, CredentialError> {
    block_on(Protocol::production()?.refresh(previous, clock))
}

pub(super) fn authorize(clock: &dyn Clock) -> Result<Vec<u8>, CredentialError> {
    block_on(Protocol::production()?.login(clock))
}

fn block_on<T>(
    future: impl std::future::Future<Output = Result<T, CredentialError>>,
) -> Result<T, CredentialError> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| CredentialError::oauth("cannot start OAuth runtime"))?
        .block_on(future)
}

#[cfg(test)]
mod tests;
