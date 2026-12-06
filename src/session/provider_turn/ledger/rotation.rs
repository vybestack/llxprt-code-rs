use super::*;

pub(in crate::session) fn inspect_obsolete(
    dir: &openat::Dir,
    current: u64,
    previous: Option<u64>,
) -> Result<Vec<(String, FileEvidence)>, StoreError> {
    let mut obsolete = Vec::new();
    for entry in dir
        .list_dir(".")
        .map_err(|e| StoreError::Io(format!("list provider ledger generations: {e}")))?
    {
        let entry =
            entry.map_err(|e| StoreError::Io(format!("list provider ledger artifact: {e}")))?;
        let Some(name) = entry.file_name().to_str() else {
            continue;
        };
        let artifact = name
            .strip_prefix('.')
            .and_then(|name| name.strip_suffix(".manifest.tmp"));
        let generation = if matches!(
            name,
            LOG_NAME | MANIFEST_NAME | ".provider-turn-ledger.manifest.tmp"
        ) {
            0
        } else {
            let Some((hex, suffix)) = (if let Some(artifact) = artifact {
                artifact
                    .strip_prefix("provider-turn-ledger-")
                    .map(|hex| (hex, "manifest"))
            } else {
                name.strip_prefix("provider-turn-ledger-")
                    .and_then(|rest| rest.split_once('.'))
            }) else {
                continue;
            };
            if !matches!(suffix, "log" | "manifest")
                || hex.len() != 16
                || !hex
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            {
                continue;
            }
            let generation = u64::from_str_radix(hex, 16).expect("validated generation");
            if generation == 0 {
                continue;
            }
            generation
        };
        if generation != current && Some(generation) != previous {
            if let Some(file) = inspect_file(dir, name)? {
                obsolete.push((name.to_owned(), FileEvidence::read(&file)?));
            }
        }
    }
    obsolete.sort_unstable_by(|left, right| left.0.cmp(&right.0));
    Ok(obsolete)
}

pub(in crate::session) fn remove_obsolete(
    dir: &openat::Dir,
    obsolete: Vec<(String, FileEvidence)>,
) -> Result<(), StoreError> {
    if obsolete.is_empty() {
        return Ok(());
    }
    // Recovery may have observed a manifest rename whose directory sync failed.
    sync_parent(dir)?;
    for (name, observed) in obsolete {
        observed.open_checked(dir, &name, libc::O_RDONLY)?;
        dir.remove_file(&name).map_err(|e| {
            StoreError::Io(format!("remove obsolete provider ledger artifact: {e}"))
        })?;
    }
    sync_parent(dir)
}

pub(super) fn is_base_position(generation: u64, offset: u64) -> bool {
    generation != 0 && offset == 0
}

pub(in crate::session) fn audit(dir: &openat::Dir, generation: u64) -> Result<(), StoreError> {
    replay_from(
        dir,
        generation,
        ReplayCursor::default(),
        &mut Vec::new(),
        &mut super::super::apply_ledger_entry,
    )?;
    Ok(())
}

pub(in crate::session) fn stage_generation(
    dir: &openat::Dir,
    from: &LedgerFrontier,
    generation: u64,
) -> Result<LedgerFrontier, StoreError> {
    let mut turns = Vec::new();
    let cursor = replay_from(
        dir,
        from.generation,
        ReplayCursor::default(),
        &mut turns,
        &mut super::super::apply_ledger_entry,
    )?;
    if (cursor.offset, cursor.sequence, cursor.previous)
        != (from.end_offset, from.sequence, from.head_digest)
    {
        return Err(StoreError::Corrupt(
            "provider ledger changed before rotation".into(),
        ));
    }
    let name = log_name(generation);
    let mut file = open_regular_at(
        dir,
        &name,
        libc::O_RDWR | libc::O_CREAT | libc::O_EXCL,
        0o600,
    )
    .map_err(|e| StoreError::Io(format!("create provider ledger generation: {e}")))?;
    fchmod(std::os::fd::AsRawFd::as_raw_fd(&file), 0o600)?;
    let sequence = from.sequence.max(1);
    let (frame_len, digest) = write_base(&mut file, sequence, &turns)
        .map_err(|e| StoreError::Io(format!("stage provider ledger base: {e}")))?;
    let frontier = LedgerFrontier {
        generation,
        sequence,
        end_offset: u64::from(frame_len),
        head_digest: digest,
        head_frame_len: frame_len,
    };
    // Publishing the head also syncs both names before the session manifest can refer to them.
    publish_manifest(
        dir,
        &LedgerManifest {
            generation,
            format_version: LEDGER_FORMAT,
            sequence,
            committed_offset: frontier.end_offset,
            digest,
            transaction_id: None,
            lease_id: None,
        },
    )?;
    Ok(frontier)
}

