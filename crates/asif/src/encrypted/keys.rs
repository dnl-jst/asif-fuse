//! The data keys: unwrapping them with a passphrase, and making new ones.

use super::header::{EncryptionHeader, HEADER_SIZE, MAX_ITERATIONS, PassphraseEntry};
use crate::Error;
use aes::Aes192;
use aes::cipher::block_padding::Pkcs7;
use aes::cipher::{BlockModeDecrypt, BlockModeEncrypt, KeyIvInit};
use sha1::Sha1;
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

/// Marker after the two keys in the unwrapped blob.
const CKIE: &[u8; 4] = b"CKIE";
/// Unwrapped blob: AES key (32), HMAC key (20), `CKIE`, a zero byte.
const UNWRAPPED: usize = 57;

/// The keys of an encrypted image's payload: the AES-256 key the blocks are encrypted with and the
/// HMAC-SHA1 key their IVs are derived from. Zeroed when dropped; deliberately neither `Debug`
/// nor `Clone`, so they are neither printed nor copied by accident.
pub struct Keys {
    aes: [u8; 32],
    hmac: [u8; 20],
}

impl Keys {
    /// The keys as 52 bytes, AES key first, for handing them to another process.
    pub fn to_bytes(&self) -> Zeroizing<[u8; 52]> {
        let mut b = Zeroizing::new([0; 52]);
        b[..32].copy_from_slice(&self.aes);
        b[32..].copy_from_slice(&self.hmac);
        b
    }

    /// The keys from the 52 bytes [`to_bytes`](Self::to_bytes) gave.
    pub fn from_bytes(bytes: &[u8; 52]) -> Keys {
        Keys {
            aes: bytes[..32].try_into().unwrap(),
            hmac: bytes[32..].try_into().unwrap(),
        }
    }

    /// The AES-256 key of the payload.
    pub(crate) fn aes_key(&self) -> &[u8; 32] {
        &self.aes
    }

    /// The HMAC-SHA1 key the IV of each payload block is derived from.
    pub(crate) fn hmac_key(&self) -> &[u8; 20] {
        &self.hmac
    }
}

impl Zeroize for Keys {
    fn zeroize(&mut self) {
        self.aes.zeroize();
        self.hmac.zeroize();
    }
}

impl Drop for Keys {
    fn drop(&mut self) {
        self.zeroize();
    }
}

impl ZeroizeOnDrop for Keys {}

/// Unwrap the keys of an encrypted image with `passphrase`, trying each passphrase entry in turn.
///
/// The passphrase is used as the exact bytes given, as macOS does: no Unicode normalisation,
/// no trimming. Entries with an iteration count outside 1 to 10 000 000 are skipped, as
/// [`EncryptionHeader::parse`] refuses them, so a header built by hand cannot make unlocking
/// take hours. [`Error::WrongPassphrase`] if no entry unwraps.
pub fn unlock(header: &EncryptionHeader, passphrase: &[u8]) -> Result<Keys, Error> {
    header
        .passphrases
        .iter()
        .filter(|entry| tried(entry))
        .find_map(|entry| {
            let kek = kek(passphrase, &entry.salt, entry.iterations);
            unwrap(&kek, &entry.wrap_iv, &entry.wrapped)
        })
        .ok_or(Error::WrongPassphrase)
}

/// Whether [`unlock`] tries `entry`: only with an iteration count [`EncryptionHeader::parse`]
/// accepts.
fn tried(entry: &PassphraseEntry) -> bool {
    (1..=MAX_ITERATIONS).contains(&entry.iterations)
}

/// The random values of a new header; given by the caller only in tests.
pub(crate) struct Secrets {
    pub(crate) aes: [u8; 32],
    pub(crate) hmac: [u8; 20],
    pub(crate) salt: [u8; 20],
    pub(crate) wrap_iv: [u8; 8],
    pub(crate) uuid: [u8; 16],
}

