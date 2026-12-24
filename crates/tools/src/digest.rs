//! Digest helpers shared by the tools crate and the host redaction layer.
//!
//! The host previously owned these in `src/redact.rs`; they live here so
//! the worker never needs the host crate. The host re-exports
//! [`SHA256_HEX_LEN`] and [`avoid_partial_hex_run`] from `crate::redact`
//! for its existing callers.

/// Length of a lowercase hex SHA-256 digest.
pub const SHA256_HEX_LEN: usize = 64;

/// Whether a byte is a lowercase hexadecimal digit.
fn is_lower_hex(byte: u8) -> bool {
    byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)
}

/// Move a byte cut back to the start of the digest token it would split,
/// so a truncated string never carries a partial digest. Only a run of
/// exactly [`SHA256_HEX_LEN`] lowercase-hex bytes flanked by non-hex
/// bytes is treated as digest-shaped; that recognition keeps ordinary
/// short hex-looking prose (a decimal constant, a hex literal in source)
/// un-reshaped, because those runs are shorter than [`SHA256_HEX_LEN`]
/// bytes or not flanked the way a rendered digest is.
pub fn avoid_partial_hex_run(s: &str, end: usize) -> usize {
    let bytes = s.as_bytes();
    if end == 0 || end >= bytes.len() || !is_lower_hex(bytes[end]) {
        // No cut, or the cut sits between runs: nothing to protect.
        return end;
    }
    let mut start = end;
    while start > 0 && is_lower_hex(bytes[start - 1]) {
        start -= 1;
    }
    let mut stop = end;
    while stop < bytes.len() && is_lower_hex(bytes[stop]) {
        stop += 1;
    }
    // A hex run that is not exactly one whole digest is ordinary prose
    // (a decimal constant, a short hex literal, or repeated filler), so
    // it keeps its exact bytes.
    if stop - start != SHA256_HEX_LEN {
        return end;
    }
    // The run is digest-shaped, and the cut lands inside it: no matter
    // which byte of the token the budget reached, what survives would be
    // a usable-looking abbreviation, so the whole token is omitted
    // instead. Hex bytes are ASCII, so `start` is already a char
    // boundary.
    start
}
