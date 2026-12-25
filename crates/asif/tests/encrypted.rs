//! Encrypted images made by macOS, read through `EncryptedStorage`.

mod common;

use std::fs::File;
use std::io::Read;
use std::path::Path;

use asif::encrypted::{EncryptedStorage, EncryptionHeader, unlock};
use asif::{FileStorage, Image};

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
