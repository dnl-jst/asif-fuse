mod common;

use asif::{Error, Image, Report};
use common::*;
use proptest::prelude::*;

const CS: usize = 32768;
/// Bytes of a 32 KiB-chunk table that hold entries (one group of 2048 data entries + bitmap).
const TABLE_ENTRY_BYTES: usize = 8 * 2049;

fn check(b: ImageBuilder) -> Report {
    check_bytes(b.build())
}

fn check_bytes(bytes: Vec<u8>) -> Report {
    Image::from_storage(MemStorage::new(bytes))
        .unwrap()
        .check()
        .unwrap()
}

fn has(r: &Report, needle: &str) -> bool {
    r.problems.iter().any(|p| p.contains(needle))
}

fn assert_problem(r: &Report, needle: &str) {
    assert!(
        has(r, needle),
        "no problem containing {needle:?}: {:?}",
        r.problems
    );
}

fn assert_clean(r: &Report) {
    assert!(
        r.problems.is_empty(),
        "unexpected problems: {:?}",
        r.problems
    );
}

// Physical layout used below: chunk 0 header, 1 = table 0, then whatever the builder
// allocates next (`full` allocates one data chunk; `partial` a bitmap chunk, then data).

#[test]
fn clean_image_counts_logical_chunks() {
    let r = check(ImageBuilder::new().full(0, &[1; CS]).unmapped(1).partial(
        2,
        &[2; CS],
        &[1, 0, 2, 1],
    ));
    assert_clean(&r);
    assert_eq!(
        (r.uninitialized, r.full, r.unmapped, r.partial),
        (5, 1, 1, 1)
    );
    assert!(r.unreferenced.is_empty());
}

#[test]
fn counters_ignore_chunks_beyond_the_logical_size() {
    // Default size is 8 chunks; chunks 10 and 11 are metadata area.
    let r = check(
        ImageBuilder::new()
            .full(10, &[1; CS])
            .unmapped(11)
            .partial(12, &[2; CS], &[1]),
    );
    assert_clean(&r);
    assert_eq!(
        (r.uninitialized, r.full, r.unmapped, r.partial),
        (8, 0, 0, 0)
    );
    assert!(r.unreferenced.is_empty());
}

#[test]
fn absent_tables_count_as_uninitialized() {
    // 4096 logical chunks; table 1 is absent.
    let r = check(
        ImageBuilder::new()
            .size_sectors(2 * 2048 * 64)
            .full(0, &[1; CS]),
    );
    assert_clean(&r);
    assert_eq!(
        (r.uninitialized, r.full, r.unmapped, r.partial),
        (4095, 1, 0, 0)
    );
}

#[test]
fn partially_covered_last_table_counts_only_logical_chunks() {
    // 2048 + 10 logical chunks: table 1 contributes 10 uninitialized chunks.
    let r = check(
        ImageBuilder::new()
            .size_sectors((2048 + 10) * 64)
            .full(2048, &[1; CS]),
    );
    assert_clean(&r);
    assert_eq!(
        (r.uninitialized, r.full, r.unmapped, r.partial),
        (2048 + 9, 1, 0, 0)
    );
}

#[test]
fn an_absent_last_table_counts_only_logical_chunks() {
    // 2048 + 10 logical chunks; table 1 is absent and contributes 10.
    let r = check(
        ImageBuilder::new()
            .size_sectors((2048 + 10) * 64)
            .full(0, &[1; CS]),
    );
    assert_clean(&r);
    assert_eq!(
        (r.uninitialized, r.full, r.unmapped, r.partial),
        (2047 + 10, 1, 0, 0)
    );
}

#[test]
fn doubly_referenced_data_chunk() {
    // Table 1, data 2 and 3; chunk 1 is pointed at chunk 0's data.
    let r = check(
        ImageBuilder::new()
            .full(0, &[1; CS])
            .full(1, &[2; CS])
            .raw_entry(1, STATUS_FULL | 2),
    );
    assert_problem(&r, "more than once");
    assert_problem(&r, "table 0 group 0 entry 1");
    assert_eq!(r.unreferenced, [3]);
}

