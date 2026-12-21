//! Opening and reading ASIF images.

use std::fs::File;
use std::io;
use std::path::Path;
use std::sync::{Arc, RwLock};

use crate::entry::{
    ChunkState, check_chunk_start, decode_ref, read_raw_table, read_raw_u64s, sector_state,
    validate_directory, validate_table,
};
use crate::{Error, FileStorage, Geometry, Header, Slot, Storage};

/// A validated table: raw entries, all of which passed [`validate_table`].
struct Table {
    entries: Vec<u64>,
}

/// Mutable image state, guarded by one lock (write support will mutate it under the same lock).
pub(crate) struct State {
    /// Index (0 or 1) of the active directory copy.
    pub(crate) active: usize,
    /// Sequence number of the active directory.
    version: u64,
    /// Entries of the active directory (validated at open).
    pub(crate) directory: Vec<u64>,
    /// Lazily loaded tables, one slot per directory entry.
    tables: Vec<Option<Arc<Table>>>,
}

/// A readable ASIF image.
pub struct Image<S: Storage = FileStorage> {
    pub(crate) storage: S,
    pub(crate) header: Header,
    pub(crate) geometry: Geometry,
    pub(crate) state: RwLock<State>,
}

impl Image<FileStorage> {
    /// Open the image file at `path` read-only.
    pub fn open(path: &Path) -> Result<Self, Error> {
        let file = File::open(path)?;
        Image::from_storage(FileStorage::new(file))
    }
}

pub(crate) fn poisoned<T>(_: T) -> Error {
    Error::Poisoned
}

impl<S: Storage> Image<S> {
    /// Parse the header and both directories of the image held by `storage`.
    pub fn from_storage(storage: S) -> Result<Self, Error> {
        let file_len = storage.len()?;
        let mut raw = [0u8; 512];
        storage.read_exact_at(&mut raw, 0).map_err(|e| {
            if e.kind() == io::ErrorKind::UnexpectedEof {
                Error::NotAsif
            } else {
                Error::Io(e)
            }
        })?;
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
        let tables = vec![None; count];
        Ok(Image {
            storage,
            header,
            geometry,
            state: RwLock::new(State {
                active,
                version,
                directory,
                tables,
            }),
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
        let s = self.state.read().map_err(poisoned)?;
        Ok((s.active, s.version))
    }

    /// The decoded state of logical chunk `chunk`.
    ///
    /// Accepts every chunk number whose table exists in the directory address space, that is
    /// `chunk < table_count * chunks_per_table`. This can exceed the logical size: chunks past
    /// the end of the image (up to the maximum size) are addressable and report their stored
    /// state. Larger numbers fail with [`Error::OutOfRange`].
    pub fn chunk_state(&self, chunk: u64) -> Result<ChunkState, Error> {
        let (slot, table) = self.locate(chunk)?;
        match table {
            None => Ok(ChunkState::Uninitialized),
            Some(t) => ChunkState::decode(t.entries[slot.data_index]),
        }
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
        let file_len = self.storage.len()?;
        let cs = self.geometry.chunk_size;
        let mut done = 0usize;
        while done < n {
            let pos = off + done as u64;
            let in_chunk = pos % cs;
            let take = (cs - in_chunk).min((n - done) as u64) as usize;
            self.read_chunk_part(pos / cs, in_chunk, &mut buf[done..done + take], file_len)?;
            done += take;
        }
        Ok(n)
    }

    /// Find the slot of `chunk` and its table (`None` when the directory has no table).
    fn locate(&self, chunk: u64) -> Result<(Slot, Option<Arc<Table>>), Error> {
        if chunk / self.geometry.chunks_per_table >= self.geometry.table_count {
            return Err(Error::OutOfRange);
        }
        let slot = self.geometry.slot(chunk);
        let table = self.table(slot.table)?;
        Ok((slot, table))
    }

    /// Return table `t`, loading and validating it on first use.
    fn table(&self, t: usize) -> Result<Option<Arc<Table>>, Error> {
        let (entry, cached) = {
            let s = self.state.read().map_err(poisoned)?;
            (s.directory[t], s.tables[t].clone())
        };
        if cached.is_some() {
            return Ok(cached);
        }
        let Some(phys) = decode_ref(entry, "directory")? else {
            return Ok(None);
        };
        let file_len = self.storage.len()?;
        let entries = read_raw_table(&self.storage, &self.geometry, phys, file_len)?;
        validate_table(&entries, &self.geometry, file_len, t)?;
        let loaded = Arc::new(Table { entries });
        let mut s = self.state.write().map_err(poisoned)?;
        // Another thread may have won the race; keep its copy.
        Ok(Some(s.tables[t].get_or_insert(loaded).clone()))
    }

    /// Read `out.len()` bytes starting `in_chunk` bytes into logical chunk `chunk`.
    fn read_chunk_part(
        &self,
        chunk: u64,
        in_chunk: u64,
        out: &mut [u8],
        file_len: u64,
    ) -> Result<(), Error> {
        let (slot, table) = self.locate(chunk)?;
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
                let bitmap = decode_ref(table.entries[slot.bitmap_index], "bitmap")?
                    .ok_or_else(|| Error::Corrupt("partial chunk without bitmap chunk".into()))?;
                self.read_partial(p, bitmap, &slot, in_chunk, out, file_len)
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

    /// Read from a partially allocated chunk, honouring the sector bitmap.
    fn read_partial(
        &self,
        phys: u64,
        bitmap_chunk: u64,
        slot: &Slot,
        in_chunk: u64,
        out: &mut [u8],
        file_len: u64,
    ) -> Result<(), Error> {
        let block = self.geometry.block_size;
        let len = out.len() as u64;
        let first = in_chunk / block;
        let last = (in_chunk + len - 1) / block;
        // Bitmap bytes covering sectors first..=last (four sectors per byte).
        let (b0, b1) = (first / 4, last / 4);
        let mut bits = vec![0u8; (b1 - b0 + 1) as usize];
        check_chunk_start(bitmap_chunk, &self.geometry, file_len, "bitmap")?;
        let bitmap_off = bitmap_chunk
            .checked_mul(self.geometry.chunk_size)
            .and_then(|o| o.checked_add(slot.bitmap_offset + b0))
            .ok_or_else(|| Error::Corrupt("bitmap offset overflow".into()))?;
        self.read_file(bitmap_off, &mut bits, file_len)?;

        // Merge consecutive allocated sectors into one read; `run` is the output range.
        let mut run: Option<(usize, usize)> = None;
        for s in first..=last {
            let byte = bits[(s / 4 - b0) as usize];
            let state = sector_state(byte, (s % 4) as u8);
            let lo = (s * block).max(in_chunk) - in_chunk;
            let hi = ((s + 1) * block).min(in_chunk + len) - in_chunk;
            let (lo, hi) = (lo as usize, hi as usize);
            match state {
                1 => run = Some((run.map_or(lo, |r| r.0), hi)),
                0 | 2 => {
                    if let Some((a, b)) = run.take() {
                        self.read_physical(phys, in_chunk + a as u64, &mut out[a..b], file_len)?;
                    }
                    out[lo..hi].fill(0);
                }
                _ => {
                    return Err(Error::Corrupt(format!(
                        "invalid bitmap state 3 at sector {s} of a chunk"
                    )));
                }
            }
        }
        if let Some((a, b)) = run {
            self.read_physical(phys, in_chunk + a as u64, &mut out[a..b], file_len)?;
        }
        Ok(())
    }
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
