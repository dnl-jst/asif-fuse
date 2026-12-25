//! Long random sequences of writes, discards and flushes, also from two threads, with a simulated
//! crash at every operation that reaches the disk.
//!
//! Every write stamps its sectors with its own number, so each sector of a crashed image tells
//! which write it is from. The journal of the calls then decides whether it may still be there.
//!
//! Everything runs twice: on a plain image file, and on an encrypted one, whose decrypted view
//! the image uses while the simulated disk with its faults and crashes is the outer file.

mod common;

use std::sync::Barrier;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};

use asif::encrypted::{EncryptedStorage, EncryptionHeader, Keys, new_header};
use asif::{Image, Storage};
use common::*;

/// How the storage the image uses is built on the file.
trait Stack: Sync {
    /// The storage the image uses, on top of a file of type `B`.
    type On<B: Storage>: Storage;
    /// The file that holds the plain image `image`.
    fn file(&self, image: Vec<u8>) -> Vec<u8>;
    /// The storage the image uses, on top of the file `base`.
    fn on<B: Storage>(&self, base: B) -> Self::On<B>;
}

/// The image is the file.
struct Plain;

impl Stack for Plain {
    type On<B: Storage> = B;
    fn file(&self, image: Vec<u8>) -> Vec<u8> {
        image
    }
    fn on<B: Storage>(&self, base: B) -> B {
        base
    }
}

/// The image is the decrypted payload of an encrypted file.
struct Encrypted {
    header: EncryptionHeader,
    keys: [u8; 52],
}

impl Encrypted {
    fn new() -> Self {
        let (header, keys) = new_header(b"pw", 1000).unwrap();
        Encrypted {
            header,
            keys: *keys.to_bytes(),
        }
    }
}

impl Stack for Encrypted {
    type On<B: Storage> = EncryptedStorage<B>;
    fn file(&self, image: Vec<u8>) -> Vec<u8> {
        let file = MemStorage::new(self.header.serialize());
        self.on(file.clone()).write_all_at(&image, 0).unwrap();
        file.bytes()
    }
    fn on<B: Storage>(&self, base: B) -> EncryptedStorage<B> {
        EncryptedStorage::new(base, &self.header, Keys::from_bytes(&self.keys)).unwrap()
    }
}

const CS: usize = 32768;
const SECTOR: usize = 512;
const PER_CHUNK: u64 = (CS / SECTOR) as u64;
/// The last chunk has only this many sectors.
const TAIL: u64 = 10;
/// The short last chunk. The directory entry of its table is not in the first sector.
const LAST: u64 = 150 * 2048 + 1;
/// The chunks to work on, in three tables.
const CHUNKS: [u64; 7] = [0, 1, 2, 2047, 2048, LAST - 1, LAST];
const SECTORS: u64 = LAST * PER_CHUNK + TAIL;

/// Deterministic random numbers.
struct Random(u64);

impl Random {
    fn below(&mut self, n: u64) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let bytes = pseudo_random(self.0, 8);
        u64::from_le_bytes(bytes.try_into().unwrap()) % n
    }
}

/// Content of sector `sector` as of write number `id`; 0 stands for zeros.
fn stamp(id: u64, sector: u64) -> [u8; SECTOR] {
    let word = if id == 0 { 0 } else { id << 32 | sector };
    let mut out = [0; SECTOR];
    for bytes in out.as_chunks_mut::<8>().0 {
        *bytes = word.to_be_bytes();
    }
    out
}

/// The number of the write that `data`, read from `sector`, comes from.
fn origin(data: &[u8], sector: u64, what: &str) -> u64 {
    assert!(
        data != [0xEE; SECTOR],
        "{what}: old bytes in sector {sector}"
    );
    let id = u64::from_be_bytes(data[..8].try_into().unwrap()) >> 32;
    assert!(
        data == stamp(id, sector),
        "{what}: sector {sector} was never written like this (starts with {:x?})",
        &data[..16]
    );
    id
}

/// All sectors to work on, by number.
fn sectors() -> impl Iterator<Item = u64> {
    CHUNKS.iter().flat_map(|&c| {
        let len = if c == LAST { TAIL } else { PER_CHUNK };
        c * PER_CHUNK..c * PER_CHUNK + len
    })
}

/// The write that each of [`sectors`] comes from.
fn origins<S: Storage>(img: &Image<S>, what: &str) -> Vec<u64> {
    let mut chunks = std::collections::BTreeMap::new();
    for c in CHUNKS {
        let mut data = vec![0xCC; CS];
        let n = img.read_at(&mut data, c * CS as u64).unwrap();
        data.truncate(n);
        chunks.insert(c, data);
    }
    sectors()
        .map(|s| {
            let at = (s % PER_CHUNK) as usize * SECTOR;
            origin(&chunks[&(s / PER_CHUNK)][at..at + SECTOR], s, what)
        })
        .collect()
}

