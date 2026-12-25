//! The `encrcdsa` version 2 header and its passphrase key entries. All integers are big endian.

use super::{BLOCK, MAGIC};
use crate::{Error, Storage};

/// Data offset of the images macOS makes and of the images [`new_header`](super::new_header)
/// makes: the payload starts at 16 KiB. Smaller data offsets are refused.
pub(crate) const HEADER_SIZE: usize = 0x4000;
/// Largest accepted data offset; bounds the memory a hostile file can make us allocate.
const MAX_DATA_OFFSET: usize = 1 << 20;
/// Most key entries accepted. macOS writes one; with at most 16, any parsed header can be
/// serialized again in the macOS layout within 16 KiB.
const MAX_KEY_ENTRIES: usize = 16;
/// Most PBKDF2 iterations accepted. macOS calibrates the count to the machine (250 000 to 303 030
/// in the samples); the limit leaves room for faster machines and keeps a hostile file from
/// making unlocking take hours.
pub(crate) const MAX_ITERATIONS: u32 = 10_000_000;

const VERSION: u32 = 2;
const DATA_IV_SIZE: u32 = 16;
const DATA_CIPHER_MODE: u32 = 5;
const CIPHER_AES: u32 = 0x8000_0001;
const DATA_KEY_BITS: u32 = 256;
const IV_GENERATOR_HMAC_SHA1: u32 = 0x5b;
const IV_GENERATOR_KEY_BITS: u32 = 160;

const DATA_OFFSET_FIELD: usize = 0x40;
const ENTRY_COUNT_FIELD: usize = 0x48;
const ENTRY_TABLE: usize = 0x4C;
const ENTRY_RECORD: usize = 20;

const ENTRY_PASSPHRASE: u32 = 1;
const PASSPHRASE_ENTRY_OFFSET: usize = 0x1dc;
const PASSPHRASE_ENTRY_SIZE: usize = 0x268;
/// Bytes of a passphrase entry that hold fields; the rest of its 0x268 bytes are zero.
const PASSPHRASE_FIELDS: usize = 168;

const KDF_PBKDF2: u32 = 103;
const SALT_LEN: usize = 20;
const WRAP_IV_LEN: usize = 8;
const WRAP_KEY_BITS: u32 = 192;
const PADDING_PKCS7: u32 = 7;
const MODE_CBC: u32 = 6;
const WRAPPED_LEN: usize = 64;

/// One way to unlock the image: the data keys, wrapped with a key derived from a passphrase.
/// None of this is secret; it is stored in the file as it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PassphraseEntry {
    /// PBKDF2-HMAC-SHA1 iteration count.
    pub iterations: u32,
    pub salt: [u8; 20],
    /// The first eight bytes of the IV for unwrapping; the other eight are zero.
    pub wrap_iv: [u8; 8],
    /// AES-192-CBC of the AES key, the HMAC key, `CKIE` and a zero byte, PKCS#7 padded.
    pub wrapped: [u8; 64],
}

/// The parsed header of an encrypted image.
///
/// The fields that only have one supported value (version, cipher, IV generator, block size, ...)
/// are checked by [`parse`](Self::parse) and written by [`serialize`](Self::serialize), not kept.
/// Key entries of other types than passphrase are skipped and not kept either: the header of an
/// existing image is never written back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncryptionHeader {
    pub uuid: [u8; 16],
    /// Where the encrypted payload starts, a multiple of [`BLOCK`].
    pub data_offset: u64,
    /// The passphrase key entries, in the order of the entry table.
    pub passphrases: Vec<PassphraseEntry>,
}

fn be32(b: &[u8], o: usize) -> u32 {
    u32::from_be_bytes(b[o..o + 4].try_into().unwrap())
}

fn be64(b: &[u8], o: usize) -> u64 {
    u64::from_be_bytes(b[o..o + 8].try_into().unwrap())
}

fn put32(b: &mut [u8], o: usize, v: u32) {
    b[o..o + 4].copy_from_slice(&v.to_be_bytes());
}

fn put64(b: &mut [u8], o: usize, v: u64) {
    b[o..o + 8].copy_from_slice(&v.to_be_bytes());
}

