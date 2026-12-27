use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;

use rustix::fs::{FallocateFlags, fallocate};
use rustix::io::Errno;

use crate::encrypted::EncryptedStorage;

/// Positioned byte storage backing an image.
///
/// All offsets are absolute byte offsets into the backing object.
#[allow(clippy::len_without_is_empty)] // `len` is fallible; an `is_empty` would add no value
pub trait Storage: Send + Sync {
    /// Current length in bytes.
    fn len(&self) -> io::Result<u64>;
    /// Fill `buf` from `off`; fails with `UnexpectedEof` if the range is not fully present.
    fn read_exact_at(&self, buf: &mut [u8], off: u64) -> io::Result<()>;
    /// Write all of `buf` at `off`, extending the storage if needed.
    fn write_all_at(&self, buf: &[u8], off: u64) -> io::Result<()>;
    /// Truncate or extend the storage to `len` bytes.
    fn set_len(&self, len: u64) -> io::Result<()>;
    /// Flush written data to stable storage.
    fn sync_data(&self) -> io::Result<()>;
    /// Deallocate `[off, off + len)` so it reads as zeroes, without changing the length.
    /// Backends that cannot do this treat it as a successful no-op.
    fn punch_hole(&self, off: u64, len: u64) -> io::Result<()>;
}

/// [`Storage`] backed by a regular file.
pub struct FileStorage(File);

impl FileStorage {
    /// Wrap an open file. It must be opened for writing if any mutating method is used.
    pub fn new(file: File) -> Self {
        FileStorage(file)
    }
}

impl Storage for FileStorage {
    fn len(&self) -> io::Result<u64> {
        Ok(self.0.metadata()?.len())
    }

    fn read_exact_at(&self, buf: &mut [u8], off: u64) -> io::Result<()> {
        FileExt::read_exact_at(&self.0, buf, off)
    }

    fn write_all_at(&self, buf: &[u8], off: u64) -> io::Result<()> {
        FileExt::write_all_at(&self.0, buf, off)
    }

    fn set_len(&self, len: u64) -> io::Result<()> {
        self.0.set_len(len)
    }

    fn sync_data(&self) -> io::Result<()> {
        self.0.sync_data()
    }

    fn punch_hole(&self, off: u64, len: u64) -> io::Result<()> {
        if len == 0 {
            return Ok(());
        }
        punch_result(fallocate(
            &self.0,
            FallocateFlags::PUNCH_HOLE | FallocateFlags::KEEP_SIZE,
            off,
            len,
        ))
    }
}

/// The storage of an image file that may or may not be encrypted: the file itself, or the
/// decrypted view of an encrypted one.
// One value per open image, so the size of the cipher state in `Encrypted` does not matter.
#[allow(clippy::large_enum_variant)]
pub enum AnyStorage {
    Plain(FileStorage),
    Encrypted(EncryptedStorage<FileStorage>),
}

impl AnyStorage {
    /// True for the decrypted view of an encrypted image.
    pub fn is_encrypted(&self) -> bool {
        matches!(self, AnyStorage::Encrypted(_))
    }
}

/// Call `$method` on whichever storage `$self` holds.
macro_rules! delegate {
    ($self:ident.$method:ident($($arg:expr),*)) => {
        match $self {
            AnyStorage::Plain(s) => s.$method($($arg),*),
            AnyStorage::Encrypted(s) => s.$method($($arg),*),
        }
    };
}

impl Storage for AnyStorage {
    fn len(&self) -> io::Result<u64> {
        delegate!(self.len())
    }

    fn read_exact_at(&self, buf: &mut [u8], off: u64) -> io::Result<()> {
        delegate!(self.read_exact_at(buf, off))
    }

    fn write_all_at(&self, buf: &[u8], off: u64) -> io::Result<()> {
        delegate!(self.write_all_at(buf, off))
    }

    fn set_len(&self, len: u64) -> io::Result<()> {
        delegate!(self.set_len(len))
    }

    fn sync_data(&self) -> io::Result<()> {
        delegate!(self.sync_data())
    }

    fn punch_hole(&self, off: u64, len: u64) -> io::Result<()> {
        delegate!(self.punch_hole(off, len))
    }
}

