use super::{parse_credential, Clock, CodexCredential, CredentialError, CredentialSource};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

/// Clients share items but record their own operations, including external updates.
#[derive(Default)]
pub(crate) struct FakeKeychain {
    items: Arc<Mutex<BTreeMap<String, Vec<u8>>>>,
    reads: Mutex<Vec<String>>,
    writes: AtomicUsize,
}

impl FakeKeychain {
    pub(crate) fn other_client(&self) -> Self {
        Self {
            items: self.items.clone(),
            ..Self::default()
        }
    }

    pub(crate) fn write(&self, bucket: &str, value: &serde_json::Value) {
        let bytes = serde_json::to_vec(value).unwrap();
        self.items.lock().unwrap().insert(bucket.to_owned(), bytes);
        self.writes.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn assert_no_writes(&self) {
        assert_eq!(self.writes.load(Ordering::Relaxed), 0);
    }

    pub(crate) fn reads(&self) -> Vec<String> {
        self.reads.lock().unwrap().clone()
    }
}

impl CredentialSource for FakeKeychain {
    fn load(&self, bucket: &str, clock: &dyn Clock) -> Result<CodexCredential, CredentialError> {
        self.reads.lock().unwrap().push(bucket.to_owned());
        let items = self.items.lock().unwrap();
        let bytes = items.get(bucket).ok_or(CredentialError::Unavailable)?;
        parse_credential(bytes, clock)
    }
}
