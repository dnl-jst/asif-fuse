mod common;

use std::io::Read;
use std::sync::{Arc, Barrier};

use asif::{ChunkState, Error, Image};
use common::*;
use proptest::prelude::*;
use sha2::{Digest, Sha256};

const CS: usize = 32768;
const SECTORS_PER_CHUNK: usize = CS / 512;

fn open(b: ImageBuilder) -> Image<MemStorage> {
    Image::from_storage(b.build_storage()).unwrap()
}

fn open_bytes(bytes: Vec<u8>) -> Image<MemStorage> {
    Image::from_storage(MemStorage::new(bytes)).unwrap()
}

fn read_all(img: &Image<MemStorage>, off: u64, len: usize) -> Vec<u8> {
    let mut buf = vec![0xFFu8; len];
    let n = img.read_at(&mut buf, off).unwrap();
    buf.truncate(n);
    buf
}

fn corrupt<T: std::fmt::Debug>(r: Result<T, Error>) -> String {
    match r {
        Err(Error::Corrupt(m)) => m,
        other => panic!("expected Corrupt, got {other:?}"),
    }
}

#[test]
fn zero_states_read_as_zeros() {
    // Chunk 0: status 0 (never written); chunk 1: status 2 (unmapped); chunk 2: full.
    let b = ImageBuilder::new()
        .unmapped(1)
        .full(2, &pseudo_random(1, CS));
    let img = open(b);
    assert_eq!(img.chunk_state(0).unwrap(), ChunkState::Uninitialized);
    assert_eq!(img.chunk_state(1).unwrap(), ChunkState::Unmapped);
    assert!(read_all(&img, 0, CS).iter().all(|&x| x == 0));
    assert!(read_all(&img, CS as u64, CS).iter().all(|&x| x == 0));
    assert!(read_all(&img, 2 * CS as u64, CS).iter().any(|&x| x != 0));
}

#[test]
fn directory_without_table_reads_zeros() {
    // Table 1 is absent: its whole range is sparse.
    let img = open(ImageBuilder::new().size_sectors(2 * 2048 * 64));
    assert_eq!(img.chunk_state(2048).unwrap(), ChunkState::Uninitialized);
    assert!(read_all(&img, 2048 * CS as u64, CS).iter().all(|&x| x == 0));
}

#[test]
fn full_chunk_returns_data() {
    let data = pseudo_random(7, CS);
    let img = open(ImageBuilder::new().full(3, &data));
    assert!(matches!(img.chunk_state(3).unwrap(), ChunkState::Full(_)));
    assert_eq!(read_all(&img, 3 * CS as u64, CS), data);
    // Sub-range, unaligned to sectors.
    assert_eq!(read_all(&img, 3 * CS as u64 + 5, 1000), &data[5..1005]);
}

#[test]
fn partial_uses_lsb_first_bitmap() {
    // Byte 0b10_00_01_00: sector 0 = 0, sector 1 = 1, sector 2 = 0, sector 3 = 2.
    let b = ImageBuilder::new()
        .partial(0, &[0xEE; CS], &[])
        .set_bitmap(0, &[0b10_00_01_00]);
    let img = open(b);
    let d = read_all(&img, 0, 2048);
    assert!(d[..512].iter().all(|&x| x == 0));
    assert!(d[512..1024].iter().all(|&x| x == 0xEE));
    assert!(d[1024..].iter().all(|&x| x == 0));
    // The rest of the chunk is state 0.
    assert!(read_all(&img, 2048, CS - 2048).iter().all(|&x| x == 0));
}

#[test]
fn partial_state_two_hides_old_data() {
    let b = ImageBuilder::new().partial(0, &[0xEE; CS], &[1, 2, 1, 2, 0, 1]);
    let img = open(b);
    let d = read_all(&img, 0, 6 * 512);
    for (i, want) in [0xEEu8, 0, 0xEE, 0, 0, 0xEE].into_iter().enumerate() {
        assert!(d[i * 512..(i + 1) * 512].iter().all(|&x| x == want), "{i}");
    }
}

