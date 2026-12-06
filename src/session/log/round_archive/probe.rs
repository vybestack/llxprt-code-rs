use super::{ArchiveArtifact, RecordHandle, RoundFrontier, RoundIndexPage, StoreError};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::fmt::Write as _;
use std::io::ErrorKind;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct RoundProbe {
    sealed_page_stat_digest: [u8; 16],
    sealed_segment_stat_digest: [u8; 16],
    tail_page_stamp: Option<FileStamp>,
    tail_segment_stamp: Option<FileStamp>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct FileStamp {
    dev: u64,
    ino: u64,
    len: u64,
    mtime_sec: i64,
    mtime_nsec: i64,
    ctime_sec: i64,
    ctime_nsec: i64,
}

fn device_number(value: libc::dev_t) -> u64 {
    #[cfg(target_os = "macos")]
    let value = i64::from(value) as u64;
    unsigned_stamp(value)
}

fn unsigned_stamp(value: impl Into<u64>) -> u64 {
    value.into()
}

fn signed_stamp(value: impl Into<i64>) -> i64 {
    value.into()
}

impl FileStamp {
    fn read(dir: &openat::Dir, name: &str) -> Result<Option<Self>, StoreError> {
        let metadata = match dir.metadata(name) {
            Ok(metadata) if metadata.is_file() => metadata,
            Ok(_) => {
                return Err(StoreError::Corrupt(format!(
                    "{name} is not a regular round artifact"
                )))
            }
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(StoreError::Io(format!("stat {name}: {error}"))),
        };
        let stat = metadata.stat();
        Ok(Some(Self {
            dev: device_number(stat.st_dev),
            ino: unsigned_stamp(stat.st_ino),
            len: metadata.len(),
            mtime_sec: signed_stamp(stat.st_mtime),
            mtime_nsec: signed_stamp(stat.st_mtime_nsec),
            ctime_sec: signed_stamp(stat.st_ctime),
            ctime_nsec: signed_stamp(stat.st_ctime_nsec),
        }))
    }

    fn fold(self, digest: &mut [u8; 16], domain: &[u8], branch: RecordHandle, number: u64) {
        let mut hash = Sha256::new();
        hash.update(domain);
        hash.update(*digest);
        hash.update(branch.0);
        hash.update(number.to_le_bytes());
        hash.update(self.dev.to_le_bytes());
        hash.update(self.ino.to_le_bytes());
        hash.update(self.len.to_le_bytes());
        hash.update(self.mtime_sec.to_le_bytes());
        hash.update(self.mtime_nsec.to_le_bytes());
        hash.update(self.ctime_sec.to_le_bytes());
        hash.update(self.ctime_nsec.to_le_bytes());
        digest.copy_from_slice(&hash.finalize()[..16]);
    }
}

pub(super) struct ProbeFiles<'a> {
    pub(super) dir: &'a openat::Dir,
    pub(super) branch: RecordHandle,
    pub(super) name: &'a mut String,
}

impl ProbeFiles<'_> {
    fn stamp(&mut self, artifact: ArchiveArtifact) -> Result<Option<FileStamp>, StoreError> {
        self.name.clear();
        write!(self.name, "{}", artifact.name(self.branch)).expect("format into a string");
        FileStamp::read(self.dir, self.name)
    }

    pub(super) fn missing(&self) -> StoreError {
        StoreError::Corrupt(format!("round artifact {} is missing", self.name))
    }

    pub(super) fn update(
        &mut self,
        probe: &mut RoundProbe,
        previous: &RoundFrontier,
        end: &RoundFrontier,
    ) -> Result<bool, StoreError> {
        let Some(last) = end.last_location else {
            return Ok(true);
        };
        let last_page = page_at_end(end);
        let first_page = previous.last_location.map_or(0, |_| page_at_end(previous));
        let first_segment = previous
            .last_location
            .map_or(0, |location| location.segment);
        for number in first_page..last_page {
            let Some(stamp) = self.stamp(ArchiveArtifact::Page(number))? else {
                return Ok(false);
            };
            stamp.fold(
                &mut probe.sealed_page_stat_digest,
                b"llxprt-round-page-stat-v1",
                self.branch,
                number,
            );
        }
        for number in first_segment..last.segment {
            let Some(stamp) = self.stamp(ArchiveArtifact::Segment(number))? else {
                return Ok(false);
            };
            stamp.fold(
                &mut probe.sealed_segment_stat_digest,
                b"llxprt-round-segment-stat-v1",
                self.branch,
                u64::from(number),
            );
        }
        self.refresh_tail(probe, end)
    }

    pub(super) fn refresh_tail(
        &mut self,
        probe: &mut RoundProbe,
        end: &RoundFrontier,
    ) -> Result<bool, StoreError> {
        let Some(last) = end.last_location else {
            return Ok(true);
        };
        let Some(page) = self.stamp(ArchiveArtifact::Page(page_at_end(end)))? else {
            return Ok(false);
        };
        let Some(segment) = self.stamp(ArchiveArtifact::Segment(last.segment))? else {
            return Ok(false);
        };
        probe.tail_page_stamp = Some(page);
        probe.tail_segment_stamp = Some(segment);
        Ok(true)
    }
}

fn page_at_end(frontier: &RoundFrontier) -> u64 {
    (frontier.round_count - 1) / RoundIndexPage::MAX_ENTRIES as u64
}
