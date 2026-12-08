use super::*;
use std::io::{self, BufRead, Read, Write};

const CHUNK: usize = 64 * 1024;
const CHUNK_HEADER: usize = HEADER_LEN + 4 + NONCE_LEN;
const CHUNK_OVERHEAD: usize = NONCE_LEN + TAG_LEN;

#[derive(Default)]
struct Count(usize);

impl Write for Count {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 = self
            .0
            .checked_add(bytes.len())
            .ok_or_else(|| io::Error::other("ledger length overflow"))?;
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn stage_error(error: impl std::fmt::Display) -> StoreError {
    StoreError::Io(format!("stage provider ledger base: {error}"))
}

pub(super) fn write_base(
    dir: &openat::Dir,
    file: &mut std::fs::File,
    generation: u64,
    sequence: u64,
    turns: &[TurnRecord],
) -> Result<(u32, [u8; DIGEST_LEN]), StoreError> {
    let mut count = Count::default();
    serde_json::to_writer(&mut count, turns).map_err(stage_error)?;
    let logical = count.0;
    let chunks = logical.div_ceil(CHUNK);
    let frame_len =
        u32::try_from(stored_len(logical, chunks) + HEADER_LEN + DIGEST_LEN).map_err(|_| {
            StoreError::Invalid("provider ledger base exceeds its frame length bound".into())
        })?;
    let mut header = header(generation, 0, sequence);
    header[12..16]
        .copy_from_slice(&((frame_len as usize - HEADER_LEN - DIGEST_LEN) as u32).to_le_bytes());
    header[88..92].copy_from_slice(&(logical as u32).to_le_bytes());
    header[92..96].copy_from_slice(&(chunks as u32).to_le_bytes());
    let mut writer = BaseWriter {
        file,
        crypto: PayloadWriter::open(dir, LEDGER_PURPOSE)?,
        header,
        hash: Sha256::new_with_prefix(header),
        buffer: Vec::with_capacity(CHUNK),
        index: 0,
    };
    writer.file.write_all(&header).map_err(stage_error)?;
    serde_json::to_writer(&mut writer, turns).map_err(stage_error)?;
    if !writer.buffer.is_empty() {
        writer.seal_chunk().map_err(stage_error)?;
    }
    assert_eq!(writer.index as usize, chunks);
    let digest = finish_hash(writer.hash);
    writer.file.write_all(&digest).map_err(stage_error)?;
    writer.file.sync_all().map_err(stage_error)?;
    Ok((frame_len, digest))
}

fn stored_len(logical: usize, chunks: usize) -> usize {
    logical + chunks * CHUNK_OVERHEAD
}

fn finish_hash(hash: Sha256) -> [u8; DIGEST_LEN] {
    hash.finalize()[..DIGEST_LEN].try_into().unwrap()
}

fn associated(header: &[u8; HEADER_LEN], index: u32) -> [u8; CHUNK_HEADER] {
    let mut aad = [0; CHUNK_HEADER];
    aad[..HEADER_LEN].copy_from_slice(header);
    aad[HEADER_LEN..HEADER_LEN + 4].copy_from_slice(&index.to_le_bytes());
    aad
}

struct BaseWriter<'a> {
    file: &'a mut std::fs::File,
    crypto: PayloadWriter,
    header: [u8; HEADER_LEN],
    hash: Sha256,
    buffer: Vec<u8>,
    index: u32,
}

impl BaseWriter<'_> {
    fn seal_chunk(&mut self) -> io::Result<()> {
        let mut aad = associated(&self.header, self.index);
        let tag = self
            .crypto
            .seal(&mut aad, &mut self.buffer)
            .map_err(io::Error::other)?;
        for bytes in [&aad[CHUNK_HEADER - NONCE_LEN..], &self.buffer, &tag] {
            self.file.write_all(bytes)?;
            self.hash.update(bytes);
        }
        self.index += 1;
        self.buffer.clear();
        Ok(())
    }
}

impl Write for BaseWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let n = bytes.len().min(CHUNK - self.buffer.len());
        self.buffer.extend_from_slice(&bytes[..n]);
        if self.buffer.len() == CHUNK {
            self.seal_chunk()?;
        }
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

struct BaseReader<'a, R> {
    file: R,
    key: &'a PayloadKey,
    header: &'a [u8; HEADER_LEN],
    hash: Sha256,
    buffer: Vec<u8>,
    pos: usize,
    remaining: usize,
    index: u32,
}

impl<'a, R: Read> BaseReader<'a, R> {
    fn new(file: R, key: &'a PayloadKey, header: &'a [u8; HEADER_LEN]) -> Result<Self, StoreError> {
        let logical = u32_at(header, 88) as usize;
        let chunks = u32_at(header, 92) as usize;
        if header[24..72] != [0; 48]
            || header[96..] != [0; NONCE_LEN]
            || logical < 2
            || chunks != logical.div_ceil(CHUNK)
            || stored_len(logical, chunks) != u32_at(header, 12) as usize
        {
            return Err(StoreError::Corrupt(
                "provider ledger base extent is invalid".into(),
            ));
        }
        Ok(Self {
            file,
            key,
            header,
            hash: Sha256::new_with_prefix(header),
            buffer: Vec::with_capacity(CHUNK + TAG_LEN),
            pos: 0,
            remaining: logical,
            index: 0,
        })
    }

    fn finish(mut self) -> Result<[u8; DIGEST_LEN], StoreError> {
        assert_eq!(self.remaining, 0);
        let digest = finish_hash(self.hash);
        let mut trailer = [0; DIGEST_LEN];
        self.file.read_exact(&mut trailer).map_err(read_error)?;
        if trailer != digest {
            return Err(StoreError::Corrupt(
                "provider ledger base digest mismatch".into(),
            ));
        }
        Ok(digest)
    }
}

