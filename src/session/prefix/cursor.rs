//! A pinned view of one saved prefix and the fallible cursor that reads it.
//!
//! The view holds the exact head, its ordered index rows and open pack handles, so later
//! publication, rename or unlink cannot change what it reads. The cursor authenticates
//! each record before it yields any part of it.

use std::collections::HashMap;
use std::sync::Arc;

use serdes_ai::core::ModelRequest;

use super::frame::{read_record, DecodeBudget, Digest, Scratch, FRAME_PAYLOAD, RECORD_JSON_MAX};
use super::index::Row;
use super::meta::Head;
use super::store::PackFile;
use crate::request_source::RequestSource;
use crate::session::payload_crypto::PayloadKey;
use crate::session::StoreError;

/// The expected persisted record count and the digest of the last record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(not(test), allow(dead_code))] // read by the streaming send in the next change
pub(crate) struct PrefixTail {
    pub count: u64,
    pub digest: Digest,
}

struct Pinned {
    session: String,
    key: Arc<PayloadKey>,
    head: Head,
    tail: Digest,
    rows: Vec<Row>,
    packs: HashMap<u32, Arc<PackFile>>,
    dictionary: HashMap<[u8; 16], String>,
}

/// An exact saved prefix: branch, epoch and tail. Cheap to clone and safe to send to a
/// worker; every clone reads the same records.
#[derive(Clone)]
pub(crate) struct PinnedPrefix {
    inner: Arc<Pinned>,
}

impl std::fmt::Debug for PinnedPrefix {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PinnedPrefix")
            .field("epoch", &self.inner.head.epoch)
            .field("records", &self.inner.rows.len())
            .finish()
    }
}

impl PinnedPrefix {
    pub(super) fn new(
        session: String,
        key: Arc<PayloadKey>,
        head: Head,
        rows: Vec<Row>,
        packs: HashMap<u32, Arc<PackFile>>,
        dictionary: HashMap<[u8; 16], String>,
    ) -> Self {
        let tail = rows.last().map_or([0; 32], |row| row.digest);
        Self {
            inner: Arc::new(Pinned {
                session,
                key,
                head,
                tail,
                rows,
                packs,
                dictionary,
            }),
        }
    }

    #[cfg_attr(not(test), allow(dead_code))] // read by the streaming send in the next change
    pub(crate) fn epoch(&self) -> u64 {
        self.inner.head.epoch
    }

    /// Records the view holds.
    pub(crate) fn len(&self) -> usize {
        self.inner.rows.len()
    }

    #[cfg_attr(not(test), allow(dead_code))] // read by the streaming send in the next change
    pub(crate) fn is_empty(&self) -> bool {
        self.inner.rows.is_empty()
    }

    /// Length of the JSON array that encodes the records.
    #[cfg_attr(not(test), allow(dead_code))] // read by the streaming send in the next change
    pub(crate) fn array_len(&self) -> u64 {
        self.inner.head.array_len
    }

    #[cfg_attr(not(test), allow(dead_code))] // read by the streaming send in the next change
    pub(crate) fn tail(&self) -> PrefixTail {
        PrefixTail {
            count: self.inner.rows.len() as u64,
            digest: self.inner.tail,
        }
    }

    pub(crate) fn head(&self) -> &Head {
        &self.inner.head
    }

    /// Encoded length of record `index`.
    pub(crate) fn record_len(&self, index: usize) -> u32 {
        self.inner.rows[index].json_len
    }

    /// Digest of record `index`, which names the chain through it.
    pub(crate) fn digest_at(&self, index: usize) -> Digest {
        self.inner.rows[index].digest
    }

    /// Array length of the first `count` records.
    pub(crate) fn array_len_of(&self, count: usize) -> u64 {
        if count == 0 {
            return 2;
        }
        let json: u64 = self.inner.rows[..count]
            .iter()
            .map(|row| u64::from(row.json_len))
            .sum();
        2 + json + count as u64 - 1
    }