impl Drop for Secrets {
    fn drop(&mut self) {
        self.aes.zeroize();
        self.hmac.zeroize();
    }
}

/// Fill `buf` from the operating system's random number generator.
fn random(buf: &mut [u8]) -> Result<(), Error> {
    let mut filled = 0;
    while filled < buf.len() {
        match rustix::rand::getrandom(&mut buf[filled..], rustix::rand::GetRandomFlags::empty()) {
            Ok(n) => filled += n,
            Err(rustix::io::Errno::INTR) => {}
            Err(e) => return Err(Error::Io(e.into())),
        }
    }
    Ok(())
}

/// A header for a new image, in the layout macOS writes, with one passphrase entry, and its keys.
/// The keys, the salt, the wrap IV and the UUID (version 4) are fresh random values from the
/// operating system. `iterations` is the PBKDF2 count, 1 to 10 000 000.
pub fn new_header(passphrase: &[u8], iterations: u32) -> Result<(EncryptionHeader, Keys), Error> {
    let mut s = Secrets {
        aes: [0; 32],
        hmac: [0; 20],
        salt: [0; 20],
        wrap_iv: [0; 8],
        uuid: [0; 16],
    };
    random(&mut s.aes)?;
    random(&mut s.hmac)?;
    random(&mut s.salt)?;
    random(&mut s.wrap_iv)?;
    random(&mut s.uuid)?;
    s.uuid[6] = (s.uuid[6] & 0x0f) | 0x40;
    s.uuid[8] = (s.uuid[8] & 0x3f) | 0x80;
    new_header_with(passphrase, iterations, s)
}

/// [`new_header`] with the random values given.
pub(crate) fn new_header_with(
    passphrase: &[u8],
    iterations: u32,
    secrets: Secrets,
) -> Result<(EncryptionHeader, Keys), Error> {
    if !(1..=MAX_ITERATIONS).contains(&iterations) {
        return Err(Error::InvalidOptions(format!(
            "iteration count {iterations} is outside 1 to {MAX_ITERATIONS}"
        )));
    }
    let keys = Keys {
        aes: secrets.aes,
        hmac: secrets.hmac,
    };
    let mut plain = Zeroizing::new([0; UNWRAPPED]);
    plain[..52].copy_from_slice(&*keys.to_bytes());
    plain[52..56].copy_from_slice(CKIE);
    let kek = kek(passphrase, &secrets.salt, iterations);
    let entry = PassphraseEntry {
        iterations,
        salt: secrets.salt,
        wrap_iv: secrets.wrap_iv,
        wrapped: wrap(&kek, &secrets.wrap_iv, &plain),
    };
    let header = EncryptionHeader {
        uuid: secrets.uuid,
        data_offset: HEADER_SIZE as u64,
        passphrases: vec![entry],
    };
    Ok((header, keys))
}

/// The key-encryption key: PBKDF2-HMAC-SHA1 of the passphrase, 24 bytes for AES-192.
fn kek(passphrase: &[u8], salt: &[u8; 20], iterations: u32) -> Zeroizing<[u8; 24]> {
    let mut k = Zeroizing::new([0; 24]);
    pbkdf2::pbkdf2_hmac::<Sha1>(passphrase, salt, iterations, &mut k[..]);
    k
}

/// The 16-byte IV of the key wrap: the eight stored bytes, then eight zero bytes.
fn wrap_iv16(iv: &[u8; 8]) -> [u8; 16] {
    let mut full = [0; 16];
    full[..8].copy_from_slice(iv);
    full
}

/// AES-192-CBC with PKCS#7 padding of the 57-byte blob.
fn wrap(kek: &[u8; 24], iv: &[u8; 8], plain: &[u8; UNWRAPPED]) -> [u8; 64] {
    let mut buf = Zeroizing::new([0; 64]);
    buf[..UNWRAPPED].copy_from_slice(plain);
    cbc::Encryptor::<Aes192>::new(kek.into(), &wrap_iv16(iv).into())
        .encrypt_padded::<Pkcs7>(&mut buf[..], UNWRAPPED)
        .expect("57 bytes pad to 64");
    *buf
}