fn truncated() -> Error {
    Error::Corrupt("encryption header is truncated".into())
}

/// Refuse a field that does not have the one supported value.
fn expect(b: &[u8], o: usize, want: u32, name: &str, hex: bool) -> Result<(), Error> {
    let got = be32(b, o);
    match (got == want, hex) {
        (true, _) => Ok(()),
        (false, true) => Err(Error::Unsupported(format!("encryption: {name} {got:#x}"))),
        (false, false) => Err(Error::Unsupported(format!("encryption: {name} {got}"))),
    }
}

/// Check the data offset field before anything relies on it.
fn data_offset(value: u64) -> Result<usize, Error> {
    match usize::try_from(value) {
        Ok(v) if v.is_multiple_of(BLOCK) && (HEADER_SIZE..=MAX_DATA_OFFSET).contains(&v) => Ok(v),
        _ => Err(Error::Unsupported(format!(
            "encryption: data offset {value:#x}"
        ))),
    }
}

impl EncryptionHeader {
    /// Parse the header from `raw`, the first `data_offset` bytes of the file (16 KiB for every
    /// image seen so far). Bytes after the data offset are ignored.
    ///
    /// Errors: [`Error::NotAsif`] without the magic, [`Error::Corrupt`] for a truncated header or
    /// key entries outside it, [`Error::Unsupported`] for values other than the ones macOS
    /// writes, or without any passphrase entry.
    pub fn parse(raw: &[u8]) -> Result<Self, Error> {
        if !super::is_encrypted(raw) {
            return Err(Error::NotAsif);
        }
        if raw.len() < ENTRY_TABLE {
            return Err(truncated());
        }
        expect(raw, 0x08, VERSION, "header version", false)?;
        expect(raw, 0x0C, DATA_IV_SIZE, "data cipher IV size", false)?;
        expect(raw, 0x10, DATA_CIPHER_MODE, "data cipher mode", false)?;
        expect(raw, 0x14, CIPHER_AES, "data cipher", true)?;
        expect(raw, 0x18, DATA_KEY_BITS, "data key bits", false)?;
        expect(raw, 0x1C, IV_GENERATOR_HMAC_SHA1, "IV generator", true)?;
        expect(
            raw,
            0x20,
            IV_GENERATOR_KEY_BITS,
            "IV generator key bits",
            false,
        )?;
        expect(raw, 0x34, BLOCK as u32, "data block size", false)?;
        let offset = data_offset(be64(raw, DATA_OFFSET_FIELD))?;
        if raw.len() < offset {
            return Err(truncated());
        }
        let raw = &raw[..offset];
        let count = be32(raw, ENTRY_COUNT_FIELD) as usize;
        if count > MAX_KEY_ENTRIES {
            return Err(Error::Unsupported(format!(
                "encryption: {count} key entries"
            )));
        }
        let table_end = ENTRY_TABLE + count * ENTRY_RECORD;
        let mut passphrases = Vec::new();
        for i in 0..count {
            let record = ENTRY_TABLE + i * ENTRY_RECORD;
            let kind = be32(raw, record);
            let (start, size) = (be64(raw, record + 4), be64(raw, record + 12));
            let inside = start
                .checked_add(size)
                .is_some_and(|end| start >= table_end as u64 && end <= offset as u64);
            if !inside {
                return Err(Error::Corrupt(format!(
                    "key entry {i} at {start:#x}, {size:#x} bytes, lies outside the header"
                )));
            }
            if kind != ENTRY_PASSPHRASE {
                continue;
            }
            // Both fit in usize: the entry lies inside `raw`.
            let entry = &raw[start as usize..(start + size) as usize];
            passphrases.push(PassphraseEntry::parse(entry, i)?);
        }
        if passphrases.is_empty() {
            return Err(Error::Unsupported("encryption: no passphrase entry".into()));
        }
        Ok(EncryptionHeader {
            uuid: raw[0x24..0x34].try_into().unwrap(),
            data_offset: offset as u64,
            passphrases,
        })
    }

