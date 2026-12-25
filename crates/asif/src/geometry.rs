use crate::{Error, header::Header};

/// Address arithmetic derived from a [`Header`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Geometry {
    /// Chunk size in bytes.
    pub chunk_size: u64,
    /// Sector size in bytes.
    pub block_size: u64,
    /// Data chunks per chunk group (`N = 4 * block`).
    pub group_chunks: u64,
    /// Chunk groups per table (`C`).
    pub groups_per_table: u64,
    /// Data chunks addressed by one table (`C * N`).
    pub chunks_per_table: u64,
    /// Number of tables (directory entries) for the maximum size (`T`).
    pub table_count: u64,
    /// Logical image size in bytes.
    pub size: u64,
}

/// Where the table entries for one logical chunk live.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Slot {
    /// Table (directory entry) index.
    pub table: usize,
    /// Entry index of the data chunk within the table.
    pub data_index: usize,
    /// Entry index of the group's bitmap chunk within the table.
    pub bitmap_index: usize,
    /// Byte offset of this data chunk's bitmap within the bitmap chunk.
    pub bitmap_offset: u64,
}

fn corrupt(msg: &str) -> Error {
    Error::Corrupt(msg.to_string())
}

impl Geometry {
    /// Derive the geometry, rejecting headers whose values cannot be addressed safely.
    pub fn new(h: &Header) -> Result<Geometry, Error> {
        let chunk_size = u64::from(h.chunk_size);
        let block_size = u64::from(h.block_size);
        if chunk_size == 0 || block_size == 0 {
            return Err(corrupt("zero chunk or block size"));
        }
        let group_chunks = 4 * block_size;
        let group_bytes = 8 * (group_chunks + 1);
        let groups_per_table = chunk_size / group_bytes;
        if groups_per_table == 0 {
            return Err(corrupt("chunk too small to hold one chunk group"));
        }
        if !chunk_size.is_multiple_of(group_chunks) {
            return Err(Error::Unsupported(format!(
                "chunk size {chunk_size} is not a multiple of {group_chunks}"
            )));
        }
        // Both bounded by the 64 MiB chunk limit enforced in `Header::parse`, but keep the
        // arithmetic checked so `Geometry::new` is safe for any `Header` value.
        let chunks_per_table = groups_per_table
            .checked_mul(group_chunks)
            .ok_or_else(|| corrupt("chunks per table overflow"))?;
        let table_bytes = chunks_per_table
            .checked_mul(chunk_size)
            .ok_or_else(|| corrupt("table range overflow"))?;
        let size = h
            .sector_count
            .checked_mul(block_size)
            .ok_or_else(|| corrupt("image size overflows u64"))?;
        let max_bytes = h
            .max_sector_count
            .checked_mul(block_size)
            .ok_or_else(|| corrupt("maximum image size overflows u64"))?;
        let table_count = max_bytes.div_ceil(table_bytes);

        // Both directory copies (8-byte version + one entry per table) must lie in chunk 0,
        // after the header, and must not overlap each other.
        let dir_len = table_count
            .checked_mul(8)
            .and_then(|n| n.checked_add(8))
            .ok_or_else(|| corrupt("directory size overflow"))?;
        let mut ranges = [(0u64, 0u64); 2];
        for (r, &off) in ranges.iter_mut().zip(&h.directory_offsets) {
            let end = off
                .checked_add(dir_len)
                .ok_or_else(|| corrupt("directory range overflow"))?;
            if off < 0x200 || end > chunk_size {
                return Err(corrupt("directory not inside chunk 0"));
            }
            *r = (off, end);
        }
        if ranges[0].0 < ranges[1].1 && ranges[1].0 < ranges[0].1 {
            return Err(corrupt("directories overlap"));
        }

        Ok(Geometry {
            chunk_size,
            block_size,
            group_chunks,
            groups_per_table,
            chunks_per_table,
            table_count,
            size,
        })
    }