#[test]
fn partial_unaligned_read_inside_sectors() {
    let data = pseudo_random(9, CS);
    let b = ImageBuilder::new().partial(0, &data, &[1, 0, 1, 1]);
    let img = open(b);
    let d = read_all(&img, 300, 2000); // sector 0 (tail) .. sector 4 (head)
    let mut want = vec![0u8; 2000];
    want[..212].copy_from_slice(&data[300..512]); // rest of sector 0
    want[212 + 512..212 + 512 + 1024].copy_from_slice(&data[1024..2048]);
    assert_eq!(d, want);
}

#[test]
fn bitmap_state_3_is_error() {
    let b = ImageBuilder::new().partial(0, &[1; CS], &[1, 3, 1]);
    let img = open(b);
    corrupt(img.read_at(&mut [0u8; 1536], 0));
    // Sectors without state 3 are still readable.
    assert!(read_all(&img, 0, 512).iter().all(|&x| x == 1));
    assert!(read_all(&img, 1024, 512).iter().all(|&x| x == 1));
    // And the error is not cached away: it happens again.
    corrupt(img.read_at(&mut [0u8; 512], 512));
}

#[test]
fn unallocated_sectors_of_a_partial_chunk_are_never_read() {
    // Sector 0 allocated, sector 1 not. A read from inside sector 0 to the end of sector 1
    // must take sector 1 from the bitmap alone, not from the bytes stored behind it.
    let data = pseudo_random(4, CS);
    let bytes = ImageBuilder::new().partial(0, &data, &[1, 0]).build();
    let phys = bytes.len() as u64 - CS as u64; // the data chunk is the last one
    let storage = MemStorage::new(bytes);
    storage.fail_reads(phys + 512, phys + CS as u64);
    let img = Image::from_storage(storage).unwrap();
    let mut want = vec![0u8; 768];
    want[..256].copy_from_slice(&data[256..512]);
    assert_eq!(read_all(&img, 256, 768), want);
}

#[test]
fn bitmap_state_3_beyond_logical_size_is_ignored() {
    let mut states = vec![1u8; 10];
    states.extend([3, 3, 3]);
    let b = ImageBuilder::new()
        .size_sectors(10)
        .partial(0, &[5; CS], &states);
    let img = open(b);
    assert_eq!(read_all(&img, 0, 10 * 512), vec![5; 10 * 512]);
}

#[test]
fn partial_reads_coalesce_allocated_sectors() {
    let b = ImageBuilder::new().partial(0, &[7; CS], &[1, 1, 1, 0, 1, 1]);
    let st = b.build_storage();
    let img = Image::from_storage(st.clone()).unwrap();
    st.clear_log();
    let d = read_all(&img, 0, 6 * 512);
    assert_eq!(d[..1536], vec![7; 1536][..]);
    let log = st.read_log();
    // table, bitmap bytes, then one read per allocated run (2 runs).
    let data_reads: Vec<_> = log.iter().filter(|r| r.1 == 1536 || r.1 == 1024).collect();
    assert_eq!(data_reads.len(), 2, "{log:?}");
}

#[test]
fn only_needed_bytes_are_read() {
    let b = ImageBuilder::new().partial(0, &[7; CS], &[1; 64]);
    let st = b.build_storage();
    let img = Image::from_storage(st.clone()).unwrap();
    img.chunk_state(0).unwrap(); // loads the table
    st.clear_log();
    read_all(&img, 512, 512);
    let log = st.read_log();
    let total: usize = log.iter().map(|r| r.1).sum();
    assert_eq!(total, 1 + 512, "{log:?}"); // one bitmap byte + one sector
}

#[test]
fn open_reads_no_tables_and_tables_are_cached() {
    let st = ImageBuilder::new().full(0, &[1; CS]).build_storage();
    st.clear_log();
    let img = Image::from_storage(st.clone()).unwrap();
    let after_open = st.read_log();
    assert!(after_open.iter().all(|r| r.1 < CS), "{after_open:?}");
    read_all(&img, 0, 16);
    let first = st.read_log().len();
    st.clear_log();
    read_all(&img, 0, 16);
    let second = st.read_log().len();
    assert!(second < first, "table should not be read twice");
    assert_eq!(second, 1);
}