    /// A new cursor at index zero of this same view.
    pub(crate) fn records(&self) -> PrefixCursor {
        PrefixCursor {
            pinned: self.clone(),
            next: 0,
            scratch: Scratch::default(),
            record: Vec::new(),
            current: None,
            failed: false,
        }
    }
}

/// Forward cursor over a pinned prefix. A record is authenticated before it is yielded.
/// Any failure poisons the cursor: it never skips a bad record.
pub(crate) struct PrefixCursor {
    pinned: PinnedPrefix,
    next: usize,
    scratch: Scratch,
    record: Vec<u8>,
    current: Option<ModelRequest>,
    failed: bool,
}

impl PrefixCursor {
    fn read_next(&mut self) -> Result<bool, StoreError> {
        if self.failed {
            return Err(StoreError::Corrupt(
                "request prefix cursor already failed".into(),
            ));
        }
        self.current = None;
        let pinned = Arc::clone(&self.pinned.inner);
        let Some(row) = pinned.rows.get(self.next) else {
            return Ok(false);
        };
        let result =
            (|| {
                let pack = pinned.packs.get(&row.pack).ok_or_else(|| {
                    StoreError::Corrupt("request prefix pack is not pinned".into())
                })?;
                let origin = pinned.dictionary.get(&row.branch).ok_or_else(|| {
                    StoreError::Corrupt("request prefix branch is not pinned".into())
                })?;
                self.record.clear();
                self.record.reserve_exact(row.json_len as usize);
                read_record(
                    &mut self.scratch,
                    &pack.file,
                    &pinned.key,
                    &pinned.session,
                    origin,
                    row,
                    Some(&mut self.record),
                )?;
                if self.next + 1 == pinned.rows.len() && row.digest != pinned.tail {
                    return Err(StoreError::Corrupt(
                        "request prefix ends at a record other than its signed tail".into(),
                    ));
                }
                Ok(())
            })();
        if let Err(error) = result {
            self.failed = true;
            self.record = Vec::new();
            return Err(error);
        }
        self.next += 1;
        Ok(true)
    }

    fn release_buffer(&mut self) {
        if self.record.capacity() > 4 * FRAME_PAYLOAD {
            self.record = Vec::new();
        } else {
            self.record.clear();
        }
    }

    /// Authenticates the next record and lends its exact JSON bytes until the next call.
    pub(crate) fn next_raw(&mut self) -> Result<Option<&[u8]>, StoreError> {
        if !self.read_next()? {
            return Ok(None);
        }
        Ok(Some(&self.record))
    }

    /// The next decoded request, `Ok(None)` at the verified end.
    #[cfg_attr(not(test), allow(dead_code))] // read by the streaming send in the next change
    pub(crate) fn next_record(&mut self) -> Result<Option<&ModelRequest>, StoreError> {
        self.next_request()
    }
}

impl RequestSource for PrefixCursor {
    fn advance(&mut self) -> Result<bool, StoreError> {
        if !self.read_next()? {
            return Ok(false);
        }
        let decoded = (|| {
            let mut budget = DecodeBudget::default();
            budget.scan(&self.record);
            budget.check()?;
            debug_assert!(self.record.len() <= RECORD_JSON_MAX);
            serde_json::from_slice::<ModelRequest>(&self.record)
                .map_err(|error| StoreError::Corrupt(format!("request prefix record: {error}")))
        })();
        // The encoded buffer and frame scratch are released before the request is lent.
        self.release_buffer();
        match decoded {
            Ok(request) => {
                self.current = Some(request);
                Ok(true)
            }
            Err(error) => {
                self.failed = true;
                Err(error)
            }
        }
    }

    fn current(&self) -> &ModelRequest {
        self.current.as_ref().expect("a request is current")
    }
}

impl PrefixCursor {
    /// Moves the current request out of the cursor.
    pub(crate) fn take_current(&mut self) -> ModelRequest {
        self.current.take().expect("a request is current")
    }
}
