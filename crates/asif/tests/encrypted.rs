//! Encrypted images: opening, creating and writing them, and the ones made by macOS.

mod common;

use std::cell::Cell;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

use asif::encrypted::{EncryptedStorage, EncryptionHeader, Keys, unlock};
use asif::{
    CreateOptions, Error, FileStorage, Image, Storage, create, create_encrypted, open_image,
};
use common::{Fault, MemStorage, Op, SimStorage, pseudo_random};

const PASSPHRASE: &[u8] = b"asif-test-passphrase-1";

/// Read the logical disk of the encrypted image `name` and compare it with the RAW file macOS
/// made of it, in chunks.
fn compare_with_raw(dir: &Path, name: &str) {
    let asif = dir.join(format!("{name}.asif"));
    let raw = dir.join(format!("{name}.raw"));
    let storage = FileStorage::new(File::open(&asif).unwrap());
    let header = EncryptionHeader::read(&storage).unwrap();
    let keys = unlock(&header, PASSPHRASE).unwrap();
    let image =
        Image::from_storage(EncryptedStorage::new(storage, &header, keys).unwrap()).unwrap();
    let mut expected = File::open(&raw).unwrap();
    assert_eq!(image.size(), expected.metadata().unwrap().len(), "{name}");
    let (mut got, mut want) = (vec![0; 1 << 20], vec![0; 1 << 20]);
    let mut off = 0;
    while off < image.size() {
        let n = image.read_at(&mut got, off).unwrap();
        assert!(n > 0, "{name}: short read at {off}");
        expected.read_exact(&mut want[..n]).unwrap();
        assert!(got[..n] == want[..n], "{name}: differs in the MiB at {off}");
        off += n as u64;
    }
    eprintln!("{name}: {off} bytes identical");
}

/// `ASIF_TEST_ENCRYPTED` names the directory with the samples made by macOS: the encrypted
/// images and the RAW files of their logical disks, as macOS converted them.
#[test]
#[ignore = "needs images made by macOS (ASIF_TEST_ENCRYPTED)"]
fn reads_macos_samples_like_macos() {
    let Some(dir) = std::env::var_os("ASIF_TEST_ENCRYPTED") else {
        common::skip("ASIF_TEST_ENCRYPTED is not set");
        return;
    };
    let dir = Path::new(&dir);
    for name in ["enc-daten", "enc-apfs", "enc-none-a"] {
        compare_with_raw(dir, name);
    }
}

const SECTORS: u64 = 5 * 2048 + 3;

fn options() -> CreateOptions {
    CreateOptions {
        sector_count: SECTORS,
        uuid: [0x11; 16],
        stable_uuid: [0x22; 16],
    }
}

fn new_file(path: &Path) -> FileStorage {
    let file = File::options()
        .read(true)
        .write(true)
        .create_new(true)
        .open(path)
        .unwrap();
    FileStorage::new(file)
}

/// Writes that cross chunk and sector boundaries, and their offsets.
fn writes() -> Vec<(u64, Vec<u8>)> {
    vec![
        (0, pseudo_random(1, 1000)),
        ((1 << 20) - 300, pseudo_random(2, 70_000)),
        (3 * (1 << 20) + 5, pseudo_random(3, 3)),
        (SECTORS * 512 - 700, pseudo_random(4, 700)),
    ]
}

/// A new image at `path` with [`writes`], flushed; encrypted with `b"pw"` if `encrypted`.
fn make_image(path: &Path, encrypted: bool) {
    let storage = new_file(path);
    if encrypted {
        let storage = create_encrypted(storage, b"pw", 1000).unwrap();
        write_and_flush(&create(storage, &options()).unwrap());
    } else {
        write_and_flush(&create(storage, &options()).unwrap());
    }
}

fn write_and_flush<S: Storage>(image: &Image<S>) {
    for (off, data) in writes() {
        image.write_at(&data, off).unwrap();
    }
    image.flush().unwrap();
}

