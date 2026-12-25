//! The random tests of reading and writing with other geometries and sizes than the 32 KiB
//! chunks and 512-byte sectors of `read.rs` and `write.rs`: 4096-byte sectors, several groups
//! per table, Apple's 1 MiB chunks across two tables, and images of one sector, exactly one
//! chunk and one chunk and a sector.

mod common;
mod model;

use asif::Image;
use common::*;
use model::*;
use proptest::prelude::*;

/// 4096-byte sectors: one group of 16384 chunks per table of 144 KiB.
fn block_4096_setup() -> impl Strategy<Value = Setup> {
    let chunks = prop_oneof![1u64..4, 16_383u64..16_386];
    (chunks, tail_sectors(36), stale()).prop_map(|(chunks, tail_sectors, stale)| Setup {
        stale,
        cs: 147_456,
        block: 4096,
        chunks,
        tail_sectors,
        tables: 2,
    })
}

/// Two groups per table (64 KiB would hold three; 36 KiB holds exactly two).
fn two_groups_setup() -> impl Strategy<Value = Setup> {
    let chunks = prop_oneof![2046u64..2051, 4094u64..4099];
    (chunks, tail_sectors(72), stale()).prop_map(|(chunks, tail_sectors, stale)| Setup {
        stale,
        cs: 36_864,
        block: 512,
        chunks,
        tail_sectors,
        tables: 2,
    })
}

/// Apple's geometry: 1 MiB chunks, 63 groups of 2048 chunks per table, two tables.
fn apple_setup() -> impl Strategy<Value = Setup> {
    let per_table: u64 = 63 * 2048;
    let chunks = prop_oneof![1u64..4, 2047u64..2050, per_table - 1..per_table + 2];
    (chunks, tail_sectors(2048), stale()).prop_map(|(chunks, tail_sectors, stale)| Setup {
        stale,
        cs: 1 << 20,
        block: 512,
        chunks,
        tail_sectors,
        tables: 2,
    })
}

/// One sector, exactly one chunk, one chunk and one sector, in every geometry above.
fn tiny_setup() -> impl Strategy<Value = Setup> {
    let geometry = prop_oneof![
        Just((32_768u64, 512u64, 3u64)),
        Just((36_864, 512, 2)),
        Just((147_456, 4096, 2)),
        Just((1 << 20, 512, 2)),
    ];
    let size = prop_oneof![Just((0u64, 1u64)), Just((1, 0)), Just((1, 1))];
    (geometry, size, stale()).prop_map(|((cs, block, tables), (chunks, tail), stale)| Setup {
        stale,
        cs,
        block,
        chunks,
        tail_sectors: tail,
        tables,
    })
}

/// Any setup above.
fn any_setup() -> impl Strategy<Value = Setup> {
    prop_oneof![
        block_4096_setup(),
        two_groups_setup(),
        apple_setup(),
        tiny_setup(),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(32))]

    #[test]
    fn random_ops_match_model_with_two_groups_per_table(
        setup in two_groups_setup(),
        kinds in kinds_strategy(),
        truncate: bool,
        seed: u64,
        steps in prop::collection::vec(step(), 1..25),
    ) {
        run_random(&setup, &kinds, truncate, seed, &steps);
    }

    #[test]
    fn random_ops_match_model_with_4096_byte_sectors(
        setup in block_4096_setup(),
        kinds in kinds_strategy(),
        truncate: bool,
        seed: u64,
        steps in prop::collection::vec(step(), 1..15),
    ) {
        run_random(&setup, &kinds, truncate, seed, &steps);
    }

    #[test]
    fn random_ops_match_model_with_apple_chunks_and_two_tables(
        setup in apple_setup(),
        kinds in kinds_strategy(),
        truncate: bool,
        seed: u64,
        steps in prop::collection::vec(step(), 1..10),
    ) {
        run_random(&setup, &kinds, truncate, seed, &steps);
    }

    #[test]
    fn random_ops_match_model_with_tiny_images(
        setup in tiny_setup(),
        kinds in kinds_strategy(),
        truncate: bool,
        seed: u64,
        steps in prop::collection::vec(step(), 1..15),
    ) {
        run_random(&setup, &kinds, truncate, seed, &steps);
    }

    /// Reads of any length at any offset, also across chunk and table borders and past the end.
    #[test]
    fn unaligned_reads_match_model(
        setup in any_setup(),
        kinds in kinds_strategy(),
        truncate: bool,
        seed: u64,
        reads in prop::collection::vec((0usize..9, 0u64..1000, 0u64..2200, any::<bool>()), 1..12),
    ) {
        let (bytes, model) = build(&setup, &kinds, truncate, seed);
        let image = Image::from_storage(MemStorage::new(bytes)).unwrap();
        prop_assert_eq!(image.size(), setup.size());
        prop_assert_eq!(image.check().unwrap().problems, Vec::<String>::new());
        for (anchor, off, len, past) in reads {
            let (off, len) = setup.range(anchor, off, len, Align::Byte);
            // Sometimes beyond the end.
            let len = if past { len + setup.cs } else { len };
            let mut buf = vec![0xCC; len as usize];
            let n = image.read_at(&mut buf, off).unwrap();
            let want = model.bytes(off, len);
            prop_assert_eq!(n, want.len());
            prop_assert!(buf[..n] == want[..], "{} bytes at {}", len, off);
        }
    }
}
