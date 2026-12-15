//! Format 12 request prefixes: one neutral request per independently authenticated
//! record, in immutable packs, under an authenticated ordered index.
//!
//! The vault no longer holds prefix data. A saved prefix is a head (branch, epoch, record
//! count, array length, tail digest) over a chain of records that follow each other by
//! digest. Appends seal only new records; a checkpoint reuses the unchanged leading run.
//! [`PinnedPrefix`] selects one exact head and its open pack handles, and
//! [`PrefixCursor`] reads it a record at a time, authenticating each record before it
//! yields any part of it.
//!
//! Memory bound of one cursor, regardless of prefix length: at most 32 MiB of encoded
//! record plaintext and one 64 KiB frame while a record is assembled, and a decode
//! budget of 64 MiB for the request and the parser, which is released before the next
//! record is read. That is 96 MiB plus 64 KiB. The decode budget is an estimate made
//! before allocation (encoded bytes plus a fixed cost per JSON value), not a measurement
//! of the parser.

mod cursor;
mod frame;
mod index;
mod meta;
mod publish;
mod store;

pub(crate) use cursor::PinnedPrefix;
#[cfg(test)]
pub(crate) use cursor::PrefixTail;
#[cfg(test)]
pub(crate) use frame::RECORD_JSON_MAX;
pub(crate) use meta::{Head, PrefixProof};
pub(crate) use publish::{PrefixWrite, Reuse, StageTarget};
pub(crate) use store::PrefixStore;

use serdes_ai::core::ModelRequest;

use crate::request_source::RequestSource;
use crate::session::StoreError;

/// Decoded history an adapter that still needs a vector may collect, including the
/// vector's own capacity.
pub(crate) const COLLECT_BUDGET: usize = 128 << 20;

/// Collects a pinned prefix into a vector. The charge is each record's encoded length
/// plus the slot it occupies, an estimate made before any record is read.
pub(crate) fn collect_bounded(
    pinned: &PinnedPrefix,
    budget: usize,
) -> Result<Vec<ModelRequest>, StoreError> {
    let mut charge = 0usize;
    for index in 0..pinned.len() {
        charge = charge
            .saturating_add(pinned.record_len(index) as usize)
            .saturating_add(std::mem::size_of::<ModelRequest>());
    }
    if charge > budget {
        return Err(StoreError::Invalid(format!(
            "request history needs about {charge} bytes, over the {budget} byte collection bound"
        )));
    }
    let mut requests = Vec::with_capacity(pinned.len());
    let mut cursor = pinned.records();
    while cursor.advance()? {
        requests.push(cursor.take_current());
    }
    Ok(requests)
}

#[cfg(test)]
mod tests;
