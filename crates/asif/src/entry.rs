//! Table entries, sector states and table validation.

use std::fmt::Display;

use crate::{Error, Geometry, Storage};

/// Bits 0..55 of an entry: the physical chunk number.
const PHYS_MASK: u64 = (1 << 55) - 1;
/// Bits 55..62 of a data entry: reserved, must be clear.
const RESERVED_MASK: u64 = 0x3F80_0000_0000_0000;
/// Bits 55..64: must be clear in directory and bitmap entries.
const HIGH_MASK: u64 = !PHYS_MASK;

/// Decoded form of a data-chunk entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChunkState {
    /// Never written (status 0); reads as zeros.
    Uninitialized,
    /// Fully allocated at the given physical chunk (status 1).
    Full(u64),
    /// Discarded (status 2); reads as zeros.
    Unmapped,
    /// Partially allocated at the given physical chunk; the bitmap decides per sector (status 3).
    Partial(u64),
}

impl ChunkState {
    /// Decode a raw data entry, rejecting reserved bits and inconsistent status/number pairs.
    pub fn decode(raw: u64) -> Result<Self, Error> {
        if raw & RESERVED_MASK != 0 {
            return Err(Error::Corrupt(format!(
                "reserved bits set in data entry {raw:#018x}"
            )));
        }
        let phys = raw & PHYS_MASK;
        match (raw >> 62, phys) {
            (0, 0) => Ok(ChunkState::Uninitialized),
            (2, 0) => Ok(ChunkState::Unmapped),
            (1, p) if p != 0 => Ok(ChunkState::Full(p)),
            (3, p) if p != 0 => Ok(ChunkState::Partial(p)),
            (s @ (0 | 2), _) => Err(Error::Corrupt(format!(
                "data entry {raw:#018x}: status {s} with a chunk number"
            ))),
            (s, _) => Err(Error::Corrupt(format!(
                "data entry {raw:#018x}: status {s} without a chunk number"
            ))),
        }
    }

    /// Encode to the raw entry. The chunk number must fit in 55 bits; higher bits are dropped.
    pub fn encode(self) -> u64 {
        match self {
            ChunkState::Uninitialized => 0,
            ChunkState::Full(p) => (1 << 62) | (p & PHYS_MASK),
            ChunkState::Unmapped => 2 << 62,
            ChunkState::Partial(p) => (3 << 62) | (p & PHYS_MASK),
        }
    }
}

/// State of the sector `index_in_byte` (0..4, least significant pair first) of a bitmap byte.
pub fn sector_state(byte: u8, index_in_byte: u8) -> u8 {
    debug_assert!(index_in_byte < 4);
    (byte >> (2 * (index_in_byte & 3))) & 3
}

/// Decode a directory or bitmap entry: `None` for 0, otherwise the physical chunk number.
pub(crate) fn decode_ref(raw: u64, what: impl Display) -> Result<Option<u64>, Error> {
    if raw & HIGH_MASK != 0 {
        return Err(Error::Corrupt(format!(
            "high bits set in {what} entry {raw:#018x}"
        )));
    }
    Ok((raw != 0).then_some(raw))
}

/// Check that the chunk `phys` starts inside a file of `file_len` bytes.
pub(crate) fn check_chunk_start(
    phys: u64,
    geom: &Geometry,
    file_len: u64,
    what: impl Display,
) -> Result<(), Error> {
    match phys.checked_mul(geom.chunk_size) {
        Some(start) if start < file_len => Ok(()),
        _ => Err(Error::Corrupt(format!(
            "{what} references chunk {phys} at or beyond end of file"
        ))),
    }
}

/// Number of entries of one table: `groups_per_table * (N + 1)`.
pub(crate) fn table_entry_count(geom: &Geometry) -> Result<usize, Error> {
    geom.groups_per_table
        .checked_mul(geom.group_chunks + 1)
        .and_then(|n| usize::try_from(n).ok())
        .ok_or_else(|| Error::Corrupt("table entry count overflow".into()))
}

/// Read `count` big-endian u64 values at `off` without any validation of their content.
pub(crate) fn read_raw_u64s<S: Storage + ?Sized>(
    storage: &S,
    off: u64,
    count: usize,
    file_len: u64,
    what: &str,
) -> Result<Vec<u64>, Error> {
    let bytes = count
        .checked_mul(8)
        .ok_or_else(|| Error::Corrupt(format!("{what} size overflow")))?;
    let end = off
        .checked_add(bytes as u64)
        .ok_or_else(|| Error::Corrupt(format!("{what} range overflow")))?;
    if end > file_len {
        return Err(Error::Corrupt(format!("{what} lies beyond end of file")));
    }
    let mut buf = vec![0u8; bytes];
    storage.read_exact_at(&mut buf, off)?;
    let (words, _) = buf.as_chunks::<8>();
    Ok(words.iter().map(|w| u64::from_be_bytes(*w)).collect())
}

