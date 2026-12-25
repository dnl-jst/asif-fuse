use crate::Error;

const MAGIC: &[u8; 4] = b"shdw";
const HEADER_SIZE: u32 = 0x200;
/// Largest accepted chunk size; bounds the memory a hostile image can make us allocate.
pub(crate) const MAX_CHUNK_SIZE: u32 = 64 << 20;

/// The parsed 512-byte ASIF header. All on-disk integers are big endian.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    /// Byte offsets of the two directory copies.
    pub directory_offsets: [u64; 2],
    pub uuid: [u8; 16],
    /// Logical size in sectors (exact logical disk size).
    pub sector_count: u64,
    /// Maximum size in sectors; determines the number of tables.
    pub max_sector_count: u64,
    /// Chunk size in bytes.
    pub chunk_size: u32,
    /// Sector (block) size in bytes.
    pub block_size: u16,
    /// Metadata chunk index as stored in the header. Parsed only, never validated.
    pub metadata_chunk: u64,
}

fn be32(b: &[u8; 512], o: usize) -> u32 {
    u32::from_be_bytes(b[o..o + 4].try_into().unwrap())
}

fn be64(b: &[u8; 512], o: usize) -> u64 {
    u64::from_be_bytes(b[o..o + 8].try_into().unwrap())
}

impl Header {
    /// Parse and sanity-check the header. Geometry-dependent checks live in
    /// [`Geometry::new`](crate::Geometry::new).
    pub fn parse(b: &[u8; 512]) -> Result<Header, Error> {
        if &b[0..4] != MAGIC {
            return Err(Error::NotAsif);
        }
        let version = be32(b, 4);
        if version != 1 {
            return Err(Error::Unsupported(format!("header version {version}")));
        }
        let header_size = be32(b, 8);
        if header_size != HEADER_SIZE {
            return Err(Error::Corrupt(format!("header size {header_size:#x}")));
        }
        let flags = be32(b, 0x0C);
        if flags != 0 {
            return Err(Error::Unsupported(format!("header flags {flags:#x}")));
        }
        let segments = u16::from_be_bytes([b[0x46], b[0x47]]);
        if segments != 0 {
            return Err(Error::Unsupported(format!("segment count {segments}")));
        }
        let chunk_size = be32(b, 0x40);
        let block_size = u16::from_be_bytes([b[0x44], b[0x45]]);
        if block_size == 0 || !block_size.is_multiple_of(512) {
            return Err(Error::Corrupt(format!("block size {block_size}")));
        }
        if chunk_size == 0 || !chunk_size.is_multiple_of(u32::from(block_size)) {
            return Err(Error::Corrupt(format!(
                "chunk size {chunk_size} is not a non-zero multiple of block size {block_size}"
            )));
        }
        if chunk_size > MAX_CHUNK_SIZE {
            return Err(Error::Unsupported(format!(
                "chunk size {chunk_size} exceeds {MAX_CHUNK_SIZE}"
            )));
        }
        let sector_count = be64(b, 0x30);
        let max_sector_count = be64(b, 0x38);
        if sector_count > max_sector_count {
            return Err(Error::Corrupt(format!(
                "sector count {sector_count} exceeds maximum {max_sector_count}"
            )));
        }
        Ok(Header {
            directory_offsets: [be64(b, 0x10), be64(b, 0x18)],
            uuid: b[0x20..0x30].try_into().unwrap(),
            sector_count,
            max_sector_count,
            chunk_size,
            block_size,
            metadata_chunk: be64(b, 0x48),
        })
    }

