//! Read-only sidecar preflight and application of checked recovery actions.
use super::*;
use crate::session::log::{round_archive, ReplayScan, SidecarAdvance};
use crate::session::provider_turn::ledger;
use crate::session::records::{RoundFrontier, SidecarFrontier};
use std::collections::HashMap;
use std::fs::File;
use std::os::unix::fs::MetadataExt as _;

pub(in crate::session) fn inspect_file(
    dir: &openat::Dir,
    name: &str,
) -> Result<Option<File>, StoreError> {
    match open_regular_at(dir, name, libc::O_RDONLY, 0) {
        Ok(file) => Ok(Some(file)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error)
            if error.kind() == ErrorKind::InvalidInput
                || error.raw_os_error() == Some(libc::ELOOP) =>
        {
            Err(StoreError::Corrupt(format!(
                "{name} is not a regular recovery artifact"
            )))
        }
        Err(error) => Err(StoreError::Io(format!(
            "open {name} for inspection: {error}"
        ))),
    }
}

#[derive(PartialEq, Eq)]
pub(in crate::session) struct FileEvidence {
    pub(super) identity: (u64, u64),
    pub len: u64,
}

impl FileEvidence {
    pub fn read(file: &File) -> Result<Self, StoreError> {
        let metadata = file
            .metadata()
            .map_err(|e| StoreError::Io(format!("inspect recovery artifact: {e}")))?;
        Ok(Self {
            identity: (metadata.dev(), metadata.ino()),
            len: metadata.len(),
        })
    }

    pub fn open_checked(
        &self,
        dir: &openat::Dir,
        name: &str,
        flags: libc::c_int,
    ) -> Result<File, StoreError> {
        let file = open_regular_at(dir, name, flags, 0)
            .map_err(|e| StoreError::Io(format!("reopen {name} for recovery: {e}")))?;
        if Self::read(&file)? != *self {
            return Err(StoreError::Io(format!(
                "{name} changed after recovery preflight"
            )));
        }
        Ok(file)
    }
}

#[derive(PartialEq, Eq)]
pub(in crate::session) struct Truncation {
    pub name: String,
    pub observed: FileEvidence,
    pub end: u64,
}

impl Truncation {
    pub fn apply(self, dir: &openat::Dir) -> Result<(), StoreError> {
        let file = self.observed.open_checked(dir, &self.name, libc::O_RDWR)?;
        file.set_len(self.end)
            .and_then(|()| file.sync_all())
            .map_err(|e| StoreError::Io(format!("truncate and sync {}: {e}", self.name)))
    }
}

#[derive(PartialEq, Eq)]
enum Publication<'a> {
    Round(round_archive::BranchRepair),
    Ledger(&'a records::LedgerFrontier, &'a ledger::LedgerReference),
}

#[derive(PartialEq, Eq)]
pub(super) struct RepairPlan<'a> {
    short_tail: Option<Truncation>,
    publications: Vec<(log::ReplayCursor, Publication<'a>)>,
    branches: Vec<round_archive::BranchRepair>,
    ledger_tail: Option<Truncation>,
}

impl RepairPlan<'_> {
    pub(super) fn needs_durability_confirmation(&self) -> bool {
        !self.publications.is_empty()
    }

    pub(super) fn apply(self, dir: &openat::Dir) -> Result<bool, StoreError> {
        let repaired_tail = self.short_tail.is_some();
        if let Some(tail) = self.short_tail {
            let file = tail.observed.open_checked(dir, &tail.name, libc::O_RDWR)?;
            log::repair_tail(&file, tail.end)?;
        }
        for (_, publication) in self.publications {
            match publication {
                Publication::Round(repair) => round_archive::reconcile_branch(dir, repair)?,
                Publication::Ledger(end, reference) => {
                    ledger::publish_recovered_end(dir, end, reference)?
                }
            }
        }
        for branch in self.branches {
            round_archive::reconcile_branch(dir, branch)?;
        }
        ledger::reconcile_tail(dir, self.ledger_tail)?;
        Ok(repaired_tail)
    }
}

pub(super) fn preflight<'a>(
    dir: &openat::Dir,
    base: &SidecarFrontier,
    proved: &SidecarFrontier,
    scan: &'a ReplayScan,
    active: Option<(&str, (u64, u64))>,
    _manifest: Option<&Manifest>,
    retained: bool,
) -> Result<RepairPlan<'a>, StoreError> {
    let boundaries = ReplayBoundaries::collect(scan);
    let (installed_ledger, ledger_tail) = ledger::inspect_frontier(
        dir,
        &base.ledger,
        &proved.ledger,
        &boundaries.ledger,
        retained,
    )?;
    for (after, reference) in &boundaries.ledger {
        if after.sequence > installed_ledger {
            ledger::read_reference(dir, reference)?;
        }
    }
    let (branches, publish_round) =
        inspect_rounds(dir, base, proved, &boundaries.rounds, retained)?;
    let publications = pending_publications(scan, installed_ledger, publish_round);
    let short_tail = if let (Some(end), Some((name, identity))) = (scan.short_tail_at, active) {
        let file = inspect_file(dir, name)?
            .ok_or_else(|| StoreError::Io("active session segment disappeared".into()))?;
        let observed = FileEvidence::read(&file)?;
        if observed.identity != identity || observed.len != scan.observed_len {
            return Err(StoreError::Io(
                "active session segment changed after scan".into(),
            ));
        }
        Some(Truncation {
            name: name.into(),
            observed,
            end,
        })
    } else {
        None
    };
    Ok(RepairPlan {
        short_tail,
        publications,
        branches,
        ledger_tail,
    })
}