#[test]
fn data_chunk_reusing_a_table_chunk() {
    let r = check(
        ImageBuilder::new()
            .full(0, &[1; CS])
            .raw_entry(0, STATUS_FULL | 1),
    );
    assert_problem(&r, "more than once");
}

#[test]
fn data_chunk_reusing_a_bitmap_chunk() {
    // Table 1, bitmap 2, data 3; chunk 1 is a full chunk placed on the bitmap chunk.
    let r = check(
        ImageBuilder::new()
            .partial(0, &[1; CS], &[1])
            .raw_entry(1, STATUS_FULL | 2),
    );
    assert_problem(&r, "more than once");
}

#[test]
fn bitmap_chunk_shared_between_groups() {
    // One group per table: tables 0 and 1 both point their bitmap at chunk 2.
    let b = ImageBuilder::new()
        .partial(0, &[1; CS], &[1])
        .partial(2048, &[2; CS], &[1])
        .raw_bitmap_entry(2048, 2);
    let r = check(b);
    assert_problem(&r, "more than once");
    assert_problem(&r, "table 1 group 0 bitmap");
}

#[test]
fn table_chunk_used_twice_in_the_directory() {
    let r = check(
        ImageBuilder::new()
            .full(0, &[1; CS])
            .full(2048, &[2; CS])
            .raw_dir_entry_both(1, 1),
    );
    assert_problem(&r, "more than once");
    assert_problem(&r, "directory entry 1");
}

#[test]
fn reference_to_chunk_zero_is_a_problem() {
    // Status "full" with chunk number 0 would point at the header chunk.
    let r = check(ImageBuilder::new().raw_entry(0, STATUS_FULL));
    assert_problem(&r, "table 0 group 0 entry 0");
    assert_problem(&r, "without a chunk number");
    let r = check(ImageBuilder::new().raw_entry(3, STATUS_PARTIAL));
    assert_problem(&r, "table 0 group 0 entry 3");
}

#[test]
fn reference_beyond_end_of_file() {
    let r = check(ImageBuilder::new().raw_entry(0, STATUS_FULL | 9999));
    assert_problem(&r, "table 0 group 0 entry 0");
    assert_problem(&r, "at or beyond end of file");
    // Exactly one chunk past the last one.
    let r = check(ImageBuilder::new().raw_entry(0, STATUS_FULL | 2));
    assert_problem(&r, "at or beyond end of file");
    let r = check(ImageBuilder::new().raw_entry(0, 0).raw_bitmap_entry(0, 77));
    assert_problem(&r, "table 0 group 0 bitmap");
    assert_problem(&r, "at or beyond end of file");
}

#[test]
fn malformed_entries_are_problems() {
    let r = check(
        ImageBuilder::new()
            .raw_entry(0, 5)
            .raw_entry(1, 1 << 55)
            .raw_bitmap_entry(0, 1 << 60),
    );
    assert_problem(&r, "table 0 group 0 entry 0");
    assert_problem(&r, "status 0 with a chunk number");
    assert_problem(&r, "table 0 group 0 entry 1");
    assert_problem(&r, "reserved bits");
    assert_problem(&r, "table 0 group 0 bitmap");
    assert_problem(&r, "high bits");
}

#[test]
fn all_problems_are_collected() {
    let r = check(ImageBuilder::new().raw_entry(0, 5).raw_entry(7, 9));
    assert_eq!(r.problems.len(), 2, "{:?}", r.problems);
}

#[test]
fn partial_chunk_without_bitmap_chunk() {
    let mut b = ImageBuilder::new().raw_entry(0, 0);
    let p = b.put_chunk(&[1; CS]);
    let r = check(b.raw_entry(0, STATUS_PARTIAL | p));
    assert_problem(&r, "missing although a partial chunk needs it");
}

