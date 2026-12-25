//! The FUSE file system: a directory with the single file `disk.raw`, the image's content.

use std::ffi::OsStr;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime};

use asif::{Error, FileStorage, Image, Storage};
use fuser::{
    Config, Errno, FallocateFlags, FileAttr, FileHandle, FileType, Filesystem, FopenFlags,
    Generation, INodeNo, LockOwner, MountOption, OpenAccMode, OpenFlags, ReplyAttr, ReplyData,
    ReplyDirectory, ReplyEmpty, ReplyEntry, ReplyOpen, ReplyWrite, Request, SessionACL, SetAttr,
    WriteFlags,
};
use rustix::fs::OFlags;

/// Name of the file that holds the image's content.
pub const DISK_NAME: &str = "disk.raw";

/// Requests that are handled at the same time.
pub const THREADS: usize = 4;

/// Inode number of that file.
pub const DISK_INODE: u64 = 2;

const DISK: INodeNo = INodeNo(DISK_INODE);

/// Handles of files that are open for reading only, and of all others.
const READER: FileHandle = FileHandle(0);
const WRITER: FileHandle = FileHandle(1);

/// How long the kernel may cache names and attributes. They never change.
const TTL: Duration = Duration::from_secs(3600);

/// Who may change the image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    ReadOnly,
    /// Programs that work with `disk.raw` themselves and see every error.
    Programs,
    /// The driver of a file system on a loop device. It writes long after the programs that use
    /// the file system have made their changes, so they do not learn about errors.
    FileSystem,
}

impl Access {
    pub fn is_writable(self) -> bool {
        self != Access::ReadOnly
    }
}

/// The image that is served. Shared between the file system and the server, which has to save
/// the last changes when the file system is gone.
pub struct Disk<S: Storage = FileStorage> {
    image: Image<S>,
    /// For messages.
    path: PathBuf,
    access: Access,
    /// The failure that ended all writing.
    cause: OnceLock<String>,
    /// Why changes that no program can be told about are lost.
    lost: OnceLock<String>,
}

/// Why changes are not saved. The reason names the image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unsaved {
    pub reason: String,
    /// Nothing is lost yet: saving works as soon as there is room.
    pub can_retry: bool,
}

impl<S: Storage> Disk<S> {
    /// The image must have been opened for writing if `access` allows that.
    pub fn new(image: Image<S>, path: PathBuf, access: Access) -> Self {
        Disk {
            image,
            path,
            access,
            cause: OnceLock::new(),
            lost: OnceLock::new(),
        }
    }

    /// The image, for messages.
    pub fn name(&self) -> String {
        self.path.display().to_string()
    }

    pub fn is_writable(&self) -> bool {
        self.access.is_writable()
    }

    pub fn access(&self) -> Access {
        self.access
    }

    /// Whether changes are waiting to be saved.
    pub fn is_dirty(&self) -> bool {
        self.image.is_dirty()
    }

    /// Whether some changes are gone for good, although the image can still be written.
    pub fn has_lost_changes(&self) -> bool {
        self.lost.get().is_some()
    }

    /// Make all changes durable. Fails for ever once changes are lost, but saves the others.
    pub fn save(&self) -> Result<(), Unsaved> {
        self.flush().map_err(|e| {
            let path = self.path.display();
            if !self.image.is_poisoned() {
                return Unsaved {
                    reason: format!("the changes to {path} cannot be saved: {e}"),
                    can_retry: true,
                };
            }
            let cause = self.cause.get().cloned().unwrap_or(e.to_string());
            Unsaved {
                reason: format!("the last changes to {path} could not be saved: {cause}"),
                can_retry: false,
            }
        })?;
        match self.lost.get() {
            None => Ok(()),
            Some(cause) => {
                let path = self.path.display();
                Err(Unsaved {
                    reason: if self.access == Access::FileSystem {
                        format!(
                            "changes to {path} are lost, because the driver of the file system \
                             could not write them: {cause}"
                        )
                    } else {
                        format!("changes to {path} made through a memory mapping are lost: {cause}")
                    },
                    can_retry: false,
                })
            }
        }
    }

    /// Change the image without the file system, so that no `close` saves it.
    #[cfg(test)]
    pub fn write(&self, data: &[u8], offset: u64) {
        self.noted(self.image.write_at(data, offset)).unwrap();
    }

