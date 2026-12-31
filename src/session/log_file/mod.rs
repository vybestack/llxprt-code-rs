//! Append-only session logs, formats 19 (one-shot) and 20 (nudge capable).
mod evidence;
pub use evidence::EvidencePlace;
pub mod format;
mod frame;
mod generations;
pub use generations::{create_next, discover};
mod verify;
pub use verify::verify;
pub(crate) use verify::verify_version;
mod key;
mod ownership;
mod reader;
mod recovery;
pub use recovery::{Scan, MAX_SCAN_BYTES};
mod writer;
pub use format::{Offset, RecordKind, MAX_BODY_SIZE};
pub use reader::Record;
pub use writer::LogFile;
#[cfg(test)]
mod tests;

#[derive(Debug, thiserror::Error)]
pub enum LogError {
    #[error("incomplete append at {0:?}")]
    IncompleteTail(Offset),
    #[error("recovery scan exceeds one turn")]
    ScanLimit,
    #[error("read-only log")]
    ReadOnly,
    #[error("incomplete rollover at generation {0}")]
    IncompleteRollover(u64),
    #[error("generation {generation} at byte {offset}: {source}")]
    At {
        generation: u64,
        offset: u64,
        source: Box<LogError>,
    },
    #[error("session busy")]
    Busy,
    #[error("invalid log file magic")]
    FileMagic,
    #[error("unsupported log version {0}")]
    Version(u16),
    #[error("nonzero reserved bytes or flags")]
    Reserved,
    #[error("invalid log generation")]
    Generation,
    #[error("session log {0} is missing; a session needs every one of its log files")]
    MissingLog(String),
    #[error("invalid record offset")]
    Offset,
    #[error("unknown record kind {0}")]
    UnknownKind(u8),
    #[error("record body of {0} bytes exceeds the format limit")]
    TooLarge(usize),
    #[error("invalid record trailer magic")]
    TrailerMagic,
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Clock(#[from] std::time::SystemTimeError),
    #[error("OS random source unavailable")]
    Entropy,
    #[error("invalid session key length")]
    InvalidKey,
    #[error("expected a private, user-owned regular file with one link")]
    UnsafeFile,
    #[error("invalid session name")]
    Name,
    #[error("record length mismatch")]
    Length,
    #[error("record authentication failed")]
    Authentication,
    #[error("record encryption failed")]
    Encryption,
    #[error("log changed or write failed; reopen before appending")]
    Stale,
}

pub mod nudge;
#[cfg(test)]
mod payload_tests;
mod policy;
pub mod records;
pub use policy::{ContextCheckpoint, ContextState};
mod recover;
mod reduce;
mod reply_facts;
mod reserve;
mod store;
#[cfg(test)]
mod store_tests;
mod turn;
pub use store::{Request, Store, StoreError};
pub use turn::SendPermit;
mod rollover;
pub use rollover::{SeedCarry, SeedMessages};
mod gateway;
pub use gateway::{AdmittedCall, CalibrationPair, InheritedPrefix};
mod history;
pub use history::{History, HistoryCursor};
mod views;
pub use views::{Cancellation, InFlight, ProviderTurn, Recovery};
mod transcript;
pub use transcript::{TranscriptBranch, TranscriptLifecycle, TranscriptSelection, TranscriptView};
