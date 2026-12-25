//! Creating new images, compared with images that Apple has created.

mod common;

use std::os::unix::fs::MetadataExt;

use asif::{
    ChunkState, CreateOptions, Error, FileStorage, Image, Storage, create, create_encrypted,
};
use common::{Fault, MemStorage, SimStorage, pseudo_random, sample};
use proptest::prelude::*;

const CS: usize = 1 << 20;
/// Where the directory copies are, and their length including the version.
const DIR_A: usize = 0x200;
const DIR_B: usize = 0x41400;
const DIR_LEN: usize = 8 * (33_289 + 1);
/// Logical chunk with the metadata.
const METADATA: u64 = 0xFFFF_FFFF;

const PLIST: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>
<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
\"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">
<plist version=\"1.0\">
<dict>
\t<key>internal metadata</key>
\t<dict>
\t\t<key>stable uuid</key>
\t\t<string>abcdef01-2345-4678-9abc-def012345678</string>
\t</dict>
\t<key>user metadata</key>
\t<dict/>
</dict>
</plist>
";

fn options(sector_count: u64) -> CreateOptions {
    CreateOptions {
        sector_count,
        uuid: [
            0xEE, 0x3D, 0x55, 0xDD, 0x2C, 0x4E, 0x40, 0xA3, 0x85, 0xC4, 1, 2, 3, 4, 5, 6,
        ],
        stable_uuid: [
            0xAB, 0xCD, 0xEF, 0x01, 0x23, 0x45, 0x46, 0x78, 0x9A, 0xBC, 0xDE, 0xF0, 0x12, 0x34,
            0x56, 0x78,
        ],
    }
}

fn new_image(sector_count: u64) -> (MemStorage, Image<MemStorage>) {
    let storage = MemStorage::default();
    let image = create(storage.clone(), &options(sector_count)).unwrap();
    (storage, image)
}

fn assert_clean<S: Storage>(image: &Image<S>) {
    let report = image.check().unwrap();
    assert_eq!(report.problems, Vec::<String>::new());
    assert_eq!(report.unreferenced, Vec::<u64>::new());
}

/// The first position where two slices differ, without printing them.
fn difference(a: &[u8], b: &[u8]) -> Option<usize> {
    assert_eq!(a.len(), b.len());
    a.iter().zip(b).position(|(x, y)| x != y)
}

/// The options that Apple's image was created with: its size and both UUIDs.
fn options_of(apple: &[u8]) -> CreateOptions {
    let text = std::str::from_utf8(&apple[2 * CS + 0x200..][..351]).unwrap();
    let text = text.split("<string>").nth(1).unwrap().split('<').next();
    let digits: String = text.unwrap().split('-').collect();
    let stable = u128::from_str_radix(&digits, 16).unwrap();
    CreateOptions {
        sector_count: u64::from_be_bytes(apple[0x30..0x38].try_into().unwrap()),
        uuid: apple[0x20..0x30].try_into().unwrap(),
        stable_uuid: stable.to_be_bytes(),
    }
}

/// Everything that the sample image still has from its creation is the same in ours. Only the
/// older directory copy has been replaced since then.
fn compare_with_apple(name: &str) {
    let Some(path) = sample(name) else { return };
    let storage = FileStorage::new(std::fs::File::open(path).unwrap());
    let mut apple = vec![0; 4 * CS];
    storage.read_exact_at(&mut apple, 0).unwrap();
    let ours = MemStorage::default();
    create(ours.clone(), &options_of(&apple)).unwrap();
    let ours = ours.bytes();
    assert_eq!(difference(&ours[..DIR_A], &apple[..DIR_A]), None);
    let after_a = DIR_A + DIR_LEN;
    assert_eq!(difference(&ours[after_a..], &apple[after_a..]), None);
}

#[test]
fn a_new_image_is_identical_to_klein_before_it_was_used() {
    compare_with_apple("klein.asif");
}

#[test]
fn a_new_image_is_identical_to_gross_before_it_was_used() {
    compare_with_apple("gross.asif");
}

