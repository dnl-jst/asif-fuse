//! The FUSE file system: a directory with the single file `disk.raw`, the image's content.

use std::ffi::OsStr;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use asif::{Error, FileStorage, Image, Storage};
use fuser::{
    Config, Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags, Generation, INodeNo,
    LockOwner, MountOption, OpenAccMode, OpenFlags, ReplyAttr, ReplyData, ReplyDirectory,
    ReplyEntry, ReplyOpen, Request, SessionACL,
};

/// Name of the file that holds the image's content.
pub const DISK_NAME: &str = "disk.raw";

/// Requests that are handled at the same time.
pub const THREADS: usize = 4;

/// Inode number of that file.
pub const DISK_INODE: u64 = 2;

const DISK: INodeNo = INodeNo(DISK_INODE);

/// How long the kernel may cache names and attributes. They never change.
const TTL: Duration = Duration::from_secs(3600);

/// Serves an image as `disk.raw`.
pub struct DiskFs<S: Storage = FileStorage> {
    image: Arc<Image<S>>,
    writable: bool,
    uid: u32,
    gid: u32,
    /// Reported as the time stamps of both files.
    time: SystemTime,
    /// Dropped together with the file system.
    _companion: Option<Box<dyn Send + Sync>>,
}

/// How to mount a [`DiskFs`]. The default access rule applies: only the mounting user gets in.
pub fn mount_config() -> Config {
    let mut config = Config::default();
    config.mount_options = vec![
        MountOption::RO,
        MountOption::NoSuid,
        MountOption::NoDev,
        MountOption::NoExec,
        MountOption::FSName("asif".into()),
        MountOption::Subtype("asif".into()),
    ];
    config.acl = SessionACL::Owner;
    config.n_threads = Some(THREADS);
    config
}

impl<S: Storage> DiskFs<S> {
    /// `uid` and `gid` are reported as the owner of the file.
    pub fn new(image: Arc<Image<S>>, writable: bool, uid: u32, gid: u32) -> Self {
        DiskFs {
            image,
            writable,
            uid,
            gid,
            time: SystemTime::now(),
            _companion: None,
        }
    }

    /// Drop `companion` when the last FUSE thread lets go of the file system.
    pub fn with_companion(self, companion: impl Send + Sync + 'static) -> Self {
        DiskFs {
            _companion: Some(Box::new(companion)),
            ..self
        }
    }

    fn attr(&self, ino: INodeNo) -> Option<FileAttr> {
        let (kind, perm, nlink, size) = match ino {
            INodeNo::ROOT => (FileType::Directory, 0o555, 2, 0),
            DISK => (FileType::RegularFile, 0o444, 1, self.image.size()),
            _ => return None,
        };
        Some(FileAttr {
            ino,
            size,
            blocks: size.div_ceil(512),
            atime: self.time,
            mtime: self.time,
            ctime: self.time,
            crtime: self.time,
            kind,
            perm,
            nlink,
            uid: self.uid,
            gid: self.gid,
            rdev: 0,
            blksize: 4096,
            flags: 0,
        })
    }

    fn may_open(&self, flags: OpenFlags) -> bool {
        self.writable || flags.acc_mode() == OpenAccMode::O_RDONLY
    }

    /// Up to `size` bytes at `offset`; less only at the end of the image.
    fn read_disk(&self, offset: u64, size: u32) -> Result<Vec<u8>, Errno> {
        let left = self.image.size().saturating_sub(offset);
        // At most `size`, so the conversion cannot truncate.
        let mut data = vec![0u8; left.min(u64::from(size)) as usize];
        let got = self.image.read_at(&mut data, offset).map_err(errno)?;
        data.truncate(got);
        Ok(data)
    }
}

/// The error number for a failed access: the storage's own if it has one, `EIO` otherwise.
fn errno(e: Error) -> Errno {
    match e {
        Error::Io(e) => e.raw_os_error().map_or(Errno::EIO, Errno::from_i32),
        _ => Errno::EIO,
    }
}

/// Run a request handler. If it panics, unwinding drops the reply object, which answers the
/// request with `EIO`; catching the panic keeps the thread alive for the next request.
fn guarded(handler: impl FnOnce()) {
    let _ = catch_unwind(AssertUnwindSafe(handler));
}

