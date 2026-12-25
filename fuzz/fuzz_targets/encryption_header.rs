//! Parsing the header of an encrypted image and unlocking it: never a panic or a huge
//! allocation. A header that parses serializes to bytes that parse to the same header.
#![no_main]

use asif::encrypted::{EncryptionHeader, Keys, PassphraseEntry};
use libfuzzer_sys::fuzz_target;

/// A valid 16 KiB header from the first bytes of `data`, then damaged at the offsets the rest of
/// `data` names. Inputs of 16 KiB are too long for libFuzzer to find on its own.
fn damaged_header(data: &[u8]) -> Vec<u8> {
    let mut bytes = data.iter().copied().chain(std::iter::repeat(0));
    let mut take = |n: usize| bytes.by_ref().take(n).collect::<Vec<u8>>();
    let entries = 1 + take(1)[0] as usize % 3;
    let header = EncryptionHeader {
        uuid: take(16).try_into().unwrap(),
        data_offset: 0x4000,
        passphrases: (0..entries)
            .map(|_| PassphraseEntry {
                iterations: 1 + u32::from(take(1)[0] % 4),
                salt: take(20).try_into().unwrap(),
                wrap_iv: take(8).try_into().unwrap(),
                wrapped: take(64).try_into().unwrap(),
            })
            .collect(),
    };
    let mut raw = header.serialize();
    let used = (1 + 16 + entries * 93).min(data.len());
    for patch in data[used..].chunks_exact(3) {
        // Mostly the fields at the start: the fixed header and the first entries.
        let offset = usize::from(u16::from_le_bytes([patch[0], patch[1]])) % 0x800;
        raw[offset] = patch[2];
    }
    raw
}

fuzz_target!(|data: &[u8]| {
    let raw = match data.split_first() {
        Some((&mode, rest)) if mode & 1 == 1 => damaged_header(rest),
        _ => data.to_vec(),
    };
    let Ok(mut header) = EncryptionHeader::parse(&raw) else {
        return;
    };
    assert_eq!(
        EncryptionHeader::parse(&header.serialize()).unwrap(),
        header
    );
    // Up to ten million PBKDF2 iterations are valid; that would take seconds per input.
    for entry in &mut header.passphrases {
        entry.iterations = entry.iterations.min(16);
    }
    let _ = Keys::unlock(&header, b"x");
});