/// Every file of four chunks that begins like an ASIF image, in the directory with the samples and
/// up to two levels below it. Apple's tools leave an unused image at exactly this length, while
/// the samples and images with content are longer.
fn unused_apple_images() -> Vec<std::path::PathBuf> {
    let repo = std::fs::canonicalize(concat!(env!("CARGO_MANIFEST_DIR"), "/../..")).unwrap();
    let mut dirs = vec![(common::test_images_dir(), 0)];
    let mut found = Vec::new();
    while let Some((dir, depth)) = dirs.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = std::fs::metadata(&path) else {
                continue;
            };
            if meta.is_dir() {
                let ours = std::fs::canonicalize(&path).is_ok_and(|p| p == repo);
                if depth < 2 && !ours {
                    dirs.push((path, depth + 1));
                }
            } else if meta.len() == 4 * CS as u64 {
                let mut magic = [0; 4];
                let file = std::fs::File::open(&path).unwrap();
                if std::os::unix::fs::FileExt::read_exact_at(&file, &mut magic, 0).is_ok()
                    && &magic == b"shdw"
                {
                    found.push(path);
                }
            }
        }
    }
    found.sort();
    found
}

/// Images that Apple's tools created without content are identical to ours, once the two UUIDs
/// are the same. Without such images, for example `diskutil image create blank --fs none`, the
/// test is skipped.
#[test]
fn a_new_image_is_identical_to_an_unused_apple_image() {
    let found = unused_apple_images();
    if found.is_empty() {
        common::skip(&format!(
            "no unused image of Apple's (four chunks long) in or below {}",
            common::test_images_dir().display()
        ));
        return;
    }
    for path in found {
        let apple = std::fs::read(&path).unwrap();
        let ours = MemStorage::default();
        create(ours.clone(), &options_of(&apple)).unwrap();
        let ours = ours.bytes();
        assert_eq!(ours.len(), apple.len(), "{}", path.display());
        assert_eq!(difference(&ours, &apple), None, "{}", path.display());
    }
}

#[test]
fn every_byte_of_a_new_image_is_known() {
    let mut want = vec![0; 4 * CS];
    let mut put = |at: usize, bytes: &[u8]| want[at..at + bytes.len()].copy_from_slice(bytes);
    let o = options(500_000);
    put(0, b"shdw\0\0\0\x01\0\0\x02\0\0\0\0\0");
    put(0x10, &0x200u64.to_be_bytes());
    put(0x18, &0x41400u64.to_be_bytes());
    put(0x20, &o.uuid);
    put(0x30, &500_000u64.to_be_bytes());
    put(0x38, &0x800_0000_0000u64.to_be_bytes());
    put(0x40, &[0, 0x10, 0, 0, 2, 0, 0, 0]);
    put(0x48, &METADATA.to_be_bytes());
    // Both directory copies map the table of the metadata; only the version differs.
    put(DIR_A + 8 + 8 * 33_288, &1u64.to_be_bytes());
    put(DIR_B, &1u64.to_be_bytes());
    put(DIR_B + 8 + 8 * 33_288, &1u64.to_be_bytes());
    put(CS + 8 * 16_390, &0xC000_0000_0000_0002u64.to_be_bytes());
    put(CS + 8 * 16_391, &3u64.to_be_bytes());
    put(2 * CS, b"meta\0\0\0\x01\0\0\x02\0\0\0\0\0\0\0\x02\0");
    put(2 * CS + 0x200, PLIST.as_bytes());
    put(3 * CS + 0xFFE00, &[0x05]);

    let (storage, image) = new_image(500_000);
    assert_eq!(difference(&storage.bytes(), &want), None);
    assert_eq!(image.active_directory().unwrap(), (1, 1));
    assert_eq!(image.header().uuid, o.uuid);
}

#[test]
fn only_the_sector_count_depends_on_the_size() {
    let (small, large) = (new_image(1).0.bytes(), new_image(976_562_500).0.bytes());
    assert_eq!(difference(&small[..0x30], &large[..0x30]), None);
    assert_eq!(difference(&small[0x38..], &large[0x38..]), None);
}

#[test]
fn new_images_are_sound_and_empty() {
    for sectors in [1, 2047, 2048, 2049, 500_000] {
        let (storage, image) = new_image(sectors);
        assert_eq!(image.size(), sectors * 512);
        assert!(!image.is_dirty());
        assert_clean(&image);
        let report = image.check().unwrap();
        assert_eq!(report.uninitialized, sectors.div_ceil(2048), "{sectors}");
        assert_eq!((report.full, report.unmapped, report.partial), (0, 0, 0));
        // Also for a reader that knows nothing of its creation.
        for image in [image, Image::from_storage(storage).unwrap()] {
            let mut buf = vec![1; CS];
            for off in (0..image.size()).step_by(CS) {
                let n = image.read_at(&mut buf, off).unwrap();
                assert!(buf[..n].iter().all(|&b| b == 0));
            }
        }
    }
}

