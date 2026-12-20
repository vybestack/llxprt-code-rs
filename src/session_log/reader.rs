use super::{format::*, LogError, LogFile};
use std::{fs::File, os::unix::fs::FileExt};

#[derive(Debug, PartialEq, Eq)]
pub struct Record {
    pub offset: Offset,
    pub kind: RecordKind,
    pub back: Option<Offset>,
    pub body: Vec<u8>,
}

pub(super) fn read<const N: usize>(file: &File, pos: u64) -> Result<[u8; N], LogError> {
    let mut buf = [0; N];
    file.read_exact_at(&mut buf, pos)?;
    Ok(buf)
}

impl LogFile {
    pub(super) fn read_metadata<const N: usize>(&self, pos: u64) -> Result<[u8; N], LogError> {
        let bytes = read(&self.file, pos)?;
        self.count(|io| io.metadata_read_bytes += N as u64);
        Ok(bytes)
    }
    /// Verify this record against its physical predecessor, regardless of the logical link.
    pub fn read_at(&self, offset: Offset) -> Result<Record, LogError> {
        self.read_record(offset, None).map(|(record, _)| record)
    }

    pub fn last(&self) -> Result<Option<Record>, LogError> {
        self.tail(self.file.metadata()?.len())
            .map(|tail| tail.map(|(record, _)| record))
    }

    pub(super) fn tail(&self, end: u64) -> Result<Option<(Record, [u8; TAG_SIZE])>, LogError> {
        if end == Offset::FIRST.get() {
            return Ok(None);
        }
        self.read_record(self.frame_start(end)?, Some(end))
            .map(Some)
    }

    pub(super) fn frame_start(&self, end: u64) -> Result<Offset, LogError> {
        if end < Offset::FIRST.get() + OVERHEAD as u64 {
            return Err(LogError::Length);
        }
        let len = trailer_len(self.read_metadata(end - TRAILER_SIZE as u64)?)?;
        let start = end
            .checked_sub((len + OVERHEAD) as u64)
            .ok_or(LogError::Length)?;
        Offset::new(start)
    }

    pub(super) fn read_record(
        &self,
        offset: Offset,
        expected_end: Option<u64>,
    ) -> Result<(Record, [u8; TAG_SIZE]), LogError> {
        let pos = offset.get();
        let header = RecordHeader::decode(self.read_metadata(pos)?)?;
        let end = pos + header.frame_len() as u64;
        if end > i64::MAX as u64 || expected_end.is_some_and(|e| e != end) {
            return Err(LogError::Length);
        }
        let trailer_pos = end - TRAILER_SIZE as u64;
        if trailer_len(self.read_metadata(trailer_pos)?)? != header.body_len() {
            return Err(LogError::Length);
        }
        self.authenticate(offset, header)
    }

    pub(super) fn authenticate(
        &self,
        offset: Offset,
        header: RecordHeader,
    ) -> Result<(Record, [u8; TAG_SIZE]), LogError> {
        let pos = offset.get();
        let previous = if offset == Offset::FIRST {
            [0; TAG_SIZE]
        } else {
            if pos < Offset::FIRST.get() + OVERHEAD as u64 {
                return Err(LogError::Offset);
            }
            self.read_metadata(pos - (TRAILER_SIZE + TAG_SIZE) as u64)?
        };
        self.decrypt_record(offset, header, previous)
    }

    pub(super) fn sequential(
        &self,
        offset: Offset,
        previous: [u8; TAG_SIZE],
    ) -> Result<(Record, [u8; TAG_SIZE]), LogError> {
        let header = RecordHeader::decode(self.read_metadata(offset.get())?)?;
        let end = offset.get() + header.frame_len() as u64;
        if end > self.end
            || trailer_len(self.read_metadata(end - TRAILER_SIZE as u64)?)? != header.body_len()
        {
            return Err(LogError::Length);
        }
        self.decrypt_record(offset, header, previous)
    }

    fn decrypt_record(
        &self,
        offset: Offset,
        header: RecordHeader,
        previous: [u8; TAG_SIZE],
    ) -> Result<(Record, [u8; TAG_SIZE]), LogError> {
        let pos = offset.get();
        let trailer_pos = pos + (header.frame_len() - TRAILER_SIZE) as u64;
        let tag = self.read_metadata(trailer_pos - TAG_SIZE as u64)?;
        let mut body = vec![0; header.body_len()];
        self.file
            .read_exact_at(&mut body, pos + RECORD_HEADER_SIZE as u64)?;
        self.count(|io| {
            io.records_read += 1;
            io.payload_read_bytes += body.len() as u64;
        });
        self.codec
            .decrypt(offset, previous, &header, &mut body, tag)?;
        if header.back.is_some_and(|back| back >= offset) {
            return Err(LogError::Offset);
        }
        Ok((
            Record {
                offset,
                body,
                back: header.back,
                kind: header.kind,
            },
            tag,
        ))
    }
}
