//! Encrypted ASIF images: the `encrcdsa` version 2 container that macOS puts around an ordinary
//! ASIF file when an image is created with a passphrase.
//!
//! The file starts with a header ([`EncryptionHeader`], normally 16 KiB) that holds the
//! parameters and the data keys, wrapped with a key derived from the passphrase. After the header
//! come the encrypted bytes of a complete ASIF file, in blocks of [`BLOCK`] bytes. See
//! `docs/format-encryption.md` for the layout and how it was found.
//!
//! The format has no integrity protection: whoever can change the file can change the decrypted
//! data without the passphrase and without that being noticed.

mod header;
mod keys;
mod storage;

pub use header::{EncryptionHeader, PassphraseEntry};
pub use keys::{Keys, new_header, unlock};
pub use storage::EncryptedStorage;

/// The first eight bytes of an encrypted image.
pub const MAGIC: &[u8; 8] = b"encrcdsa";

/// Size of the blocks the payload is encrypted in, each with its own IV.
pub const BLOCK: usize = 512;

/// True if `first_bytes`, the start of a file, is the start of an encrypted image.
pub fn is_encrypted(first_bytes: &[u8]) -> bool {
    first_bytes.starts_with(MAGIC)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_encrypted_looks_at_the_magic() {
        assert!(is_encrypted(b"encrcdsa\0\0\0\x02"));
        assert!(is_encrypted(b"encrcdsa"));
        assert!(!is_encrypted(b"encrcds"));
        assert!(!is_encrypted(b"shdw\0\0\0\x01"));
        assert!(!is_encrypted(b""));
    }
}