#[test]
fn read_clamps_at_logical_size() {
    // Size ends 10 sectors into chunk 1.
    let sectors = (SECTORS_PER_CHUNK + 10) as u64;
    let data = pseudo_random(3, CS);
    let img = open(ImageBuilder::new().size_sectors(sectors).full(1, &data));
    let size = sectors * 512;
    assert_eq!(img.size(), size);
    let mut buf = vec![0u8; 10_000];
    let n = img.read_at(&mut buf, size - 100).unwrap();
    assert_eq!(n, 100);
    assert_eq!(&buf[..100], &data[10 * 512 - 100..10 * 512]);
    assert_eq!(img.read_at(&mut buf, size).unwrap(), 0);
    assert_eq!(img.read_at(&mut buf, size + 12345).unwrap(), 0);
    assert_eq!(img.read_at(&mut buf, u64::MAX).unwrap(), 0);
    assert_eq!(img.read_at(&mut [], 0).unwrap(), 0);
    // A read starting before the end and spanning chunk 0 -> 1 is complete up to the end.
    let n = img.read_at(&mut buf, CS as u64 - 10).unwrap();
    assert_eq!(n, 10 + 10 * 512);
}

#[test]
fn read_ending_exactly_at_size_is_full() {
    let img = open(ImageBuilder::new().size_sectors(4));
    let mut buf = [0u8; 2048];
    assert_eq!(img.read_at(&mut buf, 0).unwrap(), 2048);
}

#[test]
fn truncated_backing_file() {
    // Sector 0 and 40 allocated; the data chunk is the last chunk and cut after 20 sectors.
    let mut states = vec![0u8; 64];
    states[0] = 1;
    states[40] = 1;
    let b = ImageBuilder::new()
        .partial(0, &pseudo_random(2, CS), &states)
        .truncate_last_chunk(20 * 512);
    let img = open(b);
    assert!(read_all(&img, 0, 512).iter().any(|&x| x != 0));
    // Unallocated sectors beyond the end of file read as zeros.
    assert!(read_all(&img, 20 * 512, 20 * 512).iter().all(|&x| x == 0));
    // Allocated sector beyond the end of file: error, never zeros.
    corrupt(img.read_at(&mut [0u8; 512], 40 * 512));
    // A read touching both is an error as a whole.
    corrupt(img.read_at(&mut [0u8; 64 * 512], 0));
}

#[test]
fn truncated_full_chunk_is_error_beyond_eof() {
    let data = pseudo_random(4, CS);
    let b = ImageBuilder::new().full(0, &data).truncate_last_chunk(1000);
    let img = open(b);
    // Bytes inside the file are fine, bytes beyond are an error.
    assert_eq!(read_all(&img, 0, 1000), &data[..1000]);
    corrupt(img.read_at(&mut [0u8; 1001], 0));
    corrupt(img.read_at(&mut [0u8; 16], 1000));
    corrupt(img.read_at(&mut [0u8; 512], 4096));
}

#[test]
fn truncated_bitmap_is_error() {
    // The bitmap chunk is the last one and the file ends 1 byte into it.
    let mut b = ImageBuilder::new().raw_entry(0, 0); // table = chunk 1
    let data = b.put_chunk(&[9; CS]); // chunk 2
    let b = b
        .raw_entry(0, STATUS_PARTIAL | data)
        .set_bitmap(0, &[0x55, 0x55]) // chunk 3
        .truncate_last_chunk(1);
    let img = open(b);
    // Sectors 0..4 live in bitmap byte 0.
    assert_eq!(read_all(&img, 0, 2048), vec![9; 2048]);
    // Sector 4 needs byte 1, which is beyond the end of the file.
    corrupt(img.read_at(&mut [0u8; 512], 4 * 512));
}

