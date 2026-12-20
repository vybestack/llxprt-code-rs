use super::{format::*, frame::Codec, key, reader, LogError};
use std::{
    fs::{self, File, OpenOptions},
    io::Write,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

/// Single-writer handle. Callers must exclude concurrent mutations until locking lands.
pub struct LogFile {
    pub(super) file: File,
    pub(super) codec: Codec,
    end: u64,
    previous: [u8; TAG_SIZE],
    failed: bool,
}

fn log_path(root: &Path, name: &str, generation: u64) -> Result<PathBuf, LogError> {
    if generation == 0 {
        return Err(LogError::Generation);
    }
    if matches!(name, "" | "." | "..") || name.contains(['/', '\0']) {
        return Err(LogError::Name);
    }
    Ok(root.join(format!("{name}.{generation:04}.log")))
}

impl LogFile {
    pub fn create(root: &Path, name: &str, generation: u64) -> Result<Self, LogError> {
        let path = log_path(root, name, generation)?;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(root)?;
        let user = key::user_key(root, true)?;
        let header = FileHeader {
            salt: key::random()?,
            generation,
            created: SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs(),
        };
        let derived = key::derive(&user, &header.salt, name);
        let codec = Codec::new(header, derived);
        let mut file = OpenOptions::new()
            .read(true)
            .append(true)
            .create_new(true)
            .mode(0o600)
            .open(path)?;
        file.write_all(&codec.header)?;
        Ok(Self {
            file,
            codec,
            end: Offset::FIRST.get(),
            previous: [0; TAG_SIZE],
            failed: false,
        })
    }

    /// Authenticate the tail before accepting more writes. Never repair on open.
    pub fn open(root: &Path, name: &str, generation: u64) -> Result<Self, LogError> {
        let path = log_path(root, name, generation)?;
        let file = OpenOptions::new()
            .read(true)
            .append(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?;
        let end = key::private_file(&file)?.len();
        let header = FileHeader::decode(reader::read(&file, 0)?)?;
        if header.generation != generation {
            return Err(LogError::Generation);
        }
        let derived = key::derive(&key::user_key(root, false)?, &header.salt, name);
        let mut log = Self {
            file,
            codec: Codec::new(header, derived),
            end,
            previous: [0; TAG_SIZE],
            failed: false,
        };
        if let Some((_, tag)) = log.tail(end)? {
            log.previous = tag;
        }
        Ok(log)
    }

    pub fn append(
        &mut self,
        back: Option<Offset>,
        kind: RecordKind,
        body: &[u8],
    ) -> Result<Offset, LogError> {
        if self.failed || self.file.metadata()?.len() != self.end {
            return Err(LogError::Stale);
        }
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
        self.end = end;
        self.previous = frame.tag;
        self.failed = false;
        Ok(at)
    }

    pub fn sync(&mut self) -> Result<(), LogError> {
        if self.failed {
            return Err(LogError::Stale);
        }
        self.failed = true;
        self.file.sync_all()?;
        self.failed = false;
        Ok(())
    }
}