fn read_all<S: Storage>(image: &Image<S>) -> Vec<u8> {
    let mut b = vec![0xEE; image.size() as usize];
    assert_eq!(image.read_at(&mut b, 0).unwrap(), b.len());
    b
}

fn expected() -> Vec<u8> {
    let mut want = vec![0; (SECTORS * 512) as usize];
    for (off, data) in writes() {
        want[off as usize..off as usize + data.len()].copy_from_slice(&data);
    }
    want
}

/// A callback for [`open_image`] that unlocks with `passphrase` and counts its calls.
fn unlocker<'a>(
    passphrase: &'a [u8],
    calls: &'a Cell<u32>,
) -> impl FnMut(&EncryptionHeader) -> Result<Keys, Error> + 'a {
    move |header| {
        calls.set(calls.get() + 1);
        unlock(header, passphrase)
    }
}

fn temp_dir() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let plain = dir.path().join("plain.asif");
    let encrypted = dir.path().join("encrypted.asif");
    (dir, plain, encrypted)
}

fn is_err<T>(r: Result<T, Error>, want: fn(&Error) -> bool) {
    match r {
        Err(e) if want(&e) => {}
        Err(e) => panic!("unexpected error: {e:?}"),
        Ok(_) => panic!("unexpected success"),
    }
}

#[test]
fn plain_open_refuses_encrypted_files() {
    let (_dir, _, path) = temp_dir();
    make_image(&path, true);
    let encrypted = |e: &Error| matches!(e, Error::Encrypted);
    is_err(Image::open(&path), encrypted);
    is_err(Image::from_file(File::open(&path).unwrap()), encrypted);
    is_err(Image::open_writable(&path), encrypted);
    let bytes = std::fs::read(&path).unwrap();
    is_err(
        Image::from_storage(MemStorage::new(bytes.clone())),
        encrypted,
    );
    is_err(
        Image::from_storage_writable(MemStorage::new(bytes.clone())),
        encrypted,
    );
    // Even when nothing but the magic is there.
    is_err(
        Image::from_storage(MemStorage::new(b"encrcdsa".to_vec())),
        encrypted,
    );
    is_err(
        Image::from_storage(MemStorage::new(b"encrcds".to_vec())),
        |e| matches!(e, Error::NotAsif),
    );
    assert!(std::fs::read(&path).unwrap() == bytes, "file unchanged");
}

#[test]
fn open_image_reads_plain_and_encrypted() {
    let (_dir, plain, encrypted) = temp_dir();
    make_image(&plain, false);
    make_image(&encrypted, true);
    let calls = Cell::new(0);
    let p = open_image(&plain, false, &mut unlocker(b"pw", &calls)).unwrap();
    assert_eq!(calls.get(), 0, "no callback for plain images");
    assert!(!p.is_encrypted());
    let e = open_image(&encrypted, false, &mut unlocker(b"pw", &calls)).unwrap();
    assert_eq!(calls.get(), 1);
    assert!(e.is_encrypted());
    assert_eq!(p.size(), e.size());
    let content = read_all(&p);
    assert!(content == expected());
    assert!(read_all(&e) == content);
    // Written encrypted: none of the data is in the file in the clear.
    let raw = std::fs::read(&encrypted).unwrap();
    assert!(raw.starts_with(b"encrcdsa"));
    let (_, sample) = &writes()[1];
    assert!(!raw.windows(64).any(|w| w == &sample[1000..1064]));
}

#[test]
fn open_image_passes_the_callback_error() {
    let (_dir, _, path) = temp_dir();
    make_image(&path, true);
    for writable in [false, true] {
        let calls = Cell::new(0);
        let r = open_image(&path, writable, &mut unlocker(b"wrong", &calls));
        is_err(r, |e| matches!(e, Error::WrongPassphrase));
        assert_eq!(calls.get(), 1);
        let r = open_image(&path, writable, &mut |_| {
            Err(Error::Unsupported("no".into()))
        });
        is_err(r, |e| matches!(e, Error::Unsupported(m) if m == "no"));
    }
}