#[test]
fn bitmap_state_3_is_a_problem() {
    let r = check(ImageBuilder::new().partial(0, &[1; CS], &[1, 3, 1]));
    assert_problem(&r, "table 0 group 0 entry 0");
    assert_problem(&r, "state 3");
    assert_eq!(r.partial, 1);
}

#[test]
fn bitmap_state_3_is_a_problem_outside_the_logical_size() {
    // Logical size: 1 chunk + 4 sectors. Sector 4 of chunk 1 lies past the end of the image,
    // but state 3 is invalid wherever it is.
    let r = check(
        ImageBuilder::new()
            .size_sectors(64 + 4)
            .partial(1, &[1; CS], &[1, 1, 1, 1, 3]),
    );
    assert_problem(&r, "table 0 group 0 entry 1");
    assert_problem(&r, "state 3 at sector 4");
    // A chunk wholly in the metadata area is judged in full.
    let r = check(ImageBuilder::new().partial(20, &[1; CS], &[3]));
    assert_problem(&r, "table 0 group 0 entry 20");
    assert_problem(&r, "state 3 at sector 0");
}

#[test]
fn truncated_bitmap_slice_in_the_metadata_area() {
    let mut b = ImageBuilder::new().raw_entry(20, 0);
    let p = b.put_chunk(&[1; CS]);
    let b = b
        .raw_entry(20, STATUS_PARTIAL | p)
        .set_bitmap(20, &[0b01])
        .truncate_last_chunk(8);
    let r = check(b);
    assert_problem(&r, "table 0 group 0 entry 20");
    assert_problem(&r, "bitmap lies beyond end of file");
}

#[test]
fn allocated_sector_beyond_end_of_file_in_the_metadata_area() {
    let ok = check(
        ImageBuilder::new()
            .partial(20, &[1; CS], &[1, 1])
            .truncate_last_chunk(1024),
    );
    assert_clean(&ok);
    let bad = check(
        ImageBuilder::new()
            .partial(20, &[1; CS], &[1, 1, 1])
            .truncate_last_chunk(1024),
    );
    assert_problem(&bad, "table 0 group 0 entry 20");
    assert_problem(&bad, "sector 2 is allocated but lies beyond end of file");
}

#[test]
fn truncated_full_chunk_in_the_metadata_area() {
    let r = check(
        ImageBuilder::new()
            .full(20, &[1; CS])
            .truncate_last_chunk(1000),
    );
    assert_problem(&r, "full chunk");
    assert_problem(&r, "truncated");
}

#[test]
fn truncated_tail_of_the_last_logical_full_chunk_is_accepted() {
    // Logical size: 1 chunk + 4 sectors; chunk 1 is the last logical chunk.
    let build = |keep| {
        ImageBuilder::new()
            .size_sectors(64 + 4)
            .full(1, &[1; CS])
            .truncate_last_chunk(keep)
    };
    assert_clean(&check(build(2048)));
    assert_problem(&check(build(1536)), "truncated");
}

#[test]
fn allocated_sector_beyond_end_of_file() {
    // The data chunk is the last chunk of the file and is cut after two sectors.
    let ok = check(
        ImageBuilder::new()
            .partial(0, &[1; CS], &[1, 1, 0, 2])
            .truncate_last_chunk(1024),
    );
    assert_clean(&ok);
    let bad = check(
        ImageBuilder::new()
            .partial(0, &[1; CS], &[1, 1, 1])
            .truncate_last_chunk(1024),
    );
    assert_problem(&bad, "table 0 group 0 entry 0");
    assert_problem(&bad, "beyond end of file");
}