impl<S: Storage + 'static> Filesystem for DiskFs<S> {
    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        guarded(|| {
            let found = parent == INodeNo::ROOT && name == DISK_NAME;
            match self.attr(DISK).filter(|_| found) {
                Some(attr) => reply.entry(&TTL, &attr, Generation(0)),
                None => reply.error(Errno::ENOENT),
            }
        });
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        guarded(|| match self.attr(ino) {
            Some(attr) => reply.attr(&TTL, &attr),
            None => reply.error(Errno::ENOENT),
        });
    }

    fn open(
        &self,
        _req: &Request,
        _ino: INodeNo,
        flags: OpenFlags,
        _kill_suid_gid: bool,
        reply: ReplyOpen,
    ) {
        guarded(|| {
            if self.may_open(flags) {
                // The content never changes, so cached pages stay valid between opens.
                reply.opened(FileHandle(0), FopenFlags::FOPEN_KEEP_CACHE);
            } else {
                reply.error(Errno::EROFS);
            }
        });
    }

    fn read(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyData,
    ) {
        guarded(|| match self.read_disk(offset, size) {
            Ok(data) => reply.data(&data),
            Err(e) => reply.error(e),
        });
    }

    fn readdir(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        guarded(|| {
            let entries = [
                (INodeNo::ROOT, FileType::Directory, "."),
                (INodeNo::ROOT, FileType::Directory, ".."),
                (DISK, FileType::RegularFile, DISK_NAME),
            ];
            // An entry's offset is where reading continues after it.
            for (next, (ino, kind, name)) in (1..).zip(entries) {
                if next > offset && reply.add(ino, next, kind, name) {
                    break;
                }
            }
            reply.ok();
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::{ImageBuilder, MemStorage, pseudo_random};
    use crate::testing::{AbortOnDrop, fuse_available};
    use std::io;
    use std::os::unix::fs::FileExt;

    const CS: usize = 32768;

    /// Serves the image from memory, but reads that touch `trap` do something bad.
    #[derive(Clone)]
    struct Trapped {
        inner: MemStorage,
        trap: u64,
        action: fn() -> io::Result<()>,
    }

    impl Storage for Trapped {
        fn len(&self) -> io::Result<u64> {
            self.inner.len()
        }
        fn read_exact_at(&self, buf: &mut [u8], off: u64) -> io::Result<()> {
            if (off..off + buf.len() as u64).contains(&self.trap) {
                (self.action)()?;
            }
            self.inner.read_exact_at(buf, off)
        }
        fn write_all_at(&self, _: &[u8], _: u64) -> io::Result<()> {
            unreachable!()
        }
        fn set_len(&self, _: u64) -> io::Result<()> {
            unreachable!()
        }
        fn sync_data(&self) -> io::Result<()> {
            unreachable!()
        }
        fn punch_hole(&self, _: u64, _: u64) -> io::Result<()> {
            unreachable!()
        }
    }

    /// Chunks 0 and 4 hold data; reading the first byte of chunk 4 triggers `action`.
    fn trapped(action: fn() -> io::Result<()>) -> DiskFs<Trapped> {
        let bytes = ImageBuilder::new()
            .full(0, &pseudo_random(1, CS))
            .full(4, &pseudo_random(2, CS))
            .build();
        let storage = Trapped {
            trap: (bytes.len() - CS) as u64,
            inner: MemStorage::new(bytes),
            action,
        };
        DiskFs::new(Arc::new(Image::from_storage(storage).unwrap()), false, 1, 2)
    }

    #[test]
    fn library_errors_become_error_numbers() {
        let io = |n| Error::Io(io::Error::from_raw_os_error(n));
        assert_eq!(errno(io(6)).code(), 6);
        assert_eq!(errno(io(5)).code(), 5);
        assert_eq!(
            errno(Error::Io(io::ErrorKind::UnexpectedEof.into())).code(),
            5
        );
        assert_eq!(errno(Error::Corrupt("x".into())).code(), 5);
        assert_eq!(errno(Error::Poisoned).code(), 5);
        assert_eq!(errno(Error::OutOfRange).code(), 5);
    }

    #[test]
    fn read_passes_the_error_number_of_the_storage() {
        let fs = trapped(|| Err(io::Error::from_raw_os_error(6)));
        assert_eq!(fs.read_disk(4 * CS as u64, 512).unwrap_err().code(), 6);
        assert!(fs.read_disk(0, 512).unwrap() == pseudo_random(1, CS)[..512]);
    }

    #[test]
    fn read_is_short_at_the_end_and_empty_behind_it() {
        let fs = trapped(|| Ok(()));
        let size = 8 * CS as u64;
        assert_eq!(fs.read_disk(size - 10, 4096).unwrap().len(), 10);
        assert_eq!(fs.read_disk(size, 4096).unwrap().len(), 0);
        assert_eq!(fs.read_disk(u64::MAX, u32::MAX).unwrap().len(), 0);
    }

    #[test]
    fn only_reading_is_allowed_unless_writable() {
        let mut fs = trapped(|| Ok(()));
        // O_RDONLY, O_WRONLY, O_RDWR
        assert!(fs.may_open(OpenFlags(0)));
        assert!(!fs.may_open(OpenFlags(1)));
        assert!(!fs.may_open(OpenFlags(2)));
        fs.writable = true;
        assert!(fs.may_open(OpenFlags(2)));
    }

    #[test]
    fn attributes() {
        let fs = trapped(|| Ok(()));
        let disk = fs.attr(DISK).unwrap();
        assert_eq!(
            (disk.size, disk.perm, disk.uid, disk.gid),
            (8 * CS as u64, 0o444, 1, 2)
        );
        assert_eq!(disk.kind, FileType::RegularFile);
        let root = fs.attr(INodeNo::ROOT).unwrap();
        assert_eq!((root.perm, root.kind), (0o555, FileType::Directory));
        assert!(fs.attr(INodeNo(3)).is_none());
    }

    #[test]
    fn panics_in_a_handler_give_eio_and_do_not_use_up_the_threads() {
        if !fuse_available() {
            return;
        }
        // `resume_unwind` unwinds like a panic without printing a message.
        let fs = trapped(|| std::panic::resume_unwind(Box::new("deliberate")));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().canonicalize().unwrap();
        let session = fuser::Session::new(fs, &path, &mount_config()).unwrap();
        let session = session.spawn().unwrap();
        let guard = AbortOnDrop::new(&path);

        let (tx, rx) = std::sync::mpsc::channel();
        let user = std::thread::spawn(move || {
            let disk = std::fs::File::open(path.join("disk.raw")).unwrap();
            let mut b = [0u8; 512];
            // Far more often than there are threads.
            for _ in 0..3 * THREADS {
                let e = disk.read_at(&mut b, 4 * CS as u64).unwrap_err();
                assert_eq!(e.raw_os_error(), Some(5));
            }
            disk.read_exact_at(&mut b, 0).unwrap();
            assert!(b == pseudo_random(1, CS)[..512]);
            let _ = tx.send(());
        });
        let finished = rx.recv_timeout(Duration::from_secs(20));
        drop(guard);
        drop(session);
        user.join().unwrap();
        finished.expect("a request was never answered");
    }
}
