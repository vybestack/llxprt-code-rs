//! Fixed-width little-endian fields. Decoding alone does not authenticate a record.
use super::LogError;

pub const FILE_HEADER_SIZE: usize = 64;
pub const RECORD_HEADER_SIZE: usize = 28;
pub const TAG_SIZE: usize = 16;
pub const TRAILER_SIZE: usize = 8;
pub const OVERHEAD: usize = RECORD_HEADER_SIZE + TAG_SIZE + TRAILER_SIZE;
pub const MAX_BODY_SIZE: usize = 64 * 1024 * 1024;
const MAGIC: &[u8; 8] = b"LLXSLOG\0";

pub(super) const TRAILER_MAGIC: u32 = u32::from_le_bytes(*b"SL19");

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct Offset(u64);

impl Offset {
    pub const FIRST: Self = Self(FILE_HEADER_SIZE as u64);

    pub fn new(value: u64) -> Result<Self, LogError> {
        if !(Self::FIRST.0..=i64::MAX as u64 - OVERHEAD as u64).contains(&value) {
            return Err(LogError::Offset);
        }
        Ok(Self(value))
    }

    pub fn get(self) -> u64 {
        self.0
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum RecordKind {
    Seed = 1,
    TurnStart = 2,
    Message = 3,
    SendIntent = 4,
    Reply = 5,
    ToolStart = 6,
    ToolResult = 7,
    Policy = 8,
    Telemetry = 9,
    TurnEnd = 10,
    Head = 11,
    Nudge = 12,
}

impl TryFrom<u8> for RecordKind {
    type Error = LogError;
    fn try_from(byte: u8) -> Result<Self, LogError> {
        use RecordKind::*;
        [
            Seed, TurnStart, Message, SendIntent, Reply, ToolStart, ToolResult, Policy, Telemetry,
            TurnEnd, Head, Nudge,
        ]
        .into_iter()
        .find(|kind| *kind as u8 == byte)
        .ok_or(LogError::UnknownKind(byte))
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct FileHeader {
    pub version: u16,
    pub salt: [u8; 16],
    pub generation: u64,
    pub created: u64,
}

impl FileHeader {
    pub fn encode(&self) -> [u8; FILE_HEADER_SIZE] {
        let mut buf = [0; FILE_HEADER_SIZE];
        buf[..8].copy_from_slice(MAGIC);
        buf[8..10].copy_from_slice(&self.version.to_le_bytes());
        buf[16..32].copy_from_slice(&self.salt);
        buf[32..40].copy_from_slice(&self.generation.to_le_bytes());
        buf[40..48].copy_from_slice(&self.created.to_le_bytes());
        buf
    }

    pub fn decode(buf: [u8; FILE_HEADER_SIZE]) -> Result<Self, LogError> {
        if &buf[..8] != MAGIC {
            return Err(LogError::FileMagic);
        }
        let version = u16::from_le_bytes([buf[8], buf[9]]);
        if !matches!(
            u32::from(version),
            crate::session::STORE_VERSION | crate::session::NUDGE_STORE_VERSION
        ) {
            return Err(LogError::Version(version));
        }
        if buf[10..16] != [0; 6] || buf[48..] != [0; 16] {
            return Err(LogError::Reserved);
        }
        let generation = u64::from_le_bytes(field(&buf, 32));
        if generation == 0 {
            return Err(LogError::Generation);
        }
        Ok(Self {
            version,
            salt: field(&buf, 16),
            generation,
            created: u64::from_le_bytes(field(&buf, 40)),
        })
    }
}

// Called only with fixed offsets into fixed-size headers or trailers.
fn field<const N: usize>(buf: &[u8], start: usize) -> [u8; N] {
    let mut bytes = [0; N];
    bytes.copy_from_slice(&buf[start..start + N]);
    bytes
}

fn checked_len(len: usize) -> Result<u32, LogError> {
    if len > MAX_BODY_SIZE {
        return Err(LogError::TooLarge(len));
    }
    Ok(len as u32)
}

#[derive(Debug, PartialEq, Eq)]
pub struct RecordHeader {
    len: u32,
    pub kind: RecordKind,
    pub back: Option<Offset>,
    pub nonce: [u8; 12],
}

impl RecordHeader {
    pub fn new(
        len: usize,
        kind: RecordKind,
        back: Option<Offset>,
        nonce: [u8; 12],
    ) -> Result<Self, LogError> {
        Ok(Self {
            len: checked_len(len)?,
            kind,
            back,
            nonce,
        })
    }

    pub fn body_len(&self) -> usize {
        self.len as usize
    }
    pub fn frame_len(&self) -> usize {
        self.body_len() + OVERHEAD
    }

    pub fn encode(&self) -> [u8; RECORD_HEADER_SIZE] {
        let mut buf = [0; RECORD_HEADER_SIZE];
        buf[..4].copy_from_slice(&self.len.to_le_bytes());
        buf[4] = self.kind as u8;
        buf[8..16].copy_from_slice(&self.back.map_or(0, Offset::get).to_le_bytes());
        buf[16..].copy_from_slice(&self.nonce);
        buf
    }

    pub fn decode(buf: [u8; RECORD_HEADER_SIZE]) -> Result<Self, LogError> {
        if buf[5..8] != [0; 3] {
            return Err(LogError::Reserved);
        }
        let back = match u64::from_le_bytes(field(&buf, 8)) {
            0 => None,
            offset => Some(Offset::new(offset)?),
        };
        Self::new(
            u32::from_le_bytes(field(&buf, 0)) as usize,
            buf[4].try_into()?,
            back,
            field(&buf, 16),
        )
    }

    pub fn trailer(&self) -> [u8; TRAILER_SIZE] {
        let mut bytes = [0; TRAILER_SIZE];
        bytes[..4].copy_from_slice(&self.len.to_le_bytes());
        bytes[4..].copy_from_slice(&TRAILER_MAGIC.to_le_bytes());
        bytes
    }
}

pub fn trailer_len(bytes: [u8; TRAILER_SIZE]) -> Result<usize, LogError> {
    if bytes[4..] != TRAILER_MAGIC.to_le_bytes() {
        return Err(LogError::TrailerMagic);
    }
    let len = u32::from_le_bytes(field(&bytes, 0)) as usize;
    checked_len(len)?;
    Ok(len)
}