#[test]
fn encrypted_image_is_locked_like_a_plain_one() {
    let (_dir, plain, encrypted) = temp_dir();
    make_image(&plain, false);
    make_image(&encrypted, true);
    let locked = |e: &Error| matches!(e, Error::Locked);
    for path in [&plain, &encrypted] {
        let calls = Cell::new(0);
        let writer = open_image(path, true, &mut unlocker(b"pw", &calls)).unwrap();
        let before = calls.get();
        is_err(open_image(path, true, &mut unlocker(b"pw", &calls)), locked);
        is_err(
            open_image(path, false, &mut unlocker(b"pw", &calls)),
            locked,
        );
        is_err(Image::open(path), locked);
        is_err(Image::open_writable(path), locked);
        assert_eq!(
            calls.get(),
            before,
            "never asked for a passphrase while locked"
        );
        drop(writer);

        let reader = open_image(path, false, &mut unlocker(b"pw", &calls)).unwrap();
        let second = open_image(path, false, &mut unlocker(b"pw", &calls)).unwrap();
        is_err(open_image(path, true, &mut unlocker(b"pw", &calls)), locked);
        drop((reader, second));
        open_image(path, true, &mut unlocker(b"pw", &calls)).unwrap();
    }
    // Writing wants a regular file, as with plain images.
    let r = open_image(
        Path::new("/dev/null"),
        true,
        &mut unlocker(b"pw", &Cell::new(0)),
    );
    is_err(
        r,
        |e| matches!(e, Error::Unsupported(m) if m.contains("regular file")),
    );
}

#[test]
fn created_encrypted_image_round_trips() {
    let (_dir, _, path) = temp_dir();
    let storage = create_encrypted(new_file(&path), b"pw", 1000).unwrap();
    write_and_flush(&create(storage, &options()).unwrap());

    let calls = Cell::new(0);
    let image = open_image(&path, true, &mut unlocker(b"pw", &calls)).unwrap();
    assert!(read_all(&image) == expected());
    assert_eq!(image.check().unwrap().problems, Vec::<String>::new());
    image.write_at(b"again", 12345).unwrap();
    image.flush().unwrap();
    drop(image);
    let image = open_image(&path, false, &mut unlocker(b"pw", &calls)).unwrap();
    let mut want = expected();
    want[12345..12350].copy_from_slice(b"again");
    assert!(read_all(&image) == want);
    assert_eq!(image.check().unwrap().problems, Vec::<String>::new());

    // The header is the one the keys came from, with the iteration count given.
    let header = EncryptionHeader::read(&FileStorage::new(File::open(&path).unwrap())).unwrap();
    assert_eq!(header.passphrases.len(), 1);
    assert_eq!(header.passphrases[0].iterations, 1000);
}

#[test]
fn create_encrypted_wants_empty_storage_and_a_valid_count() {
    let storage = MemStorage::new(vec![1]);
    is_err(create_encrypted(storage.clone(), b"pw", 1000), |e| {
        matches!(e, Error::InvalidOptions(_))
    });
    assert_eq!(storage.bytes(), [1]);
    let storage = MemStorage::new(vec![]);
    is_err(create_encrypted(storage.clone(), b"pw", 0), |e| {
        matches!(e, Error::InvalidOptions(_))
    });
    assert_eq!(storage.bytes(), [0u8; 0]);
    assert_eq!(asif::CREATE_ITERATIONS, 300_000);
}

const ENOSPC: i32 = 28;

/// A new encrypted image on a simulated disk, with 512 bytes of 0xAA at 0, flushed.
fn encrypted_on_sim() -> (SimStorage, Image<EncryptedStorage<SimStorage>>) {
    let disk = SimStorage::default();
    let storage = create_encrypted(disk.clone(), b"pw", 1000).unwrap();
    let image = create(storage, &options()).unwrap();
    image.write_at(&[0xAA; 512], 0).unwrap();
    image.flush().unwrap();
    (disk, image)
}

