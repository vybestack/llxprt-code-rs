use super::*;

pub(super) fn append_round_with_segment_limit(
    dir: &openat::Dir,
    branch: RecordHandle,
    ordinal: u64,
    handle: RecordHandle,
    payload: &[u8],
    segment_limit: u64,
    publish: bool,
) -> Result<RecordLocation, StoreError> {
    validate_staging_bounds(payload.len(), segment_limit)?;
    let head = read_head(dir, branch)?.unwrap_or_else(|| BranchRoundHead::empty(branch));
    if head.frontier.round_count > ordinal {
        return committed_retry(dir, branch, ordinal, handle, payload);
    }
    for pending in head.frontier.round_count..ordinal {
        if lookup_staged_round(dir, branch, pending)?.is_none() {
            return Err(StoreError::Invalid(
                "round ordinals must be staged contiguously".into(),
            ));
        }
    }

    let page_number = ordinal / RoundIndexPage::MAX_ENTRIES as u64;
    let in_page = (ordinal % RoundIndexPage::MAX_ENTRIES as u64) as usize;
    let name = page_name(branch, page_number);
    let page = read_page_if_present(dir, branch, page_number)?;
    if let Some(candidate) = retry_location(
        dir,
        branch,
        ordinal,
        handle,
        payload,
        page.as_ref(),
        in_page,
    )? {
        if publish {
            head.publish_next(dir, candidate)?;
        }
        return Ok(candidate);
    }

    let location = append_payload(
        dir,
        (branch, ordinal, handle),
        payload,
        segment_limit,
        publish,
    )?;

    publish_index_entry(
        dir,
        &name,
        branch,
        page_number,
        page,
        RoundIndexEntry {
            ordinal,
            record: location,
        },
    )?;
    if publish {
        head.publish_next(dir, location)?;
    }
    Ok(location)
}

fn append_payload(
    dir: &openat::Dir,
    (branch, ordinal, handle): (RecordHandle, u64, RecordHandle),
    payload: &[u8],
    segment_limit: u64,
    publish: bool,
) -> Result<RecordLocation, StoreError> {
    let mut writer = PayloadWriter::open(dir, ROUND_PURPOSE)?;
    if payload.len() <= MAX_ROUND_CHUNK_BYTES {
        let (segment, offset) = next_location(
            dir,
            branch,
            ordinal,
            round_frame_len(payload.len()) as u64,
            segment_limit,
        )?;
        write_frame(
            dir,
            &mut writer,
            FrameIdentity {
                branch,
                ordinal,
                handle,
                segment,
                offset,
            },
            (0, 1),
            payload,
            publish,
        )
    } else {
        append_chunked_round(
            dir,
            &mut writer,
            (branch, ordinal, handle),
            payload,
            segment_limit,
            publish,
        )
    }
}

fn validate_staging_bounds(payload_len: usize, segment_limit: u64) -> Result<(), StoreError> {
    if payload_len > MAX_ROUND_VALUE_BYTES {
        return Err(StoreError::Invalid(
            "round payload exceeds its session byte limit".into(),
        ));
    }
    if segment_limit == 0 {
        return Err(StoreError::Invalid(
            "round segment limit must be nonzero".into(),
        ));
    }
    Ok(())
}

fn committed_retry(
    dir: &openat::Dir,
    branch: RecordHandle,
    ordinal: u64,
    handle: RecordHandle,
    payload: &[u8],
) -> Result<RecordLocation, StoreError> {
    let existing = lookup_round(dir, branch, ordinal)?.ok_or_else(|| {
        StoreError::Corrupt("round head count disagrees with its index page".into())
    })?;
    let stored = read_payload_at(dir, branch, ordinal, existing)?;
    if existing.handle == handle && stored == payload {
        return Ok(existing);
    }
    Err(StoreError::Invalid(
        "round ordinal is already committed with different content".into(),
    ))
}

fn publish_index_entry(
    dir: &openat::Dir,
    name: &str,
    branch: RecordHandle,
    page_number: u64,
    page: Option<RoundIndexPage>,
    entry: RoundIndexEntry,
) -> Result<(), StoreError> {
    let mut page = page.unwrap_or_else(|| RoundIndexPage {
        format_version: RoundIndexPage::FORMAT_VERSION,
        branch,
        page_number,
        entries: Vec::new(),
    });
    page.entries.push(entry);
    page.validate()?;
    let page_bytes = serde_json::to_vec(&page)
        .map_err(|error| StoreError::Corrupt(format!("serialize round index page: {error}")))?;
    crate::session::snapshot::round_index::publish_round_index_page(dir, name, &page_bytes)
}

fn retry_location(
    dir: &openat::Dir,
    branch: RecordHandle,
    ordinal: u64,
    handle: RecordHandle,
    payload: &[u8],
    page: Option<&RoundIndexPage>,
    committed_entries: usize,
) -> Result<Option<RecordLocation>, StoreError> {
    match page {
        Some(page) if page.entries.len() == committed_entries => {}
        Some(page) if page.entries.len() == committed_entries + 1 => {
            let candidate = page.entries[committed_entries];
            if candidate.ordinal != ordinal || candidate.record.handle != handle {
                return Err(StoreError::Corrupt(
                    "uncommitted round index page conflicts with the retry".into(),
                ));
            }
            let stored = read_payload_at(dir, branch, ordinal, candidate.record)?;
            if stored != payload {
                return Err(StoreError::Corrupt(
                    "uncommitted round frame conflicts with the retry".into(),
                ));
            }
            return Ok(Some(candidate.record));
        }
        Some(_) => {
            return Err(StoreError::Corrupt(
                "round index page has an impossible entry count".into(),
            ));
        }
        None if committed_entries != 0 => {
            return Err(StoreError::Corrupt(
                "round index page is missing committed entries".into(),
            ));
        }
        None => {}
    }
    Ok(None)
}

