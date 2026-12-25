//! Opening and reading ASIF images.

use std::fs::{File, TryLockError};
use std::io;
use std::ops::Range;
use std::path::Path;
use std::sync::{OnceLock, RwLock, RwLockReadGuard};

use rustix::io::Errno;

use crate::encrypted::{EncryptedStorage, EncryptionHeader, Keys, MAGIC, is_encrypted};
use crate::entry::{
    ChunkState, check_chunk_start, decode_ref, read_raw_table, read_raw_u64s, sector_state,
    validate_directory, validate_table,
};
use crate::write::Pending;
use crate::{AnyStorage, Error, FileStorage, Geometry, Header, Slot, Storage};

/// A validated table: raw entries, all of which passed [`validate_table`].
#[derive(Clone)]
pub(crate) struct Table {
    pub(crate) entries: Vec<u64>,
}

/// Mutable image state, guarded by one lock. Readers hold the read lock for their whole
/// operation, data I/O included, and everything that modifies the image holds the write lock.
/// So a reader never sees a physical chunk that was released, reused or half converted since it
/// looked up the entry, and never caches a table that is being changed.
pub(crate) struct State {
    /// Index (0 or 1) of the active directory copy.
    pub(crate) active: usize,
    /// Sequence number of the active directory.
    pub(crate) version: u64,
    /// Entries of the active directory (validated at open), plus tables not yet flushed.
    pub(crate) directory: Vec<u64>,
    /// Lazily loaded tables, one slot per directory entry. Loading needs only the read lock.
    pub(crate) tables: Vec<OnceLock<Table>>,
    /// Changes that are not on disk yet.
    pub(crate) pending: Pending,
}

/// An ASIF image, opened for reading only or for reading and writing.
///
/// # Writing
///
/// Written data and the entries that make it visible reach the disk only through
/// [`flush`](Image::flush). **Dropping an image does not flush**: everything since the last
/// successful `flush` is lost then, as after a crash, although the file stays valid. Callers
/// must call `flush` and look at its result before they drop a writable image.
pub struct Image<S: Storage = FileStorage> {
    pub(crate) storage: S,
    pub(crate) header: Header,
    pub(crate) geometry: Geometry,
    pub(crate) state: RwLock<State>,
    pub(crate) writable: bool,
}

impl Image<FileStorage> {
    /// Open the image file at `path` read-only, see [`from_file`](Self::from_file).
    pub fn open(path: &Path) -> Result<Self, Error> {
        Self::from_storage(FileStorage::new(open_locked(path, false)?))
    }

    /// Use an already open image file read-only. Takes a shared lock, so it fails with
    /// [`Error::Locked`] while the image is open for writing elsewhere. File systems that do not
    /// support locks are accepted. [`Error::Encrypted`] for an encrypted image; [`open_image`]
    /// opens those.
    pub fn from_file(file: File) -> Result<Self, Error> {
        lock_outcome(file.try_lock_shared(), false)?;
        Image::from_storage(FileStorage::new(file))
    }
}

/// Open the image file at `path` and lock it: shared for reading, see [`Image::from_file`];
/// exclusive for writing, see [`Image::open_writable`], which also wants a regular file.
pub(crate) fn open_locked(path: &Path, writable: bool) -> Result<File, Error> {
    if !writable {
        let file = File::open(path)?;
        lock_outcome(file.try_lock_shared(), false)?;
        return Ok(file);
    }
    let file = File::options().read(true).write(true).open(path)?;
    if !file.metadata()?.is_file() {
        return Err(Error::Unsupported("not a regular file".into()));
    }
    lock_outcome(file.try_lock(), true)?;
    Ok(file)
}

/// Whether `storage` starts with the magic of an encrypted image.
fn starts_encrypted<S: Storage>(storage: &S) -> Result<bool, Error> {
    let mut first = [0; MAGIC.len()];
    let n = storage.len()?.min(first.len() as u64) as usize;
    storage.read_exact_at(&mut first[..n], 0)?;
    Ok(is_encrypted(&first[..n]))
}

/// Open the image file at `path`, plain or encrypted, read-only or for `writable`. Locks it
/// exactly like [`Image::open`] and [`Image::open_writable`] do. For an encrypted image,
/// `unlock` is then called with its header and must return the keys, normally from
/// [`encrypted::unlock`](crate::encrypted::unlock) with a passphrase; its error is returned
/// as it is. It is not called for a plain image.
pub fn open_image(
    path: &Path,
    writable: bool,
    unlock: &mut dyn FnMut(&EncryptionHeader) -> Result<Keys, Error>,
) -> Result<Image<AnyStorage>, Error> {
    let file = FileStorage::new(open_locked(path, writable)?);
    let storage = if starts_encrypted(&file)? {
        let header = EncryptionHeader::read(&file)?;
        let keys = unlock(&header)?;
        AnyStorage::Encrypted(EncryptedStorage::new(file, &header, keys)?)
    } else {
        AnyStorage::Plain(file)
    };
    if writable {
        Image::from_storage_writable(storage)
    } else {
        Image::from_storage(storage)
    }
}

