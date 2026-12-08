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
    let (frame_len, digest) = base::write_base(dir, &mut file, generation, sequence, &turns)?;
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

mod base;
pub(in crate::session::provider_turn::ledger) use base::{read_base, verify_base};