#[test]
fn rejects_bad_entries() {
    let data_ok = |b: ImageBuilder| b.full(5, &[1; 512]);
    let cases: Vec<(&str, &str, ImageBuilder)> = vec![
        (
            "reserved bit 55",
            "reserved bits set",
            data_ok(ImageBuilder::new()).raw_entry(0, STATUS_FULL | 1 | (1 << 55)),
        ),
        (
            "reserved bit 58",
            "reserved bits set",
            data_ok(ImageBuilder::new()).raw_entry(0, STATUS_FULL | 1 | (1 << 58)),
        ),
        (
            "reserved bit 61",
            "reserved bits set",
            data_ok(ImageBuilder::new()).raw_entry(0, STATUS_FULL | 1 | (1 << 61)),
        ),
        (
            "status 0 with number",
            "status 0 with a chunk number",
            data_ok(ImageBuilder::new()).raw_entry(0, 1),
        ),
        (
            "status 2 with number",
            "status 2 with a chunk number",
            data_ok(ImageBuilder::new()).raw_entry(0, STATUS_UNMAPPED | 1),
        ),
        (
            "status 1 without number",
            "status 1 without a chunk number",
            data_ok(ImageBuilder::new()).raw_entry(0, STATUS_FULL),
        ),
        (
            "status 3 without number",
            "status 3 without a chunk number",
            data_ok(ImageBuilder::new()).raw_entry(0, STATUS_PARTIAL),
        ),
        (
            "full beyond eof",
            "entry 0 references chunk 1000 at or beyond end of file",
            data_ok(ImageBuilder::new()).raw_entry(0, STATUS_FULL | 1000),
        ),
        (
            "partial beyond eof",
            "entry 0 references chunk 1000 at or beyond end of file",
            data_ok(ImageBuilder::new())
                .raw_entry(0, STATUS_PARTIAL | 1000)
                .raw_bitmap_entry(0, 1),
        ),
        (
            "partial without bitmap",
            "missing although a partial chunk needs it",
            data_ok(ImageBuilder::new()).raw_entry(0, STATUS_PARTIAL | 1),
        ),
        (
            "bitmap bit 62",
            "high bits set in table 0 group 0 bitmap",
            data_ok(ImageBuilder::new()).raw_bitmap_entry(0, STATUS_FULL | 1),
        ),
        (
            "bitmap bit 63",
            "high bits set in table 0 group 0 bitmap",
            data_ok(ImageBuilder::new()).raw_bitmap_entry(0, 1 << 63 | 1),
        ),
        (
            "bitmap bit 58",
            "high bits set in table 0 group 0 bitmap",
            data_ok(ImageBuilder::new()).raw_bitmap_entry(0, (1 << 58) | 1),
        ),
        (
            "bitmap beyond eof",
            "bitmap references chunk 5000 at or beyond end of file",
            data_ok(ImageBuilder::new()).raw_bitmap_entry(0, 5000),
        ),
        (
            "full chunk number overflowing offset",
            "references chunk 36028797018963967 at or beyond end of file",
            data_ok(ImageBuilder::new()).raw_entry(0, STATUS_FULL | ((1 << 55) - 1)),
        ),
    ];
    for (name, want, b) in cases {
        let has = |r: Result<_, Error>| match r {
            Err(Error::Corrupt(m)) => m.contains(want),
            _ => false,
        };
        let st = b.build_storage();
        let img = Image::from_storage(st).unwrap_or_else(|e| panic!("{name}: open failed: {e}"));
        assert!(has(img.chunk_state(0).map(|_| ())), "{name}: chunk_state");
        assert!(
            has(img.read_at(&mut [0u8; 16], 0).map(|_| ())),
            "{name}: read_at"
        );
        // The whole table is invalid, not just the bad chunk.
        assert!(
            has(img.read_at(&mut [0u8; 16], 5 * CS as u64).map(|_| ())),
            "{name}: other chunk of same table"
        );
        // Repeated access fails the same way (no half-loaded state).
        assert!(img.chunk_state(0).is_err(), "{name}: second access");
    }
}

