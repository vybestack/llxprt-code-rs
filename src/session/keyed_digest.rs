//! HMAC-SHA256 (RFC 2104) for digests of sealed content that are stored in
//! plaintext metadata. An unkeyed hash of a sealed segment lets anyone who can
//! read the metadata test whether two branches stored the same content, or
//! confirm a guessed short segment. Keying the digest with a key derived from
//! the session vault key removes both without changing what the digest proves
//! to the session itself.

use sha2::{Digest as _, Sha256};
use std::io;

const BLOCK: usize = 64;

/// Incremental HMAC-SHA256.
#[derive(Clone)]
pub(crate) struct Hmac {
    inner: Sha256,
    outer_pad: [u8; BLOCK],
}

impl Hmac {
    pub(crate) fn new(key: &[u8]) -> Self {
        let mut block = [0u8; BLOCK];
        if key.len() > BLOCK {
            block[..32].copy_from_slice(&Sha256::digest(key));
        } else {
            block[..key.len()].copy_from_slice(key);
        }
        let mut inner_pad = [0u8; BLOCK];
        let mut outer_pad = [0u8; BLOCK];
        for (index, byte) in block.iter().enumerate() {
            inner_pad[index] = byte ^ 0x36;
            outer_pad[index] = byte ^ 0x5c;
        }
        let mut inner = Sha256::new();
        inner.update(inner_pad);
        Self { inner, outer_pad }
    }

    pub(crate) fn update(&mut self, data: &[u8]) {
        self.inner.update(data);
    }

    pub(crate) fn finalize(self) -> [u8; 32] {
        let inner = self.inner.finalize();
        let mut outer = Sha256::new();
        outer.update(self.outer_pad);
        outer.update(inner);
        outer.finalize().into()
    }

    pub(crate) fn finalize_hex(self) -> String {
        hex(&self.finalize())
    }
}

impl io::Write for Hmac {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.update(buffer);
        Ok(buffer.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(crate) fn mac(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut hmac = Hmac::new(key);
    hmac.update(data);
    hmac.finalize()
}

/// Derives a purpose-specific key so the vault key itself is never used as an
/// HMAC key and different metadata kinds cannot be compared with each other.
pub(crate) fn derive_key(root: &[u8], purpose: &[u8]) -> [u8; 32] {
    mac(root, purpose)
}

/// Equality that does not stop at the first differing byte.
pub(crate) fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .fold(0u8, |acc, (a, b)| acc | (a ^ b))
            == 0
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(&mut out, "{byte:02x}").expect("writing to a string cannot fail");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unhex(text: &str) -> Vec<u8> {
        (0..text.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
            .collect()
    }

    // RFC 4231 test cases 1, 2, 3, 6 and 7 (HMAC-SHA-256).
    #[test]
    fn rfc4231_vectors() {
        let cases: [(Vec<u8>, Vec<u8>, &str); 5] = [
            (
                vec![0x0b; 20],
                b"Hi There".to_vec(),
                "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7",
            ),
            (
                b"Jefe".to_vec(),
                b"what do ya want for nothing?".to_vec(),
                "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843",
            ),
            (
                vec![0xaa; 20],
                vec![0xdd; 50],
                "773ea91e36800e46854db8ebd09181a72959098b3ef8c122d9635514ced565fe",
            ),
            (
                vec![0xaa; 131],
                b"Test Using Larger Than Block-Size Key - Hash Key First".to_vec(),
                "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54",
            ),
            (
                vec![0xaa; 131],
                b"This is a test using a larger than block-size key and a larger than block-size data. The key needs to be hashed before being used by the HMAC algorithm.".to_vec(),
                "9b09ffa71b942fcb27635fbcd5b0e944bfdc63644f0713938a7f51535c3a35e2",
            ),
        ];
        for (key, data, expected) in cases {
            assert_eq!(mac(&key, &data).to_vec(), unhex(expected));
        }
    }

    #[test]
    fn streaming_matches_one_shot() {
        use std::io::Write as _;
        let mut hmac = Hmac::new(b"key");
        hmac.write_all(b"split ").unwrap();
        hmac.write_all(b"input").unwrap();
        assert_eq!(hmac.finalize(), mac(b"key", b"split input"));
    }

    #[test]
    fn constant_time_eq_compares_length_and_bytes() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
    }
}