#[test]
fn truncation_past_the_logical_end_is_not_judged() {
    // Logical size: 1 chunk + 4 sectors. The file ends after sector 3 of chunk 1; sector 5 is
    // marked allocated but lies beyond both the logical size and the file.
    let ok = check(
        ImageBuilder::new()
            .size_sectors(64 + 4)
            .partial(1, &[1; CS], &[1, 1, 1, 1, 0, 1])
            .truncate_last_chunk(2048),
    );
    assert_clean(&ok);
    // The same with sector 3 allocated and the file ending after sector 2: a problem.
    let bad = check(
        ImageBuilder::new()
            .size_sectors(64 + 4)
            .partial(1, &[1; CS], &[1, 1, 1, 1])
            .truncate_last_chunk(1536),
    );
    assert_problem(&bad, "beyond end of file");
}

#[test]
fn truncated_full_chunk_is_a_problem() {
    let r = check(
        ImageBuilder::new()
            .full(0, &[1; CS])
            .truncate_last_chunk(1000),
    );
    assert_problem(&r, "table 0 group 0 entry 0");
    assert_problem(&r, "truncated");
    // A full chunk that is complete is fine, including at the very end of the file.
    assert_clean(&check(ImageBuilder::new().full(0, &[1; CS])));
}

#[test]
fn truncated_bitmap_is_a_problem() {
    // Bitmap chunk is the last chunk (data chunk comes first), and cut before the bytes of
    // chunk 0's bitmap slice are complete.
    let mut b = ImageBuilder::new().raw_entry(0, 0);
    let p = b.put_chunk(&[1; CS]);
    let b = b
        .raw_entry(0, STATUS_PARTIAL | p)
        .set_bitmap(0, &[0b01])
        .truncate_last_chunk(8);
    let r = check(b);
    assert_problem(&r, "bitmap");
    assert_problem(&r, "beyond end of file");
}

#[test]
fn unreferenced_chunks_are_listed_but_are_no_problem() {
    let mut b = ImageBuilder::new().full(0, &[1; CS]);
    let (a, c) = (b.alloc_chunk(), b.alloc_chunk());
    let b = b.full(1, &[2; CS]); // chunk after the free ones
    let r = check(b);
    assert_clean(&r);
    assert_eq!(r.unreferenced, [a, c]);
    assert_eq!((a, c), (3, 4));
}

#[test]
fn nonzero_bytes_after_the_last_group_are_a_problem() {
    let mut bytes = ImageBuilder::new().full(0, &[1; CS]).build();
    assert_clean(&check_bytes(bytes.clone()));
    bytes[CS + TABLE_ENTRY_BYTES + 5] = 1;
    let r = check_bytes(bytes);
    assert_problem(&r, "table 0");
    assert_problem(&r, "after the last group");
}

#[test]
fn table_ending_exactly_at_the_end_of_file() {
    // The table is the last chunk; its unused tail may be missing from the file.
    let b = ImageBuilder::new()
        .raw_entry(0, 0)
        .truncate_last_chunk(TABLE_ENTRY_BYTES as u64);
    assert_clean(&check(b));
    let b = ImageBuilder::new()
        .raw_entry(0, 0)
        .truncate_last_chunk(TABLE_ENTRY_BYTES as u64 - 8);
    assert_problem(&check(b), "table");
}

#[test]
fn inactive_directory_tables_are_neither_unreferenced_nor_problems() {
    let mut b = ImageBuilder::new().full(0, &[1; CS]);
    let stale = b.alloc_chunk();
    let free = b.alloc_chunk();
    let r = check(
        b.dir_versions(2, 1)
            .raw_dir_entry(1, 0, stale)
            .raw_dir_entry(1, 1, 9999) // garbage in the inactive copy is ignored
            .raw_dir_entry(1, 1, (1 << 62) | 3),
    );
    assert_clean(&r);
    assert_eq!(r.unreferenced, [free]);
}