fn append_chunked_round(
    dir: &openat::Dir,
    writer: &mut PayloadWriter,
    (branch, ordinal, handle): (RecordHandle, u64, RecordHandle),
    payload: &[u8],
    segment_limit: u64,
    publish: bool,
) -> Result<RecordLocation, StoreError> {
    let chunk_count = payload.len().div_ceil(MAX_ROUND_CHUNK_BYTES);
    let chunk_count_u32 = u32::try_from(chunk_count).expect("bounded round chunk count");
    let mut previous = if ordinal == 0 {
        None
    } else {
        Some(
            lookup_staged_round(dir, branch, ordinal - 1)?.ok_or_else(|| {
                StoreError::Corrupt("previous round is missing from the branch index".into())
            })?,
        )
    };
    let mut chunks = Vec::with_capacity(chunk_count);
    for (chunk_index, chunk) in payload.chunks(MAX_ROUND_CHUNK_BYTES).enumerate() {
        let (segment, offset) =
            next_after_location(previous, round_frame_len(chunk.len()) as u64, segment_limit)?;
        let location = write_frame(
            dir,
            writer,
            FrameIdentity {
                branch,
                ordinal,
                handle,
                segment,
                offset,
            },
            (chunk_index as u32, chunk_count_u32),
            chunk,
            publish,
        )?;
        chunks.push(RoundChunkLocation {
            segment,
            offset,
            frame_len: location.frame_len,
            digest: location.digest,
        });
        previous = Some(location);
    }
    let descriptor = RoundDescriptor {
        format_version: RoundIndexPage::FORMAT_VERSION,
        total_len: payload.len() as u64,
        digest: digest_prefix(payload),
        chunks,
    };
    let descriptor_bytes = serde_json::to_vec(&descriptor)
        .map_err(|error| StoreError::Corrupt(format!("serialize round descriptor: {error}")))?;
    if descriptor_bytes.len() > MAX_ROUND_CHUNK_BYTES {
        return Err(StoreError::Invalid(
            "round chunk descriptor exceeds its frame limit".into(),
        ));
    }
    let (segment, offset) = next_after_location(
        previous,
        round_frame_len(descriptor_bytes.len()) as u64,
        segment_limit,
    )?;
    write_frame(
        dir,
        writer,
        FrameIdentity {
            branch,
            ordinal,
            handle,
            segment,
            offset,
        },
        (DESCRIPTOR_CHUNK_INDEX, chunk_count_u32),
        &descriptor_bytes,
        publish,
    )
}

fn write_frame(
    dir: &openat::Dir,
    writer: &mut PayloadWriter,
    identity: FrameIdentity,
    chunk: (u32, u32),
    payload: &[u8],
    publish: bool,
) -> Result<RecordLocation, StoreError> {
    #[cfg(test)]
    if publish {
        if let Some(location) = exact_unindexed_retry(dir, identity, chunk, payload)? {
            return Ok(location);
        }
    }
    let frame = encode_round_frame(writer, identity, chunk.0, chunk.1, payload)?;
    let location = frame_location(identity.handle, identity.segment, identity.offset, &frame)?;
    append_segment_frame(dir, identity.branch, &location, &frame, publish)?;
    Ok(location)
}

// The direct fixture writer can retry a complete frame left before its index.
// Production repairs unreferenced tails before calling the staging writer.
#[cfg(test)]
fn exact_unindexed_retry(
    dir: &openat::Dir,
    identity: FrameIdentity,
    chunk: (u32, u32),
    payload: &[u8],
) -> Result<Option<RecordLocation>, StoreError> {
    let Some(mut file) = inspect_file(dir, &segment_name(identity.branch, identity.segment))?
    else {
        return Ok(None);
    };
    let len = round_frame_len(payload.len());
    if file
        .metadata()
        .map_err(|error| StoreError::Io(error.to_string()))?
        .len()
        != identity.offset + len as u64
    {
        return Ok(None);
    }
    file.seek(std::io::SeekFrom::Start(identity.offset))
        .map_err(|error| StoreError::Io(error.to_string()))?;
    let mut frame = vec![0; len];
    file.read_exact(&mut frame)
        .map_err(|error| StoreError::Io(error.to_string()))?;
    let location = frame_location(identity.handle, identity.segment, identity.offset, &frame)?;
    let key = PayloadKey::open_existing(dir, ROUND_PURPOSE)?;
    let decoded = decode_round_frame(&key, frame, identity.branch, identity.ordinal, location)?;
    Ok(
        ((decoded.chunk_index, decoded.chunk_count) == chunk && decoded.payload == payload)
            .then_some(location),
    )
}