#[test]
fn the_first_write_allocates_like_apple_did() {
    let (storage, image) = new_image(500_000);
    image.write_at(&[7; 512], 0).unwrap();
    image.flush().unwrap();
    // As in both samples: table 0 in chunk 4, its first data in chunk 5, directory A version 2.
    assert_eq!(image.active_directory().unwrap(), (0, 2));
    assert_eq!(image.chunk_state(0).unwrap(), ChunkState::Full(5));
    let bytes = storage.bytes();
    let word = |at: usize| u64::from_be_bytes(bytes[at..at + 8].try_into().unwrap());
    assert_eq!((word(DIR_A), word(DIR_A + 8)), (2, 4));
    assert_eq!(word(DIR_A + 8 + 8 * 33_288), 1);
}

#[test]
fn a_new_image_can_be_written_saved_and_opened_again() {
    // The last chunk is complete, almost empty, and almost complete.
    for sectors in [6 * 2048, 6 * 2048 + 1, 7 * 2048 - 1] {
        let (storage, image) = new_image(sectors);
        let size = image.size() as usize;
        let mut want = vec![0; size];
        for (seed, at, len) in [
            (1, 5, 1000),
            (2, CS - 100, 2 * CS + 7),
            (3, size - 300, 300),
        ] {
            let data = pseudo_random(seed, len);
            image.write_at(&data, at as u64).unwrap();
            want[at..at + len].copy_from_slice(&data);
        }
        image.flush().unwrap();
        drop(image);
        let again = Image::from_storage_writable(storage).unwrap();
        assert_clean(&again);
        let mut found = vec![1; size];
        assert_eq!(again.read_at(&mut found, 0).unwrap(), size);
        assert_eq!(difference(&found, &want), None, "{sectors}");
        assert_eq!(again.chunk_state(3).unwrap(), ChunkState::Uninitialized);
    }
}

#[test]
fn a_short_last_chunk_stays_partial_like_in_the_samples() {
    let (storage, image) = new_image(2048 + 288);
    image.write_at(&pseudo_random(1, 512), CS as u64).unwrap();
    image.flush().unwrap();
    let state = image.chunk_state(1).unwrap();
    assert!(matches!(state, ChunkState::Partial(_)), "{state:?}");
    image
        .write_at(&pseudo_random(2, 288 * 512), CS as u64)
        .unwrap();
    image.flush().unwrap();
    assert_eq!(image.chunk_state(1).unwrap(), state);
    assert_clean(&Image::from_storage(storage).unwrap());
}

#[test]
fn impossible_sizes_are_refused_and_nothing_is_written() {
    let max = 0x800_0000_0000u64;
    for (sectors, reason) in [
        (0, "size is 0"),
        (max - 2047, "larger than the maximum"),
        (max, "larger than the maximum"),
        (max + 1, "larger than the maximum"),
        (u64::MAX, "larger than the maximum"),
    ] {
        let storage = MemStorage::default();
        match create(storage.clone(), &options(sectors)) {
            Err(Error::InvalidOptions(m)) => assert!(m.contains(reason), "{sectors}: {m}"),
            other => panic!("{sectors}: {:?}", other.err()),
        }
        assert_eq!(storage.len().unwrap(), 0);
    }
}

/// The very last chunk of the address space holds the metadata, so it cannot be content.
#[test]
fn the_largest_image_does_not_reach_its_metadata() {
    let (storage, image) = new_image(CreateOptions::MAX_SECTOR_COUNT);
    assert_eq!(image.size(), METADATA * CS as u64);
    let before = storage.bytes()[2 * CS..3 * CS].to_vec();
    let data = pseudo_random(1, 5000);
    let off = image.size() - 5000;
    image.write_at(&data, off).unwrap();
    image.flush().unwrap();
    assert_clean(&image);
    let mut found = vec![0; 5000];
    image.read_at(&mut found, off).unwrap();
    assert_eq!(difference(&found, &data), None);
    let state = image.chunk_state(METADATA).unwrap();
    assert_eq!(state, ChunkState::Partial(2));
    assert_eq!(difference(&storage.bytes()[2 * CS..3 * CS], &before), None);
}