    /// The reverse of [`parse`](Self::parse).
    pub(crate) fn encode(&self) -> [u8; 512] {
        let mut b = [0; 512];
        let mut put = |at: usize, field: &[u8]| b[at..at + field.len()].copy_from_slice(field);
        put(0, MAGIC);
        put(0x04, &1u32.to_be_bytes());
        put(0x08, &HEADER_SIZE.to_be_bytes());
        put(0x10, &self.directory_offsets[0].to_be_bytes());
        put(0x18, &self.directory_offsets[1].to_be_bytes());
        put(0x20, &self.uuid);
        put(0x30, &self.sector_count.to_be_bytes());
        put(0x38, &self.max_sector_count.to_be_bytes());
        put(0x40, &self.chunk_size.to_be_bytes());
        put(0x44, &self.block_size.to_be_bytes());
        put(0x48, &self.metadata_chunk.to_be_bytes());
        b
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Error;

    /// First 512 bytes of Apple's `klein.asif`, UUID zeroed.
    pub(crate) const KLEIN: [u8; 512] = {
        let mut b = [0u8; 512];
        let head: [u8; 0x50] = [
            0x73, 0x68, 0x64, 0x77, 0, 0, 0, 1, 0, 0, 2, 0, 0, 0, 0, 0, //
            0, 0, 0, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 4, 0x14, 0, //
            0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, //
            0, 0, 0, 0, 0, 7, 0xa1, 0x20, 0, 0, 8, 0, 0, 0, 0, 0, //
            0, 0x10, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, 0xff, 0xff,
        ];
        let mut i = 0;
        while i < head.len() {
            b[i] = head[i];
            i += 1;
        }
        b
    };

    #[test]
    fn parses_reference_header() {
        let h = Header::parse(&KLEIN).unwrap();
        assert_eq!(h.chunk_size, 1_048_576);
        assert_eq!(h.block_size, 512);
        assert_eq!(h.sector_count, 500_000);
        assert_eq!(h.max_sector_count, 0x80000000000);
        assert_eq!(h.metadata_chunk, 0xFFFF_FFFF);
        assert_eq!(h.directory_offsets, [0x200, 0x41400]);
        assert_eq!(h.uuid, [0u8; 16]);
        assert_eq!(h.encode(), KLEIN);
    }

    #[test]
    fn uuid_is_read_verbatim() {
        let mut b = KLEIN;
        for (i, x) in b[0x20..0x30].iter_mut().enumerate() {
            *x = i as u8 + 1;
        }
        let h = Header::parse(&b).unwrap();
        assert_eq!(h.uuid, core::array::from_fn::<u8, 16, _>(|i| i as u8 + 1));
    }

    fn mutated(f: impl FnOnce(&mut [u8; 512])) -> Result<Header, Error> {
        let mut b = KLEIN;
        f(&mut b);
        Header::parse(&b)
    }

    #[test]
    fn rejects_bad_magic() {
        assert!(matches!(mutated(|b| b[0] = b'x'), Err(Error::NotAsif)));
        assert!(matches!(mutated(|b| b[3] = 0), Err(Error::NotAsif)));
        assert!(matches!(Header::parse(&[0u8; 512]), Err(Error::NotAsif)));
    }

    #[test]
    fn rejects_unsupported_fields() {
        assert!(matches!(mutated(|b| b[7] = 2), Err(Error::Unsupported(_))));
        assert!(matches!(
            mutated(|b| b[0x0F] = 1),
            Err(Error::Unsupported(_))
        ));
        assert!(matches!(
            mutated(|b| b[0x0C] = 0x80),
            Err(Error::Unsupported(_))
        ));
        assert!(matches!(
            mutated(|b| b[0x47] = 1),
            Err(Error::Unsupported(_))
        ));
        assert!(matches!(
            mutated(|b| b[0x46] = 1),
            Err(Error::Unsupported(_))
        ));
    }

    #[test]
    fn rejects_bad_header_size() {
        assert!(matches!(mutated(|b| b[0x0A] = 3), Err(Error::Corrupt(_))));
    }

    #[test]
    fn rejects_bad_sizes() {
        // chunk size 0
        assert!(matches!(
            mutated(|b| b[0x40..0x44].fill(0)),
            Err(Error::Corrupt(_))
        ));
        // Block sizes that are zero or not a multiple of 512, each refused by its own check
        // (the chunk size is made a multiple of the block size where possible).
        for (block, chunk) in [(0u16, 1_048_576u32), (513, 1_048_576), (1000, 1_024_000)] {
            match mutated(|b| {
                b[0x44..0x46].copy_from_slice(&block.to_be_bytes());
                b[0x40..0x44].copy_from_slice(&chunk.to_be_bytes());
            }) {
                Err(Error::Corrupt(m)) => assert_eq!(m, format!("block size {block}")),
                r => panic!("block size {block}: {r:?}"),
            }
        }
        // chunk not a multiple of block (1 MiB + 512 with block 1024)
        assert!(matches!(
            mutated(|b| {
                b[0x44..0x46].copy_from_slice(&1024u16.to_be_bytes());
                b[0x40..0x44].copy_from_slice(&(1_048_576u32 + 512).to_be_bytes());
            }),
            Err(Error::Corrupt(_))
        ));
        // sector_count > max
        assert!(matches!(
            mutated(|b| b[0x30..0x38].copy_from_slice(&u64::MAX.to_be_bytes())),
            Err(Error::Corrupt(_))
        ));
        // chunk larger than the 64 MiB safety limit
        assert!(matches!(
            mutated(|b| b[0x40..0x44].copy_from_slice(&(128u32 << 20).to_be_bytes())),
            Err(Error::Unsupported(_))
        ));
    }

    #[test]
    fn accepts_block_multiples_and_chunk_limit() {
        assert!(mutated(|b| b[0x44..0x46].copy_from_slice(&1024u16.to_be_bytes())).is_ok());
        assert!(mutated(|b| b[0x40..0x44].copy_from_slice(&(64u32 << 20).to_be_bytes())).is_ok());
    }

    #[test]
    fn metadata_chunk_index_is_parsed_not_validated() {
        let h = mutated(|b| b[0x48..0x50].copy_from_slice(&u64::MAX.to_be_bytes())).unwrap();
        assert_eq!(h.metadata_chunk, u64::MAX);
        let h = mutated(|b| b[0x48..0x50].fill(0)).unwrap();
        assert_eq!(h.metadata_chunk, 0);
    }
}
