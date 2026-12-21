use std::collections::BTreeSet;
use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::de::{self, Deserialize, Deserializer, MapAccess, Visitor};
use serde_json::Value;

mod pool;
pub(super) use pool::CredentialPool;

const MAX_CREDENTIAL_BYTES: usize = 65_536;
const MAX_CREDENTIAL_FIELDS: usize = 32;
const MAX_ACCESS_TOKEN_BYTES: usize = 4_096;
const MAX_ACCOUNT_ID_BYTES: usize = 256;
const MAX_OPTIONAL_TOKEN_BYTES: usize = 16_384;
const MAX_SCOPE_OR_RESOURCE_BYTES: usize = 2_048;
const MAX_UNKNOWN_STRING_BYTES: usize = 16_384;
pub(crate) const CREDENTIAL_EXPIRY_SKEW_SECONDS: i64 = 30;

const CREDENTIAL_REMEDIATION: &str =
    "Codex OAuth credential is unavailable or invalid; sign in again with LLxprt Code using the native macOS keychain";
#[cfg(not(target_os = "macos"))]
const UNSUPPORTED_PLATFORM: &str =
    "Codex OAuth credentials require the native macOS keychain on this platform";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CredentialError {
    Unavailable,
    Expired,
    EmptyPool,
    ListingFailed,
    Exhausted(Vec<String>),
    Diagnostic(String),
}

impl CredentialError {
    pub(crate) fn local(message: &str) -> Self {
        Self::Diagnostic(format!("local OAuth: {message}"))
    }

    pub(crate) fn remediation() -> Self {
        Self::Unavailable
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn keychain_timeout(service: &str, account: &str) -> Self {
        Self::Diagnostic(format!(
            "The macOS keychain prompt for service={service}, account={account} went unanswered for 10s in a headless run. Run once from an interactive Terminal and click Always Allow, or pre-grant with security set-generic-password-partition-list.",
        ))
    }

    #[cfg(not(target_os = "macos"))]
    fn unsupported() -> Self {
        Self::Diagnostic(UNSUPPORTED_PLATFORM.to_owned())
    }
}

impl fmt::Display for CredentialError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable | Self::Expired => formatter.write_str(CREDENTIAL_REMEDIATION),
            Self::EmptyPool => {
                formatter.write_str("no Codex OAuth buckets found in the macOS keychain")
            }
            Self::ListingFailed => {
                formatter.write_str("could not list Codex OAuth buckets in the macOS keychain")
            }
            Self::Exhausted(buckets) => write!(
                formatter,
                "no usable Codex OAuth credential in buckets {buckets:?}; {CREDENTIAL_REMEDIATION}"
            ),
            Self::Diagnostic(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for CredentialError {}

pub(crate) trait Clock: Send + Sync {
    fn unix_seconds(&self) -> Result<i64, CredentialError>;
}

pub(crate) struct SystemClock;

impl Clock for SystemClock {
    fn unix_seconds(&self) -> Result<i64, CredentialError> {
        let seconds = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| CredentialError::remediation())?
            .as_secs();
        i64::try_from(seconds).map_err(|_| CredentialError::remediation())
    }
}

pub(crate) trait CredentialSource: Send + Sync {
    fn validate_policy(
        &self,
        _policy: &crate::profile::OAuthPolicy,
    ) -> Result<(), CredentialError> {
        Ok(())
    }

    fn list_accounts(&self) -> Result<Vec<String>, CredentialError> {
        Err(CredentialError::ListingFailed)
    }

    fn load(&self, bucket: &str, clock: &dyn Clock) -> Result<CodexCredential, CredentialError>;

    /// LLxprt Code owns Keychain refresh and rotation. Only a source that owns
    /// its store (local OAuth) may exchange tokens instead of just re-reading.
    fn recover_rejected(
        &self,
        bucket: &str,
        rejected: &CodexCredential,
        clock: &dyn Clock,
    ) -> Result<CodexCredential, CredentialError> {
        let current = self.load(bucket, clock)?;
        if current.access_token == rejected.access_token {
            return Err(CredentialError::Unavailable);
        }
        Ok(current)
    }
}

#[cfg(not(target_os = "macos"))]
pub(crate) struct UnsupportedCredentialSource;

#[cfg(not(target_os = "macos"))]
impl CredentialSource for UnsupportedCredentialSource {
    fn list_accounts(&self) -> Result<Vec<String>, CredentialError> {
        Err(CredentialError::unsupported())
    }