fn reopen_encrypted(disk: &SimStorage) -> Image<EncryptedStorage<MemStorage>> {
    let file = MemStorage::new(disk.bytes());
    let header = EncryptionHeader::read(&file).unwrap();
    let keys = unlock(&header, b"pw").unwrap();
    let image = Image::from_storage(EncryptedStorage::new(file, &header, keys).unwrap()).unwrap();
    assert_eq!(image.check().unwrap().problems, Vec::<String>::new());
    image
}

fn first_sector<S: Storage>(image: &Image<S>) -> Vec<u8> {
    let mut b = vec![0; 512];
    image.read_at(&mut b, 0).unwrap();
    b
}

/// Fail writes of one block, storing only 400 bytes of it; `times` of them, or all if `None`.
fn tear_block_writes(disk: &SimStorage, times: Option<usize>) {
    let mut left = times.unwrap_or(usize::MAX);
    disk.fail_if(move |op| match op {
        Op::Write { data, .. } if data.len() == 512 && left > 0 => {
            left -= 1;
            Some(Fault {
                errno: ENOSPC,
                written: 400,
            })
        }
        _ => None,
    });
}

/// Review finding: a short write tore the ciphertext block of a read-modify-write, so bytes the
/// write did not cover decrypted to garbage, and as "no room" did not poison the image, the next
/// flush made that durable. Now the old ciphertext is put back.
#[test]
fn torn_block_of_a_failed_write_is_restored() {
    let (disk, image) = encrypted_on_sim();
    tear_block_writes(&disk, Some(1));
    match image.write_at(&[0x11; 10], 300) {
        Err(Error::Io(e)) => assert_eq!(e.raw_os_error(), Some(ENOSPC), "{e}"),
        other => panic!("{:?}", other.err()),
    }
    assert!(!image.is_poisoned());
    assert_eq!(first_sector(&image), [0xAA; 512]);
    disk.heal();
    image.flush().unwrap();
    assert_eq!(first_sector(&reopen_encrypted(&disk)), [0xAA; 512]);
    // And the image is still usable.
    image.write_at(&[0x11; 10], 300).unwrap();
    image.flush().unwrap();
    let mut want = [0xAA; 512];
    want[300..310].fill(0x11);
    assert_eq!(first_sector(&reopen_encrypted(&disk)), want);
}

/// The same, when putting the old block back fails as well: the image is poisoned, and the
/// message still names the first error.
#[test]
fn torn_block_that_cannot_be_restored_poisons() {
    let (disk, image) = encrypted_on_sim();
    tear_block_writes(&disk, None);
    match image.write_at(&[0x11; 10], 300) {
        Err(Error::Io(e)) => {
            let m = e.to_string();
            assert!(m.contains("os error 28") && m.contains("restoring"), "{m}");
        }
        other => panic!("{:?}", other.err()),
    }
    assert!(image.is_poisoned());
    disk.heal();
    assert!(matches!(image.write_at(&[1], 0), Err(Error::Poisoned)));
    assert!(matches!(image.flush(), Err(Error::Poisoned)));
}

/// A failed write past the end of the payload leaves no partial block behind: the payload is
/// cut back to whole blocks, so the image still opens.
#[test]
fn failed_extension_is_cut_back() {
    let disk = SimStorage::new(vec![]);
    let storage = create_encrypted(disk.clone(), b"pw", 1000).unwrap();
    storage.write_all_at(&[1; 1024], 0).unwrap();
    let len = disk.bytes().len();
    disk.fail_if(|op| {
        matches!(op, Op::Write { .. }).then_some(Fault {
            errno: ENOSPC,
            written: 700,
        })
    });
    let e = storage.write_all_at(&[2; 3000], 1024).unwrap_err();
    assert_eq!(e.raw_os_error(), Some(ENOSPC));
    assert_eq!(disk.bytes().len(), len);
    assert_eq!(storage.len().unwrap(), 1024);
    let mut b = [0; 1024];
    storage.read_exact_at(&mut b, 0).unwrap();
    assert_eq!(b, [1; 1024]);
}
