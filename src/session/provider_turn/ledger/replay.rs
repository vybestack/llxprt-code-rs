use super::*;

/// Replay validated committed entries in order without retaining the ledger.
/// Position just after a validated ledger prefix: the next frame must start at
/// `offset`, carry sequence `sequence + 1` and chain from `previous`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ReplayCursor {
    pub(crate) generation: u64,
    pub(crate) offset: u64,
    pub(crate) sequence: u64,
    pub(crate) previous: [u8; DIGEST_LEN],
    pub(crate) file_identity: Option<(u64, u64)>,
}

#[cfg(test)]
pub(crate) fn replay(
    dir: &openat::Dir,
    mut visit: impl FnMut(&LedgerEntry) -> Result<(), StoreError>,
) -> Result<u64, StoreError> {
    replay_from(
        dir,
        0,
        ReplayCursor::default(),
        &mut Vec::new(),
        &mut |_, entry| visit(entry),
    )
    .map(|cursor| cursor.sequence)
}

/// Replays committed frames after `from`, which must be a cursor this function
/// returned earlier for the same ledger (or the default for a full replay).
/// The ledger is append-only and hash-chained, so the frames before `from`
/// are already validated; the chain check on the first new frame and the
/// manifest check at the end bind the new tail to that prefix.
pub(crate) fn replay_from(
    dir: &openat::Dir,
    generation: u64,
    from: ReplayCursor,
    turns: &mut Vec<TurnRecord>,
    visit: &mut impl FnMut(&mut Vec<TurnRecord>, &LedgerEntry) -> Result<(), StoreError>,
) -> Result<ReplayCursor, StoreError> {
    let cursor_matches_generation =
        from == ReplayCursor::default() || from.generation == generation;
    debug_assert!(cursor_matches_generation);
    let Some(manifest) = read_manifest(dir, generation)? else {
        if generation != 0 || from != ReplayCursor::default() {
            return Err(StoreError::Corrupt(
                "provider ledger manifest disappeared".into(),
            ));
        }
        return Ok(from);
    };
    let mut file = open_log(dir, generation, libc::O_RDONLY)?;
    let metadata = file
        .metadata()
        .map_err(|_| StoreError::Io("inspect provider ledger failed".into()))?;
    use std::os::unix::fs::MetadataExt as _;
    let identity = (metadata.dev(), metadata.ino());
    if let Some(cursor) = resume_cursor(&manifest, from, identity, metadata.len())? {
        return Ok(cursor);
    }
    replay_tail(&mut file, &manifest, from, identity, turns, visit)
}

fn resume_cursor(
    manifest: &LedgerManifest,
    from: ReplayCursor,
    identity: (u64, u64),
    length: u64,
) -> Result<Option<ReplayCursor>, StoreError> {
    if manifest.committed_offset == from.offset {
        if manifest.sequence != from.sequence || manifest.digest != from.previous {
            return Err(StoreError::Corrupt(
                "provider ledger manifest cursor is inconsistent".into(),
            ));
        }
        if from.file_identity.is_some_and(|cached| cached != identity) {
            return Err(StoreError::Corrupt(
                "provider ledger file identity changed".into(),
            ));
        }
        let mut cursor = from;
        cursor.file_identity = Some(identity);
        if length < manifest.committed_offset {
            return Err(StoreError::Corrupt(
                "provider ledger is shorter than its manifest".into(),
            ));
        }
        return Ok(Some(cursor));
    }
    if from
        .file_identity
        .is_some_and(|previous| previous != identity)
    {
        return Err(StoreError::Corrupt(
            "provider ledger file identity changed".into(),
        ));
    }
    if length < manifest.committed_offset {
        return Err(StoreError::Corrupt(
            "provider ledger is shorter than its manifest".into(),
        ));
    }
    if manifest.committed_offset < from.offset {
        return Err(StoreError::Corrupt(
            "provider ledger moved behind a replayed position".into(),
        ));
    }
    Ok(None)
}