/// The keys in a wrapped blob, or `None` if it does not unwrap with this key-encryption key: bad
/// padding, or not the length and the marker of a key blob.
fn unwrap(kek: &[u8; 24], iv: &[u8; 8], wrapped: &[u8; 64]) -> Option<Keys> {
    let mut buf = Zeroizing::new(*wrapped);
    let plain = cbc::Decryptor::<Aes192>::new(kek.into(), &wrap_iv16(iv).into())
        .decrypt_padded::<Pkcs7>(&mut buf[..])
        .ok()?;
    if plain.len() != UNWRAPPED || &plain[52..56] != CKIE || plain[56] != 0 {
        return None;
    }
    Some(Keys {
        aes: plain[..32].try_into().unwrap(),
        hmac: plain[32..52].try_into().unwrap(),
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::encrypted::header::EncryptionHeader;
    use crate::{Error, FileStorage};
    use std::path::Path;

    /// Fixed secrets for deterministic tests.
    pub(crate) fn fixed_secrets() -> Secrets {
        Secrets {
            aes: std::array::from_fn(|i| 0x20 + i as u8),
            hmac: std::array::from_fn(|i| 0x40 + i as u8),
            salt: std::array::from_fn(|i| 1 + i as u8),
            wrap_iv: std::array::from_fn(|i| 0xA0 + i as u8),
            uuid: std::array::from_fn(|i| 0x60 + i as u8),
        }
    }

    fn fixed_key_bytes() -> [u8; 52] {
        std::array::from_fn(|i| {
            if i < 32 {
                0x20 + i as u8
            } else {
                0x40 + (i - 32) as u8
            }
        })
    }

    #[test]
    fn unlock_finds_the_keys() {
        let (header, keys) = new_header_with(b"pw", 1000, fixed_secrets()).unwrap();
        assert_eq!(*keys.to_bytes(), fixed_key_bytes());
        let unlocked = unlock(&header, b"pw").unwrap();
        assert_eq!(*unlocked.to_bytes(), *keys.to_bytes());
        assert_eq!(unlocked.aes_key()[..], fixed_key_bytes()[..32]);
        assert_eq!(unlocked.hmac_key()[..], fixed_key_bytes()[32..]);
    }

    #[test]
    fn wrong_passphrase_is_reported() {
        let (header, _) = new_header_with(b"pw", 1000, fixed_secrets()).unwrap();
        for wrong in [&b"pW"[..], b"", b"p", b"pw\n", b"pw\0\0x"] {
            assert!(matches!(
                unlock(&header, wrong),
                Err(Error::WrongPassphrase)
            ));
        }
        // A property of PBKDF2-HMAC, not of this code: HMAC pads a short key with zero bytes, so
        // trailing zero bytes of a passphrase make no difference.
        assert!(unlock(&header, b"pw\0").is_ok());
    }

    #[test]
    fn unwrapped_blob_needs_ckie() {
        let (mut header, _) = new_header_with(b"pw", 1000, fixed_secrets()).unwrap();
        let entry = &mut header.passphrases[0];
        let kek = kek(b"pw", &entry.salt, entry.iterations);
        let mut plain = [0u8; UNWRAPPED];
        plain[..52].copy_from_slice(&fixed_key_bytes());
        plain[52..56].copy_from_slice(b"CKIF");
        entry.wrapped = wrap(&kek, &entry.wrap_iv, &plain);
        assert!(matches!(
            unlock(&header, b"pw"),
            Err(Error::WrongPassphrase)
        ));
        // With the marker but a different last byte.
        plain[52..56].copy_from_slice(CKIE);
        plain[56] = 1;
        header.passphrases[0].wrapped = wrap(&kek, &header.passphrases[0].wrap_iv, &plain);
        assert!(matches!(
            unlock(&header, b"pw"),
            Err(Error::WrongPassphrase)
        ));
        plain[56] = 0;
        header.passphrases[0].wrapped = wrap(&kek, &header.passphrases[0].wrap_iv, &plain);
        assert!(unlock(&header, b"pw").is_ok());
    }

    #[test]
    fn the_second_passphrase_entry_can_unlock() {
        let (mut header, keys) = new_header_with(b"pw", 1000, fixed_secrets()).unwrap();
        let (other, _) = new_header_with(b"other", 1000, fixed_secrets()).unwrap();
        header.passphrases.insert(0, other.passphrases[0].clone());
        let unlocked = unlock(&header, b"pw").unwrap();
        assert_eq!(*unlocked.to_bytes(), *keys.to_bytes());
    }

    #[test]
    fn unlock_skips_entries_with_iteration_counts_parse_refuses() {
        let (mut header, keys) = new_header_with(b"pw", 1000, fixed_secrets()).unwrap();
        let with = |iterations| PassphraseEntry {
            iterations,
            ..header.passphrases[0].clone()
        };
        // The filter itself, at the limits: what would take hours is never tried.
        for (iterations, expected) in [
            (0, false),
            (1, true),
            (MAX_ITERATIONS, true),
            (MAX_ITERATIONS + 1, false),
            (u32::MAX, false),
        ] {
            assert_eq!(tried(&with(iterations)), expected, "{iterations}");
        }
        // And `unlock` applies it, shown with a count that is quick to try: PBKDF2 with 0
        // rounds equals 1 round, so this entry, wrapped with 1 round and stored with 0, would
        // unlock if it were tried.
        let (mut one, _) = new_header_with(b"pw", 1, fixed_secrets()).unwrap();
        assert!(unlock(&one, b"pw").is_ok());
        let mut zero = one.passphrases.remove(0);
        zero.iterations = 0;
        header.passphrases.insert(0, zero.clone());
        assert_eq!(
            *unlock(&header, b"pw").unwrap().to_bytes(),
            *keys.to_bytes()
        );
        header.passphrases = vec![zero];
        assert!(matches!(
            unlock(&header, b"pw"),
            Err(Error::WrongPassphrase)
        ));
    }

    #[test]
    fn known_answer() {
        // Cross-checked with independent tools:
        //   python3 -c "import hashlib; print(hashlib.pbkdf2_hmac('sha1',
        //       b'asif-test-passphrase-1', bytes(range(1, 21)), 1000, 24).hex())"
        //   -> KEK below
        //   python3 -c "import sys; sys.stdout.buffer.write(bytes(range(0x20, 0x40))
        //       + bytes(range(0x40, 0x54)) + b'CKIE\0')" |
        //   openssl enc -aes-192-cbc -K <KEK> -iv a0a1a2a3a4a5a6a70000000000000000 | xxd -p
        //   -> WRAPPED below
        const KEK: &str = "4da8812fabd2f2e3372a66c1146da5bb7d96dbc91e99724e";
        const WRAPPED: &str = concat!(
            "282076717b3e227cc552a20ea150e81fc888fe3045880a8ba301e441b765434f",
            "07b6137da7511abc76341545b84c8fbadf3c13b57dc8f6eb3ca55da0036eb647"
        );
        let secrets = fixed_secrets();
        let k = kek(b"asif-test-passphrase-1", &secrets.salt, 1000);
        assert_eq!(hex(&k[..]), KEK);
        let (header, _) = new_header_with(b"asif-test-passphrase-1", 1000, secrets).unwrap();
        assert_eq!(hex(&header.passphrases[0].wrapped), WRAPPED);
    }

    fn hex(b: &[u8]) -> String {
        b.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn keys_bytes_round_trip() {
        let keys = Keys::from_bytes(&fixed_key_bytes());
        assert_eq!(*keys.to_bytes(), fixed_key_bytes());
        let mut keys = keys;
        keys.zeroize();
        assert_eq!(*keys.to_bytes(), [0; 52]);
    }

    #[test]
    fn new_header_uses_fresh_random_values() {
        let (a, ka) = new_header(b"pw", 1000).unwrap();
        let (b, kb) = new_header(b"pw", 1000).unwrap();
        assert_ne!(*ka.to_bytes(), *kb.to_bytes());
        assert_ne!(a.uuid, b.uuid);
        assert_ne!(a.passphrases[0].salt, b.passphrases[0].salt);
        assert_ne!(a.passphrases[0].wrap_iv, b.passphrases[0].wrap_iv);
        for h in [&a, &b] {
            assert_eq!(h.uuid[6] >> 4, 4, "UUID version 4");
            assert_eq!(h.uuid[8] >> 6, 0b10, "UUID variant");
            assert_eq!(h.data_offset, 0x4000);
            assert_eq!(EncryptionHeader::parse(&h.serialize()).unwrap(), *h);
        }
        assert_eq!(*unlock(&a, b"pw").unwrap().to_bytes(), *ka.to_bytes());
        assert_eq!(*unlock(&b, b"pw").unwrap().to_bytes(), *kb.to_bytes());
    }

    #[test]
    fn new_header_refuses_bad_iteration_counts() {
        for n in [0, 10_000_001] {
            assert!(matches!(
                new_header(b"pw", n),
                Err(Error::InvalidOptions(_))
            ));
        }
    }

    fn check_sample(path: &Path, right: &[u8], wrong: &[u8]) {
        let file = std::fs::File::open(path).unwrap();
        let header = EncryptionHeader::read(&FileStorage::new(file)).unwrap();
        // The layout new images get is exactly the one macOS wrote.
        let raw = std::fs::read(path).unwrap();
        assert!(header.serialize() == raw[..0x4000], "{}", path.display());
        assert!(unlock(&header, right).is_ok(), "{}", path.display());
        assert!(
            matches!(unlock(&header, wrong), Err(Error::WrongPassphrase)),
            "{}",
            path.display()
        );
        eprintln!("unlocked {}", path.display());
    }

    /// Images made by macOS, outside the repository: `ASIF_TEST_ENCRYPTED` names the directory
    /// with `enc-none-a.asif` and `enc-none-p2.asif`; `ASIF_TEST_ENCRYPTED_UMLAUT` (optional)
    /// the one with `enc-nfc.asif` and `enc-nfd.asif`.
    #[test]
    #[ignore = "needs images made by macOS (ASIF_TEST_ENCRYPTED)"]
    fn unlocks_macos_samples() {
        const P1: &[u8] = b"asif-test-passphrase-1";
        const P2: &[u8] = b"zweite-test-phrase-2";
        let Some(dir) = std::env::var_os("ASIF_TEST_ENCRYPTED") else {
            eprintln!("skipped: ASIF_TEST_ENCRYPTED is not set");
            return;
        };
        let dir = Path::new(&dir);
        check_sample(&dir.join("enc-none-a.asif"), P1, P2);
        check_sample(&dir.join("enc-none-p2.asif"), P2, P1);
        let Some(umlaut) = std::env::var_os("ASIF_TEST_ENCRYPTED_UMLAUT") else {
            eprintln!("skipped: ASIF_TEST_ENCRYPTED_UMLAUT is not set");
            return;
        };
        let umlaut = Path::new(&umlaut);
        let nfc = "Prüfung-äöüß-1".as_bytes();
        // The same text with combining diaeresis marks (NFD); ß has no decomposition.
        let nfd = "Pru\u{308}fung-a\u{308}o\u{308}u\u{308}ß-1".as_bytes();
        assert_ne!(nfc, nfd);
        check_sample(&umlaut.join("enc-nfc.asif"), nfc, nfd);
        check_sample(&umlaut.join("enc-nfd.asif"), nfd, nfc);
    }
}