#[test]
fn storage_with_content_is_refused_and_left_alone() {
    for content in [vec![0], vec![7; 5000], new_image(9).0.bytes()] {
        let storage = MemStorage::new(content.clone());
        match create(storage.clone(), &options(100)) {
            Err(Error::InvalidOptions(m)) => assert!(m.contains("not empty"), "{m}"),
            other => panic!("{:?}", other.err()),
        }
        assert_eq!(difference(&storage.bytes(), &content), None);
    }
}

#[test]
fn a_crash_leaves_no_image_or_a_complete_one() {
    let storage = SimStorage::default();
    create(storage.clone(), &options(5000)).unwrap();
    let want = storage.bytes();
    let steps = storage.op_count();
    let mut complete = 0;
    storage.for_each_crash(|done, state| {
        for file in state.images(done as u64) {
            match Image::from_storage(MemStorage::new(file.clone())) {
                Err(Error::NotAsif) => assert!(done < steps, "not durable at the end"),
                Err(e) => panic!("after {done} operations: {e}"),
                Ok(_) => {
                    assert_eq!(difference(&file, &want), None, "after {done} operations");
                    complete += 1;
                }
            }
        }
    });
    assert!(complete > 0);
}

/// Create an image, plain or encrypted, on a simulated disk.
type Make = fn(SimStorage) -> Result<(), Error>;

fn make_plain(storage: SimStorage) -> Result<(), Error> {
    create(storage, &options(5000)).map(drop)
}

fn make_encrypted(storage: SimStorage) -> Result<(), Error> {
    create(create_encrypted(storage, b"pw", 1000)?, &options(5000)).map(drop)
}

#[test]
fn every_failed_operation_is_reported() {
    every_failed_operation_is_reported_by(make_plain);
}

#[test]
fn every_failed_operation_is_reported_when_encrypted() {
    every_failed_operation_is_reported_by(make_encrypted);
}

fn every_failed_operation_is_reported_by(make: Make) {
    let good = SimStorage::default();
    make(good.clone()).unwrap();
    for n in 0..good.op_count() {
        // Failing at once, or after storing part of a write.
        for written in [0, 300] {
            let storage = SimStorage::default();
            let mut seen = 0;
            storage.fail_if(move |_| {
                seen += 1;
                (seen == n + 1).then_some(Fault { errno: 28, written })
            });
            match make(storage) {
                Err(Error::Io(e)) => assert_eq!(e.raw_os_error(), Some(28), "{e}"),
                other => panic!("operation {n}, {written} written: {:?}", other.err()),
            }
        }
    }
    let storage = SimStorage::default();
    storage.fail_if(|_| {
        Some(Fault {
            errno: 5,
            written: 0,
        })
    });
    assert!(make(storage.clone()).is_err());
    assert_eq!(storage.bytes().len(), 0);
}

#[test]
fn a_new_image_file_takes_little_room() {
    let file = tempfile::NamedTempFile::new().unwrap();
    let storage = FileStorage::new(file.reopen().unwrap());
    create(storage, &options(CreateOptions::MAX_SECTOR_COUNT)).unwrap();
    let meta = file.as_file().metadata().unwrap();
    assert_eq!(meta.len(), 4 * CS as u64);
    assert!(meta.blocks() * 512 < 100_000, "{} blocks", meta.blocks());
    assert_clean(&Image::open(file.path()).unwrap());
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(24))]

    /// Any sizes and writes: what was saved is there after opening the image again.
    #[test]
    fn random_writes_to_random_sizes(
        sectors in 1u64..5 * 2048,
        writes in prop::collection::vec((any::<u64>(), 1usize..200_000, any::<bool>()), 0..12),
        discard in any::<(u32, u32)>(),
    ) {
        let (storage, image) = new_image(sectors);
        let size = image.size() as usize;
        let mut want = vec![0; size];
        for (seed, len, save) in writes {
            let at = seed as usize % size;
            let data = pseudo_random(seed, len.min(size - at));
            image.write_at(&data, at as u64).unwrap();
            want[at..at + data.len()].copy_from_slice(&data);
            if save {
                image.flush().unwrap();
            }
        }
        let at = discard.0 as usize % size;
        let len = discard.1 as usize % (size - at);
        image.discard(at as u64, len as u64).unwrap();
        want[at..at + len].fill(0);
        image.flush().unwrap();
        drop(image);
        let again = Image::from_storage_writable(storage).unwrap();
        prop_assert_eq!(again.check().unwrap().problems, Vec::<String>::new());
        let mut found = vec![1; size];
        again.read_at(&mut found, 0).unwrap();
        prop_assert_eq!(difference(&found, &want), None);
    }
}
