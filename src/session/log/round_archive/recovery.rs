use super::*;
use std::fmt::Write as _;

#[derive(Default)]
pub(in crate::session) struct BranchArtifacts {
    head: bool,
    pages: Vec<u64>,
    segments: Vec<u32>,
}

pub(in crate::session) fn stage_artifacts(
    dir: &openat::Dir,
    branch: RecordHandle,
    end: &RoundFrontier,
) -> Result<BranchArtifacts, StoreError> {
    let mut artifacts = BranchArtifacts {
        head: inspect_file(dir, &head_name(branch))?.is_some(),
        ..Default::default()
    };
    let mut number = end.round_count.div_ceil(RoundIndexPage::MAX_ENTRIES as u64);
    while inspect_file(dir, &page_name(branch, number))?.is_some() {
        artifacts.pages.push(number);
        number = number.checked_add(1).ok_or_else(pages::corrupt)?;
    }
    let mut number = match end.last_location {
        Some(last) => last.segment.checked_add(1).ok_or_else(pages::corrupt)?,
        None => 0,
    };
    while inspect_file(dir, &segment_name(branch, number))?.is_some() {
        artifacts.segments.push(number);
        number = number.checked_add(1).ok_or_else(pages::corrupt)?;
    }
    Ok(artifacts)
}

#[derive(Default, PartialEq, Eq)]
pub(in crate::session) struct BranchRepair {
    page: Option<(String, FileEvidence, Vec<u8>)>,
    pages_to_remove: Vec<(String, FileEvidence)>,
    tail: Option<Truncation>,
    segments_to_remove: Vec<(String, FileEvidence)>,
    head: Option<Box<BranchRoundHead>>,
}

pub(in crate::session) struct BranchInspection<'a> {
    dir: &'a openat::Dir,
    retained: bool,
    explicit: bool,
    name: String,
    bytes: Vec<u8>,
}

impl<'a> BranchInspection<'a> {
    pub(in crate::session) fn new(dir: &'a openat::Dir, retained: bool) -> Self {
        Self {
            dir,
            retained,
            explicit: false,
            name: String::new(),
            bytes: Vec::new(),
        }
    }

    pub(in crate::session) fn verify_snapshot(
        &mut self,
        rows: &[records::BranchFrontier],
    ) -> Result<(), StoreError> {
        self.explicit = true;
        let mut repairs = Vec::new();
        for row in rows {
            let artifacts = stage_artifacts(self.dir, row.branch, &row.rounds)?;
            let (_, repair) =
                self.inspect_branch(row.branch, &row.rounds, &row.rounds, &[], artifacts)?;
            if let Some(repair) = repair {
                repairs.push(repair);
            }
        }
        for repair in repairs {
            reconcile_branch(self.dir, repair)?;
        }
        Ok(())
    }

    fn set_name(&mut self, branch: RecordHandle, artifact: ArchiveArtifact) {
        self.name.clear();
        write!(self.name, "{}", artifact.name(branch)).expect("format into a string");
    }

    fn read(&mut self) -> Result<bool, StoreError> {
        crate::session::snapshot::round_index::read_index_artifact_into(
            self.dir,
            &self.name,
            &mut self.bytes,
        )
    }

    pub(in crate::session) fn inspect_branch(
        &mut self,
        branch: RecordHandle,
        base: &RoundFrontier,
        proved: &RoundFrontier,
        boundaries: &[&RoundFrontier],
        artifacts: BranchArtifacts,
    ) -> Result<(bool, Option<BranchRepair>), StoreError> {
        let dir = self.dir;
        let retained = self.retained;
        let installed = self.inspect_head(branch, base, proved, boundaries, artifacts.head)?;
        let count = installed.frontier.round_count;
        let advance = count != proved.round_count;
        let mut probe = RoundProbe::default();
        let mut files = ProbeFiles {
            dir,
            branch,
            name: &mut self.name,
        };
        let covered = files.update(&mut probe, &RoundFrontier::default(), proved)?;
        let audit = retained || advance || (self.explicit && probe != installed.probe);
        if audit {
            audit_branch(dir, branch, proved)?;
        }
        if !covered {
            return Err(files.missing());
        }
        let mut repair = BranchRepair::default();
        if !retained && audit {
            repair.head = Some(Box::new(BranchRoundHead {
                frontier: proved.clone(),
                probe,
                ..installed
            }));
        }
        let page_size = RoundIndexPage::MAX_ENTRIES as u64;
        let page_count = proved.round_count.div_ceil(page_size);
        if let Some(last) = proved.last_location {
            self.inspect_last_round(branch, proved.round_count - 1, last, &mut repair)?;
        }
        if !retained {
            for number in artifacts.pages.into_iter().filter(|&n| n >= page_count) {
                let name = page_name(branch, number);
                let evidence = required_evidence(dir, &name)?;
                repair.pages_to_remove.push((name, evidence));
            }
            for number in artifacts
                .segments
                .into_iter()
                .filter(|&n| proved.last_location.is_none_or(|last| n > last.segment))
            {
                let name = segment_name(branch, number);
                let evidence = required_evidence(dir, &name)?;
                repair.segments_to_remove.push((name, evidence));
            }
        }
        repair
            .pages_to_remove
            .sort_unstable_by(|a, b| a.0.cmp(&b.0));
        repair
            .segments_to_remove
            .sort_unstable_by(|a, b| a.0.cmp(&b.0));
        let has_repair = repair.head.is_some()
            || repair.page.is_some()
            || repair.tail.is_some()
            || !repair.pages_to_remove.is_empty()
            || !repair.segments_to_remove.is_empty();
        Ok((advance, has_repair.then_some(repair)))
    }