#[test]
fn bitmap_entry_is_only_needed_for_partial_chunks() {
    let img = open(ImageBuilder::new().full(0, &[1; 100]).unmapped(1));
    assert!(matches!(img.chunk_state(0), Ok(ChunkState::Full(_))));
    // A bitmap entry that is present must still be valid even if unused.
    let b = ImageBuilder::new()
        .full(0, &[1; 100])
        .raw_bitmap_entry(0, 1 << 62);
    let img = open(b);
    assert!(img.chunk_state(0).is_err());
}

#[test]
fn reference_start_boundary() {
    // A chunk starting inside the file is accepted even if the file ends within it;
    // a chunk starting exactly at the end of the file is rejected.
    let build = |cut: u64| {
        let mut b = ImageBuilder::new().raw_entry(0, 0);
        let last = b.put_chunk(&[3; 64]);
        open(
            b.raw_entry(0, STATUS_FULL | last)
                .truncate_file(last * CS as u64 + cut),
        )
    };
    let img = build(1);
    assert!(matches!(img.chunk_state(0), Ok(ChunkState::Full(_))));
    assert_eq!(read_all(&img, 0, 1), vec![3]);
    corrupt(img.read_at(&mut [0u8; 2], 0));
    corrupt(build(0).chunk_state(0));
}

#[test]
fn bad_directory_entries_fail_at_open() {
    let st = ImageBuilder::new()
        .raw_dir_entry_both(1, 1 << 63 | 1)
        .build_storage();
    assert!(matches!(Image::from_storage(st), Err(Error::Corrupt(_))));
    let st = ImageBuilder::new()
        .raw_dir_entry_both(1, 1 << 55)
        .build_storage();
    assert!(matches!(Image::from_storage(st), Err(Error::Corrupt(_))));
    let st = ImageBuilder::new()
        .raw_dir_entry_both(1, 9999)
        .build_storage();
    assert!(matches!(Image::from_storage(st), Err(Error::Corrupt(_))));
    // Reference exactly at the end of file.
    let b = ImageBuilder::new().full(0, &[1]);
    let len = b.build().len() as u64 / CS as u64;
    let st = ImageBuilder::new()
        .full(0, &[1])
        .raw_dir_entry_both(1, len)
        .build_storage();
    assert!(matches!(Image::from_storage(st), Err(Error::Corrupt(_))));
}

/// Image whose directory copy 0 maps table 0 to table A (chunk 0 = 0xAA) and whose copy 1 maps
/// it to table B (chunk 0 = 0xBB).
fn two_copy_image(v0: u64, v1: u64) -> ImageBuilder {
    // Table 0 -> physical chunk 1 holds chunk 0; table 1 -> physical chunk 3 (after data chunk 2).
    let b = ImageBuilder::new()
        .full(0, &[0xAA; CS])
        .full(2048, &[0xBB; CS])
        .dir_versions(v0, v1);
    // Copy 1 uses what is table 1 as its table 0.
    let phys_table1 = 3;
    b.raw_dir_entry(1, 0, phys_table1)
}

#[test]
fn picks_higher_directory_version() {
    let img = open(two_copy_image(5, 4));
    assert_eq!(img.active_directory().unwrap(), (0, 5));
    assert!(read_all(&img, 0, 16).iter().all(|&x| x == 0xAA));
    let img = open(two_copy_image(4, 5));
    assert_eq!(img.active_directory().unwrap(), (1, 5));
    assert!(read_all(&img, 0, 16).iter().all(|&x| x == 0xBB));
    // Large versions compare as unsigned numbers.
    let img = open(two_copy_image(u64::MAX, 1));
    assert_eq!(img.active_directory().unwrap(), (0, u64::MAX));
}

#[test]
fn equal_directory_versions() {
    // Different contents with the same version: corrupt.
    let st = two_copy_image(7, 7).build_storage();
    corrupt(Image::from_storage(st).map(|_| ()));
    // Identical contents: fine, copy 0 is active.
    let img = open(ImageBuilder::new().full(0, &[1; 8]).dir_versions(7, 7));
    assert_eq!(img.active_directory().unwrap(), (0, 7));
}