/// An image with a random state of every chunk. Everything that must never be read is 0xEE.
fn random_image(random: &mut Random) -> Vec<u8> {
    let mut b = ImageBuilder::new()
        .dir_versions(1, 2)
        .max_sectors(200 * 2048 * PER_CHUNK)
        .size_sectors(SECTORS);
    // Often without the other tables, so that they have to be created.
    let missing = [false, random.below(3) > 0, random.below(3) > 0];
    for c in CHUNKS {
        if missing[(c / 2048).min(2) as usize] {
            continue;
        }
        let first = c * PER_CHUNK;
        let mut data: Vec<u8> = (first..first + PER_CHUNK)
            .flat_map(|s| stamp(1, s))
            .collect();
        b = match random.below(5) {
            0 => b,
            1 => b.unmapped(c),
            2 => {
                let size = if c == LAST { TAIL as usize } else { 64 };
                data[size * SECTOR..].fill(0xEE);
                b.full(c, &data)
            }
            3 => b.set_bitmap(c, &pseudo_random(c, 16)),
            _ => {
                let states: Vec<u8> = (0..PER_CHUNK).map(|_| random.below(3) as u8).collect();
                for (sector, state) in data.as_chunks_mut::<SECTOR>().0.iter_mut().zip(&states) {
                    if *state != 1 {
                        *sector = [0xEE; SECTOR];
                    }
                }
                b.partial(c, &data, &states)
            }
        };
    }
    b.build()
}

/// A finished call that changed the image: it happened between two ticks of a common clock.
struct Change {
    started: u64,
    ended: u64,
    /// Length of the operation log before the call.
    ops_before: usize,
    id: u64,
    first: u64,
    count: u64,
}

struct Flush {
    started: u64,
    /// Length of the operation log after the call.
    ops_after: usize,
}

/// What was done to the image, by any number of threads.
struct Journal {
    disk: SimStorage,
    /// Origins of all sectors at the start.
    initial: Vec<u64>,
    clock: AtomicU64,
    changes: Mutex<Vec<Change>>,
    flushes: Mutex<Vec<Flush>>,
}

impl Journal {
    fn new<S: Storage>(disk: &SimStorage, img: &Image<S>) -> Self {
        Journal {
            disk: disk.clone(),
            initial: origins(img, "before"),
            clock: AtomicU64::new(0),
            changes: Mutex::default(),
            flushes: Mutex::default(),
        }
    }

    fn tick(&self) -> u64 {
        self.clock.fetch_add(1, SeqCst)
    }

    /// Write (`id` > 0) or discard (`id` = 0) `count` sectors.
    fn change<S: Storage>(&self, img: &Image<S>, id: u64, first: u64, count: u64) {
        let (started, ops_before) = (self.tick(), self.disk.op_count());
        let off = first * SECTOR as u64;
        if id == 0 {
            img.discard(off, count * SECTOR as u64).unwrap();
        } else {
            let data: Vec<u8> = (first..first + count).flat_map(|s| stamp(id, s)).collect();
            img.write_at(&data, off).unwrap();
        }
        let ended = self.tick();
        self.changes.lock().unwrap().push(Change {
            started,
            ended,
            ops_before,
            id,
            first,
            count,
        });
    }

    fn flush<S: Storage>(&self, img: &Image<S>) {
        let started = self.tick();
        img.flush().unwrap();
        let ops_after = self.disk.op_count();
        let flush = Flush { started, ops_after };
        self.flushes.lock().unwrap().push(flush);
    }

    /// Do `steps` random things. `ids` are the numbers of the writes.
    fn work<S: Storage>(
        &self,
        img: &Image<S>,
        random: &mut Random,
        steps: usize,
        ids: impl IntoIterator<Item = u64>,
    ) {
        for (_, id) in (0..steps).zip(ids) {
            let chunk = CHUNKS[random.below(CHUNKS.len() as u64) as usize];
            let start = chunk * PER_CHUNK;
            let left = SECTORS - start;
            let (at, count) = match random.below(6) {
                0 => (0, PER_CHUNK),
                1 => (random.below(PER_CHUNK), PER_CHUNK),
                _ => (random.below(PER_CHUNK), 1 + random.below(5)),
            };
            let at = at.min(left - 1);
            let count = count.min(left - at);
            match random.below(10) {
                0..=5 => self.change(img, id, start + at, count),
                6..=7 => self.change(img, 0, start + at, count),
                _ => self.flush(img),
            }
        }
    }