fn write_base(
    file: &mut std::fs::File,
    sequence: u64,
    turns: &[TurnRecord],
) -> std::io::Result<(u32, [u8; DIGEST_LEN])> {
    file.seek(std::io::SeekFrom::Start(HEADER_LEN as u64))?;
    let mut writer = BufWriter::new(&mut *file);
    serde_json::to_writer(&mut writer, turns)?;
    writer.flush()?;
    drop(writer);
    let body_end = file.stream_position()?;
    let frame_len = u32::try_from(body_end + DIGEST_LEN as u64).map_err(|_| {
        std::io::Error::other("provider ledger base exceeds its frame length bound")
    })?;
    let payload_len = frame_len - (HEADER_LEN + DIGEST_LEN) as u32;
    let mut header = [0; HEADER_LEN];
    header[..8].copy_from_slice(LEDGER_MAGIC);
    header[8..12].copy_from_slice(&LEDGER_FORMAT.to_le_bytes());
    header[12..16].copy_from_slice(&payload_len.to_le_bytes());
    header[16..24].copy_from_slice(&sequence.to_le_bytes());
    file.seek(std::io::SeekFrom::Start(0))?;
    file.write_all(&header)?;
    let digest = digest_base(file, &header, u64::from(payload_len))?;
    file.write_all(&digest)?;
    file.sync_all()?;
    Ok((frame_len, digest))
}

pub(super) fn read_base(
    file: &mut std::fs::File,
    header: &[u8; HEADER_LEN],
    payload_len: u64,
) -> Result<(Vec<TurnRecord>, [u8; DIGEST_LEN]), StoreError> {
    if header[24..56] != [0; 32] {
        return Err(StoreError::Corrupt(
            "provider ledger base has transaction or lease IDs".into(),
        ));
    }
    let payload_start = HEADER_LEN as u64;
    let digest = (|| {
        let digest = digest_base(file, header, payload_len)?;
        let mut trailer = [0; DIGEST_LEN];
        file.read_exact(&mut trailer)?;
        Ok::<_, std::io::Error>((digest, trailer))
    })()
    .map_err(|e| {
        if e.kind() == ErrorKind::UnexpectedEof {
            StoreError::Corrupt("provider ledger base is torn".into())
        } else {
            StoreError::Io(format!("read provider ledger base: {e}"))
        }
    })?;
    if digest.0 != digest.1 {
        return Err(StoreError::Corrupt(
            "provider ledger base digest mismatch".into(),
        ));
    }
    file.seek(std::io::SeekFrom::Start(payload_start))
        .map_err(|e| StoreError::Io(format!("seek provider ledger base: {e}")))?;
    let reader = BufReader::new((&mut *file).take(payload_len));
    let turns: Vec<TurnRecord> = serde_json::from_reader(reader)
        .map_err(|e| StoreError::Corrupt(format!("invalid provider ledger base: {e}")))?;
    gateway::validate_records(&turns)
        .map_err(|e| StoreError::Corrupt(format!("invalid provider ledger base: {e}")))?;
    if turns
        .iter()
        .any(|turn| turn.intent.identity.is_empty() || turn.intent.identity.len() > 256)
    {
        return Err(StoreError::Corrupt(
            "provider ledger base identity is invalid".into(),
        ));
    }
    Ok((turns, digest.0))
}

fn digest_base(
    file: &mut std::fs::File,
    header: &[u8; HEADER_LEN],
    mut remaining: u64,
) -> std::io::Result<[u8; DIGEST_LEN]> {
    let mut hash = Sha256::new();
    hash.update(header);
    let mut buffer = [0; 8192];
    while remaining != 0 {
        let n = remaining.min(buffer.len() as u64) as usize;
        file.read_exact(&mut buffer[..n])?;
        hash.update(&buffer[..n]);
        remaining -= n as u64;
    }
    Ok(hash.finalize()[..DIGEST_LEN]
        .try_into()
        .expect("fixed digest prefix"))
}