    fn inspect_head(
        &mut self,
        branch: RecordHandle,
        base: &RoundFrontier,
        proved: &RoundFrontier,
        boundaries: &[&RoundFrontier],
        has_head: bool,
    ) -> Result<BranchRoundHead, StoreError> {
        let installed = if has_head {
            self.set_name(branch, ArchiveArtifact::Head);
            if !self.read()? {
                return Err(StoreError::Corrupt(
                    "installed round head disappeared".into(),
                ));
            }
            decode_head(&self.bytes, branch)?
        } else {
            BranchRoundHead::empty(branch)
        };
        let count = installed.frontier.round_count;
        if count < base.round_count
            || count > proved.round_count
            || (self.retained && count != proved.round_count)
        {
            return Err(StoreError::Corrupt(
                "published round head is outside the allowed replay frontier".into(),
            ));
        }
        let boundary = if count == base.round_count {
            base
        } else {
            let i = usize::try_from(count - base.round_count - 1).ok();
            i.and_then(|i| boundaries.get(i)).copied().ok_or_else(|| {
                StoreError::Corrupt("published round head is not at a proved boundary".into())
            })?
        };
        if &installed.frontier != boundary {
            return Err(StoreError::Corrupt(
                "published round head digest or location disagrees with replay".into(),
            ));
        }
        Ok(installed)
    }

    fn inspect_last_round(
        &mut self,
        branch: RecordHandle,
        ordinal: u64,
        last: RecordLocation,
        repair: &mut BranchRepair,
    ) -> Result<(), StoreError> {
        let number = ordinal / RoundIndexPage::MAX_ENTRIES as u64;
        let in_page = (ordinal % RoundIndexPage::MAX_ENTRIES as u64) as usize;
        self.set_name(branch, ArchiveArtifact::Page(number));
        if !self.read()? {
            return Err(StoreError::Corrupt(
                "last committed round page is missing".into(),
            ));
        }
        let page: RoundIndexPage<InlinePageEntries> = serde_json::from_slice(&self.bytes)
            .map_err(|_| StoreError::Corrupt("round index page is invalid".into()))?;
        validate_page_identity(&page, branch, number)?;
        let entries = page.entries.as_ref();
        if !entries.get(in_page).is_some_and(|entry| {
            entry.ordinal == ordinal
                && entry.record == last
                && last.handle == round_handle(branch, ordinal)
        }) {
            return Err(StoreError::Corrupt(
                "last committed round location disagrees with its index".into(),
            ));
        }
        if !self.retained && entries.len() > in_page + 1 {
            let evidence = required_evidence(self.dir, &self.name)?;
            let bytes = serde_json::to_vec(&RoundIndexPage {
                format_version: page.format_version,
                branch: page.branch,
                page_number: page.page_number,
                entries: &entries[..=in_page],
            })
            .map_err(|e| StoreError::Corrupt(format!("encode checked round page: {e}")))?;
            repair.page = Some((self.name.clone(), evidence, bytes));
        }
        self.set_name(branch, ArchiveArtifact::Segment(last.segment));
        let observed = required_evidence(self.dir, &self.name)?;
        let end = last
            .offset
            .checked_add(u64::from(last.frame_len))
            .ok_or_else(|| StoreError::Corrupt("round segment offset overflow".into()))?;
        if observed.len < end {
            return Err(StoreError::Corrupt(
                "committed round segment is shorter than its index".into(),
            ));
        }
        if !self.retained && observed.len > end {
            repair.tail = Some(Truncation {
                name: self.name.clone(),
                observed,
                end,
            });
        }
        Ok(())
    }
}

struct InlinePageEntries {
    entries: [RoundIndexEntry; RoundIndexPage::MAX_ENTRIES],
    len: usize,
}

impl AsRef<[RoundIndexEntry]> for InlinePageEntries {
    fn as_ref(&self) -> &[RoundIndexEntry] {
        &self.entries[..self.len]
    }
}

impl<'de> Deserialize<'de> for InlinePageEntries {
    fn deserialize<D: serde::Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        struct EntriesVisitor;

        impl<'de> serde::de::Visitor<'de> for EntriesVisitor {
            type Value = InlinePageEntries;

