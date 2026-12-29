//! Bounded capture of one command's output, with the overflow saved to disk.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Most bytes of one command's output saved to disk, so a runaway command cannot fill it.
const MAX_SAVED_BYTES: u64 = 64 * 1024 * 1024;

pub(super) const STDOUT: usize = 0;
pub(super) const STDERR: usize = 1;

/// Output that did not fit the capture budget, saved from its first byte.
#[derive(Debug)]
pub struct SavedOutput {
    pub path: PathBuf,
    /// Bytes in the file.
    pub bytes: u64,
    /// Bytes the command wrote, including any past the size limit of the file.
    pub total: u64,
    file: File,
}

impl SavedOutput {
    fn create() -> std::io::Result<SavedOutput> {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos());
        let path = std::env::temp_dir().join(format!(
            "llxprt-shell-{}-{nanos}-{}.log",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        Ok(SavedOutput {
            path,
            bytes: 0,
            total: 0,
            file,
        })
    }

    fn append(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        self.total += bytes.len() as u64;
        let room = usize::try_from(MAX_SAVED_BYTES - self.bytes).unwrap_or(usize::MAX);
        let kept = &bytes[..bytes.len().min(room)];
        self.file.write_all(kept)?;
        self.bytes += kept.len() as u64;
        Ok(())
    }
}

/// Both output streams of one command under one byte budget.
pub(super) struct Capture {
    pub(super) streams: [Vec<u8>; 2],
    pub(super) truncated: [bool; 2],
    /// `None` until output overflows; `Err` when it could not be saved.
    pub(super) saved: Option<Result<SavedOutput, String>>,
    remaining: usize,
    save_overflow: bool,
}

impl Capture {
    pub(super) fn new(limit: usize, save_overflow: bool) -> Capture {
        Capture {
            streams: [Vec::new(), Vec::new()],
            truncated: [false; 2],
            saved: None,
            remaining: limit,
            save_overflow,
        }
    }

    pub(super) fn push(&mut self, stream: usize, bytes: &[u8]) {
        let kept = bytes.len().min(self.remaining);
        if self.save_overflow && (kept < bytes.len() || self.saved.is_some()) {
            self.save(bytes);
        }
        self.streams[stream].extend_from_slice(&bytes[..kept]);
        self.remaining -= kept;
        self.truncated[stream] |= kept < bytes.len();
    }

    fn save(&mut self, bytes: &[u8]) {
        let streams = &self.streams;
        let saved = self.saved.get_or_insert_with(|| {
            let start = || {
                let mut saved = SavedOutput::create()?;
                for stream in streams {
                    saved.append(stream)?;
                }
                Ok(saved)
            };
            start().map_err(|error: std::io::Error| error.to_string())
        });
        if let Ok(output) = saved {
            if let Err(error) = output.append(bytes) {
                let _ = std::fs::remove_file(&output.path);
                *saved = Err(error.to_string());
            }
        }
    }
}