    /// Locate the table entries of logical chunk `chunk`. Total for any input.
    pub fn slot(&self, chunk: u64) -> Slot {
        let table = chunk / self.chunks_per_table;
        let i = chunk % self.chunks_per_table;
        let group = i / self.group_chunks;
        let k = i % self.group_chunks;
        let base = group * (self.group_chunks + 1);
        Slot {
            table: usize::try_from(table).unwrap_or(usize::MAX),
            data_index: (base + k) as usize,
            bitmap_index: (base + self.group_chunks) as usize,
            // Each data chunk owns chunk_size / N bytes of the bitmap chunk.
            bitmap_offset: k * (self.chunk_size / self.group_chunks),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Error;
    use crate::header::Header;

    fn klein() -> Header {
        Header {
            directory_offsets: [0x200, 0x41400],
            uuid: [0; 16],
            sector_count: 500_000,
            max_sector_count: 0x80000000000,
            chunk_size: 1_048_576,
            block_size: 512,
            metadata_chunk: 0xFFFF_FFFF,
        }
    }

    #[test]
    fn geometry_matches_reference() {
        let g = Geometry::new(&klein()).unwrap();
        assert_eq!(g.chunk_size, 1_048_576);
        assert_eq!(g.block_size, 512);
        assert_eq!(g.group_chunks, 2048);
        assert_eq!(g.groups_per_table, 63);
        assert_eq!(g.chunks_per_table, 129_024);
        assert_eq!(g.table_count, 33_289);
        assert_eq!(g.size, 256_000_000);
    }

    #[test]
    fn slot_math() {
        let g = Geometry::new(&klein()).unwrap();
        let s = g.slot(0);
        assert_eq!(
            (s.table, s.data_index, s.bitmap_index, s.bitmap_offset),
            (0, 0, 2048, 0)
        );
        let s = g.slot(2048);
        assert_eq!(
            (s.table, s.data_index, s.bitmap_index, s.bitmap_offset),
            (0, 2049, 4097, 0)
        );
        let s = g.slot(129_024);
        assert_eq!((s.table, s.data_index, s.bitmap_offset), (1, 0, 0));
        let s = g.slot(5);
        assert_eq!(s.bitmap_offset, 2560);
        // last data chunk of the last group of a table
        let s = g.slot(129_023);
        assert_eq!(
            (s.table, s.data_index, s.bitmap_index),
            (0, 62 * 2049 + 2047, 62 * 2049 + 2048)
        );
        assert_eq!(s.bitmap_offset, 2047 * 512);
    }

    #[test]
    fn slot_does_not_panic_on_huge_chunk() {
        let g = Geometry::new(&klein()).unwrap();
        let s = g.slot(u64::MAX);
        assert_eq!(s.table as u64, u64::MAX / 129_024);
    }

    fn corrupt(h: Header) -> bool {
        matches!(Geometry::new(&h), Err(Error::Corrupt(_)))
    }

    #[test]
    fn rejects_size_overflow() {
        let mut h = klein();
        h.sector_count = u64::MAX / 256;
        h.max_sector_count = u64::MAX;
        assert!(corrupt(h));
        let mut h = klein();
        h.max_sector_count = u64::MAX;
        assert!(corrupt(h)); // max * block overflows
    }

    #[test]
    fn rejects_directories_outside_chunk_zero() {
        let mut h = klein();
        h.directory_offsets[1] = 1_048_576 - 8; // runs past chunk 0
        assert!(corrupt(h));
        let mut h = klein();
        h.directory_offsets[1] = u64::MAX - 4; // offset + size overflows
        assert!(corrupt(h));
        let mut h = klein();
        h.directory_offsets[0] = 0; // overlaps the header
        assert!(corrupt(h));
        let mut h = klein();
        h.directory_offsets[0] = 0x1FF;
        assert!(corrupt(h));
    }

    #[test]
    fn rejects_overlapping_directories() {
        let mut h = klein();
        h.directory_offsets[1] = 0x200 + 8; // overlaps A
        assert!(corrupt(h));
        let mut h = klein();
        h.directory_offsets = [0x200, 0x200];
        assert!(corrupt(h));
        let mut h = klein();
        h.directory_offsets = [0x41400, 0x200]; // swapped order is fine
        assert!(Geometry::new(&h).is_ok());
        // adjacent, not overlapping: A ends at 0x200 + 8 + 8*33289 = 0x41250
        let mut h = klein();
        h.directory_offsets[1] = 0x41250;
        assert!(Geometry::new(&h).is_ok());
        h.directory_offsets[1] = 0x4124F;
        assert!(corrupt(h));
    }

    #[test]
    fn rejects_zero_chunk_groups() {
        // chunk too small to hold one group: 8 * (N + 1) > chunk
        let mut h = klein();
        h.chunk_size = 4096;
        h.directory_offsets = [0x200, 0x400];
        assert!(corrupt(h));
    }

    #[test]
    fn rejects_zero_sizes_defensively() {
        let mut h = klein();
        h.block_size = 0;
        assert!(corrupt(h));
        let mut h = klein();
        h.chunk_size = 0;
        assert!(corrupt(h));
    }

    #[test]
    fn rejects_chunk_not_multiple_of_group_data_size() {
        let mut h = klein();
        h.block_size = 1024; // N = 4096; 1 MiB / 4096 fine -> ok
        h.max_sector_count = 1 << 30; // keeps the directories inside chunk 0
        h.sector_count = 1000;
        assert!(Geometry::new(&h).is_ok());
        h.chunk_size = 1_048_576 + 1024; // multiple of block, not of N
        assert!(matches!(Geometry::new(&h), Err(Error::Unsupported(_))));
    }

    #[test]
    fn other_block_size_geometry() {
        let mut h = klein();
        h.block_size = 4096;
        h.chunk_size = 16 << 20;
        h.directory_offsets = [0x200, 0x1000];
        h.sector_count = 1 << 20;
        h.max_sector_count = 1 << 30;
        let g = Geometry::new(&h).unwrap();
        // N = 16384, S = 8 * 16385 = 131080, C = 16 MiB / S = 127
        assert_eq!(g.group_chunks, 16384);
        assert_eq!(g.groups_per_table, 127);
        assert_eq!(g.size, (1u64 << 20) * 4096);
        let s = g.slot(5);
        assert_eq!(s.bitmap_offset, 5 * (16 << 20) / 16384);
    }
}