impl Image<AnyStorage> {
    /// True if the image is encrypted, that is, read through the decrypted view of its file.
    pub fn is_encrypted(&self) -> bool {
        self.storage.is_encrypted()
    }
}

/// Judge an attempt to lock the image file. Without lock support in the file system reading goes
/// on, but writing (`exclusive`) is refused.
pub(crate) fn lock_outcome(
    attempt: Result<(), TryLockError>,
    exclusive: bool,
) -> Result<(), Error> {
    let e = match attempt {
        Ok(()) => return Ok(()),
        Err(TryLockError::WouldBlock) => return Err(Error::Locked),
        Err(TryLockError::Error(e)) => e,
    };
    let unsupported = e.kind() == io::ErrorKind::Unsupported
        || [Errno::NOLCK, Errno::NOSYS, Errno::OPNOTSUPP, Errno::INVAL]
            .iter()
            .any(|n| e.raw_os_error() == Some(n.raw_os_error()));
    match (unsupported, exclusive) {
        (true, false) => Ok(()),
        (true, true) => Err(Error::Unsupported(format!(
            "the file system cannot lock the image, which writing needs: {e}"
        ))),
        (false, _) => Err(Error::Io(e)),
    }
}

pub(crate) fn poisoned<T>(_: T) -> Error {
    Error::Poisoned
}

impl<S: Storage> Image<S> {
    /// Parse the header and both directories of the image held by `storage`.
    ///
    /// [`Error::Encrypted`] if `storage` holds an encrypted image: then it is opened through an
    /// [`EncryptedStorage`], or with [`open_image`].
    pub fn from_storage(storage: S) -> Result<Self, Error> {
        let file_len = storage.len()?;
        let mut raw = [0u8; 512];
        let n = file_len.min(raw.len() as u64) as usize;
        storage.read_exact_at(&mut raw[..n], 0)?;
        if is_encrypted(&raw[..n]) {
            return Err(Error::Encrypted);
        }
        if n < raw.len() {
            return Err(Error::NotAsif);
        }
        let header = Header::parse(&raw)?;
        let geometry = Geometry::new(&header)?;

        let count = usize::try_from(geometry.table_count)
            .map_err(|_| Error::Corrupt("table count overflow".into()))?;
        let mut copies = Vec::with_capacity(2);
        for off in header.directory_offsets {
            let v = read_raw_u64s(&storage, off, count + 1, file_len, "directory")?;
            copies.push(v);
        }
        let (active, version) = pick_directory(&copies[0], &copies[1])?;
        let directory = copies.swap_remove(active)[1..].to_vec();
        validate_directory(&directory, &geometry, file_len)?;
        let tables = vec![OnceLock::new(); count];
        Ok(Image {
            storage,
            header,
            geometry,
            state: RwLock::new(State {
                active,
                version,
                directory,
                tables,
                pending: Pending::default(),
            }),
            writable: false,
        })
    }

    /// Logical size of the image in bytes.
    pub fn size(&self) -> u64 {
        self.geometry.size
    }

    /// The parsed header.
    pub fn header(&self) -> &Header {
        &self.header
    }

    /// The derived geometry.
    pub fn geometry(&self) -> &Geometry {
        &self.geometry
    }

    /// Index (0 or 1) and sequence number of the active directory copy.
    pub fn active_directory(&self) -> Result<(usize, u64), Error> {
        let s = self.read_state()?;
        Ok((s.active, s.version))
    }

    /// The decoded state of logical chunk `chunk`.
    ///
    /// Accepts every chunk number whose table exists in the directory address space, that is
    /// `chunk < table_count * chunks_per_table`. This can exceed the logical size: chunks past
    /// the end of the image (up to the maximum size) are addressable and report their stored
    /// state. Larger numbers fail with [`Error::OutOfRange`].
    pub fn chunk_state(&self, chunk: u64) -> Result<ChunkState, Error> {
        let state = self.read_state()?;
        let (slot, table) = self.locate(&state, chunk)?;
        match table {
            None => Ok(ChunkState::Uninitialized),
            Some(t) => ChunkState::decode(t.entries[slot.data_index]),
        }
    }

