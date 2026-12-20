//! The ordered index of sealed records: fixed 112-byte rows sorted by record digest.

use super::frame::{Digest, RECORD_JSON_MAX, ZERO};
use crate::session::StoreError;

pub(super) const ROW_LEN: usize = 112;
/// Distinct reachable records one generation can hold.
pub(crate) const DISTINCT_RECORDS_MAX: usize = 65_536;
pub(super) const INDEX_FILE_MAX: usize = DISTINCT_RECORDS_MAX * ROW_LEN;

/// Where one record lives and what it follows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Row {
    pub digest: Digest,
    pub predecessor: Digest,
    /// Handle of the branch that sealed the record; its full ID is in the dictionary.
    pub branch: [u8; 16],
    pub epoch: u64,
    pub index: u64,
    pub pack: u32,
    pub offset: u64,
    pub json_len: u32,
}

impl Row {
    fn encode(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.digest);
        out.extend_from_slice(&self.predecessor);
        out.extend_from_slice(&self.branch);
        out.extend_from_slice(&self.epoch.to_le_bytes());
        out.extend_from_slice(&self.index.to_le_bytes());
        out.extend_from_slice(&self.pack.to_le_bytes());
        out.extend_from_slice(&self.offset.to_le_bytes());
        out.extend_from_slice(&self.json_len.to_le_bytes());
    }

    fn decode(bytes: &[u8]) -> Self {
        let take = |from: usize, len: usize| &bytes[from..from + len];
        Self {
            digest: take(0, 32).try_into().expect("row digest"),
            predecessor: take(32, 32).try_into().expect("row predecessor"),
            branch: take(64, 16).try_into().expect("row branch"),
            epoch: u64::from_le_bytes(take(80, 8).try_into().expect("row epoch")),
            index: u64::from_le_bytes(take(88, 8).try_into().expect("row index")),
            pack: u32::from_le_bytes(take(96, 4).try_into().expect("row pack")),
            offset: u64::from_le_bytes(take(100, 8).try_into().expect("row offset")),
            json_len: u32::from_le_bytes(take(108, 4).try_into().expect("row length")),
        }
    }
}

/// Rows must already be sorted by digest.
pub(super) fn encode_index(rows: &[&Row]) -> Vec<u8> {
    let mut out = Vec::with_capacity(rows.len() * ROW_LEN);
    for row in rows {
        row.encode(&mut out);
    }
    out
}

pub(super) fn decode_index(bytes: &[u8]) -> Result<Vec<Row>, StoreError> {
    let corrupt = |message: &str| StoreError::Corrupt(format!("request prefix index {message}"));
    if !bytes.len().is_multiple_of(ROW_LEN) || bytes.len() > INDEX_FILE_MAX {
        return Err(corrupt(
            "length is not a whole number of rows within the cap",
        ));
    }
    let rows: Vec<Row> = bytes
        .as_chunks::<ROW_LEN>()
        .0
        .iter()
        .map(|row| Row::decode(row))
        .collect();
    for (at, row) in rows.iter().enumerate() {
        if row.digest == ZERO || row.json_len == 0 || row.json_len as usize > RECORD_JSON_MAX {
            return Err(corrupt("has a row with an invalid digest or length"));
        }
        if at > 0 && rows[at - 1].digest >= row.digest {
            return Err(corrupt("rows are not strictly ordered by digest"));
        }
    }
    Ok(rows)
}