/// Map the result of a hole-punch call: "not supported" counts as success.
fn punch_result(r: Result<(), Errno>) -> io::Result<()> {
    match r {
        Ok(()) | Err(Errno::OPNOTSUPP) => Ok(()),
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::OpenOptions;
    use std::io::Write;
    use std::os::unix::fs::MetadataExt;

    fn tmp() -> (std::path::PathBuf, FileStorage) {
        let mut p = std::env::temp_dir();
        p.push(format!(
            "asif-storage-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let f = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&p)
            .unwrap();
        (p, FileStorage::new(f))
    }

    #[test]
    fn write_read_len_set_len() {
        let (p, s) = tmp();
        assert_eq!(s.len().unwrap(), 0);
        s.write_all_at(b"hello", 10).unwrap();
        assert_eq!(s.len().unwrap(), 15);
        let mut b = [0u8; 5];
        s.read_exact_at(&mut b, 10).unwrap();
        assert_eq!(&b, b"hello");
        let mut z = [1u8; 10];
        s.read_exact_at(&mut z, 0).unwrap();
        assert_eq!(z, [0u8; 10]);
        s.set_len(4).unwrap();
        assert_eq!(s.len().unwrap(), 4);
        s.sync_data().unwrap();
        std::fs::remove_file(p).unwrap();
    }

    #[test]
    fn read_past_end_is_unexpected_eof() {
        let (p, s) = tmp();
        s.write_all_at(b"abc", 0).unwrap();
        let mut b = [0u8; 4];
        let e = s.read_exact_at(&mut b, 0).unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::UnexpectedEof);
        std::fs::remove_file(p).unwrap();
    }

    #[test]
    fn punch_hole_zeroes_and_keeps_size() {
        let (p, s) = tmp();
        let data = vec![0xAB; 1 << 20];
        s.write_all_at(&data, 0).unwrap();
        s.sync_data().unwrap();
        // Probe support first so an unsupported filesystem is reported, not silently passed.
        if let Err(Errno::OPNOTSUPP) = fallocate(
            &s.0,
            FallocateFlags::PUNCH_HOLE | FallocateFlags::KEEP_SIZE,
            0,
            1,
        ) {
            let _ = writeln!(
                std::io::stderr(),
                "skipped: hole punching unsupported on {}",
                p.parent().unwrap().display()
            );
            std::fs::remove_file(p).unwrap();
            return;
        }
        s.punch_hole(4096, 8192).unwrap();
        assert_eq!(s.len().unwrap(), 1 << 20);
        let mut b = vec![0u8; 1 << 20];
        s.read_exact_at(&mut b, 0).unwrap();
        // The probe above zeroed byte 0.
        assert_eq!(b[0], 0);
        assert!(b[1..4096].iter().all(|&x| x == 0xAB));
        assert!(b[4096..4096 + 8192].iter().all(|&x| x == 0));
        assert!(b[4096 + 8192..].iter().all(|&x| x == 0xAB));
        assert!(std::fs::metadata(&p).unwrap().blocks() * 512 < 1 << 20);
        std::fs::remove_file(p).unwrap();
    }

    #[test]
    fn punch_result_maps_errno() {
        assert!(punch_result(Ok(())).is_ok());
        assert!(punch_result(Err(Errno::OPNOTSUPP)).is_ok());
        let e = punch_result(Err(Errno::IO)).unwrap_err();
        assert_eq!(e.raw_os_error(), Some(rustix::io::Errno::IO.raw_os_error()));
    }

    #[test]
    fn any_storage_delegates() {
        use crate::encrypted::{EncryptionHeader, new_header};
        let (p, s) = tmp();
        let plain = AnyStorage::Plain(s);
        assert!(!plain.is_encrypted());
        plain.write_all_at(b"plain", 3).unwrap();
        assert_eq!(plain.len().unwrap(), 8);
        let mut b = [0u8; 5];
        plain.read_exact_at(&mut b, 3).unwrap();
        assert_eq!(&b, b"plain");

        // The same file as an encrypted image: header, then the payload.
        let AnyStorage::Plain(s) = plain else {
            unreachable!()
        };
        let (header, keys) = new_header(b"pw", 1000).unwrap();
        s.set_len(0).unwrap();
        s.write_all_at(&header.serialize(), 0).unwrap();
        let enc = AnyStorage::Encrypted(EncryptedStorage::new(s, &header, keys).unwrap());
        assert!(enc.is_encrypted());
        assert_eq!(enc.len().unwrap(), 0);
        enc.write_all_at(b"secret", 10).unwrap();
        assert_eq!(enc.len().unwrap(), 512);
        enc.punch_hole(10, 1).unwrap();
        enc.read_exact_at(&mut b, 11).unwrap();
        assert_eq!(&b, b"ecret");
        enc.set_len(1024).unwrap();
        enc.sync_data().unwrap();
        assert_eq!(enc.len().unwrap(), 1024);
        let raw = std::fs::read(&p).unwrap();
        assert_eq!(raw.len(), 0x4000 + 1024);
        assert!(!raw.windows(5).any(|w| w == b"ecret"), "stored encrypted");
        assert!(EncryptionHeader::parse(&raw).unwrap() == header);
        std::fs::remove_file(p).unwrap();
    }

    #[test]
    fn punch_hole_zero_len_is_noop() {
        let (p, s) = tmp();
        s.write_all_at(&[7u8; 100], 0).unwrap();
        s.punch_hole(10, 0).unwrap();
        let mut b = [0u8; 100];
        s.read_exact_at(&mut b, 0).unwrap();
        assert_eq!(b, [7u8; 100]);
        std::fs::remove_file(p).unwrap();
    }
}