    fn flush(&self) -> Result<(), Error> {
        self.noted(self.image.flush())
    }

    /// Remember the failure after which nothing can be written any more. Later ones only say
    /// that there was an earlier one.
    fn noted(&self, result: Result<(), Error>) -> Result<(), Error> {
        if let Err(e) = &result
            && !matches!(e, Error::Poisoned)
            && self.image.is_poisoned()
        {
            let _ = self.cause.set(e.to_string());
        }
        result
    }
}

/// Serves an image as `disk.raw`.
pub struct DiskFs<S: Storage = FileStorage> {
    disk: Arc<Disk<S>>,
    uid: u32,
    gid: u32,
    /// Reported as the time stamps of both files.
    time: SystemTime,
    /// Dropped together with the file system.
    _companion: Option<Box<dyn Send + Sync>>,
}

/// How to mount a [`DiskFs`]. The default access rule applies: only the mounting user gets in.
pub fn mount_config(writable: bool) -> Config {
    let mut config = Config::default();
    config.mount_options = vec![
        MountOption::NoSuid,
        MountOption::NoDev,
        MountOption::NoExec,
        MountOption::FSName("asif".into()),
        MountOption::Subtype("asif".into()),
    ];
    config.mount_options.extend(if writable {
        // The kernel then refuses to create or remove files, as the directory is read-only.
        vec![MountOption::RW, MountOption::DefaultPermissions]
    } else {
        vec![MountOption::RO]
    });
    config.acl = SessionACL::Owner;
    config.n_threads = Some(THREADS);
    config
}

impl<S: Storage> DiskFs<S> {
    /// `uid` and `gid` are reported as the owner of the file.
    pub fn new(disk: Arc<Disk<S>>, uid: u32, gid: u32) -> Self {
        DiskFs {
            disk,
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
            DISK => {
                let perm = if self.disk.is_writable() {
                    0o600
                } else {
                    0o400
                };
                (FileType::RegularFile, perm, 1, self.disk.image.size())
            }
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
        self.disk.is_writable() || flags.acc_mode() == OpenAccMode::O_RDONLY
    }

    /// Up to `size` bytes at `offset`; less only at the end of the image.
    fn read_disk(&self, offset: u64, size: u32) -> Result<Vec<u8>, Errno> {
        let left = self.disk.image.size().saturating_sub(offset);
        // At most `size`, so the conversion cannot truncate.
        let mut data = vec![0u8; left.min(u64::from(size)) as usize];
        let got = self.disk.image.read_at(&mut data, offset).map_err(errno)?;
        data.truncate(got);
        Ok(data)
    }
}

/// Requests that change the image. They fail with the error number for the caller.
impl<S: Storage> DiskFs<S> {
    /// `from_cache` tells that the kernel writes back a page that a program has changed through a
    /// memory mapping. It drops the page whatever the answer is, and usually nobody learns of it.
    /// The driver of a file system does the same with the changes of its programs.
    fn write_disk(
        &self,
        offset: u64,
        data: &[u8],
        flags: OpenFlags,
        from_cache: bool,
    ) -> Result<(), Errno> {
        // The APFS driver of Linux waits until its writes are answered and then writes a new
        // superblock, but it never asks for a flush, not even for `fsync`. The superblock often
        // goes to a chunk that exists, while the data can be in new chunks that only this process
        // knows about until the next save. So this is the place to keep the promise.
        let commit = is_apfs_commit(offset, data);
        let of_driver = self.disk.access == Access::FileSystem;
        if commit && of_driver && self.disk.has_lost_changes() {
            // It would refer to data that is not there. The driver may not have noticed.
            return Err(Errno::EIO);
        }
        let mut written = Ok(());
        if commit {
            written = self.disk.flush();
        }
        written = written.and_then(|()| self.disk.noted(self.disk.image.write_at(data, offset)));
        if commit {
            written = written.and_then(|()| self.disk.flush());
        }
        if let Err(e) = &written
            && (from_cache || of_driver)
        {
            let _ = self.disk.lost.set(e.to_string());
        }
        written.map_err(errno)?;
        // The kernel usually asks for that itself, but does not promise to.
        let synchronous = OFlags::DSYNC.bits().cast_signed();
        if flags.0 & synchronous != 0 {
            self.save()?;
        }
        Ok(())
    }