    fn read_state(&self) -> Result<RwLockReadGuard<'_, State>, Error> {
        self.state.read().map_err(poisoned)
    }

    /// Read up to `buf.len()` bytes at logical offset `off`. The result is shorter than the
    /// buffer only at the logical end of the image; at or past it, 0 is returned.
    pub fn read_at(&self, buf: &mut [u8], off: u64) -> Result<usize, Error> {
        let size = self.geometry.size;
        if off >= size || buf.is_empty() {
            return Ok(0);
        }
        let n = (size - off).min(buf.len() as u64) as usize;
        let buf = &mut buf[..n];
        // Held until all data is read, see `State`. Never lock again below this point: a second
        // read lock could deadlock with a waiting writer.
        let state = self.read_state()?;
        let file_len = self.storage.len()?;
        let cs = self.geometry.chunk_size;
        let mut done = 0usize;
        while done < n {
            let pos = off + done as u64;
            let in_chunk = pos % cs;
            let take = (cs - in_chunk).min((n - done) as u64) as usize;
            let out = &mut buf[done..done + take];
            self.read_chunk_part(&state, pos / cs, in_chunk, out, file_len)?;
            done += take;
        }
        Ok(n)
    }

    /// Find the slot of `chunk` and its table (`None` when the directory has no table).
    pub(crate) fn locate<'a>(
        &self,
        state: &'a State,
        chunk: u64,
    ) -> Result<(Slot, Option<&'a Table>), Error> {
        if chunk / self.geometry.chunks_per_table >= self.geometry.table_count {
            return Err(Error::OutOfRange);
        }
        let slot = self.geometry.slot(chunk);
        let table = self.table(state, slot.table)?;
        Ok((slot, table))
    }

    /// Return table `t`, loading and validating it on first use.
    fn table<'a>(&self, state: &'a State, t: usize) -> Result<Option<&'a Table>, Error> {
        let cell = &state.tables[t];
        if let Some(table) = cell.get() {
            return Ok(Some(table));
        }
        let Some(phys) = decode_ref(state.directory[t], "directory")? else {
            return Ok(None);
        };
        let file_len = self.storage.len()?;
        let entries = read_raw_table(&self.storage, &self.geometry, phys, file_len)?;
        validate_table(&entries, &self.geometry, file_len, t)?;
        // Another reader may have won the race; then its identical copy is kept.
        Ok(Some(cell.get_or_init(|| Table { entries })))
    }

    /// Read `out.len()` bytes starting `in_chunk` bytes into logical chunk `chunk`.
    fn read_chunk_part(
        &self,
        state: &State,
        chunk: u64,
        in_chunk: u64,
        out: &mut [u8],
        file_len: u64,
    ) -> Result<(), Error> {
        let (slot, table) = self.locate(state, chunk)?;
        let Some(table) = table else {
            out.fill(0);
            return Ok(());
        };
        match ChunkState::decode(table.entries[slot.data_index])? {
            ChunkState::Uninitialized | ChunkState::Unmapped => {
                out.fill(0);
                Ok(())
            }
            ChunkState::Full(p) => self.read_physical(p, in_chunk, out, file_len),
            ChunkState::Partial(p) => {
                let block = self.geometry.block_size;
                let first = in_chunk / block;
                let last = (in_chunk + out.len() as u64 - 1) / block;
                let states = self.sector_states(state, table, chunk, first..last + 1, file_len)?;
                for (allocated, run) in sector_runs(&states) {
                    let lo = ((first + run.start as u64) * block).max(in_chunk) - in_chunk;
                    let hi = (first + run.end as u64) * block - in_chunk;
                    let part = lo as usize..out.len().min(hi as usize);
                    if allocated {
                        self.read_physical(p, in_chunk + lo, &mut out[part], file_len)?;
                    } else {
                        out[part].fill(0);
                    }
                }
                Ok(())
            }
        }
    }

    /// Read bytes from physical chunk `phys`; any byte beyond the end of file is an error.
    fn read_physical(
        &self,
        phys: u64,
        in_chunk: u64,
        out: &mut [u8],
        file_len: u64,
    ) -> Result<(), Error> {
        let start = phys
            .checked_mul(self.geometry.chunk_size)
            .and_then(|s| s.checked_add(in_chunk))
            .ok_or_else(|| Error::Corrupt("physical offset overflow".into()))?;
        self.read_file(start, out, file_len)
    }

    fn read_file(&self, start: u64, out: &mut [u8], file_len: u64) -> Result<(), Error> {
        let end = start
            .checked_add(out.len() as u64)
            .ok_or_else(|| Error::Corrupt("physical offset overflow".into()))?;
        if end > file_len {
            return Err(Error::Corrupt(format!(
                "bytes {start}..{end} lie beyond end of file ({file_len})"
            )));
        }
        self.storage.read_exact_at(out, start)?;
        Ok(())
    }

    /// Bitmap states (0, 1 or 2) of the given sectors of the partial chunk `chunk`; state 3 is
    /// an error.
    pub(crate) fn sector_states(
        &self,
        state: &State,
        table: &Table,
        chunk: u64,
        sectors: Range<u64>,
        file_len: u64,
    ) -> Result<Vec<u8>, Error> {
        let slot = self.geometry.slot(chunk);
        // Bitmap bytes covering the sectors (four sectors per byte).
        let (b0, b1) = (sectors.start / 4, sectors.end.div_ceil(4));
        let mut bits = vec![0u8; (b1 - b0) as usize];
        if let Some(tail) = state.pending.tail_bitmap(chunk) {
            bits.copy_from_slice(&tail[b0 as usize..b1 as usize]);
        } else {
            let bitmap = decode_ref(table.entries[slot.bitmap_index], "bitmap")?
                .ok_or_else(|| Error::Corrupt("partial chunk without bitmap chunk".into()))?;
            check_chunk_start(bitmap, &self.geometry, file_len, "bitmap")?;
            self.read_physical(bitmap, slot.bitmap_offset + b0, &mut bits, file_len)?;
        }
        sectors
            .map(|s| {
                let byte = bits[(s / 4 - b0) as usize];
                match sector_state(byte, (s % 4) as u8) {
                    3 => Err(Error::Corrupt(format!(
                        "invalid bitmap state 3 at sector {s} of a chunk"
                    ))),
                    v => Ok(v),
                }
            })
            .collect()
    }
}