#[test]
fn only_the_active_directory_is_validated() {
    let b = ImageBuilder::new()
        .full(0, &[1; 8])
        .dir_versions(2, 1)
        .raw_dir_entry(1, 1, 1 << 63);
    let img = open(b);
    assert_eq!(img.active_directory().unwrap().0, 0);
    let b = ImageBuilder::new()
        .full(0, &[1; 8])
        .dir_versions(1, 2)
        .raw_dir_entry(0, 1, 1 << 63);
    assert_eq!(open(b).active_directory().unwrap().0, 1);
}

#[test]
fn second_table_and_table_boundary() {
    let a = pseudo_random(11, CS);
    let b = pseudo_random(12, CS);
    let img = open(
        ImageBuilder::new()
            .size_sectors(2 * 2048 * 64)
            .full(2047, &a)
            .full(2048, &b),
    );
    // Read spanning the last chunk of table 0 and the first of table 1.
    let got = read_all(&img, 2048 * CS as u64 - 100, 200);
    assert_eq!(&got[..100], &a[CS - 100..]);
    assert_eq!(&got[100..], &b[..100]);
}

#[test]
fn chunk_state_out_of_range() {
    let img = open(ImageBuilder::new());
    assert!(img.chunk_state(2 * 2048 - 1).is_ok());
    assert!(matches!(img.chunk_state(2 * 2048), Err(Error::OutOfRange)));
    assert!(matches!(img.chunk_state(u64::MAX), Err(Error::OutOfRange)));
}

#[test]
fn multiple_groups_with_one_mebibyte_chunks() {
    // 63 groups per table; bitmap entry and offset depend on the group and index.
    const MIB: usize = 1 << 20;
    let chunks: [u64; 5] = [5, 2048 + 3, 62 * 2048 + 2047, 129_024, 129_024 + 2048 + 7];
    let mut b = ImageBuilder::with_chunk_size(MIB as u64).size_sectors(2 * 129_024 * 2048);
    for (i, &c) in chunks.iter().enumerate() {
        let mut data = vec![0xE0 + i as u8; MIB];
        data[0] = i as u8;
        b = b.partial(c, &data, &[0, 1, 2, 1]);
    }
    let img = open(b);
    for (i, &c) in chunks.iter().enumerate() {
        let d = read_all(&img, c * MIB as u64, 2048);
        assert!(d[..512].iter().all(|&x| x == 0), "chunk {c}");
        assert!(
            d[512..1024].iter().all(|&x| x == 0xE0 + i as u8),
            "chunk {c}"
        );
        assert!(d[1024..1536].iter().all(|&x| x == 0));
        assert_eq!(d[1536], 0xE0 + i as u8);
        // Neighbouring chunk in the same group is untouched.
        assert!(
            read_all(&img, (c ^ 1) * MIB as u64, 512)
                .iter()
                .all(|&x| x == 0)
        );
    }
    assert_eq!(img.geometry().groups_per_table, 63);
}

#[test]
fn io_error_while_opening() {
    let st = ImageBuilder::new().build_storage();
    st.fail_reads(0, u64::MAX);
    assert!(matches!(Image::from_storage(st), Err(Error::Io(_))));
}

#[test]
fn read_error_in_table_and_bitmap_and_data() {
    // Layout: chunk 1 = table, 2 = data of chunk 0, 3 = bitmap, 4 = data of chunk 1.
    for (range, chunk, name) in [
        ((CS as u64, 2 * CS as u64), 0u64, "table"),
        ((2 * CS as u64, 3 * CS as u64), 0, "full data"),
        ((3 * CS as u64, 4 * CS as u64), 1, "bitmap"),
        ((4 * CS as u64, 5 * CS as u64), 1, "partial data"),
    ] {
        let st = ImageBuilder::new()
            .full(0, &[1; CS])
            .partial(1, &[2; CS], &[1; 64])
            .build_storage();
        let img = Image::from_storage(st.clone()).unwrap();
        st.fail_reads(range.0, range.1);
        let mut buf = vec![0u8; 512];
        let r = img.read_at(&mut buf, chunk * CS as u64);
        assert!(matches!(r, Err(Error::Io(_))), "{name}: {r:?}");
    }
}