impl<R: Read> BufRead for BaseReader<'_, R> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        if self.pos != self.buffer.len() || self.remaining == 0 {
            return Ok(&self.buffer[self.pos..]);
        }
        let n = self.remaining.min(CHUNK);
        self.buffer.resize(n + TAG_LEN, 0);
        let mut aad = associated(self.header, self.index);
        let nonce = &mut aad[CHUNK_HEADER - NONCE_LEN..];
        self.file.read_exact(nonce)?;
        self.file.read_exact(&mut self.buffer)?;
        self.hash.update(nonce);
        self.hash.update(&self.buffer);
        self.key
            .open(&aad, &mut self.buffer)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        self.buffer.truncate(n);
        self.pos = 0;
        self.remaining -= n;
        self.index += 1;
        Ok(&self.buffer)
    }

    fn consume(&mut self, amt: usize) {
        self.pos += amt;
    }
}

impl<R: Read> Read for BaseReader<'_, R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let n = self.fill_buf()?.read(out)?;
        self.consume(n);
        Ok(n)
    }
}

fn read_error(error: io::Error) -> StoreError {
    match error.kind() {
        io::ErrorKind::UnexpectedEof | io::ErrorKind::InvalidData => {
            StoreError::Corrupt(format!("provider ledger base: {error}"))
        }
        _ => StoreError::Io(format!("read provider ledger base: {error}")),
    }
}

pub(in crate::session::provider_turn::ledger) fn verify_base(
    file: impl Read,
    key: &PayloadKey,
    header: &[u8; HEADER_LEN],
) -> Result<[u8; DIGEST_LEN], StoreError> {
    let mut reader = BaseReader::new(file, key, header)?;
    loop {
        let len = reader.fill_buf().map_err(read_error)?.len();
        if len == 0 {
            return reader.finish();
        }
        reader.consume(len);
    }
}

pub(in crate::session::provider_turn::ledger) fn read_base(
    file: impl Read,
    key: &PayloadKey,
    header: &[u8; HEADER_LEN],
) -> Result<(Vec<TurnRecord>, [u8; DIGEST_LEN]), StoreError> {
    let mut reader = BaseReader::new(file, key, header)?;
    let turns: Vec<TurnRecord> = serde_json::from_reader(&mut reader)
        .map_err(|e| StoreError::Corrupt(format!("invalid provider ledger base: {e}")))?;
    let digest = reader.finish()?;
    gateway::validate_records(&turns)
        .map_err(|e| StoreError::Corrupt(format!("invalid provider ledger base: {e}")))?;
    if turns
        .iter()
        .any(|turn| turn.intent.identity.is_empty() || turn.intent.identity.len() > 256)
    {
        return Err(StoreError::Corrupt(
            "provider ledger base identity is invalid".into(),
        ));
    }
    Ok((turns, digest))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotated_base_authenticates_each_chunk_before_exposing_bytes() {
        let root = tempfile::tempdir().unwrap();
        let dir = openat::Dir::open(root.path()).unwrap();
        crate::session::nonce_reservation::initialize(&dir).unwrap();
        let canary = "violet observatory ledger notes";
        let reply = canary.repeat(2500).into_bytes();
        let turns = [TurnRecord {
            intent: gateway::SendIntent {
                identity: "base-canary".into(),
                branch: "b1".into(),
                owner: "owner".into(),
                epoch: 1,
                context_version: 1,
                request_hash: "a".repeat(64),
                contract_hash: "b".repeat(64),
                class: gateway::ProviderClass::AtMostOneAttempt,
                kind: gateway::TurnKind::Conversation,
                allowance: reply.len(),
            },
            status: gateway::Status::Pending,
            response: Some(reply.clone()),
            executions: Vec::new(),
        }];
        let mut file = tempfile::tempfile().unwrap();
        let (len, digest) = write_base(&dir, &mut file, 1, 5, &turns).unwrap();
        let mut bytes = vec![0; len as usize];
        file.read_exact_at(&mut bytes, 0).unwrap();
        let (header, stored) = bytes.split_at(HEADER_LEN);
        let header: &[u8; HEADER_LEN] = header.try_into().unwrap();
        assert!(u32_at(header, 92) > 2);
        let encoded_canary = serde_json::to_vec(canary.as_bytes()).unwrap();
        assert!(!stored
            .windows(canary.len())
            .any(|part| part == canary.as_bytes()));
        assert!(!stored
            .windows(encoded_canary.len())
            .any(|part| part == encoded_canary));
        let key = PayloadKey::open_existing(&dir, LEDGER_PURPOSE).unwrap();
        let (decoded, observed) = read_base(stored, &key, header).unwrap();
        assert_eq!(observed, digest);
        assert_eq!(decoded[0].response.as_deref(), Some(reply.as_slice()));
        let mut reader = BaseReader::new(stored, &key, header).unwrap();
        assert_eq!(reader.fill_buf().unwrap().len(), CHUNK);
        assert!(reader.buffer.capacity() <= CHUNK + TAG_LEN);
        let (first, rest) = stored.split_at(CHUNK + CHUNK_OVERHEAD);
        let (second, tail) = rest.split_at(CHUNK + CHUNK_OVERHEAD);
        let reordered = [second, first, tail].concat();
        assert!(verify_base(reordered.as_slice(), &key, header)
            .unwrap_err()
            .to_string()
            .contains("authentication failed"));
        assert!(verify_base(&stored[..stored.len() - 1], &key, header).is_err());
    }
}