    fn load(&self, _bucket: &str, _clock: &dyn Clock) -> Result<CodexCredential, CredentialError> {
        Err(CredentialError::unsupported())
    }
}

#[derive(Clone, PartialEq, Eq)]
struct AccessToken(String);

impl fmt::Debug for AccessToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("AccessToken([REDACTED])")
    }
}

#[derive(Clone, PartialEq, Eq)]
struct AccountId(String);

impl fmt::Debug for AccountId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("AccountId([REDACTED])")
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct CodexCredential {
    access_token: AccessToken,
    account_id: AccountId,
}

impl CodexCredential {
    pub(crate) fn access_token(&self) -> &str {
        &self.access_token.0
    }

    pub(crate) fn account_id(&self) -> &str {
        &self.account_id.0
    }

    pub(crate) fn secret_values(&self) -> [&str; 2] {
        [self.access_token(), self.account_id()]
    }
}

impl fmt::Debug for CodexCredential {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CodexCredential")
            .field("access_token", &"[REDACTED]")
            .field("account_id", &"[REDACTED]")
            .finish()
    }
}

pub(super) fn parse_credential(
    bytes: &[u8],
    clock: &dyn Clock,
) -> Result<CodexCredential, CredentialError> {
    decode_credential(bytes)?.into_credential(Some(clock))
}

pub(super) fn validate_stored_credential(bytes: &[u8]) -> Result<i64, CredentialError> {
    let fields = decode_credential(bytes)?;
    let expiry = fields.expiry.ok_or_else(CredentialError::remediation)?;
    fields.into_credential(None)?;
    Ok(expiry)
}

fn decode_credential(bytes: &[u8]) -> Result<CredentialFields, CredentialError> {
    if bytes.len() > MAX_CREDENTIAL_BYTES {
        return Err(CredentialError::remediation());
    }
    let mut deserializer = serde_json::Deserializer::from_slice(bytes);
    CredentialFields::deserialize(&mut deserializer)
        .and_then(|fields| {
            deserializer.end()?;
            Ok(fields)
        })
        .map_err(|_| CredentialError::remediation())
}

#[derive(Default)]
struct CredentialFields {
    access_token: Option<String>,
    account_id: Option<String>,
    expiry: Option<i64>,
    token_type_valid: Option<bool>,
}

impl CredentialFields {
    fn into_credential(
        self,
        clock: Option<&dyn Clock>,
    ) -> Result<CodexCredential, CredentialError> {
        let access_token = self.access_token.ok_or_else(CredentialError::remediation)?;
        let account_id = self.account_id.ok_or_else(CredentialError::remediation)?;
        let expiry = self.expiry.ok_or_else(CredentialError::remediation)?;
        if self.token_type_valid != Some(true) {
            return Err(CredentialError::remediation());
        }
        validate_required_string(&access_token, MAX_ACCESS_TOKEN_BYTES)?;
        validate_required_string(&account_id, MAX_ACCOUNT_ID_BYTES)?;
        validate_authorization_header(&access_token)?;
        validate_header_value(account_id.as_bytes())?;
        if let Some(clock) = clock {
            let minimum_expiry = clock
                .unix_seconds()?
                .checked_add(CREDENTIAL_EXPIRY_SKEW_SECONDS)
                .ok_or_else(CredentialError::remediation)?;
            if expiry <= minimum_expiry {
                return Err(CredentialError::Expired);
            }
        }
        Ok(CodexCredential {
            access_token: AccessToken(access_token),
            account_id: AccountId(account_id),
        })
    }
}

impl<'de> Deserialize<'de> for CredentialFields {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_map(CredentialVisitor)
    }
}

struct CredentialVisitor;