#[test]
fn failed_table_load_is_retried() {
    let st = ImageBuilder::new().full(0, &[1; CS]).build_storage();
    let img = Image::from_storage(st.clone()).unwrap();
    st.fail_reads(CS as u64, 2 * CS as u64);
    assert!(img.chunk_state(0).is_err());
    st.fail_reads(u64::MAX - 1, u64::MAX);
    assert!(matches!(img.chunk_state(0), Ok(ChunkState::Full(_))));
}

#[test]
fn open_error_cases() {
    // Empty and short files are not ASIF.
    assert!(matches!(
        Image::from_storage(MemStorage::new(vec![])),
        Err(Error::NotAsif)
    ));
    assert!(matches!(
        Image::from_storage(MemStorage::new(vec![0; 100])),
        Err(Error::NotAsif)
    ));
    let mut bytes = ImageBuilder::new().build();
    bytes[0] = b'x';
    assert!(matches!(
        Image::from_storage(MemStorage::new(bytes)),
        Err(Error::NotAsif)
    ));
    // File ends before the second directory copy.
    let st = ImageBuilder::new().truncate_file(0x4000).build_storage();
    corrupt(Image::from_storage(st).map(|_| ()));
}

#[test]
fn accessors() {
    let img = open(ImageBuilder::new().size_sectors(1234));
    assert_eq!(img.size(), 1234 * 512);
    assert_eq!(img.header().sector_count, 1234);
    assert_eq!(img.header().chunk_size as usize, CS);
    assert_eq!(img.geometry().chunk_size as usize, CS);
    assert_eq!(img.geometry().size, 1234 * 512);
}