    /// Make all changes durable, including those that were made through other handles. Whoever
    /// asks learns about lost changes too, as nobody knows whose they were.
    fn save(&self) -> Result<(), Errno> {
        self.disk.flush().map_err(errno)?;
        if self.disk.has_lost_changes() {
            // Not the original number: after ENOSPC one would try again.
            return Err(Errno::EIO);
        }
        Ok(())
    }

    /// A handle is closed. Reading leaves nothing to save.
    fn close(&self, fh: FileHandle) -> Result<(), Errno> {
        if fh == WRITER { self.save() } else { Ok(()) }
    }

    /// `fallocate`: ranges can become zero, but the file is allocated and sized as it is.
    fn zero_range(&self, offset: u64, length: u64, mode: FallocateFlags) -> Result<(), Errno> {
        let size = self.disk.image.size();
        let keep = FallocateFlags::FALLOC_FL_KEEP_SIZE;
        let inside = offset.checked_add(length).is_some_and(|end| end <= size);
        let supported = mode == FallocateFlags::FALLOC_FL_PUNCH_HOLE | keep
            || mode == FallocateFlags::FALLOC_FL_ZERO_RANGE | keep
            || (mode == FallocateFlags::FALLOC_FL_ZERO_RANGE && inside);
        if !supported {
            return Err(Errno::EOPNOTSUPP);
        }
        // Nothing exists behind the end that would have to become zero.
        let length = length.min(size.saturating_sub(offset));
        let discarded = self.disk.image.discard(offset.min(size), length);
        self.disk.noted(discarded).map_err(errno)
    }