/// Read the raw entries of the table stored at physical chunk `phys`.
pub(crate) fn read_raw_table<S: Storage + ?Sized>(
    storage: &S,
    geom: &Geometry,
    phys: u64,
    file_len: u64,
) -> Result<Vec<u64>, Error> {
    let off = phys
        .checked_mul(geom.chunk_size)
        .ok_or_else(|| Error::Corrupt("table offset overflow".into()))?;
    read_raw_u64s(storage, off, table_entry_count(geom)?, file_len, "table")
}

/// Validate every entry of a raw table: entry encoding, references inside the file, and a
/// bitmap chunk wherever a partial chunk needs one.
pub(crate) fn validate_table(
    entries: &[u64],
    geom: &Geometry,
    file_len: u64,
    table: usize,
) -> Result<(), Error> {
    let n = usize::try_from(geom.group_chunks)
        .map_err(|_| Error::Corrupt("group size overflow".into()))?;
    for (g, group) in entries.chunks_exact(n + 1).enumerate() {
        let (data, bitmap) = group.split_at(n);
        let mut needs_bitmap = false;
        for (k, &raw) in data.iter().enumerate() {
            // `format_args!` is lazy: nothing is allocated unless an error is reported.
            let ctx = format_args!("table {table} group {g} entry {k}");
            let state = ChunkState::decode(raw).map_err(|e| with_context(e, ctx))?;
            match state {
                ChunkState::Full(p) => check_chunk_start(p, geom, file_len, ctx)?,
                ChunkState::Partial(p) => {
                    needs_bitmap = true;
                    check_chunk_start(p, geom, file_len, ctx)?;
                }
                ChunkState::Uninitialized | ChunkState::Unmapped => {}
            }
        }
        let ctx = format_args!("table {table} group {g} bitmap");
        match decode_ref(bitmap[0], ctx)? {
            Some(p) => check_chunk_start(p, geom, file_len, ctx)?,
            None if needs_bitmap => {
                return Err(Error::Corrupt(format!(
                    "{ctx}: missing although a partial chunk needs it"
                )));
            }
            None => {}
        }
    }
    Ok(())
}

pub(crate) fn with_context(e: Error, ctx: impl Display) -> Error {
    match e {
        Error::Corrupt(m) => Error::Corrupt(format!("{ctx}: {m}")),
        other => other,
    }
}

/// Validate directory entries: no high bits, and every reference starts inside the file.
pub(crate) fn validate_directory(
    entries: &[u64],
    geom: &Geometry,
    file_len: u64,
) -> Result<(), Error> {
    for (t, &raw) in entries.iter().enumerate() {
        let ctx = format!("directory entry {t}");
        if let Some(p) = decode_ref(raw, &ctx)? {
            check_chunk_start(p, geom, file_len, &ctx)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_all_valid_states() {
        assert_eq!(ChunkState::decode(0).unwrap(), ChunkState::Uninitialized);
        assert_eq!(ChunkState::decode(2 << 62).unwrap(), ChunkState::Unmapped);
        assert_eq!(
            ChunkState::decode((1 << 62) | 5).unwrap(),
            ChunkState::Full(5)
        );
        assert_eq!(
            ChunkState::decode((3 << 62) | PHYS_MASK).unwrap(),
            ChunkState::Partial(PHYS_MASK)
        );
    }

    #[test]
    fn decode_rejects_inconsistent_entries() {
        for raw in [
            1u64,                      // status 0 with number
            (2 << 62) | 1,             // status 2 with number
            1 << 62,                   // status 1 without number
            3 << 62,                   // status 3 without number
            1 << 55,                   // reserved bit 55
            (1 << 62) | (1 << 61) | 1, // reserved bit 61
            (1 << 62) | (1 << 58) | 1,
        ] {
            assert!(
                matches!(ChunkState::decode(raw), Err(Error::Corrupt(_))),
                "{raw:#x}"
            );
        }
    }

    #[test]
    fn encode_roundtrips() {
        for s in [
            ChunkState::Uninitialized,
            ChunkState::Unmapped,
            ChunkState::Full(1),
            ChunkState::Full(PHYS_MASK),
            ChunkState::Partial(77),
        ] {
            assert_eq!(ChunkState::decode(s.encode()).unwrap(), s);
        }
        assert_eq!(ChunkState::Full(3).encode(), (1 << 62) | 3);
        assert_eq!(ChunkState::Unmapped.encode(), 2 << 62);
    }

    #[test]
    fn sector_state_is_lsb_first() {
        let b = 0b10_00_01_11;
        assert_eq!(sector_state(b, 0), 3);
        assert_eq!(sector_state(b, 1), 1);
        assert_eq!(sector_state(b, 2), 0);
        assert_eq!(sector_state(b, 3), 2);
    }

    #[test]
    fn decode_ref_rules() {
        assert_eq!(decode_ref(0, "x").unwrap(), None);
        assert_eq!(decode_ref(9, "x").unwrap(), Some(9));
        assert!(decode_ref(1 << 55, "x").is_err());
        assert!(decode_ref(1 << 62, "x").is_err());
        assert!(decode_ref(1 << 63, "x").is_err());
    }
}
