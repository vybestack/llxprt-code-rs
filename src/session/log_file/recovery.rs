use super::{format::*, LogError, LogFile, Record};
use std::os::unix::fs::FileExt;

pub const MAX_SCAN_BYTES: u64 = 2 * (MAX_BODY_SIZE + OVERHEAD) as u64;
const BLOCK: usize = 64 * 1024;

#[derive(Debug)]
pub struct Scan {
    pub found: Option<Record>,
    /// Records strictly after the match, in append order. All scanned records if absent.
    pub suffix: Vec<Record>,
}

impl LogFile {
    pub fn scan_back_to(&self, kind: RecordKind) -> Result<Scan, LogError> {
        let mut end = self.end;
        let floor = end.saturating_sub(MAX_SCAN_BYTES);
        let mut suffix = Vec::new();
        let found = loop {
            if end == Offset::FIRST.get() {
                break None;
            }
            let start = self.frame_start(end)?;
            if start.get() < floor {
                return Err(LogError::ScanLimit);
            }
            let (record, _) = self.read_record(start, Some(end))?;
            if record.kind == kind {
                break Some(record);
            }
            suffix.push(record);
            end = start.get();
        };
        suffix.reverse();
        Ok(Scan { found, suffix })
    }

    pub(super) fn restore_tail(&mut self) -> Result<(), LogError> {
        match self.tail(self.end) {
            Ok(None) => return Ok(()),
            Ok(Some((_, tag))) => {
                self.previous = tag;
                return Ok(());
            }
            Err(
                LogError::Length
                | LogError::Offset
                | LogError::TrailerMagic
                | LogError::TooLarge(_),
            ) => (),
            Err(err) => return Err(err),
        }
        let (boundary, tag) = self.find_boundary()?;
        self.check_partial(boundary)?;
        if !self.writable {
            return Err(LogError::IncompleteTail(Offset::new(boundary)?));
        }
        self.file.set_len(boundary)?;
        self.count(|io| io.sync_attempts += 1);
        self.file.sync_all()?;
        self.count(|io| {
            io.syncs += 1;
            io.tail_repairs += 1;
        });
        self.end = boundary;
        self.previous = tag;
        Ok(())
    }

    // Search overlapping blocks, not one syscall per byte. The last intact frame and
    // the incomplete append must both fit in the recovery budget.
    fn find_boundary(&self) -> Result<(u64, [u8; TAG_SIZE]), LogError> {
        let floor = self
            .end
            .saturating_sub(MAX_SCAN_BYTES)
            .max(Offset::FIRST.get());
        // Report the opening header and the bounded block search separately
        // from trailer probes, authentication and subsequent replay traffic.
        self.count(|io| io.recovery_scan_bytes += FILE_HEADER_SIZE as u64);
        let mut high = self.end;
        let mut buf = vec![0; BLOCK + TRAILER_SIZE - 1];
        while high >= floor + OVERHEAD as u64 {
            let low = high.saturating_sub(buf.len() as u64).max(floor);
            let chunk = &mut buf[..(high - low) as usize];
            self.file.read_exact_at(chunk, low)?;
            self.count(|io| {
                io.metadata_read_bytes += chunk.len() as u64;
                io.recovery_scan_bytes += chunk.len() as u64;
            });
            for (index, window) in chunk.windows(TRAILER_SIZE).enumerate().rev() {
                if window[4..] != TRAILER_MAGIC.to_le_bytes() {
                    continue;
                }
                let end = low + (index + TRAILER_SIZE) as u64;
                if end == self.end {
                    continue; // Already checked by tail().
                }
                let start = match self.frame_start(end) {
                    Ok(at) if at.get() >= floor => at,
                    Err(LogError::Io(e)) => return Err(e.into()),
                    _ => continue,
                };
                // A plausible complete frame before a tear must authenticate. Skipping
                // it could mistake a damaged leading length for an unfinished write.
                let (_, tag) = self.read_record(start, Some(end))?;
                return Ok((end, tag));
            }
            high = low + TRAILER_SIZE as u64 - 1;
        }
        if floor > Offset::FIRST.get() {
            return Err(LogError::ScanLimit);
        }
        Ok((floor, [0; TAG_SIZE]))
    }

    fn check_partial(&self, start: u64) -> Result<(), LogError> {
        let size = (self.end - start) as usize;
        let mut raw = [0; RECORD_HEADER_SIZE];
        self.file
            .read_exact_at(&mut raw[..size.min(RECORD_HEADER_SIZE)], start)?;
        self.count(|io| io.metadata_read_bytes += size.min(RECORD_HEADER_SIZE) as u64);
        if size < 5 {
            raw[4] = RecordKind::Seed as u8;
        }
        // A partial little-endian back link may still be missing high bytes.
        if size < 16 {
            raw[8..16].fill(0);
        }
        let header = RecordHeader::decode(raw)?;
        if size >= 16 && header.back.is_some_and(|pos| pos.get() >= start) {
            return Err(LogError::Offset);
        }
        if size >= header.frame_len() {
            return Err(LogError::Length);
        }
        // A changed leading length must not turn an otherwise complete frame into a tear.
        if size >= OVERHEAD
            && trailer_len(self.read_metadata(self.end - TRAILER_SIZE as u64)?).ok()
                == Some(size - OVERHEAD)
        {
            return Err(LogError::Length);
        }
        let trailer_at = header.frame_len() - TRAILER_SIZE;
        if size >= trailer_at {
            let mut trailer = [0; TRAILER_SIZE];
            let prefix = &mut trailer[..size - trailer_at];
            self.file.read_exact_at(prefix, start + trailer_at as u64)?;
            self.count(|io| io.metadata_read_bytes += prefix.len() as u64);
            if !header.trailer().starts_with(prefix) {
                return Err(LogError::Length);
            }
            self.authenticate(Offset::new(start)?, header)?;
        }
        Ok(())
    }
}