impl<'de> Visitor<'de> for CredentialVisitor {
    type Value = CredentialFields;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a bounded credential object")
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        let mut fields = CredentialFields::default();
        let mut seen = BTreeSet::new();
        let mut count = 0usize;
        while let Some(key) = map.next_key::<String>()? {
            count = count
                .checked_add(1)
                .ok_or_else(|| de::Error::custom("credential field count overflow"))?;
            if count > MAX_CREDENTIAL_FIELDS || !seen.insert(key.clone()) {
                return Err(de::Error::custom("invalid credential object fields"));
            }
            let value = map.next_value::<Value>()?;
            apply_field(&mut fields, &key, value).map_err(de::Error::custom)?;
        }
        Ok(fields)
    }
}

fn apply_field(fields: &mut CredentialFields, key: &str, value: Value) -> Result<(), &'static str> {
    match key {
        "access_token" => fields.access_token = Some(require_string(value)?),
        "account_id" => fields.account_id = Some(require_string(value)?),
        "expiry" => fields.expiry = Some(require_integral_i64(value)?),
        "token_type" => {
            let value = require_string(value)?;
            fields.token_type_valid = Some(value.eq_ignore_ascii_case("bearer"));
        }
        "refresh_token" | "id_token" => {
            validate_optional_string(value, MAX_OPTIONAL_TOKEN_BYTES)?;
        }
        "scope" => validate_optional_scope(value)?,
        "resource_url" => validate_optional_string(value, MAX_SCOPE_OR_RESOURCE_BYTES)?,
        _ => validate_unknown_scalar(value)?,
    }
    Ok(())
}

fn require_string(value: Value) -> Result<String, &'static str> {
    value.as_str().map(str::to_owned).ok_or("expected string")
}

fn validate_optional_string(value: Value, max_bytes: usize) -> Result<(), &'static str> {
    let value = value.as_str().ok_or("expected optional string")?;
    if value.len() > max_bytes {
        return Err("optional string exceeds byte cap");
    }
    Ok(())
}

fn validate_optional_scope(value: Value) -> Result<(), &'static str> {
    if value.is_null() {
        return Ok(());
    }
    validate_optional_string(value, MAX_SCOPE_OR_RESOURCE_BYTES)
}

fn validate_unknown_scalar(value: Value) -> Result<(), &'static str> {
    match value {
        Value::Null | Value::Bool(_) | Value::Number(_) => Ok(()),
        Value::String(value) if value.len() <= MAX_UNKNOWN_STRING_BYTES => Ok(()),
        Value::String(_) => Err("unknown string exceeds byte cap"),
        Value::Array(_) | Value::Object(_) => Err("unknown container is unsupported"),
    }
}

fn require_integral_i64(value: Value) -> Result<i64, &'static str> {
    let number = value.as_number().ok_or("expected number")?;
    if let Some(value) = number.as_i64() {
        return Ok(value);
    }
    if let Some(value) = number.as_u64() {
        return i64::try_from(value).map_err(|_| "integer is outside i64 range");
    }
    let value = number.as_f64().ok_or("number is not finite")?;
    if !value.is_finite()
        || value.fract() != 0.0
        || value < i64::MIN as f64
        || value >= -(i64::MIN as f64)
    {
        return Err("number is not a finite integral i64");
    }
    Ok(value as i64)
}

fn validate_required_string(value: &str, max_bytes: usize) -> Result<(), CredentialError> {
    if value.is_empty() || value.len() > max_bytes {
        return Err(CredentialError::remediation());
    }
    Ok(())
}

fn validate_authorization_header(access_token: &str) -> Result<(), CredentialError> {
    let length = b"Bearer "
        .len()
        .checked_add(access_token.len())
        .ok_or_else(CredentialError::remediation)?;
    if length == 0
        || !b"Bearer "
            .iter()
            .copied()
            .chain(access_token.as_bytes().iter().copied())
            .all(is_header_value_byte)
    {
        return Err(CredentialError::remediation());
    }
    Ok(())
}

fn validate_header_value(bytes: &[u8]) -> Result<(), CredentialError> {
    if bytes.iter().copied().all(is_header_value_byte) {
        Ok(())
    } else {
        Err(CredentialError::remediation())
    }
}

fn is_header_value_byte(byte: u8) -> bool {
    (32..=126).contains(&byte)
}

#[cfg(test)]
pub(super) mod fake_keychain;
#[cfg(test)]
mod tests;