            fn expecting(&self, fmt: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                fmt.write_str("a bounded sequence of round index entries")
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                const EMPTY_ENTRY: RoundIndexEntry = RoundIndexEntry {
                    ordinal: 0,
                    record: RecordLocation {
                        handle: RecordHandle([0; 16]),
                        segment: 0,
                        offset: 0,
                        frame_len: 0,
                        digest: [0; 16],
                    },
                };
                let mut page = InlinePageEntries {
                    entries: [EMPTY_ENTRY; RoundIndexPage::MAX_ENTRIES],
                    len: 0,
                };
                while let Some(entry) = seq.next_element()? {
                    let slot = page
                        .entries
                        .get_mut(page.len)
                        .ok_or_else(|| serde::de::Error::invalid_length(page.len + 1, &self))?;
                    *slot = entry;
                    page.len += 1;
                }
                Ok(page)
            }
        }
        de.deserialize_seq(EntriesVisitor)
    }
}

fn required_evidence(dir: &openat::Dir, name: &str) -> Result<FileEvidence, StoreError> {
    let file = inspect_file(dir, name)?
        .ok_or_else(|| StoreError::Corrupt(format!("round artifact {name} is missing")))?;
    FileEvidence::read(&file)
}

pub(in crate::session) fn audit_branch(
    dir: &openat::Dir,
    branch: RecordHandle,
    proved: &RoundFrontier,
) -> Result<(), StoreError> {
    let mut audited = RoundFrontier::default();
    let page_size = RoundIndexPage::MAX_ENTRIES as u64;
    for number in 0..proved.round_count.div_ceil(page_size) {
        let remaining = proved.round_count - audited.round_count;
        let page = read_page(dir, branch, number, remaining.min(page_size) as usize)?;
        for entry in page.entries {
            let ordinal = audited.round_count;
            if entry.ordinal != ordinal || entry.record.handle != round_handle(branch, ordinal) {
                return Err(StoreError::Corrupt(
                    "committed round index identity disagrees with its ordinal".into(),
                ));
            }
            read_payload_at(dir, branch, ordinal, entry.record)?;
            crate::session::records::advance_round_frontier(branch, &mut audited, entry.record)?;
        }
    }
    if &audited != proved {
        return Err(StoreError::Corrupt(
            "audited round archive disagrees with its proved frontier".into(),
        ));
    }
    Ok(())
}

pub(in crate::session) fn reconcile_branch(
    dir: &openat::Dir,
    repair: BranchRepair,
) -> Result<(), StoreError> {
    let tail_changed = repair.page.is_some() || repair.tail.is_some();
    if let Some((name, evidence, bytes)) = repair.page {
        let _file = evidence.open_checked(dir, &name, libc::O_RDONLY)?;
        crate::session::snapshot::round_index::publish_round_index_page(dir, &name, &bytes)?;
    }
    for (name, evidence) in repair.pages_to_remove {
        let _file = evidence.open_checked(dir, &name, libc::O_RDONLY)?;
        unlink_artifact(dir, &name)?;
    }
    if let Some(tail) = repair.tail {
        tail.apply(dir)?;
    }
    for (name, evidence) in repair.segments_to_remove {
        let _file = evidence.open_checked(dir, &name, libc::O_RDONLY)?;
        unlink_artifact(dir, &name)?;
    }
    if let Some(mut head) = repair.head {
        let mut files = ProbeFiles {
            dir,
            branch: head.branch,
            name: &mut String::new(),
        };
        if tail_changed && !files.refresh_tail(&mut head.probe, &head.frontier)? {
            return Err(files.missing());
        }
        publish_head(dir, &head)?;
    }
    Ok(())
}

fn unlink_artifact(dir: &openat::Dir, name: &str) -> Result<bool, StoreError> {
    let parent = dir
        .open_file(".")
        .map_err(|_| StoreError::Io("open round archive directory failed".into()))?;
    let name = std::ffi::CString::new(name)
        .map_err(|_| StoreError::Corrupt("round archive name contains NUL".into()))?;
    let result =
        unsafe { libc::unlinkat(std::os::fd::AsRawFd::as_raw_fd(&parent), name.as_ptr(), 0) };
    if result == 0 {
        sync_parent(dir)?;
        return Ok(true);
    }
    let error = std::io::Error::last_os_error();
    if error.kind() == std::io::ErrorKind::NotFound {
        Ok(false)
    } else {
        Err(StoreError::Io(
            "remove unreferenced round artifact failed".into(),
        ))
    }
}

pub(super) fn sync_parent(dir: &openat::Dir) -> Result<(), StoreError> {
    let parent = dir
        .open_file(".")
        .map_err(|_| StoreError::InstalledDurabilityUnknown)?;
    if unsafe { libc::fsync(std::os::fd::AsRawFd::as_raw_fd(&parent)) } != 0 {
        return Err(StoreError::InstalledDurabilityUnknown);
    }
    Ok(())
}
