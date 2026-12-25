//! Eight threads write, read, discard and save at the same time, each in its own range of the
//! image. The ranges are not aligned to chunks, so neighbours share chunks, and they cross the
//! border between two tables. Runs for 5 seconds, or `ASIF_STRESS_SECS`.

mod common;

use std::sync::Barrier;
use std::time::{Duration, Instant};

use asif::{FileStorage, Image};
use common::*;

const CS: u64 = 32768;
const THREADS: u64 = 8;
/// Bytes per thread: two and a half chunks plus a sector and a bit.
const RANGE: u64 = 5 * CS / 2 + 700;
/// Where the first range begins: some chunks before the end of table 0.
const START: u64 = 2040 * CS + 300;

fn duration() -> Duration {
    let secs = std::env::var("ASIF_STRESS_SECS").ok();
    Duration::from_secs(secs.and_then(|s| s.parse().ok()).unwrap_or(5))
}

/// Deterministic random numbers per thread.
struct Random(u64);

impl Random {
    fn below(&mut self, n: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) % n
    }
}

/// One thread's work on `range`; returns its model of the range and the number of operations.
fn work(image: &Image<FileStorage>, thread: u64, deadline: Instant) -> (Vec<u8>, u64) {
    let base = START + thread * RANGE;
    let mut model = vec![0; RANGE as usize];
    image.read_at(&mut model, base).unwrap();
    let mut random = Random(thread + 1);
    let mut ops = 0;
    while Instant::now() < deadline {
        ops += 1;
        let off = random.below(RANGE);
        let len = 1 + random.below(RANGE - off);
        let span = off as usize..(off + len) as usize;
        match random.below(10) {
            0..=4 => {
                let data = pseudo_random(random.below(u64::MAX), len as usize);
                image.write_at(&data, base + off).unwrap();
                model[span].copy_from_slice(&data);
            }
            5 | 6 => {
                image.discard(base + off, len).unwrap();
                model[span].fill(0);
            }
            7 => image.flush().unwrap(),
            _ => {
                let mut found = vec![0xEE; len as usize];
                image.read_at(&mut found, base + off).unwrap();
                assert!(
                    found == model[span],
                    "thread {thread}: {len} bytes at {off}"
                );
            }
        }
    }
    (model, ops)
}

#[test]
fn threads_write_read_discard_and_save_at_once() {
    // Two tables, some chunks with data already, one partial.
    let chunks = (START + THREADS * RANGE).div_ceil(CS) + 3;
    let states: Vec<u8> = (0..64).map(|s| (s % 3) as u8).collect();
    let bytes = ImageBuilder::new()
        .dir_versions(4, 5)
        .size_sectors(chunks * CS / 512)
        .full(2041, &pseudo_random(1, CS as usize))
        .partial(2049, &pseudo_random(2, CS as usize), &states)
        .unmapped(2050)
        .build();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("stress.asif");
    std::fs::write(&path, bytes).unwrap();
    let image = Image::open_writable(&path).unwrap();
    // From the start of the chunk before the first range.
    const BEFORE: u64 = START % CS + CS;
    let mut before_start = vec![0; BEFORE as usize];
    image.read_at(&mut before_start, START - BEFORE).unwrap();

    let deadline = Instant::now() + duration();
    let barrier = Barrier::new(THREADS as usize);
    let results: Vec<(Vec<u8>, u64)> = std::thread::scope(|s| {
        let workers: Vec<_> = (0..THREADS)
            .map(|t| {
                let (image, barrier) = (&image, &barrier);
                s.spawn(move || {
                    barrier.wait();
                    work(image, t, deadline)
                })
            })
            .collect();
        workers.into_iter().map(|w| w.join().unwrap()).collect()
    });
    image.flush().unwrap();
    assert!(!image.is_dirty());
    let total: u64 = results.iter().map(|r| r.1).sum();
    assert!(total > THREADS, "only {total} operations");

    let report = image.check().unwrap();
    assert_eq!(report.problems, Vec::<String>::new());
    drop(image);
    let again = Image::open(&path).unwrap();
    assert_eq!(again.check().unwrap().problems, Vec::<String>::new());
    for (t, (model, _)) in results.iter().enumerate() {
        let mut found = vec![0xEE; RANGE as usize];
        again.read_at(&mut found, START + t as u64 * RANGE).unwrap();
        assert!(found == *model, "thread {t} after opening again");
    }
    // Nothing outside the ranges changed.
    let mut found = vec![0; BEFORE as usize];
    again.read_at(&mut found, START - BEFORE).unwrap();
    assert!(found == before_start);
}