#[test]
fn active_data_on_an_inactive_table_chunk_is_a_problem() {
    let mut b = ImageBuilder::new().full(0, &[1; CS]);
    let stale = b.alloc_chunk();
    let r = check(
        b.dir_versions(2, 1)
            .raw_dir_entry(1, 0, stale)
            .raw_entry(1, STATUS_FULL | stale),
    );
    assert_problem(&r, "inactive directory");
    // The same chunk used as a bitmap.
    let mut b = ImageBuilder::new().partial(0, &[1; CS], &[1]);
    let stale = b.alloc_chunk();
    let r = check(
        b.dir_versions(2, 1)
            .raw_dir_entry(1, 1, stale)
            .raw_bitmap_entry(0, stale),
    );
    assert_problem(&r, "inactive directory");
}

#[test]
fn shared_table_in_both_directories_is_fine() {
    // Both copies reference the same table chunk (the builder default).
    let r = check(ImageBuilder::new().full(0, &[1; CS]).dir_versions(1, 2));
    assert_clean(&r);
}

#[test]
fn problem_list_is_capped() {
    let mut b = ImageBuilder::new();
    for c in 0..1500 {
        b = b.raw_entry(c, 1); // status 0 with a chunk number
    }
    let r = check(b);
    assert_eq!(r.problems.len(), 1001);
    assert!(r.problems[1000].contains("further problems omitted"));
    assert!(!r.problems[..1000].iter().any(|p| p.contains("omitted")));
    // Exactly at the cap nothing is omitted.
    let mut b = ImageBuilder::new();
    for c in 0..1000 {
        b = b.raw_entry(c, 1);
    }
    assert_eq!(check(b).problems.len(), 1000);
}

#[test]
fn check_does_not_depend_on_the_table_cache() {
    // Reading fails on the bad table, but check reports and continues with the other table.
    let img = Image::from_storage(
        ImageBuilder::new()
            .size_sectors(2 * 2048 * 64)
            .raw_entry(0, 5)
            .full(2048, &[1; CS])
            .build_storage(),
    )
    .unwrap();
    img.read_at(&mut [0u8; 16], 0).unwrap_err();
    let r = img.check().unwrap();
    assert_problem(&r, "table 0");
    assert_eq!(r.full, 1);
}

#[test]
fn io_errors_are_errors_not_problems() {
    let st = ImageBuilder::new().full(0, &[1; CS]).build_storage();
    let img = Image::from_storage(st.clone()).unwrap();
    st.fail_reads(CS as u64, CS as u64 + 1); // the table
    assert!(matches!(img.check(), Err(Error::Io(_))));
}

#[test]
fn an_io_error_in_the_inactive_directory_is_an_error() {
    let st = ImageBuilder::new()
        .dir_versions(1, 2)
        .full(0, &[1; CS])
        .build_storage();
    let img = Image::from_storage(st.clone()).unwrap();
    st.fail_reads(0x200, 0x201);
    assert!(matches!(img.check(), Err(Error::Io(_))));
}

#[test]
fn io_errors_in_the_table_tail_and_the_bitmap_are_errors() {
    let mk = || {
        let st = ImageBuilder::new()
            .partial(0, &[1; CS], &[1])
            .build_storage();
        (st.clone(), Image::from_storage(st).unwrap())
    };
    // Table 0 is chunk 1; its unused tail starts after the entries.
    let (st, img) = mk();
    let tail = (CS + TABLE_ENTRY_BYTES) as u64;
    st.fail_reads(tail + 8, tail + 9);
    assert!(matches!(img.check(), Err(Error::Io(_))));
    // The bitmap chunk is chunk 2.
    let (st, img) = mk();
    st.fail_reads(2 * CS as u64, 2 * CS as u64 + 1);
    assert!(matches!(img.check(), Err(Error::Io(_))));
}

#[test]
fn check_is_repeatable() {
    let img = Image::from_storage(
        ImageBuilder::new()
            .full(0, &[1; CS])
            .partial(1, &[2; CS], &[1, 3])
            .build_storage(),
    )
    .unwrap();
    assert_eq!(img.check().unwrap(), img.check().unwrap());
}