    /// Read and parse the header at the start of `storage`.
    pub fn read<S: Storage>(storage: &S) -> Result<Self, Error> {
        let len = storage.len()?;
        let mut head = [0; ENTRY_TABLE];
        let n = len.min(ENTRY_TABLE as u64) as usize;
        storage.read_exact_at(&mut head[..n], 0)?;
        if !super::is_encrypted(&head[..n]) {
            return Err(Error::NotAsif);
        }
        if n < ENTRY_TABLE {
            return Err(truncated());
        }
        let offset = data_offset(be64(&head, DATA_OFFSET_FIELD))?;
        if len < offset as u64 {
            return Err(truncated());
        }
        let mut raw = vec![0; offset];
        storage.read_exact_at(&mut raw, 0)?;
        Self::parse(&raw)
    }

    /// The header as stored: exactly `data_offset` bytes, in the layout of the images macOS makes
    /// (passphrase entries from 0x1dc, 0x268 bytes each), every unused byte zero.
    ///
    /// # Panics
    ///
    /// If the header could not have come from [`parse`](Self::parse) or
    /// [`new_header`](super::new_header): a data offset that is not a multiple of 512 or lies
    /// outside 16 KiB to 1 MiB, or more than 16 passphrase entries.
    pub fn serialize(&self) -> Vec<u8> {
        let offset = data_offset(self.data_offset).expect("valid data offset");
        assert!(
            self.passphrases.len() <= MAX_KEY_ENTRIES,
            "too many entries"
        );
        let mut b = vec![0; offset];
        b[..8].copy_from_slice(MAGIC);
        put32(&mut b, 0x08, VERSION);
        put32(&mut b, 0x0C, DATA_IV_SIZE);
        put32(&mut b, 0x10, DATA_CIPHER_MODE);
        put32(&mut b, 0x14, CIPHER_AES);
        put32(&mut b, 0x18, DATA_KEY_BITS);
        put32(&mut b, 0x1C, IV_GENERATOR_HMAC_SHA1);
        put32(&mut b, 0x20, IV_GENERATOR_KEY_BITS);
        b[0x24..0x34].copy_from_slice(&self.uuid);
        put32(&mut b, 0x34, BLOCK as u32);
        // 0x38: data size, 0 as macOS leaves it.
        put64(&mut b, DATA_OFFSET_FIELD, self.data_offset);
        put32(&mut b, ENTRY_COUNT_FIELD, self.passphrases.len() as u32);
        for (i, entry) in self.passphrases.iter().enumerate() {
            let record = ENTRY_TABLE + i * ENTRY_RECORD;
            let start = PASSPHRASE_ENTRY_OFFSET + i * PASSPHRASE_ENTRY_SIZE;
            put32(&mut b, record, ENTRY_PASSPHRASE);
            put64(&mut b, record + 4, start as u64);
            put64(&mut b, record + 12, PASSPHRASE_ENTRY_SIZE as u64);
            entry.write(&mut b[start..start + PASSPHRASE_ENTRY_SIZE]);
        }
        b
    }
}

impl PassphraseEntry {
    fn parse(e: &[u8], index: usize) -> Result<Self, Error> {
        if e.len() < PASSPHRASE_FIELDS {
            return Err(Error::Corrupt(format!(
                "passphrase entry {index} is {} bytes long",
                e.len()
            )));
        }
        expect(e, 0, KDF_PBKDF2, "key derivation", false)?;
        let iterations = be32(e, 8);
        if !(1..=MAX_ITERATIONS).contains(&iterations) {
            return Err(Error::Unsupported(format!(
                "encryption: iteration count {iterations}"
            )));
        }
        expect(e, 12, SALT_LEN as u32, "salt length", false)?;
        expect(e, 48, WRAP_IV_LEN as u32, "wrap IV length", false)?;
        expect(e, 84, WRAP_KEY_BITS, "key wrap key bits", false)?;
        expect(e, 88, CIPHER_AES, "key wrap cipher", true)?;
        expect(e, 92, PADDING_PKCS7, "key wrap padding", false)?;
        expect(e, 96, MODE_CBC, "key wrap mode", false)?;
        expect(e, 100, WRAPPED_LEN as u32, "wrapped key length", false)?;
        Ok(PassphraseEntry {
            iterations,
            salt: e[16..16 + SALT_LEN].try_into().unwrap(),
            wrap_iv: e[52..52 + WRAP_IV_LEN].try_into().unwrap(),
            wrapped: e[104..104 + WRAPPED_LEN].try_into().unwrap(),
        })
    }

