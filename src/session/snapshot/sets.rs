use super::*;

pub(super) fn recover_previous(
    dir: &openat::Dir,
    manifest: &Manifest,
    session_id: &str,
    current_error: StoreError,
) -> Result<LoadedStore, StoreError> {
    let Some(previous) = manifest.previous.as_ref() else {
        return Err(current_error);
    };
    let mut loaded = load_retained(dir, manifest, previous, session_id, current_error)?;
    let manifest = initial_manifest(
        dir,
        &loaded.state,
        &loaded.sidecar_frontier,
        loaded.cursor.seq,
        loaded.cursor.digest,
        Some(previous.clone()),
    )?;
    loaded.segment_identity = log::identity(&open_segment(dir, &manifest.current)?)?;
    loaded.manifest = manifest;
    loaded.cursor.offset = 0;
    loaded.cursor.events = 0;
    Ok(loaded)
}

pub(super) fn load_retained(
    dir: &openat::Dir,
    manifest: &Manifest,
    previous: &RecoverySet,
    session_id: &str,
    current_error: StoreError,
) -> Result<LoadedStore, StoreError> {
    let candidate = match load_candidate(dir, manifest, previous, false, Some(session_id)) {
        Ok(candidate) => candidate,
        Err(ReplayError::Candidate(previous_error)) => {
            return Err(combined_recovery_error(current_error, previous_error))
        }
        Err(ReplayError::Sidecar(error)) => {
            return Err(retained_sidecar_error(current_error, error))
        }
    };
    if let Err(error) = recovery::preflight(
        dir,
        &candidate.base,
        &candidate.loaded.sidecar_frontier,
        &candidate.scan,
        None,
        Some(manifest),
        true,
    ) {
        return Err(retained_sidecar_error(current_error, error));
    }
    let check_ledgers = || {
        let retained = &candidate.loaded.sidecar_frontier.ledger;
        if *retained != previous.ledger {
            return Err(StoreError::Corrupt(
                "sealed provider ledger frontier mismatch".into(),
            ));
        }
        let current = &manifest.current.ledger;
        ledger::inspect_frontier(dir, current, current, &[], true)?;
        ledger::audit(
            dir,
            retained,
            &candidate.loaded.sidecar_frontier.root.provider,
        )?;
        Ok(())
    };
    check_ledgers().map_err(|error| retained_sidecar_error(current_error, error))?;
    Ok(candidate.loaded)
}

pub(super) fn retained_sidecar_error(current: StoreError, error: StoreError) -> StoreError {
    match error {
        StoreError::Corrupt(_) => StoreError::Corrupt(format!(
            "current recovery set failed ({current}); retained sidecar validation failed ({error})"
        )),
        error => combined_recovery_error(current, error),
    }
}

pub(super) fn combined_recovery_error(current: StoreError, previous: StoreError) -> StoreError {
    let io = matches!(&current, StoreError::Io(_)) || matches!(&previous, StoreError::Io(_));
    let message = format!(
        "current recovery set failed ({current}); retained recovery set failed ({previous})"
    );
    if io {
        StoreError::Io(message)
    } else {
        StoreError::Corrupt(message)
    }
}

fn seal_current(dir: &openat::Dir, loaded: &LoadedStore) -> Result<RecoverySet, StoreError> {
    let mut sealed = loaded.manifest.current.clone();
    let bytes = read_artifact(
        dir,
        &sealed.segment,
        log::SEGMENT_BYTE_THRESHOLD as usize + MAX_SESSION_BYTES + 4096,
    )?;
    if bytes.len() as u64 != loaded.cursor.offset {
        return Err(StoreError::Corrupt(
            "active session segment length is inconsistent".into(),
        ));
    }
    sealed.last_seq = loaded.cursor.seq;
    sealed.ledger = loaded.sidecar_frontier.ledger.clone();
    sealed.sealed_len = Some(bytes.len() as u64);
    sealed.sealed_digest = Some(log::full_digest(&bytes));
    Ok(sealed)
}

#[cfg(test)]
pub(in crate::session) fn test_initial_manifest(
    dir: &openat::Dir,
    state: &SessionState,
) -> Result<(), StoreError> {
    initial_manifest(
        dir,
        state,
        &crate::session::records::SidecarFrontier::empty(state),
        0,
        [0; 16],
        None,
    )
    .map(|_| ())
}

pub(super) fn initial_manifest(
    dir: &openat::Dir,
    state: &SessionState,
    sidecar_frontier: &crate::session::records::SidecarFrontier,
    seq: u64,
    frame_digest: [u8; 16],
    previous: Option<RecoverySet>,
) -> Result<Manifest, StoreError> {
    if previous.is_none() {
        nonce_reservation::initialize(dir)?;
        ensure_private_subdir(dir, "journal-pages")?;
        sync_dir(dir)?;
    }
    state.validate()?;
    check_logical_write(state)?;
    validate_frontier(state, sidecar_frontier)?;
    let generation = match read_manifest(dir)? {
        Some(value) => value
            .generation
            .checked_add(1)
            .ok_or_else(|| StoreError::Corrupt("manifest generation overflow".into()))?,
        None => 0,
    };
    publish_set(
        dir,
        state,
        sidecar_frontier,
        seq,
        frame_digest,
        previous,
        generation,
    )
}