    /// Crash after every operation. What is left must open, have no problems, and hold every
    /// sector as of the last completed flush or a later write. Some are written to again.
    fn assert_crash_safe(&self, stack: &impl Stack, seed: u64) {
        let changes = self.changes.lock().unwrap();
        let flushes = self.flushes.lock().unwrap();
        // From which log length on a change must survive.
        let durable: Vec<usize> = changes
            .iter()
            .map(|c| {
                let after = flushes.iter().filter(|f| f.started > c.ended);
                after.map(|f| f.ops_after).min().unwrap_or(usize::MAX)
            })
            .collect();
        let touching: Vec<Vec<usize>> = sectors()
            .map(|s| {
                let hit = |c: &Change| (c.first..c.first + c.count).contains(&s);
                (0..changes.len()).filter(|&i| hit(&changes[i])).collect()
            })
            .collect();
        let mut random = Random(seed);
        self.disk.for_each_crash(|cut, state| {
            // Per sector: which origins are possible at this point.
            let allowed: Vec<Vec<u64>> = touching
                .iter()
                .zip(&self.initial)
                .map(|(touching, &initial)| {
                    let kept: Vec<_> = touching.iter().filter(|&&i| durable[i] <= cut).collect();
                    let possible = touching.iter().filter(|&&i| {
                        let c = &changes[i];
                        let replaced = kept.iter().any(|&&k| changes[k].started > c.ended);
                        // A write needs an operation to have any effect. Discarding what is
                        // empty already does not.
                        let begun = c.ops_before < cut || (c.id == 0 && c.ops_before == cut);
                        begun && !replaced
                    });
                    let initial = kept.is_empty().then_some(initial);
                    possible.map(|&i| changes[i].id).chain(initial).collect()
                })
                .collect();
            for file in state.images(seed ^ (cut as u64) << 8) {
                let what = format!("seed {seed}, crash after {cut} operations");
                let img = Image::from_storage(stack.on(MemStorage::new(file.clone())))
                    .unwrap_or_else(|e| panic!("{what}: {e}"));
                assert_eq!(img.check().unwrap().problems, [""; 0], "{what}");
                let got = origins(&img, &what);
                for ((s, got), allowed) in sectors().zip(&got).zip(&allowed) {
                    assert!(
                        allowed.contains(got),
                        "{what}: sector {s} is from write {got}, possible are {allowed:?}"
                    );
                }
                if random.below(16) == 0 {
                    continue_after_crash(stack, file, &got, &mut random, &what);
                }
            }
        });
    }
}

/// A crashed image must accept further changes without harm to anything else.
fn continue_after_crash(
    stack: &impl Stack,
    file: Vec<u8>,
    content: &[u64],
    random: &mut Random,
    what: &str,
) {
    let what = format!("{what}, then written again");
    let disk = SimStorage::new(file);
    let img = Image::from_storage_writable(stack.on(disk.clone()))
        .unwrap_or_else(|e| panic!("{what}: {e}"));
    let mut want = content.to_vec();
    let all: Vec<u64> = sectors().collect();
    for id in [1 << 30, (1 << 30) + 1] {
        let i = random.below(all.len() as u64) as usize;
        img.write_at(&stamp(id, all[i]), all[i] * SECTOR as u64)
            .unwrap();
        want[i] = id;
    }
    img.flush().unwrap();
    let img = Image::from_storage(stack.on(MemStorage::new(disk.bytes()))).unwrap();
    assert_eq!(img.check().unwrap().problems, [""; 0], "{what}");
    assert!(origins(&img, &what) == want, "{what}: wrong content");
}

/// Open the image in the file `bytes`.
fn open<T: Stack>(stack: &T, bytes: Vec<u8>) -> (SimStorage, Image<T::On<SimStorage>>, Journal) {
    let disk = SimStorage::new(bytes);
    let img = Image::from_storage_writable(stack.on(disk.clone())).unwrap();
    let journal = Journal::new(&disk, &img);
    (disk, img, journal)
}

/// Run `body` for every seed, spread over the processors.
fn for_seeds(count: u64, body: impl Fn(u64) + Sync) {
    let next = AtomicU64::new(0);
    let threads = std::thread::available_parallelism().map_or(1, usize::from);
    std::thread::scope(|scope| {
        for _ in 0..threads.min(count as usize) {
            scope.spawn(|| {
                loop {
                    let seed = next.fetch_add(1, SeqCst);
                    if seed >= count {
                        break;
                    }
                    body(seed);
                }
            });
        }
    });
}