/// Group consecutive sectors into runs of allocated (state 1, `true`) and other sectors.
pub(crate) fn sector_runs(states: &[u8]) -> impl Iterator<Item = (bool, Range<usize>)> {
    let mut start = 0;
    states
        .chunk_by(|a, b| (*a == 1) == (*b == 1))
        .map(move |run| {
            let range = start..start + run.len();
            start = range.end;
            (run[0] == 1, range)
        })
}

/// Choose the active directory copy: the higher sequence number wins; equal numbers are only
/// accepted when both copies are identical. Each slice starts with the version.
fn pick_directory(a: &[u64], b: &[u64]) -> Result<(usize, u64), Error> {
    match a[0].cmp(&b[0]) {
        std::cmp::Ordering::Greater => Ok((0, a[0])),
        std::cmp::Ordering::Less => Ok((1, b[0])),
        std::cmp::Ordering::Equal if a == b => Ok((0, a[0])),
        std::cmp::Ordering::Equal => Err(Error::Corrupt(
            "directories have equal versions but different contents".into(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn outcome(e: impl Into<io::Error>, exclusive: bool) -> Result<(), Error> {
        lock_outcome(Err(TryLockError::Error(e.into())), exclusive)
    }

    #[test]
    fn missing_lock_support_only_blocks_writing() {
        for e in [Errno::NOLCK, Errno::NOSYS, Errno::OPNOTSUPP, Errno::INVAL] {
            assert!(outcome(e, false).is_ok(), "{e:?}");
            match outcome(e, true) {
                Err(Error::Unsupported(m)) => assert!(m.contains("cannot lock"), "{m}"),
                other => panic!("{e:?}: {other:?}"),
            }
        }
        assert!(outcome(io::ErrorKind::Unsupported, false).is_ok());
    }

    #[test]
    fn held_locks_and_other_lock_errors_are_reported() {
        for exclusive in [false, true] {
            assert!(lock_outcome(Ok(()), exclusive).is_ok());
            let held = lock_outcome(Err(TryLockError::WouldBlock), exclusive);
            assert!(matches!(held, Err(Error::Locked)), "{held:?}");
            let broken = outcome(Errno::IO, exclusive);
            assert!(matches!(broken, Err(Error::Io(_))), "{broken:?}");
        }
    }

    #[test]
    fn sector_runs_split_only_between_allocated_and_other() {
        let runs: Vec<_> = sector_runs(&[1, 1, 0, 2, 0, 1]).collect();
        assert_eq!(runs, [(true, 0..2), (false, 2..5), (true, 5..6)]);
        assert_eq!(sector_runs(&[]).count(), 0);
    }
}