#[derive(Default)]
struct ReplayBoundaries<'a> {
    ledger: Vec<(&'a LedgerFrontier, &'a ledger::LedgerReference)>,
    rounds: HashMap<records::RecordHandle, Vec<&'a RoundFrontier>>,
}

impl<'a> ReplayBoundaries<'a> {
    fn collect(scan: &'a ReplayScan) -> Self {
        let mut boundaries = Self::default();
        for frame in &scan.frames {
            for advance in &frame.advances {
                match advance {
                    SidecarAdvance::Ledger {
                        before,
                        after,
                        reference,
                    } => {
                        debug_assert_eq!(before.sequence + 1, after.sequence);
                        boundaries.ledger.push((after, reference));
                    }
                    SidecarAdvance::Round {
                        before,
                        after,
                        reference,
                    } => {
                        debug_assert_eq!(before.round_count + 1, after.round_count);
                        boundaries
                            .rounds
                            .entry(reference.branch)
                            .or_default()
                            .push(after);
                    }
                }
            }
        }
        boundaries
    }
}

type RoundPublications = HashMap<(records::RecordHandle, u64), round_archive::BranchRepair>;

fn inspect_rounds(
    dir: &openat::Dir,
    base: &SidecarFrontier,
    proved: &SidecarFrontier,
    round_boundaries: &HashMap<records::RecordHandle, Vec<&RoundFrontier>>,
    retained: bool,
) -> Result<(Vec<round_archive::BranchRepair>, RoundPublications), StoreError> {
    let mut branches = Vec::new();
    let mut publish_round = HashMap::new();
    let Some(bytes) = read_optional(dir, STAGE, 1024)? else {
        if !round_boundaries.is_empty() {
            return Err(pages::corrupt());
        }
        return Ok((branches, publish_round));
    };
    let (id, tag): (String, pages::Id) =
        serde_json::from_slice(&bytes).map_err(|_| pages::corrupt())?;
    if !keyed_digest::constant_time_eq(&tag, &pages::authenticate(dir, STAGE.as_bytes(), &id)?) {
        return Err(pages::corrupt());
    }
    let branch = round_archive::branch_handle(&id);
    let end = proved.root.rounds(dir, &id)?;
    let bounds = round_boundaries.get(&branch).map_or(&[][..], Vec::as_slice);
    let floor = if bounds.is_empty() {
        end.clone()
    } else {
        base.root.rounds(dir, &id)?
    };
    let mut inspection = round_archive::BranchInspection::new(dir, retained);
    let artifacts = round_archive::stage_artifacts(dir, branch, &end)?;
    let (advance, repair) = inspection.inspect_branch(branch, &floor, &end, bounds, artifacts)?;
    if let Some(repair) = repair {
        if advance {
            publish_round.insert((branch, end.round_count), repair);
        } else {
            branches.push(repair);
        }
    }
    Ok((branches, publish_round))
}

fn pending_publications(
    scan: &ReplayScan,
    installed_ledger: u64,
    mut publish_round: RoundPublications,
) -> Vec<(log::ReplayCursor, Publication<'_>)> {
    let mut publications = Vec::new();
    for frame in &scan.frames {
        for advance in &frame.advances {
            let publication = match advance {
                SidecarAdvance::Ledger {
                    reference, after, ..
                } if after.sequence > installed_ledger => Publication::Ledger(after, reference),
                SidecarAdvance::Round {
                    reference, after, ..
                } => {
                    let Some(repair) = publish_round.remove(&(reference.branch, after.round_count))
                    else {
                        continue;
                    };
                    Publication::Round(repair)
                }
                _ => continue,
            };
            publications.push((frame.end, publication));
        }
    }
    publications
}

const STAGE: &str = "journal-round-stage.json";
pub(super) fn mark_round_stage(dir: &openat::Dir, id: &str) -> Result<(), StoreError> {
    let tag = pages::authenticate(dir, STAGE.as_bytes(), &id)?;
    write_temp_rename(dir, ".round-stage.tmp", STAGE, &pages::encode(&(id, tag))?)
}