    /// The size is fixed. Everything else is accepted without effect, so that tools which set
    /// permissions or times go on.
    fn set_attr(
        &self,
        ino: INodeNo,
        changes: &SetAttr,
        fh: Option<FileHandle>,
    ) -> Result<FileAttr, Errno> {
        let attr = self.attr(ino).ok_or(Errno::ENOENT)?;
        match changes.size {
            // Opening with O_TRUNC, which has no effect on a disk either. `truncate` to 0 by
            // path looks the same; `ftruncate` passes the open file.
            Some(0) if fh.is_none() => Ok(attr),
            Some(size) if size != attr.size => Err(Errno::EPERM),
            _ => Ok(attr),
        }
    }
}

/// Whether a write contains the superblock of an APFS container, which completes a transaction.
/// Only the magic number counts, so other data can look like one. Then the image is saved more
/// often than needed. If that fails, for example because the disk is full, the write fails as
/// well, and with [`Access::FileSystem`] changes count as lost from then on: the driver gives up,
/// and the user is told. No damage goes unnoticed.
fn is_apfs_commit(offset: u64, data: &[u8]) -> bool {
    const SECTOR: usize = 512;
    let first = offset.wrapping_neg() as usize % SECTOR;
    let sectors = data.get(first..).unwrap_or_default().chunks(SECTOR);
    sectors.into_iter().any(|s| s.get(32..36) == Some(b"NXSB"))
}

/// The error number for a failed access: the storage's own if it has one, `EIO` otherwise.
fn errno(e: Error) -> Errno {
    match e {
        Error::Io(e) => match e.raw_os_error().map(Errno::from_i32) {
            // The kernel would conclude that we do not know the request, count this and all
            // later ones as successful and not send them any more.
            None | Some(Errno::ENOSYS) => Errno::EIO,
            Some(n) => n,
        },
        Error::ReadOnly => Errno::EROFS,
        // As for a device: there is nothing behind the end.
        Error::OutOfRange => Errno::ENOSPC,
        _ => Errno::EIO,
    }
}

fn answer(reply: ReplyEmpty, result: Result<(), Errno>) {
    match result {
        Ok(()) => reply.ok(),
        Err(e) => reply.error(e),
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
                let reads_only = flags.acc_mode() == OpenAccMode::O_RDONLY;
                let handle = if reads_only { READER } else { WRITER };
                // The content only changes through the kernel, which keeps its cached pages up
                // to date, so they stay valid between opens.
                reply.opened(handle, FopenFlags::FOPEN_KEEP_CACHE);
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

    fn write(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        data: &[u8],
        write_flags: WriteFlags,
        flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        let from_cache = write_flags.contains(WriteFlags::FUSE_WRITE_CACHE);
        guarded(|| match self.write_disk(offset, data, flags, from_cache) {
            // Requests are far smaller than 4 GiB.
            Ok(()) => reply.written(data.len() as u32),
            Err(e) => reply.error(e),
        });
    }

    fn fsync(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _datasync: bool,
        reply: ReplyEmpty,
    ) {
        guarded(|| answer(reply, self.save()));
    }

    /// Every `close` ends up here and passes on the error.
    fn flush(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        _lock_owner: LockOwner,
        reply: ReplyEmpty,
    ) {
        guarded(|| answer(reply, self.close(fh)));
    }

    /// The last user of an open file is gone. Memory mappings can change it after the last
    /// `close`. Nobody gets this error, but the server finds out as well.
    fn release(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        guarded(|| answer(reply, self.close(fh)));
    }

    fn fallocate(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        length: u64,
        mode: FallocateFlags,
        reply: ReplyEmpty,
    ) {
        guarded(|| answer(reply, self.zero_range(offset, length, mode)));
    }

    fn setattr(
        &self,
        _req: &Request,
        ino: INodeNo,
        changes: SetAttr,
        fh: Option<FileHandle>,
        _kill_suid_gid: bool,
        reply: ReplyAttr,
    ) {
        guarded(|| match self.set_attr(ino, &changes, fh) {
            Ok(attr) => reply.attr(&TTL, &attr),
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
    use crate::common::{ImageBuilder, MemStorage, Op, SimStorage, pseudo_random};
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
        let image = Image::from_storage(storage).unwrap();
        DiskFs::new(
            Arc::new(Disk::new(image, "/a.asif".into(), Access::ReadOnly)),
            1,
            2,
        )
    }

    /// Chunk 0 holds data; everything can be changed and made to fail.
    fn writable() -> (SimStorage, DiskFs<SimStorage>) {
        writable_by(Access::Programs)
    }

    fn writable_by(access: Access) -> (SimStorage, DiskFs<SimStorage>) {
        let bytes = ImageBuilder::new()
            .dir_versions(1, 2)
            .full(0, &pseudo_random(1, CS))
            .build();
        let storage = SimStorage::new(bytes);
        let image = Image::from_storage_writable(storage.clone()).unwrap();
        let disk = Disk::new(image, "/a.asif".into(), access);
        (storage, DiskFs::new(Arc::new(disk), 1, 2))
    }

    fn code<T: std::fmt::Debug>(r: Result<T, Errno>) -> i32 {
        r.unwrap_err().code()
    }

    #[test]
    fn a_read_only_disk_rejects_every_change() {
        let fs = trapped(|| Ok(()));
        assert_eq!(code(fs.write_disk(0, &[1], OpenFlags(1), false)), 30);
        let hole = FallocateFlags::FALLOC_FL_PUNCH_HOLE | FallocateFlags::FALLOC_FL_KEEP_SIZE;
        assert_eq!(code(fs.zero_range(0, 10, hole)), 30);
        fs.save().unwrap();
    }

    #[test]
    fn only_closing_a_writer_saves() {
        let (storage, fs) = writable();
        fs.write_disk(5, &[1; 10], OpenFlags(1), false).unwrap();
        fs.close(READER).unwrap();
        assert!(fs.disk.is_dirty());
        fs.close(WRITER).unwrap();
        assert!(!fs.disk.is_dirty());
        assert_eq!(storage.ops().last(), Some(&Op::Sync));
    }

    #[test]
    fn synchronous_writes_are_saved_at_once() {
        let (_, fs) = writable();
        // O_SYNC contains O_DSYNC; O_NONBLOCK is something else.
        for (flags, saved) in [(0o4000, false), (0o10000, true), (0o4010000, true)] {
            fs.write_disk(CS as u64, &[1; 10], OpenFlags(flags), false)
                .unwrap();
            assert_eq!(!fs.disk.is_dirty(), saved, "{flags:o}");
        }
    }

    /// A block that looks like the superblock of an APFS container.
    fn superblock(fill: u8) -> Vec<u8> {
        let mut block = vec![fill; 4096];
        block[32..36].copy_from_slice(b"NXSB");
        block
    }

    #[test]
    fn an_apfs_commit_is_saved_after_all_that_it_refers_to() {
        let (storage, fs) = writable();
        let w = OpenFlags(1);
        // The superblock goes to a chunk that exists, the data to new ones: without any order
        // it would be the first to survive.
        for commit in 1..=2u8 {
            for chunk in [2, 5] {
                let off = chunk * CS as u64 + 4096 * u64::from(commit);
                fs.write_disk(off, &[commit; 4096], w, false).unwrap();
            }
            assert!(fs.disk.is_dirty());
            fs.write_disk(8192, &superblock(commit), w, false).unwrap();
            assert!(!fs.disk.is_dirty(), "commit {commit} is not durable");
        }
        let mut seen = std::collections::BTreeSet::new();
        storage.for_each_crash(|n, state| {
            for bytes in state.images(n as u64) {
                let image = Image::from_storage(MemStorage::new(bytes)).unwrap();
                let read = |off| {
                    let mut data = vec![0; 4096];
                    image.read_at(&mut data, off).unwrap();
                    data
                };
                // Every sector is old or new, and each of them could be the valid one.
                let block = read(8192);
                let newest = (1..=2)
                    .rev()
                    .find(|&c| block.as_chunks::<512>().0.contains(&[c; 512]));
                let newest = newest.unwrap_or(0);
                seen.insert(newest);
                for (commit, chunk) in (1..=newest).flat_map(|c| [(c, 2), (c, 5)]) {
                    let off = chunk * CS as u64 + 4096 * u64::from(commit);
                    assert!(
                        read(off) == [commit; 4096],
                        "after {n} steps: {commit} {chunk}"
                    );
                }
            }
        });
        assert_eq!(seen, [0, 1, 2].into());
    }

    #[test]
    fn apfs_superblocks_are_found_wherever_they_can_be() {
        let magic = |len: usize, at: usize| {
            let mut data = vec![7; len];
            data[at..at + 4].copy_from_slice(b"NXSB");
            data
        };
        for (off, data, saved) in [
            (0, magic(36, 32), true),
            (0, magic(4096, 32), true),
            (512, magic(512, 32), true),
            (4096, magic(CS / 2, 512 * 9 + 32), true),
            // Requests may begin anywhere.
            (100, magic(4096, 512 - 100 + 32), true),
            (513, magic(4096, 511 + 32), true),
            (0, magic(4096, 0), false),
            (0, magic(4096, 33), false),
            (100, magic(4096, 32), false),
            (0, b"NXSB".to_vec(), false),
            (511, vec![], false),
        ] {
            let (_, fs) = writable();
            fs.write_disk(CS as u64, &[1], OpenFlags(1), false).unwrap();
            fs.write_disk(off, &data, OpenFlags(1), false).unwrap();
            assert_eq!(!fs.disk.is_dirty(), saved, "{off}, {} bytes", data.len());
        }
    }

    #[test]
    fn an_apfs_commit_fails_before_the_superblock_if_the_rest_cannot_be_saved() {
        let (storage, fs) = writable();
        let w = OpenFlags(1);
        let before = fs.read_disk(8192, 4096).unwrap();
        fs.write_disk(CS as u64, &[1; 4096], w, false).unwrap();
        storage.fail_if(|op| {
            let metadata = matches!(op, Op::Write { data, .. } if data.len() == 512);
            metadata.then_some(crate::common::Fault {
                errno: 28,
                written: 0,
            })
        });
        assert_eq!(code(fs.write_disk(8192, &superblock(1), w, false)), 28);
        assert!(fs.read_disk(8192, 4096).unwrap() == before);
        storage.heal();
        fs.write_disk(8192, &superblock(1), w, false).unwrap();
        assert!(!fs.disk.is_dirty());
    }

    #[test]
    fn ranges_become_zero_up_to_the_end() {
        let (_, fs) = writable();
        let (hole, zero, keep) = (
            FallocateFlags::FALLOC_FL_PUNCH_HOLE,
            FallocateFlags::FALLOC_FL_ZERO_RANGE,
            FallocateFlags::FALLOC_FL_KEEP_SIZE,
        );
        let size = fs.disk.image.size();
        let mut want = pseudo_random(1, CS);
        for (mode, off, len) in [
            (hole | keep, 1, 2),
            (zero | keep, 511, 514),
            (zero, 5000, 1),
            (zero, size, 0),
            (zero, size - 1, 1),
            (hole | keep, size - 1, u64::MAX),
            (zero | keep, u64::MAX, u64::MAX),
        ] {
            fs.zero_range(off, len, mode).unwrap();
            if off < CS as u64 {
                want[off as usize..(off + len) as usize].fill(0);
            }
            assert!(fs.read_disk(0, CS as u32).unwrap() == want, "{off}+{len}");
        }
        let none = FallocateFlags::empty();
        for (mode, off, len) in [
            (none, 0, 1),
            (keep, 0, 1),
            (hole, 0, 1),
            (hole | zero | keep, 0, 1),
            (FallocateFlags::from_bits_retain(8), 0, 4096),
            (zero, size - 1, 2),
            (zero, u64::MAX, 2),
        ] {
            assert_eq!(code(fs.zero_range(off, len, mode)), 95, "{mode:?} {off}");
        }
        assert!(fs.read_disk(0, CS as u32).unwrap() == want);
    }

    #[test]
    fn only_the_present_size_can_be_set() {
        let (_, fs) = writable();
        let size = fs.disk.image.size();
        let set = |size, fh| {
            let mut changes = SetAttr::default();
            changes.size = size;
            fs.set_attr(DISK, &changes, fh).map(|attr| attr.size)
        };
        for fh in [None, Some(WRITER)] {
            assert_eq!(set(None, fh).unwrap(), size);
            assert_eq!(set(Some(size), fh).unwrap(), size);
            for wrong in [1, size - 1, size + 1] {
                assert_eq!(code(set(Some(wrong), fh)), 1);
            }
        }
        // `ftruncate` against opening with O_TRUNC.
        assert_eq!(code(set(Some(0), Some(WRITER))), 1);
        assert_eq!(set(Some(0), None).unwrap(), size);
        assert_eq!(code(fs.set_attr(INodeNo(3), &SetAttr::default(), None)), 2);
    }

    #[test]
    fn a_full_disk_can_be_retried_and_other_failures_cannot() {
        let (storage, fs) = writable();
        let fail = |errno| {
            storage.fail_if(move |op| {
                (*op == Op::Sync || matches!(op, Op::Write { data, .. } if data.len() == 512))
                    .then_some(crate::common::Fault { errno, written: 0 })
            });
        };
        // The first thing that fails is a sync, which nobody can repeat; so sync before.
        fs.write_disk(CS as u64, &[1; 10], OpenFlags(1), false)
            .unwrap();
        storage.fail_if(|op| {
            let metadata = matches!(op, Op::Write { data, .. } if data.len() == 512);
            metadata.then_some(crate::common::Fault {
                errno: 28,
                written: 0,
            })
        });
        for _ in 0..2 {
            let unsaved = fs.disk.save().unwrap_err();
            assert!(unsaved.can_retry);
            let text = "the changes to /a.asif cannot be saved: I/O error: No space left";
            assert!(unsaved.reason.starts_with(text), "{}", unsaved.reason);
            assert_eq!(code(fs.save()), 28);
        }
        fail(5);
        assert_eq!(code(fs.save()), 5);
        storage.heal();
        // The first cause stays, whatever fails later.
        assert_eq!(code(fs.save()), 5);
        assert_eq!(code(fs.write_disk(0, &[1], OpenFlags(1), false)), 5);
        let unsaved = fs.disk.save().unwrap_err();
        assert!(!unsaved.can_retry);
        let text = "the last changes to /a.asif could not be saved: I/O error: ";
        assert!(unsaved.reason.starts_with(text), "{}", unsaved.reason);
        assert!(
            unsaved.reason.ends_with("(os error 5)"),
            "{}",
            unsaved.reason
        );
    }

    #[test]
    fn changes_lost_on_the_way_from_the_page_cache_are_never_forgotten() {
        let (storage, fs) = writable();
        let full = || {
            storage.fail_if(|_| {
                Some(crate::common::Fault {
                    errno: 28,
                    written: 0,
                })
            })
        };
        full();
        // A program that calls `write` gets the error itself.
        let w = OpenFlags(1);
        assert_eq!(code(fs.write_disk(CS as u64, &[1; 10], w, false)), 28);
        storage.heal();
        assert_eq!(fs.disk.save(), Ok(()));
        assert!(!fs.disk.has_lost_changes());

        full();
        assert_eq!(code(fs.write_disk(CS as u64, &[1; 10], w, true)), 28);
        storage.heal();
        assert!(fs.disk.has_lost_changes());
        for _ in 0..2 {
            fs.write_disk(CS as u64, &[2; 10], w, false).unwrap();
            assert_eq!(code(fs.close(WRITER)), 5);
            assert!(!fs.disk.is_dirty(), "the other changes are saved");
            assert_eq!(code(fs.save()), 5);
            let unsaved = fs.disk.save().unwrap_err();
            assert!(!unsaved.can_retry);
            let text = "changes to /a.asif made through a memory mapping are lost: I/O error: No";
            assert!(unsaved.reason.starts_with(text), "{}", unsaved.reason);
        }
        fs.close(READER).unwrap();
        // As long as others can still be saved, that comes first.
        fs.write_disk(2 * CS as u64, &[1; 10], w, false).unwrap();
        storage.fail_if(|op| {
            (*op != Op::Sync).then_some(crate::common::Fault {
                errno: 28,
                written: 0,
            })
        });
        assert!(fs.disk.save().unwrap_err().can_retry);
    }

    #[test]
    fn every_failed_write_of_a_file_system_driver_is_a_loss() {
        let (storage, fs) = writable_by(Access::FileSystem);
        let full = crate::common::Fault {
            errno: 28,
            written: 0,
        };
        storage.fail_if(move |_| Some(full));
        let w = OpenFlags(1);
        assert_eq!(code(fs.write_disk(CS as u64, &[1; 10], w, false)), 28);
        storage.heal();
        for _ in 0..2 {
            assert_eq!(
                code(fs.save()),
                5,
                "also the answer to a flush of the device"
            );
            let unsaved = fs.disk.save().unwrap_err();
            assert!(!unsaved.can_retry);
            let text = "changes to /a.asif are lost, because the driver of the file system could \
                        not write them: I/O error: No space left";
            assert!(unsaved.reason.starts_with(text), "{}", unsaved.reason);
        }
        // A commit that would refer to what is missing is refused, so the last one stays valid.
        assert_eq!(code(fs.write_disk(0, &superblock(1), w, false)), 5);
        assert!(fs.read_disk(0, 4096).unwrap() == pseudo_random(1, 4096));
        fs.write_disk(0, &[1; 4096], w, false).unwrap();
        // Programs that work with the disk themselves know what was written.
        let (storage, programs) = writable();
        storage.fail_if(move |_| Some(full));
        programs
            .write_disk(CS as u64, &[1; 10], w, true)
            .unwrap_err();
        storage.heal();
        programs.write_disk(0, &superblock(1), w, false).unwrap();
        // An incomplete commit as well, although everything is still in memory.
        let (storage, fs) = writable_by(Access::FileSystem);
        fs.write_disk(CS as u64, &[1; 10], w, false).unwrap();
        storage.fail_if(move |op| (*op != Op::Sync).then_some(full));
        assert_eq!(code(fs.write_disk(0, &superblock(1), w, false)), 28);
        storage.heal();
        assert!(fs.disk.has_lost_changes());
    }

    #[test]
    fn a_failed_write_is_named_as_the_cause() {
        let (storage, fs) = writable();
        storage.fail_nth(0, 6);
        assert_eq!(code(fs.write_disk(0, &[1; 10], OpenFlags(1), false)), 6);
        storage.heal();
        assert_eq!(code(fs.save()), 5);
        let unsaved = fs.disk.save().unwrap_err();
        assert!(!unsaved.can_retry);
        assert!(unsaved.reason.contains("os error 6"), "{}", unsaved.reason);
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
        assert_eq!(errno(Error::ReadOnly).code(), 30);
        assert_eq!(errno(Error::OutOfRange).code(), 28);
        // The kernel would never ask again and count everything as saved.
        assert_eq!(errno(io(38)).code(), 5);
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
        let fs = trapped(|| Ok(()));
        // O_RDONLY, O_WRONLY, O_RDWR
        assert!(fs.may_open(OpenFlags(0)));
        assert!(!fs.may_open(OpenFlags(1)));
        assert!(!fs.may_open(OpenFlags(2)));
        let (_, fs) = writable();
        assert!(fs.may_open(OpenFlags(1)) && fs.may_open(OpenFlags(2)));
    }

    #[test]
    fn attributes() {
        let fs = trapped(|| Ok(()));
        let disk = fs.attr(DISK).unwrap();
        assert_eq!(
            (disk.size, disk.perm, disk.uid, disk.gid),
            (8 * CS as u64, 0o400, 1, 2)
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
        let session = fuser::Session::new(fs, &path, &mount_config(false)).unwrap();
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