#[test]
fn open_from_path() {
    let bytes = ImageBuilder::new().full(0, &[0x42; CS]).build();
    let dir = std::env::temp_dir().join(format!("asif-read-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("t.asif");
    std::fs::write(&path, bytes).unwrap();
    let img = Image::open(&path).unwrap();
    let mut b = [0u8; 8];
    img.read_at(&mut b, 0).unwrap();
    assert_eq!(b, [0x42; 8]);
    assert!(matches!(
        Image::open(&dir.join("missing")),
        Err(Error::Io(_))
    ));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn concurrent_reads() {
    let build = || {
        let mut b = ImageBuilder::new().size_sectors(2 * 2048 * 64);
        for c in 0..16u64 {
            b = if c % 2 == 0 {
                b.full(c, &pseudo_random(c, CS))
            } else {
                b.partial(c, &pseudo_random(c, CS), &[1, 0, 1, 1, 2, 1])
            };
        }
        b.full(2048 + 1, &pseudo_random(99, CS))
    };
    let bytes = build().build();
    let reference_img = open_bytes(bytes.clone());
    let reference = read_all(&reference_img, 0, 17 * CS);
    let reference2 = read_all(&reference_img, 2049 * CS as u64, CS);
    // Fresh image so table loading itself races; all threads start together.
    let img = Arc::new(open_bytes(bytes));
    let barrier = Arc::new(Barrier::new(8));
    let handles: Vec<_> = (0..8)
        .map(|t| {
            let (img, barrier) = (img.clone(), barrier.clone());
            std::thread::spawn(move || {
                barrier.wait();
                let mut out = vec![];
                for i in 0..20 {
                    let off = ((t * 7 + i * 13) % 17) as u64 * CS as u64 + (i as u64 * 333);
                    out.push((off, read_all(&img, off, 40_000)));
                }
                (out, read_all(&img, 2049 * CS as u64, CS))
            })
        })
        .collect();
    for h in handles {
        let (out, r2) = h.join().unwrap();
        assert_eq!(r2, reference2);
        for (off, got) in out {
            let off = off as usize;
            let end = (off + 40_000).min(17 * CS);
            let want = if off < reference.len() {
                &reference[off..end]
            } else {
                &[][..]
            };
            assert_eq!(&got[..want.len()], want);
        }
    }
}

// ---- model based ----

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    #[test]
    fn unaligned_reads_across_chunks_match_model(
        kinds in prop::collection::vec(0u8..4, 6),
        seeds in prop::collection::vec(any::<u64>(), 6),
        states in prop::collection::vec(prop::collection::vec(0u8..3, SECTORS_PER_CHUNK), 6),
        size_cut in 0u64..(SECTORS_PER_CHUNK as u64),
        reads in prop::collection::vec((0u64..(6 * CS as u64 + 600), 0usize..70_000), 12),
    ) {
        let mut b = ImageBuilder::new();
        let mut model = vec![0u8; 6 * CS];
        for c in 0..6usize {
            let data = pseudo_random(seeds[c], CS);
            let range = c * CS..(c + 1) * CS;
            match kinds[c] {
                0 => {}
                1 => { b = b.unmapped(c as u64); }
                2 => { b = b.full(c as u64, &data); model[range].copy_from_slice(&data); }
                _ => {
                    b = b.partial(c as u64, &data, &states[c]);
                    for (s, &st) in states[c].iter().enumerate() {
                        if st == 1 {
                            let r = c * CS + s * 512..c * CS + (s + 1) * 512;
                            model[r.clone()].copy_from_slice(&data[s * 512..(s + 1) * 512]);
                        }
                    }
                }
            }
        }
        let sectors = (6 * SECTORS_PER_CHUNK as u64) - size_cut;
        let size = (sectors * 512) as usize;
        model.truncate(size);
        let img = open(b.size_sectors(sectors));
        for (off, len) in reads {
            let mut buf = vec![0xCCu8; len];
            let n = img.read_at(&mut buf, off).unwrap();
            let off = off as usize;
            let want: &[u8] = if off >= size { &[] } else { &model[off..(off + len).min(size)] };
            prop_assert_eq!(n, want.len());
            prop_assert_eq!(&buf[..n], want);
        }
    }
}

// ---- Apple sample images ----

#[test]
fn apple_klein_is_byte_identical() {
    let (Some(asif), Some(gz)) = (sample("klein.asif"), sample("klein.raw.gz")) else {
        return;
    };
    let img = Image::open(&asif).unwrap();
    let mut raw = flate2::read::GzDecoder::new(std::fs::File::open(gz).unwrap());
    const BLOCK: usize = 1 << 20;
    let (mut h_img, mut h_raw) = (Sha256::new(), Sha256::new());
    let (mut got, mut want) = (vec![0u8; BLOCK], vec![0u8; BLOCK]);
    let mut off = 0u64;
    while off < img.size() {
        let n = img.read_at(&mut got, off).unwrap();
        assert!(n > 0);
        raw.read_exact(&mut want[..n]).unwrap();
        assert!(got[..n] == want[..n], "first difference in block at {off}");
        h_img.update(&got[..n]);
        h_raw.update(&want[..n]);
        off += n as u64;
    }
    assert_eq!(
        raw.read(&mut want).unwrap(),
        0,
        "reference is longer than the image"
    );
    assert_eq!(h_img.finalize(), h_raw.finalize());
}

#[test]
fn apple_samples_have_gpt() {
    for name in ["klein.asif", "gross.asif"] {
        let Some(p) = sample(name) else { continue };
        let img = Image::open(&p).unwrap();
        let mut sector = [0u8; 512];
        assert_eq!(img.read_at(&mut sector, 512).unwrap(), 512);
        assert_eq!(&sector[..8], b"EFI PART", "{name}");
        // Protective MBR signature.
        assert_eq!(img.read_at(&mut sector, 0).unwrap(), 512);
        assert_eq!(&sector[510..], &[0x55, 0xAA], "{name}");
        // Reading the very end must work and be clamped.
        let mut tail = [0u8; 4096];
        let n = img.read_at(&mut tail, img.size() - 100).unwrap();
        assert_eq!(n, 100);
    }
}