#[test]
fn one_mebibyte_chunks_with_many_groups() {
    const MIB: usize = 1 << 20;
    let b = ImageBuilder::with_chunk_size(MIB as u64)
        .size_sectors(4100 * 2048)
        .full(0, &[1; MIB])
        .partial(2049, &[2; MIB], &[1, 0, 1])
        .full(4097, &[3; MIB]);
    let r = check(b);
    assert_clean(&r);
    assert_eq!((r.full, r.partial), (2, 1));
}

// ---- robustness ----

fn robustness_image() -> Vec<u8> {
    ImageBuilder::new()
        .size_sectors(3 * 64 + 5)
        .full(0, &pseudo_random(1, CS))
        .partial(1, &pseudo_random(2, CS), &[1, 2, 1, 0, 3, 1])
        .unmapped(2)
        .build()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2000))]

    #[test]
    fn mutated_images_never_panic(
        edits in prop::collection::vec((0u8..6, any::<u16>(), any::<u8>()), 1..8),
        truncate in prop::option::of(0usize..400_000),
    ) {
        let mut bytes = robustness_image();
        // Regions: header, both directory copies, table 0 (first entries and bitmap entry),
        // bitmap chunk (builder order: table 1, data 2, bitmap 3, data 4).
        let regions: [(usize, usize); 6] = [
            (0, 0x50),
            (0x200, 0x20),
            (0x4000, 0x20),
            (CS, 64),
            (CS + 8 * 2048 - 8, 16),
            (3 * CS, 48), // bitmap chunk: slices of the first chunks
        ];
        for (r, pos, val) in edits {
            let (start, len) = regions[r as usize];
            let at = start + pos as usize % len;
            bytes[at] = val;
        }
        if let Some(t) = truncate {
            bytes.truncate(t.min(bytes.len()));
        }
        if let Ok(img) = Image::from_storage(MemStorage::new(bytes)) {
            let _ = img.check();
            let size = img.size();
            let mut buf = vec![0u8; 5000];
            for off in [0, CS as u64, 2 * CS as u64 - 100, size.saturating_sub(10), size] {
                let _ = img.read_at(&mut buf, off);
            }
            let _ = img.chunk_state(0);
            let _ = img.chunk_state(2048);
        }
    }

    #[test]
    fn mutated_bitmap_and_data_never_panic(
        edits in prop::collection::vec((any::<u16>(), any::<u8>()), 1..8),
    ) {
        let mut bytes = robustness_image();
        for (pos, val) in edits {
            // Chunk 3 is the bitmap chunk (builder order: table, data of chunk 0, bitmap, data
            // of chunk 1); the bitmap of logical chunk 1 starts at byte 16 (one slice is 16
            // bytes).
            let at = 3 * CS + 16 + pos as usize % 16;
            bytes[at] = val;
        }
        let img = Image::from_storage(MemStorage::new(bytes)).unwrap();
        let _ = img.check().unwrap();
        let mut buf = vec![0u8; 8000];
        let _ = img.read_at(&mut buf, CS as u64);
    }
}

// ---- Apple sample images ----

#[test]
fn apple_klein_has_no_problems() {
    let Some(p) = sample("klein.asif") else {
        return;
    };
    let r = Image::open(&p).unwrap().check().unwrap();
    assert_clean(&r);
    assert_eq!(
        (r.uninitialized, r.full, r.unmapped, r.partial),
        (0, 29, 211, 5)
    );
    assert!(r.unreferenced.is_empty(), "{:?}", r.unreferenced);
}

#[test]
fn apple_gross_has_no_problems() {
    let Some(p) = sample("gross.asif") else {
        return;
    };
    let r = Image::open(&p).unwrap().check().unwrap();
    assert_clean(&r);
    assert_eq!(
        (r.uninitialized, r.full, r.unmapped, r.partial),
        (129_030, 28, 347_771, 9)
    );
    assert_eq!(r.unreferenced, [13, 15, 18]);
}