fn publish_set(
    dir: &openat::Dir,
    state: &SessionState,
    sidecar_frontier: &SidecarFrontier,
    seq: u64,
    frame_digest: [u8; 16],
    previous: Option<RecoverySet>,
    generation: u64,
) -> Result<Manifest, StoreError> {
    let snapshot = format!("snapshot-{generation}-{seq}.json");
    let segment = format!("segment-{generation}-{}.log", seq.saturating_add(1));
    if let Some(installed) = read_manifest(dir)? {
        for set in std::iter::once(&installed.current).chain(installed.previous.iter()) {
            if [&set.segment, &set.snapshot]
                .iter()
                .any(|name| **name == segment || **name == snapshot)
            {
                return Err(StoreError::Corrupt(
                    "new session set aliases an installed artifact".into(),
                ));
            }
        }
    }
    let snapshot_digest =
        write_snapshot(dir, &snapshot, state, sidecar_frontier, seq, frame_digest)?;
    create_empty(dir, &segment)?;
    let current = RecoverySet {
        ledger: sidecar_frontier.ledger.clone(),
        snapshot,
        snapshot_digest,
        base_seq: seq,
        last_seq: seq,
        segment,
        first_seq: seq.saturating_add(1),
        sealed_len: None,
        sealed_digest: None,
    };
    let manifest = Manifest {
        authentication: None,
        format_version: STORE_VERSION,
        generation,
        current,
        previous,
    };
    publish_manifest(dir, &manifest)?;
    Ok(manifest)
}

pub(super) fn rotate(
    dir: &openat::Dir,
    loaded: &LoadedStore,
    state: &SessionState,
    frontier: &mut SidecarFrontier,
) -> Result<Manifest, StoreError> {
    let previous = seal_current(dir, loaded)?;
    let generation = loaded
        .manifest
        .generation
        .checked_add(1)
        .ok_or_else(|| StoreError::Corrupt("manifest generation overflow".into()))?;
    ledger::inspect_frontier(dir, &previous.ledger, &previous.ledger, &[], true)?;
    let expired = provider_turn::index::checkpoint(dir, &mut frontier.root.provider)?;
    let manifest = publish_set(
        dir,
        state,
        frontier,
        loaded.cursor.seq,
        loaded.cursor.digest,
        Some(previous),
        generation,
    )?;
    if !expired.is_empty() {
        let objects = dir.sub_dir("journal-pages").map_err(|_| pages::corrupt())?;
        for extent in expired {
            objects
                .remove_file(pages::name(&extent))
                .map_err(|_| StoreError::Io("remove cleared provider reply".into()))?;
        }
        sync_dir(&objects)?;
    }
    if let Some(old) = &loaded.manifest.previous {
        remove_set(dir, old, &manifest)?;
    }
    Ok(manifest)
}

pub(super) fn compact(dir: &openat::Dir, loaded: &mut LoadedStore) -> Result<(), StoreError> {
    loaded.state.validate()?;
    check_logical_write(&loaded.state)?;
    let mut frontier = loaded.sidecar_frontier.clone();
    let manifest = rotate(dir, loaded, &loaded.state, &mut frontier)?;
    *loaded = finish_current(
        dir,
        load_candidate(
            dir,
            &manifest,
            &manifest.current,
            true,
            Some(&loaded.state.session_id),
        )
        .map_err(ReplayError::into_store)?,
    )?;
    Ok(())
}

pub(super) struct ScannedCandidate {
    pub(super) loaded: LoadedStore,
    pub(super) base: SidecarFrontier,
    pub(super) scan: ReplayScan,
    pub(super) segment: std::fs::File,
}

#[cfg(test)]
pub(super) fn load_set(
    dir: &openat::Dir,
    manifest: &Manifest,
    set: &RecoverySet,
    active: bool,
) -> Result<LoadedStore, StoreError> {
    let candidate =
        load_candidate(dir, manifest, set, active, None).map_err(ReplayError::into_store)?;
    if active {
        finish_current(dir, candidate)
    } else {
        Ok(candidate.loaded)
    }
}

pub(super) fn finish_current(
    dir: &openat::Dir,
    mut candidate: ScannedCandidate,
) -> Result<LoadedStore, StoreError> {
    let loaded = &mut candidate.loaded;
    let plan = recovery::preflight(
        dir,
        &candidate.base,
        &loaded.sidecar_frontier,
        &candidate.scan,
        Some((&loaded.manifest.current.segment, loaded.segment_identity)),
        Some(&loaded.manifest),
        false,
    )?;
    if plan.needs_durability_confirmation() {
        let mut active = ActiveReplay {
            dir,
            manifest: &loaded.manifest,
            segment: &mut candidate.segment,
            identity: loaded.segment_identity,
        };
        active.confirm_replay_durability(
            &candidate.base,
            &candidate.scan,
            &loaded.sidecar_frontier,
            &plan,
            || {
                let (state, _, cursor) = read_snapshot_base(
                    dir,
                    &loaded.manifest.current,
                    Some(&loaded.state.session_id),
                )?;
                Ok((state, cursor))
            },
        )?;
    }
    loaded.repaired_tail = plan.apply(dir)?;
    Ok(candidate.loaded)
}