fn replay_tail(
    file: &mut std::fs::File,
    manifest: &LedgerManifest,
    from: ReplayCursor,
    identity: (u64, u64),
    turns: &mut Vec<TurnRecord>,
    visit: &mut impl FnMut(&mut Vec<TurnRecord>, &LedgerEntry) -> Result<(), StoreError>,
) -> Result<ReplayCursor, StoreError> {
    let generation = manifest.generation;
    let mut offset = from.offset;
    let mut sequence = from.sequence;
    let mut previous = from.previous;
    let mut last_ids = (None, None);
    while offset < manifest.committed_offset {
        let header = read_replay_header(file, generation, offset, sequence, previous)?;
        let is_base = is_base_position(generation, offset);
        let next_sequence = u64_at(&header, 16);
        let payload_len = u32_at(&header, 12) as usize;
        if !is_base && payload_len > MAX_PAYLOAD {
            return Err(StoreError::Corrupt(
                "provider ledger frame exceeds its byte cap".into(),
            ));
        }
        let frame_len = HEADER_LEN
            .checked_add(payload_len)
            .and_then(|size| size.checked_add(DIGEST_LEN))
            .ok_or_else(|| StoreError::Corrupt("provider ledger frame length overflow".into()))?;
        let end = offset
            .checked_add(frame_len as u64)
            .ok_or_else(|| StoreError::Corrupt("provider ledger offset overflow".into()))?;
        if end > manifest.committed_offset {
            return Err(StoreError::Corrupt(
                "manifest commits a partial provider ledger frame".into(),
            ));
        }
        if is_base {
            let (base, digest) = read_base(file, &header, payload_len as u64)?;
            *turns = base;
            sequence = next_sequence;
            offset = end;
            previous = digest;
            continue;
        }
        let (entry, digest) = read_transition(file, &header, payload_len, frame_len)?;
        visit(turns, &entry)?;
        last_ids = (Some(entry.transaction_id), Some(entry.lease_id));
        sequence = next_sequence;
        offset = end;
        previous = digest;
    }
    if offset != manifest.committed_offset
        || sequence != manifest.sequence
        || previous != manifest.digest
        || (manifest.transaction_id, manifest.lease_id) != last_ids
    {
        return Err(StoreError::Corrupt(
            "provider ledger manifest cursor is inconsistent".into(),
        ));
    }
    Ok(ReplayCursor {
        generation,
        offset,
        sequence,
        previous,
        file_identity: Some(identity),
    })
}

fn read_replay_header(
    file: &mut std::fs::File,
    generation: u64,
    offset: u64,
    sequence: u64,
    previous: [u8; DIGEST_LEN],
) -> Result<[u8; HEADER_LEN], StoreError> {
    let mut header = [0u8; HEADER_LEN];
    file.seek(std::io::SeekFrom::Start(offset))
        .map_err(|_| StoreError::Io("seek provider ledger failed".into()))?;
    file.read_exact(&mut header)
        .map_err(|_| StoreError::Corrupt("committed provider ledger header is torn".into()))?;
    let is_base = is_base_position(generation, offset);
    let next_sequence = u64_at(&header, 16);
    if &header[..8] != LEDGER_MAGIC
        || u32_at(&header, 8) != LEDGER_FORMAT
        || (is_base && next_sequence == 0)
        || (!is_base && sequence.checked_add(1) != Some(next_sequence))
        || header[56..72] != previous
    {
        return Err(StoreError::Corrupt(
            "provider ledger frame header is invalid".into(),
        ));
    }
    Ok(header)
}

fn read_transition(
    file: &mut std::fs::File,
    header: &[u8; HEADER_LEN],
    payload_len: usize,
    frame_len: usize,
) -> Result<(LedgerEntry, [u8; DIGEST_LEN]), StoreError> {
    let mut frame = vec![0u8; frame_len];
    frame[..HEADER_LEN].copy_from_slice(header);
    file.read_exact(&mut frame[HEADER_LEN..])
        .map_err(|_| StoreError::Corrupt("committed provider ledger frame is torn".into()))?;
    let digest_at = HEADER_LEN + payload_len;
    let digest = digest_prefix(&frame[..digest_at]);
    if frame[digest_at..] != digest {
        return Err(StoreError::Corrupt(
            "provider ledger digest mismatch".into(),
        ));
    }
    let entry: LedgerEntry = serde_json::from_slice(&frame[HEADER_LEN..digest_at])
        .map_err(|_| StoreError::Corrupt("provider ledger payload is invalid".into()))?;
    entry
        .validate()
        .map_err(|_| StoreError::Corrupt("provider ledger identity is invalid".into()))?;
    if header[24..40] != entry.transaction_id.0 || header[40..56] != entry.lease_id.0 {
        return Err(StoreError::Corrupt(
            "provider ledger transaction or lease ID mismatch".into(),
        ));
    }
    Ok((entry, digest))
}
