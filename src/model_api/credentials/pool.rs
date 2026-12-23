use super::{Clock, CodexCredential, CredentialError, CredentialSource};
use crate::profile::{validate_bucket_name, OAuthPolicy};

/// Snapshot the ordered names, not the credentials. Only read a bucket when binding it.
pub(crate) struct CredentialPool<'a> {
    source: &'a dyn CredentialSource,
    pub(super) buckets: Vec<String>,
    implicit: bool,
}

impl<'a> CredentialPool<'a> {
    pub(crate) fn resolve(
        source: &'a dyn CredentialSource,
        policy: Option<&OAuthPolicy>,
    ) -> Result<Self, CredentialError> {
        if let Some(policy) = policy {
            source.validate_policy(policy)?;
        }
        let buckets = match policy {
            None => vec!["default".to_owned()],
            Some(OAuthPolicy::Buckets(names)) => names.clone(),
            Some(OAuthPolicy::All) => listed_buckets(source.list_accounts()?),
        };
        if buckets.is_empty() {
            return Err(CredentialError::EmptyPool);
        }
        Ok(Self {
            source,
            buckets,
            implicit: policy.is_none(),
        })
    }

    pub(crate) fn into_names(self) -> Vec<String> {
        self.buckets
    }

    fn load(&self, index: usize, clock: &dyn Clock) -> Result<CodexCredential, CredentialError> {
        self.source.load(&self.buckets[index], clock)
    }

    pub(crate) fn first_usable(
        &self,
        clock: &dyn Clock,
    ) -> Result<(&str, CodexCredential), CredentialError> {
        for (index, bucket) in self.buckets.iter().enumerate() {
            match self.load(index, clock) {
                Ok(credential) => return Ok((bucket, credential)),
                Err(CredentialError::Unavailable | CredentialError::Expired) if !self.implicit => {
                    continue
                }
                // With a single bucket the refresh failure itself is the useful error.
                Err(CredentialError::RefreshFailed(_)) if self.buckets.len() > 1 => continue,
                Err(error) => return Err(error),
            }
        }
        Err(CredentialError::Exhausted(self.buckets.clone()))
    }
}

fn listed_buckets(accounts: Vec<String>) -> Vec<String> {
    let mut names: Vec<_> = accounts
        .iter()
        .filter_map(|account| account.strip_prefix("codex:"))
        .filter(|name| validate_bucket_name(name).is_ok())
        .map(str::to_owned)
        .collect();
    names.sort_unstable_by(|a, b| (a != "default", a).cmp(&(b != "default", b)));
    names.dedup();
    names
}
