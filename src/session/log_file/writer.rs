use super::{format::*, frame::Codec, key, ownership, reader, LogError};
use std::{
    fs::{self, File},
    io::Write,
    os::unix::fs::DirBuilderExt,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

/// The file descriptor owns the exclusive lock until this handle drops.
pub struct LogFile {
    pub(super) io: std::cell::Cell<crate::telemetry::JournalIo>,
    pub(super) file: File,
    pub(super) dir: openat::Dir,
    pub(super) name: String,
    pub(super) generation: u64,
    pub(super) codec: Codec,
    pub(super) end: u64,
    pub(super) writable: bool,
    pub(super) previous: [u8; TAG_SIZE],
    failed: bool,
}

pub(super) fn log_name(name: &str, generation: u64) -> Result<String, LogError> {
    if generation == 0 {
        return Err(LogError::Generation);
    }
    if matches!(name, "" | "." | "..") || name.contains(['/', '\0']) {
        return Err(LogError::Name);
    }
    Ok(format!("{name}.{generation:04}.log"))
}

impl LogFile {
    pub fn version(&self) -> u32 {
        u16::from_le_bytes([self.codec.header[8], self.codec.header[9]]).into()
    }
    pub fn create(root: &Path, name: &str, generation: u64) -> Result<Self, LogError> {
        Self::create_version(root, name, generation, crate::session::STORE_VERSION)
    }
    pub(super) fn create_version(
        root: &Path,
        name: &str,
        generation: u64,
        version: u32,
    ) -> Result<Self, LogError> {
        log_name(name, generation)?;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(root)?;
        Self::create_in(ownership::directory(root)?, name, generation, version)
    }

    pub(super) fn create_in(
        dir: openat::Dir,
        name: &str,
        generation: u64,
        version: u32,
    ) -> Result<Self, LogError> {
        let path = log_name(name, generation)?;
        let user = key::user_key(&dir, true)?;
        let header = FileHeader {
            version: version as u16,
            salt: key::random()?,
            generation,
            created: SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs(),
        };
        let derived = key::derive(&user, &header.salt, name);
        let codec = Codec::new(header, derived);
        let file = ownership::publish(&dir, &path, &codec.header)?;
        Ok(Self {
            file,
            dir,
            name: name.to_owned(),
            generation,
            codec,
            io: crate::telemetry::JournalIo {
                total_written_bytes: FILE_HEADER_SIZE as u64,
                sync_attempts: 1,
                syncs: 1,
                ..Default::default()
            }
            .into(),
            end: Offset::FIRST.get(),
            writable: true,
            previous: [0; TAG_SIZE],
            failed: false,
        })
    }

    /// Authenticate the tail before accepting more writes. Repair only a partial append.
    pub fn open(root: &Path, name: &str, generation: u64) -> Result<Self, LogError> {
        Self::load(root, name, generation, true)
    }

    pub fn open_read_only(root: &Path, name: &str, generation: u64) -> Result<Self, LogError> {
        Self::load(root, name, generation, false)
    }

    fn load(root: &Path, name: &str, generation: u64, writable: bool) -> Result<Self, LogError> {
        let mut log = Self::locked(ownership::directory(root)?, name, generation, writable)?;
        log.restore_tail()?;
        Ok(log)
    }

    pub(super) fn locked(
        dir: openat::Dir,
        name: &str,
        generation: u64,
        writable: bool,
    ) -> Result<Self, LogError> {
        let path = log_name(name, generation)?;
        let file = ownership::acquire(&dir, &path, writable).map_err(|error| match error {
            LogError::Io(e) if e.kind() == std::io::ErrorKind::NotFound => {
                LogError::MissingLog(path.clone())
            }
            error => error,
        })?;
        let end = file.metadata()?.len();
        let header = FileHeader::decode(reader::read(&file, 0)?)?;
        if header.generation != generation {
            return Err(LogError::Generation);
        }
        let derived = key::derive(&key::user_key(&dir, false)?, &header.salt, name);
        Ok(Self {
            file,
            dir,
            name: name.to_owned(),
            generation,
            codec: Codec::new(header, derived),
            io: crate::telemetry::JournalIo {
                metadata_read_bytes: FILE_HEADER_SIZE as u64,
                ..Default::default()
            }
            .into(),
            end,
            writable,
            previous: [0; TAG_SIZE],
            failed: false,
        })
    }

    pub(super) fn check_writer(&self) -> Result<(), LogError> {
        if !self.writable {
            return Err(LogError::ReadOnly);
        }
        if self.failed || self.file.metadata()?.len() != self.end {
            return Err(LogError::Stale);
        }
        Ok(())
    }

    pub fn append(
        &mut self,
        back: Option<Offset>,
        kind: RecordKind,
        body: impl Into<Vec<u8>>,
    ) -> Result<Offset, LogError> {
        let body = body.into();
        self.check_writer()?;
        let at = Offset::new(self.end)?;
        if back.is_some_and(|pos| pos >= at) {
            return Err(LogError::Offset);
        }
        let header = RecordHeader::new(body.len(), kind, back, key::random()?)?;
        let end = self.end + header.frame_len() as u64;
        if end > i64::MAX as u64 {
            return Err(LogError::Offset);
        }
        let frame = self.codec.seal(at, self.previous, header, body)?;
        self.failed = true;
        self.file.write_all(&frame.bytes)?;
        self.count(|io| {
            io.records_written += 1;
            io.total_written_bytes += frame.bytes.len() as u64;
        });
        self.end = end;
        self.previous = frame.tag;
        self.failed = false;
        Ok(at)
    }

    pub fn sync(&mut self) -> Result<(), LogError> {
        if !self.writable {
            return Err(LogError::ReadOnly);
        }
        if self.failed {
            return Err(LogError::Stale);
        }
        self.failed = true;
        self.count(|io| io.sync_attempts += 1);
        self.file.sync_all()?;
        self.count(|io| io.syncs += 1);
        self.failed = false;
        Ok(())
    }
}

impl Drop for LogFile {
    fn drop(&mut self) {
        // A concurrent fork may still hold a copy until exec closes it.
        // Unlock the shared open-file description before closing our descriptor.
        let _ = fs2::FileExt::unlock(&self.file);
    }
}

impl LogFile {
    pub(super) fn count(&self, f: impl FnOnce(&mut crate::telemetry::JournalIo)) {
        let mut io = self.io.get();
        f(&mut io);
        self.io.set(io);
    }
}
impl super::Store {
    pub(crate) fn io(&self) -> crate::telemetry::JournalIo {
        self.log.io.get()
    }
}
