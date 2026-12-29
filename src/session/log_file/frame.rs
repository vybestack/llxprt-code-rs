use super::{format::*, LogError};
use aes_gcm::{aead::AeadInPlace, Aes256Gcm, KeyInit};

pub(super) struct Codec {
    pub header: [u8; FILE_HEADER_SIZE],
    cipher: Aes256Gcm,
}

pub(super) struct Frame {
    pub bytes: Vec<u8>,
    pub tag: [u8; TAG_SIZE],
}

impl Codec {
    pub fn new(header: FileHeader, key: [u8; 32]) -> Self {
        Self {
            header: header.encode(),
            cipher: Aes256Gcm::new(&key.into()),
        }
    }

    fn aad(
        &self,
        raw: &[u8; RECORD_HEADER_SIZE],
        offset: Offset,
        previous: [u8; TAG_SIZE],
    ) -> [u8; 116] {
        let mut buf = [0; 116];
        buf[..64].copy_from_slice(&self.header);
        buf[64..92].copy_from_slice(raw);
        buf[92..100].copy_from_slice(&offset.get().to_le_bytes());
        buf[100..].copy_from_slice(&previous);
        buf
    }

    /// Seals in the body's own buffer, so a large record is not held twice.
    pub fn seal(
        &self,
        offset: Offset,
        previous: [u8; TAG_SIZE],
        record: RecordHeader,
        body: Vec<u8>,
    ) -> Result<Frame, LogError> {
        let raw = record.encode();
        let mut bytes = body;
        let len = bytes.len();
        bytes.reserve_exact(OVERHEAD);
        bytes.resize(len + RECORD_HEADER_SIZE, 0);
        bytes.copy_within(..len, RECORD_HEADER_SIZE);
        bytes[..RECORD_HEADER_SIZE].copy_from_slice(&raw);
        let tag = self
            .cipher
            .encrypt_in_place_detached(
                &record.nonce.into(),
                &self.aad(&raw, offset, previous),
                &mut bytes[RECORD_HEADER_SIZE..],
            )
            .map_err(|_| LogError::Encryption)?;
        bytes.extend_from_slice(&tag);
        bytes.extend_from_slice(&record.trailer());
        Ok(Frame {
            bytes,
            tag: tag.into(),
        })
    }

    pub fn decrypt(
        &self,
        offset: Offset,
        previous: [u8; TAG_SIZE],
        record: &RecordHeader,
        body: &mut [u8],
        tag: [u8; TAG_SIZE],
    ) -> Result<(), LogError> {
        self.cipher
            .decrypt_in_place_detached(
                &record.nonce.into(),
                &self.aad(&record.encode(), offset, previous),
                body,
                &tag.into(),
            )
            .map_err(|_| LogError::Authentication)
    }
}

#[cfg(test)]
impl Frame {
    pub fn fixed(header: FileHeader, key: [u8; 32], nonce: [u8; 12]) -> Result<Self, LogError> {
        Codec::new(header, key).seal(
            Offset::new(0x0102030405060708)?,
            [0xaa; 16],
            RecordHeader::new(5, RecordKind::Message, Some(Offset::FIRST), nonce)?,
            b"hello".to_vec(),
        )
    }
}