fn last_flush_is_kept(stack: &impl Stack, seeds: u64) {
    for_seeds(seeds, |seed| {
        let mut random = Random(seed);
        let (_, img, journal) = open(stack, stack.file(random_image(&mut random)));
        journal.work(&img, &mut random, 60, 2..);
        journal.flush(&img);
        journal.assert_crash_safe(stack, seed);
    });
}

fn last_flush_of_two_threads_is_kept(stack: &impl Stack, seeds: u64) {
    for_seeds(seeds, |seed| {
        let seed = 1000 + seed;
        let (_, img, journal) = open(stack, stack.file(random_image(&mut Random(seed))));
        let start = Barrier::new(2);
        std::thread::scope(|scope| {
            for thread in 0..2 {
                let (img, journal, start) = (&img, &journal, &start);
                scope.spawn(move || {
                    let mut random = Random(seed << 8 | thread);
                    start.wait();
                    journal.work(img, &mut random, 30, (2 + thread..).step_by(2));
                });
            }
        });
        journal.flush(&img);
        journal.assert_crash_safe(stack, seed);
    });
}

fn crashes_do_not_add_up(stack: &impl Stack, seeds: u64) {
    for_seeds(seeds, |seed| {
        let seed = 2000 + seed;
        let mut random = Random(seed);
        let mut bytes = stack.file(random_image(&mut random));
        for generation in 0..5 {
            let (disk, img, journal) = open(stack, bytes);
            let first_id = 2 + generation * 100;
            journal.work(&img, &mut random, 15, first_id..);
            journal.assert_crash_safe(stack, seed);
            // Go on with one of the states that a crash at this moment may leave.
            let images: Vec<_> = disk.crash_images(seed).collect();
            let choice = random.below(images.len() as u64) as usize;
            bytes = images[choice].clone();
        }
    });
}

#[test]
fn crash_preserves_last_flush() {
    last_flush_is_kept(&Plain, 6);
}

#[test]
fn crash_preserves_last_flush_of_two_threads() {
    last_flush_of_two_threads_is_kept(&Plain, 6);
}

#[test]
fn repeated_crashes_do_not_add_up() {
    crashes_do_not_add_up(&Plain, 4);
}

// Fewer seeds on encrypted images: the tests are built without optimization, and checking every
// crash state decrypts a lot, about 25 times slower than reading a plain image. The write path
// is the same; what these add is the encrypted storage under it.

#[test]
fn encrypted_crash_preserves_last_flush() {
    last_flush_is_kept(&Encrypted::new(), 2);
}

#[test]
fn encrypted_crash_preserves_last_flush_of_two_threads() {
    last_flush_of_two_threads_is_kept(&Encrypted::new(), 2);
}

#[test]
fn encrypted_repeated_crashes_do_not_add_up() {
    crashes_do_not_add_up(&Encrypted::new(), 1);
}

#[test]
fn crash_images_keep_what_was_synced_and_lose_sectors_as_a_whole() {
    let disk = SimStorage::new(vec![1; 2048]);
    disk.write_all_at(&[2; 512], 0).unwrap();
    disk.sync_data().unwrap();
    // Two parts of one sector, one more sector, a new length and a hole.
    disk.write_all_at(&[3; 100], 512).unwrap();
    disk.write_all_at(&[3; 100], 700).unwrap();
    disk.write_all_at(&[4; 512], 1024).unwrap();
    disk.set_len(4096).unwrap();
    disk.punch_hole(1536, 512).unwrap();

    let images: Vec<_> = (0..8).flat_map(|seed| disk.crash_images(seed)).collect();
    let old = vec![1; 512];
    let mut first = old.clone();
    first[..100].fill(3);
    let mut both = first.clone();
    both[188..288].fill(3);
    for (part, range, versions) in [
        ("synced", 0..512, vec![vec![2; 512]]),
        ("partly written", 512..1024, vec![old.clone(), first, both]),
        ("written", 1024..1536, vec![old.clone(), vec![4; 512]]),
        ("punched", 1536..2048, vec![old, vec![0; 512]]),
    ] {
        for version in &versions {
            let seen = images.iter().any(|i| i[range.clone()] == **version);
            assert!(seen, "{part}: a possible state never occurs");
        }
        let known = |i: &Vec<u8>| versions.iter().any(|v| i[range.clone()] == **v);
        assert!(images.iter().all(known), "{part}: impossible state");
    }
    for len in [2048, 4096] {
        assert!(images.iter().any(|i| i.len() == len), "length {len}");
    }
    disk.sync_data().unwrap();
    assert!(disk.crash_images(0).all(|i| i == disk.bytes()));
}