    /// Write the entry into `e`, which is zero.
    fn write(&self, e: &mut [u8]) {
        put32(e, 0, KDF_PBKDF2);
        // 4: the PRNG of the key derivation, 0 as macOS writes it.
        put32(e, 8, self.iterations);
        put32(e, 12, SALT_LEN as u32);
        e[16..16 + SALT_LEN].copy_from_slice(&self.salt);
        put32(e, 48, WRAP_IV_LEN as u32);
        e[52..52 + WRAP_IV_LEN].copy_from_slice(&self.wrap_iv);
        put32(e, 84, WRAP_KEY_BITS);
        put32(e, 88, CIPHER_AES);
        put32(e, 92, PADDING_PKCS7);
        put32(e, 96, MODE_CBC);
        put32(e, 100, WRAPPED_LEN as u32);
        e[104..104 + WRAPPED_LEN].copy_from_slice(&self.wrapped);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encrypted::keys::{new_header_with, tests::fixed_secrets};
    use crate::encrypted::{Keys, MAGIC};
    use crate::{Error, Storage};
    use std::io;

    const E: usize = 0x1dc;

    fn be32(b: &[u8], o: usize) -> u32 {
        u32::from_be_bytes(b[o..o + 4].try_into().unwrap())
    }

    fn be64(b: &[u8], o: usize) -> u64 {
        u64::from_be_bytes(b[o..o + 8].try_into().unwrap())
    }

    fn put32(b: &mut [u8], o: usize, v: u32) {
        b[o..o + 4].copy_from_slice(&v.to_be_bytes());
    }

    fn put64(b: &mut [u8], o: usize, v: u64) {
        b[o..o + 8].copy_from_slice(&v.to_be_bytes());
    }

    fn sample() -> (EncryptionHeader, Vec<u8>) {
        let (header, _) = new_header_with(b"pw", 1000, fixed_secrets()).unwrap();
        let raw = header.serialize();
        (header, raw)
    }

    #[test]
    fn header_round_trip() {
        let (header, raw) = sample();
        assert_eq!(raw.len(), 0x4000);
        assert_eq!(&raw[..8], MAGIC);
        assert_eq!(be32(&raw, 8), 2);
        assert_eq!(be32(&raw, 0x0C), 16);
        assert_eq!(be32(&raw, 0x10), 5);
        assert_eq!(be32(&raw, 0x14), 0x8000_0001);
        assert_eq!(be32(&raw, 0x18), 256);
        assert_eq!(be32(&raw, 0x1C), 0x5b);
        assert_eq!(be32(&raw, 0x20), 160);
        assert_eq!(raw[0x24..0x34], header.uuid);
        assert_eq!(be32(&raw, 0x34), 512);
        assert_eq!(be64(&raw, 0x38), 0);
        assert_eq!(be64(&raw, 0x40), 0x4000);
        assert_eq!(be32(&raw, 0x48), 1);
        assert_eq!(be32(&raw, 0x4C), 1);
        assert_eq!(be64(&raw, 0x50), 0x1dc);
        assert_eq!(be64(&raw, 0x58), 0x268);
        let entry = &header.passphrases[0];
        assert_eq!(be32(&raw, E), 103);
        assert_eq!(be32(&raw, E + 8), 1000);
        assert_eq!(be32(&raw, E + 12), 20);
        assert_eq!(raw[E + 16..E + 36], entry.salt);
        assert_eq!(be32(&raw, E + 48), 8);
        assert_eq!(raw[E + 52..E + 60], entry.wrap_iv);
        assert_eq!(be32(&raw, E + 84), 192);
        assert_eq!(be32(&raw, E + 88), 0x8000_0001);
        assert_eq!(be32(&raw, E + 92), 7);
        assert_eq!(be32(&raw, E + 96), 6);
        assert_eq!(be32(&raw, E + 100), 64);
        assert_eq!(raw[E + 104..E + 168], entry.wrapped);
        assert_eq!(EncryptionHeader::parse(&raw).unwrap(), header);

        // Every byte outside the fields above is zero.
        let fields = [
            0..0x60,
            E..E + 16,
            E + 16..E + 36,
            E + 48..E + 60,
            E + 84..E + 168,
        ];
        for (i, &b) in raw.iter().enumerate() {
            if !fields.iter().any(|r| r.contains(&i)) {
                assert_eq!(b, 0, "byte {i:#x}");
            }
        }
    }

    #[test]
    fn parse_ignores_bytes_after_the_data_offset() {
        let (header, mut raw) = sample();
        raw.extend_from_slice(&[0xAB; 1000]);
        assert_eq!(EncryptionHeader::parse(&raw).unwrap(), header);
    }

    #[test]
    fn unsupported_fields_are_refused() {
        let cases: &[(usize, u64, bool, &str)] = &[
            // (offset, value, 64 bits, expected part of the message)
            (0x08, 1, false, "version 1"),
            (0x0C, 8, false, "IV size 8"),
            (0x10, 6, false, "data cipher mode 6"),
            (0x34, 4096, false, "block size 4096"),
            (0x40, 0x4001, true, "data offset 0x4001"),
            (0x40, 0x400, true, "data offset 0x400"),
            (0x40, 0x10_0200, true, "data offset 0x100200"),
            (0x14, 0x8000_0002, false, "data cipher 0x80000002"),
            (0x18, 128, false, "data key bits 128"),
            (0x1C, 0x5c, false, "IV generator 0x5c"),
            (0x20, 128, false, "IV generator key bits 128"),
            (0x48, 17, false, "17 key entries"),
            (E, 104, false, "key derivation 104"),
            (E + 8, 0, false, "iteration count 0"),
            (E + 8, 10_000_001, false, "iteration count 10000001"),
            (E + 12, 33, false, "salt length 33"),
            (E + 48, 16, false, "wrap IV length 16"),
            (E + 84, 128, false, "key wrap key bits 128"),
            (E + 88, 0x8000_0002, false, "key wrap cipher 0x80000002"),
            (E + 92, 0, false, "key wrap padding 0"),
            (E + 96, 5, false, "key wrap mode 5"),
            (E + 100, 48, false, "wrapped key length 48"),
        ];
        let (_, raw) = sample();
        for &(offset, value, wide, what) in cases {
            let mut raw = raw.clone();
            if wide {
                put64(&mut raw, offset, value);
            } else {
                put32(&mut raw, offset, value as u32);
            }
            match EncryptionHeader::parse(&raw) {
                Err(Error::Unsupported(m)) => assert!(m.contains(what), "{what}: got {m:?}"),
                other => panic!("{what}: {other:?}"),
            }
        }
    }

    #[test]
    fn other_entry_types_are_skipped() {
        let (header, mut raw) = sample();
        // Type 2 first, at 0x444, then the passphrase entry.
        put32(&mut raw, 0x48, 2);
        put32(&mut raw, 0x4C, 2);
        put64(&mut raw, 0x50, 0x444);
        put64(&mut raw, 0x58, 0x100);
        put32(&mut raw, 0x60, 1);
        put64(&mut raw, 0x64, 0x1dc);
        put64(&mut raw, 0x6C, 0x268);
        raw[0x444..0x544].fill(0xEE);
        let parsed = EncryptionHeader::parse(&raw).unwrap();
        assert_eq!(parsed.passphrases, header.passphrases);
        assert!(Keys::unlock(&parsed, b"pw").is_ok());

        // Only the type 2 entry.
        put32(&mut raw, 0x48, 1);
        match EncryptionHeader::parse(&raw) {
            Err(Error::Unsupported(m)) => assert!(m.contains("no passphrase entry"), "{m}"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn truncated_and_damaged_headers_are_errors() {
        let (_, raw) = sample();
        assert!(matches!(EncryptionHeader::parse(&[]), Err(Error::NotAsif)));
        assert!(matches!(
            EncryptionHeader::parse(b"encrcds"),
            Err(Error::NotAsif)
        ));
        assert!(matches!(
            EncryptionHeader::parse(&[0; 0x4000]),
            Err(Error::NotAsif)
        ));
        for len in [8, 0x47, 0x5f, 0x1dc, 0x3fff] {
            let r = EncryptionHeader::parse(&raw[..len]);
            assert!(
                matches!(r, Err(Error::Corrupt(_))),
                "length {len:#x}: {r:?}"
            );
        }
        let damage: &[(usize, u64, bool)] = &[
            // Entry beyond the header, overflowing, inside the entry table, too short.
            (0x50, 0x3f00, true),
            (0x58, 0x4000, true),
            (0x58, u64::MAX, true),
            (0x50, u64::MAX, true),
            (0x50, 0x40, true),
            (0x58, 167, true),
            // More entries than written: the other records are zero, so entries at offset 0.
            (0x48, 16, false),
        ];
        for &(offset, value, wide) in damage {
            let mut raw = raw.clone();
            if wide {
                put64(&mut raw, offset, value);
            } else {
                put32(&mut raw, offset, value as u32);
            }
            let r = EncryptionHeader::parse(&raw);
            assert!(
                matches!(r, Err(Error::Corrupt(_))),
                "{offset:#x}={value:#x}: {r:?}"
            );
        }
        // Any single damaged byte: an error or a header, never a panic.
        for i in 0..0x290 {
            for v in [0x00, 0x01, 0x7F, 0x80, 0xFF] {
                let mut raw = raw.clone();
                raw[i] ^= v;
                let _ = EncryptionHeader::parse(&raw);
            }
        }
    }

    #[test]
    fn serialize_round_trips_several_passphrase_entries() {
        let (mut header, _) = sample();
        let mut second = header.passphrases[0].clone();
        second.iterations = 2000;
        second.salt[0] ^= 1;
        header.passphrases.push(second);
        let raw = header.serialize();
        assert_eq!(be32(&raw, 0x48), 2);
        assert_eq!(be64(&raw, 0x64), 0x1dc + 0x268);
        assert_eq!(EncryptionHeader::parse(&raw).unwrap(), header);
    }

    struct Bytes(Vec<u8>);

    impl Storage for Bytes {
        fn len(&self) -> io::Result<u64> {
            Ok(self.0.len() as u64)
        }
        fn read_exact_at(&self, buf: &mut [u8], off: u64) -> io::Result<()> {
            let off = off as usize;
            let src = self
                .0
                .get(off..off + buf.len())
                .ok_or(io::ErrorKind::UnexpectedEof)?;
            buf.copy_from_slice(src);
            Ok(())
        }
        fn write_all_at(&self, _: &[u8], _: u64) -> io::Result<()> {
            unreachable!()
        }
        fn set_len(&self, _: u64) -> io::Result<()> {
            unreachable!()
        }
        fn sync_data(&self) -> io::Result<()> {
            unreachable!()
        }
        fn punch_hole(&self, _: u64, _: u64) -> io::Result<()> {
            unreachable!()
        }
    }

    #[test]
    fn read_takes_the_header_from_storage() {
        let (header, mut raw) = sample();
        raw.extend_from_slice(&[0x55; 4096]);
        assert_eq!(EncryptionHeader::read(&Bytes(raw.clone())).unwrap(), header);
        assert!(matches!(
            EncryptionHeader::read(&Bytes(raw[..0x3fff].to_vec())),
            Err(Error::Corrupt(_))
        ));
        assert!(matches!(
            EncryptionHeader::read(&Bytes(raw[..0x40].to_vec())),
            Err(Error::Corrupt(_))
        ));
        assert!(matches!(
            EncryptionHeader::read(&Bytes(raw[..5].to_vec())),
            Err(Error::NotAsif)
        ));
        assert!(matches!(
            EncryptionHeader::read(&Bytes(b"shdw".repeat(5000))),
            Err(Error::NotAsif)
        ));
        let mut huge = raw.clone();
        put64(&mut huge, 0x40, 1 << 40);
        assert!(matches!(
            EncryptionHeader::read(&Bytes(huge)),
            Err(Error::Unsupported(_))
        ));
    }
}