pub(super) fn load_candidate(
    dir: &openat::Dir,
    manifest: &Manifest,
    set: &RecoverySet,
    active: bool,
    session_id: Option<&str>,
) -> Result<ScannedCandidate, ReplayError> {
    if manifest.format_version != STORE_VERSION || set.base_seq != set.last_seq && active {
        return Err(
            StoreError::Corrupt("unsupported or inconsistent session manifest".into()).into(),
        );
    }
    let (mut state, base, base_cursor) = read_snapshot_base(dir, set, session_id)?;
    if base.ledger.generation != set.ledger.generation || (active && base.ledger != set.ledger) {
        return Err(ReplayError::Sidecar(StoreError::Corrupt(
            "snapshot ledger checkpoint disagrees with session manifest".into(),
        )));
    }
    let mut sidecar_frontier = base.clone();
    let mut segment = open_segment(dir, set)?;
    if let (Some(length), Some(digest)) = (set.sealed_len, set.sealed_digest.as_ref()) {
        let bytes = read_artifact(
            dir,
            &set.segment,
            log::SEGMENT_BYTE_THRESHOLD as usize + MAX_SESSION_BYTES + 4096,
        )?;
        if bytes.len() as u64 != length || log::full_digest(&bytes) != *digest {
            return Err(
                StoreError::Corrupt("sealed session segment digest mismatch".into()).into(),
            );
        }
    } else if !active {
        return Err(StoreError::Corrupt("retained session segment is not sealed".into()).into());
    }
    let identity = log::identity(&segment)?;
    let scan = log::scan(
        dir,
        &mut segment,
        &mut state,
        &mut sidecar_frontier,
        base_cursor,
        active,
    )?;
    validate_frontier(&state, &sidecar_frontier)?;
    let cursor = scan.cursor;
    if !active && cursor.seq != set.last_seq {
        return Err(
            StoreError::Corrupt("retained session segment sequence mismatch".into()).into(),
        );
    }
    Ok(ScannedCandidate {
        loaded: LoadedStore {
            manifest: manifest.clone(),
            state,
            cursor,
            ledger_identity: ledger::identity(dir, &sidecar_frontier.ledger)?,
            sidecar_frontier,
            segment_identity: identity,
            repaired_tail: false,
        },
        base,
        scan,
        segment,
    })
}

pub(super) struct ActiveReplay<'a> {
    pub(super) dir: &'a openat::Dir,
    pub(super) manifest: &'a Manifest,
    pub(super) segment: &'a mut std::fs::File,
    pub(super) identity: (u64, u64),
}

impl ActiveReplay<'_> {
    pub(super) fn confirm_replay_durability(
        &mut self,
        base: &SidecarFrontier,
        scan: &ReplayScan,
        proved: &SidecarFrontier,
        plan: &recovery::RepairPlan<'_>,
        trusted_base: impl FnOnce() -> Result<(SessionState, ReplayCursor), StoreError>,
    ) -> Result<(), StoreError> {
        let observed = recovery::FileEvidence {
            identity: self.identity,
            len: scan.observed_len,
        };
        self.check_active(&observed)?;
        log::sync_for_recovery(self.segment)?;
        self.check_active(&observed)?;

        let (mut state, cursor) = trusted_base()?;
        let mut confirmed = base.clone();
        let rescanned = log::scan(
            self.dir,
            self.segment,
            &mut state,
            &mut confirmed,
            cursor,
            true,
        )
        .map_err(ReplayError::into_store)?;
        validate_frontier(&state, &confirmed)?;
        if &rescanned != scan || &confirmed != proved {
            return Err(StoreError::Corrupt(
                "session replay changed during recovery sync".into(),
            ));
        }
        let checked = recovery::preflight(
            self.dir,
            base,
            &confirmed,
            &rescanned,
            Some((&self.manifest.current.segment, self.identity)),
            Some(self.manifest),
            false,
        )?;
        if &checked != plan {
            return Err(StoreError::Corrupt(
                "session repair plan changed during recovery sync".into(),
            ));
        }
        self.check_active(&observed)
    }

    fn check_active(&self, observed: &recovery::FileEvidence) -> Result<(), StoreError> {
        if read_manifest(self.dir)?.as_ref() != Some(self.manifest) {
            return Err(StoreError::Corrupt(
                "session manifest changed during recovery sync".into(),
            ));
        }
        observed.open_checked(self.dir, &self.manifest.current.segment, libc::O_RDONLY)?;
        if recovery::FileEvidence::read(self.segment)? != *observed {
            return Err(StoreError::Io(
                "active session segment changed during recovery sync".into(),
            ));
        }
        Ok(())
    }
}
