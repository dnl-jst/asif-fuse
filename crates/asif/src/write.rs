//! Writing: `write_at`, `discard` and `flush`.
//!
//! The rule behind everything here: metadata never reaches the disk before the data it belongs
//! to. Data is written to the file at once, but only to places that the metadata on disk does
//! not expose as something else: sectors that already hold this chunk's data, sectors that read
//! as zeros whatever they contain, and new chunks at the end of the file. Changed table entries,
//! bitmap states and directory entries stay in memory ([`Pending`]) until [`Image::flush`]
//! writes them, step by step, each step synced before the next one relies on it.
//!
//! Physical chunks are never reused. A chunk that is no longer referenced is punched out of the
//! file once the entry that released it is durable.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io;
use std::ops::Range;
use std::path::Path;
use std::sync::{OnceLock, RwLockWriteGuard};

use crate::entry::{ChunkState, decode_ref, read_raw_u64s, table_entry_count};
use crate::image::{State, Table, lock_outcome, poisoned, sector_runs};
use crate::{Error, FileStorage, Image, Slot, Storage};

/// Unit in which metadata is written. A write of one such sector is assumed not to be torn.
const SECTOR: usize = 512;
/// Table or directory words per sector.
const WORDS: usize = SECTOR / 8;
/// Most zeros written with one call.
const ZEROS: usize = 1 << 20;

/// Changes that are not durable yet.
#[derive(Default)]
pub(crate) struct Pending {
    /// Something was written to the file since the last sync.
    unsynced: bool,
    /// An I/O error left the state of the file unknown; nothing may be written any more.
    poisoned: bool,
    /// Changed sectors of each table.
    tables: BTreeMap<usize, BTreeSet<usize>>,
    /// Tables allocated since the last flush; the directory on disk does not know them.
    new_tables: BTreeSet<usize>,
    /// Bitmap of the short last chunk, once it was needed.
    tail: Option<TailBitmap>,
    /// The short last chunk became partial since the last flush, while its entry on disk is
    /// something else. Its bitmap must be durable before its entry is written.
    tail_first: bool,
    /// Physical chunks to punch out after the next flush.
    released: Vec<u64>,
    /// Sectors of the inactive directory copy with entries that name chunks which did not exist
    /// when the image was opened. Such an entry must be gone before the chunk with its number
    /// is used for something else.
    stale_directory: BTreeSet<usize>,
    /// Chunks were appended since the image was opened.
    appended: bool,
    /// A metadata sector, with its offset, whose writing failed for lack of room. What the file
    /// holds there is unknown until the next flush writes it again, before anything else.
    interrupted: Option<(u64, [u8; SECTOR])>,
}

impl Pending {
    /// The bitmap slice of logical chunk `chunk` if it is held in memory.
    pub(crate) fn tail_bitmap(&self, chunk: u64) -> Option<&[u8]> {
        let tail = self.tail.as_ref().filter(|t| t.chunk == chunk)?;
        Some(&tail.sectors[tail.slice.clone()])
    }

    /// The active directory as it is on disk.
    pub(crate) fn flushed_directory(&self, state: &State) -> Vec<u64> {
        let mut directory = state.directory.clone();
        for &t in &self.new_tables {
            directory[t] = 0;
        }
        directory
    }

    fn has_metadata(&self) -> bool {
        !self.tables.is_empty() || self.tail.as_ref().is_some_and(|t| !t.changed.is_empty())
    }
}

/// The bitmap slice of the short last logical chunk, the only bitmap that is ever changed: all
/// other partial chunks become full when they are written.
#[derive(Clone)]
struct TailBitmap {
    /// The logical chunk.
    chunk: u64,
    /// File offset of `sectors`.
    offset: u64,
    /// The whole 512-byte sectors that contain the slice, including states of other chunks.
    sectors: Vec<u8>,
    /// Where in `sectors` the slice is.
    slice: Range<usize>,
    /// Changed sectors.
    changed: BTreeSet<usize>,
    /// The bitmap chunk was allocated since the last flush.
    new_chunk: bool,
}

impl TailBitmap {
    fn replace(&mut self, slice: &[u8]) {
        for (at, &byte) in self.slice.clone().zip(slice) {
            if self.sectors[at] != byte {
                self.sectors[at] = byte;
                self.changed.insert(at / SECTOR);
            }
        }
    }

    /// Mark `written` as allocated and keep all other states.
    fn mark(&mut self, written: Range<u64>) {
        let mut slice = self.sectors[self.slice.clone()].to_vec();
        mark_allocated(&mut slice, written);
        self.replace(&slice);
    }

    /// Mark `written` as allocated and everything else as never written.
    fn reset(&mut self, written: Range<u64>) {
        let mut slice = vec![0; self.slice.len()];
        mark_allocated(&mut slice, written);
        self.replace(&slice);
    }
}

fn mark_allocated(slice: &mut [u8], sectors: Range<u64>) {
    for s in sectors {
        let (byte, shift) = ((s / 4) as usize, 2 * (s % 4));
        slice[byte] = slice[byte] & !(3 << shift) | 1 << shift;
    }
}

/// Physical chunks appended for one write, not referenced by anything yet.
struct NewChunks {
    /// Length of the file before.
    old_len: u64,
    /// Table chunk, if the directory has no table yet.
    table: Option<u64>,
    /// Bitmap chunk, if one is needed and the group has none yet.
    bitmap: Option<u64>,
    data: u64,
}

/// Errors that only mean "no room": the call failed cleanly and the file is still sound.
fn is_out_of_space(e: &io::Error) -> bool {
    use io::ErrorKind::{FileTooLarge, QuotaExceeded, StorageFull};
    matches!(e.kind(), StorageFull | QuotaExceeded | FileTooLarge)
}

/// Sector `index` of a table, as stored.
fn table_sector(entries: &[u64], index: usize) -> [u8; SECTOR] {
    let mut out = [0; SECTOR];
    let words = &entries[index * WORDS..entries.len().min((index + 1) * WORDS)];
    for (bytes, word) in out.as_chunks_mut::<8>().0.iter_mut().zip(words) {
        *bytes = word.to_be_bytes();
    }
    out
}

fn set_entry(state: &mut State, table: usize, index: usize, raw: u64) {
    let entries = &mut state.tables[table]
        .get_mut()
        .expect("a table is loaded before it is changed")
        .entries;
    entries[index] = raw;
    let changed = state.pending.tables.entry(table).or_default();
    changed.insert(index / WORDS);
}

impl Image<FileStorage> {
    /// Open the image file at `path` for reading and writing. **Experimental**: keep a backup.
    ///
    /// Takes an exclusive lock without waiting; [`Error::Locked`] means that somebody else has
    /// the image open. The file must be a regular one on a file system that supports locks. See
    /// [`from_storage_writable`](Self::from_storage_writable) for what is checked, and
    /// [`Image`] about the need to call [`flush`](Self::flush).
    pub fn open_writable(path: &Path) -> Result<Self, Error> {
        let file = File::options().read(true).write(true).open(path)?;
        if !file.metadata()?.is_file() {
            return Err(Error::Unsupported("not a regular file".into()));
        }
        lock_outcome(file.try_lock(), true)?;
        Self::from_storage_writable(FileStorage::new(file))
    }
}

impl<S: Storage> Image<S> {
    /// Use the image held by `storage` for reading and writing.
    ///
    /// Runs the complete [`check`](Self::check) first and refuses an image with any problem, so
    /// that writing never builds on a damaged structure. Also refused are images whose directory
    /// copies cannot be replaced safely: with equal versions, or not aligned to 512 bytes.
    ///
    /// The caller must make sure that nobody else modifies the storage.
    pub fn from_storage_writable(storage: S) -> Result<Self, Error> {
        let mut image = Self::from_storage(storage)?;
        let mut versions = [[0; 8]; 2];
        for (version, off) in versions.iter_mut().zip(image.header.directory_offsets) {
            if !off.is_multiple_of(SECTOR as u64) {
                return Err(Error::Unsupported(format!(
                    "directory at {off:#x} is not aligned to {SECTOR} bytes, which writing needs"
                )));
            }
            image.storage.read_exact_at(version, off)?;
        }
        // A half written copy would then compete with the active one.
        if versions[0] == versions[1] {
            return Err(Error::Corrupt(
                "both directories have equal versions, which rules out writing".into(),
            ));
        }
        let problems = image.check()?.problems;
        if let Some(first) = problems.first() {
            let count = match problems.len() {
                1 => "1 problem".into(),
                // The last line only says that there are more.
                n if n > crate::check::MAX_PROBLEMS => format!("more than {} problems", n - 1),
                n => format!("{n} problems"),
            };
            return Err(Error::Corrupt(format!(
                "{first} ({count} found, refusing to write)"
            )));
        }
        let stale = image.stale_directory_sectors()?;
        let state = image.state.get_mut().map_err(poisoned)?;
        state.pending.stale_directory = stale;
        image.writable = true;
        Ok(image)
    }

    /// The sectors of the inactive directory copy that name chunks beyond the end of the file.
    fn stale_directory_sectors(&self) -> Result<BTreeSet<usize>, Error> {
        let state = self.state.read().map_err(poisoned)?;
        let off = self.header.directory_offsets[1 - state.active];
        let words = state.directory.len() + 1;
        let file_len = self.storage.len()?;
        let raw = read_raw_u64s(&self.storage, off, words, file_len, "inactive directory")?;
        let chunks = file_len.div_ceil(self.geometry.chunk_size);
        let entries = raw.iter().enumerate().skip(1); // word 0 is the version
        Ok(entries
            .filter(|&(_, &raw)| matches!(decode_ref(raw, ""), Ok(Some(p)) if p >= chunks))
            .map(|(word, _)| word / WORDS)
            .collect())
    }

    /// Write `data` at logical offset `off`.
    ///
    /// The data can be read back at once, but is safe only after [`flush`](Self::flush).
    /// Nothing is written if any part lies beyond the logical size ([`Error::OutOfRange`]).
    /// After any other error a beginning of `data` may have been written. If the disk is full,
    /// the image stays usable; any other failed write to the file ends all further writing
    /// ([`Error::Poisoned`]).
    pub fn write_at(&self, data: &[u8], off: u64) -> Result<(), Error> {
        let Some(end) = self.changeable_range(off, data.len() as u64)? else {
            return Ok(());
        };
        let mut state = self.lock_for_change()?;
        let cs = self.geometry.chunk_size;
        let (mut pos, mut rest) = (off, data);
        while pos < end {
            let in_chunk = pos % cs;
            let take = (cs - in_chunk).min(end - pos);
            let (part, later) = rest.split_at(take as usize);
            self.write_chunk(&mut state, pos / cs, in_chunk, part)?;
            pos += take;
            rest = later;
        }
        Ok(())
    }

    /// Make `len` bytes at logical offset `off` read as zeros and release whole chunks. A range
    /// that reaches the logical end covers the last chunk as a whole.
    ///
    /// Never allocates anything: the parts of chunks at either end are overwritten with zeros
    /// where they hold data. The space of released chunks is given back by the next
    /// [`flush`](Self::flush). Errors are as for [`write_at`](Self::write_at).
    pub fn discard(&self, off: u64, len: u64) -> Result<(), Error> {
        let Some(end) = self.changeable_range(off, len)? else {
            return Ok(());
        };
        let mut state = self.lock_for_change()?;
        let geom = &self.geometry;
        let table_bytes = geom.chunks_per_table.saturating_mul(geom.chunk_size);
        let mut pos = off;
        while pos < end {
            let chunk = pos / geom.chunk_size;
            if state.directory[geom.slot(chunk).table] == 0 {
                // Nothing is allocated in the whole range of the table.
                pos = (pos / table_bytes + 1).saturating_mul(table_bytes);
                continue;
            }
            let start = chunk * geom.chunk_size;
            let chunk_end = start.saturating_add(geom.chunk_size).min(geom.size);
            let stop = end.min(chunk_end);
            if pos == start && stop == chunk_end {
                self.release_chunk(&mut state, chunk)?;
            } else {
                self.zero_in_chunk(&mut state, chunk, pos - start..stop - start)?;
            }
            pos = stop;
        }
        Ok(())
    }

    /// Make everything written so far durable.
    ///
    /// On success all earlier writes and discards survive a crash. After a crash at any other
    /// time every sector has its content from the last successful `flush` or a later one, and
    /// the image is valid.
    ///
    /// If the disk (or a quota) is full, the error is returned, nothing is lost and the image
    /// stays usable: all changes are kept in memory, more can be made, and `flush` can be called
    /// again once there is room. Until it succeeds the changes are not durable, and dropping the
    /// image loses them.
    ///
    /// Any other error ends all further writing: `write_at`, `discard` and `flush` then fail
    /// with [`Error::Poisoned`], because it is unknown what reached the disk. That includes
    /// every error, even a full disk, of a sync and of the write that switches to the other
    /// directory copy. Reading goes on and includes the changes that were not saved.
    ///
    /// Does nothing if there is nothing to save, as is always the case for an image opened for
    /// reading only.
    pub fn flush(&self) -> Result<(), Error> {
        if !self.writable {
            return Ok(());
        }
        let mut state = self.lock_for_change()?;
        let result = self.flush_state(&mut state);
        // Failed syncs and the directory switch have already poisoned the image themselves.
        let no_room = matches!(&result, Err(Error::Io(e)) if is_out_of_space(e));
        state.pending.poisoned |= result.is_err() && !no_room;
        result
    }

    /// Whether anything written or discarded is not durable yet. Stays true after a failed
    /// [`flush`](Self::flush).
    pub fn is_dirty(&self) -> bool {
        self.state.read().map_or(true, |state| {
            state.pending.unsynced || state.pending.has_metadata()
        })
    }

    /// Check that `len` bytes at `off` may be changed and return their end, or `None` if there
    /// is nothing to do.
    fn changeable_range(&self, off: u64, len: u64) -> Result<Option<u64>, Error> {
        if !self.writable {
            return Err(Error::ReadOnly);
        }
        if len == 0 {
            return Ok(None);
        }
        match off.checked_add(len) {
            Some(end) if end <= self.geometry.size => Ok(Some(end)),
            _ => Err(Error::OutOfRange),
        }
    }

    fn lock_for_change(&self) -> Result<RwLockWriteGuard<'_, State>, Error> {
        let state = self.state.write().map_err(poisoned)?;
        if state.pending.poisoned {
            return Err(Error::Poisoned);
        }
        Ok(state)
    }

    // ---- storage access ----

    /// File offset of byte `in_chunk` of physical chunk `phys`.
    fn position(&self, phys: u64, in_chunk: u64) -> Result<u64, Error> {
        phys.checked_mul(self.geometry.chunk_size)
            .and_then(|start| start.checked_add(in_chunk))
            .ok_or_else(|| Error::Corrupt("physical offset overflow".into()))
    }

    /// Note that the file is being modified, and poison the image if that fails for any reason
    /// but a full disk.
    fn modify(
        &self,
        pending: &mut Pending,
        action: impl FnOnce(&S) -> io::Result<()>,
    ) -> Result<(), Error> {
        pending.unsynced = true;
        action(&self.storage).map_err(|e| {
            pending.poisoned |= !is_out_of_space(&e);
            Error::Io(e)
        })
    }

    fn put(&self, pending: &mut Pending, data: &[u8], off: u64) -> Result<(), Error> {
        self.modify(pending, |s| s.write_all_at(data, off))
    }

    /// Make everything written to the file durable. After a failure nobody knows what is, not
    /// even if the disk was only full, and a second attempt could succeed without having saved
    /// the lost part. So this always poisons.
    fn sync(&self, pending: &mut Pending) -> Result<(), Error> {
        self.storage.sync_data().map_err(|e| {
            pending.poisoned = true;
            Error::Io(e)
        })
    }

    /// Write one sector of metadata during a flush.
    fn put_sector(
        &self,
        pending: &mut Pending,
        sector: &[u8; SECTOR],
        off: u64,
    ) -> Result<(), Error> {
        pending.interrupted = Some((off, *sector));
        self.put(pending, sector, off)?;
        pending.interrupted = None;
        Ok(())
    }

    fn put_zeros(&self, pending: &mut Pending, range: Range<u64>) -> Result<(), Error> {
        let len = range.end.saturating_sub(range.start);
        let zeros = vec![0; len.min(ZEROS as u64) as usize];
        let mut pos = range.start;
        while pos < range.end {
            let n = (range.end - pos).min(ZEROS as u64);
            self.put(pending, &zeros[..n as usize], pos)?;
            pos += n;
        }
        Ok(())
    }

    /// Read `len` bytes at `off`; bytes beyond the end of the file are zero.
    fn read_padded(&self, off: u64, len: usize) -> Result<Vec<u8>, Error> {
        let mut out = vec![0; len];
        let present = self.storage.len()?.saturating_sub(off).min(len as u64);
        self.storage
            .read_exact_at(&mut out[..present as usize], off)?;
        Ok(out)
    }

    // ---- writing to one chunk ----

    /// Whether `chunk` is the last logical chunk and the logical size ends inside it. Such a
    /// chunk is stored as partial even when all its sectors are written, like Apple does it.
    fn is_short(&self, chunk: u64) -> bool {
        let geom = &self.geometry;
        !geom.size.is_multiple_of(geom.chunk_size) && chunk == geom.size / geom.chunk_size
    }

    /// The sectors touched by `len` bytes at `in_chunk`.
    fn touched(&self, in_chunk: u64, len: u64) -> Range<u64> {
        let block = self.geometry.block_size;
        in_chunk / block..(in_chunk + len).div_ceil(block)
    }

    fn write_chunk(
        &self,
        state: &mut State,
        chunk: u64,
        in_chunk: u64,
        data: &[u8],
    ) -> Result<(), Error> {
        let (slot, table) = self.locate(state, chunk)?;
        let current = match table {
            Some(t) => ChunkState::decode(t.entries[slot.data_index])?,
            None => ChunkState::Uninitialized,
        };
        let short = self.is_short(chunk);
        match current {
            ChunkState::Full(p) => self.put(&mut state.pending, data, self.position(p, in_chunk)?),
            ChunkState::Partial(p) if short => {
                self.write_short(state, chunk, &slot, p, in_chunk, data)
            }
            ChunkState::Partial(p) => self.fill_up(state, chunk, &slot, p, in_chunk, data),
            ChunkState::Uninitialized | ChunkState::Unmapped if short => {
                self.start_short(state, chunk, &slot, in_chunk, data)
            }
            ChunkState::Uninitialized | ChunkState::Unmapped => {
                let new = self.append_chunks(state, &slot, false)?;
                self.write_new(state, &new, in_chunk, data)?;
                self.publish(state, &slot, &new, ChunkState::Full(new.data))
            }
        }
    }

    /// Write to a partial chunk that becomes full. Its sectors without data get physical zeros
    /// first. They read as zeros anyway, so stopping anywhere before the entry changes is
    /// harmless.
    fn fill_up(
        &self,
        state: &mut State,
        chunk: u64,
        slot: &Slot,
        phys: u64,
        in_chunk: u64,
        data: &[u8],
    ) -> Result<(), Error> {
        let (cs, block) = (self.geometry.chunk_size, self.geometry.block_size);
        let file_len = self.storage.len()?;
        let states = self.chunk_sector_states(state, chunk, 0..cs / block, file_len)?;
        for (allocated, run) in sector_runs(&states) {
            if !allocated {
                // What lies beyond the end of the file becomes zero by extending it.
                let start = self.position(phys, run.start as u64 * block)?;
                let end = self.position(phys, run.end as u64 * block)?;
                self.put_zeros(&mut state.pending, start..end.min(file_len))?;
            }
        }
        let end = self.position(phys, cs)?;
        if file_len < end {
            self.modify(&mut state.pending, |s| s.set_len(end))?;
        }
        self.put(&mut state.pending, data, self.position(phys, in_chunk)?)?;
        let entry = ChunkState::Full(phys).encode();
        set_entry(state, slot.table, slot.data_index, entry);
        Ok(())
    }

    /// Write to the short last chunk, which is partial and stays so.
    fn write_short(
        &self,
        state: &mut State,
        chunk: u64,
        slot: &Slot,
        phys: u64,
        in_chunk: u64,
        data: &[u8],
    ) -> Result<(), Error> {
        let block = self.geometry.block_size;
        let end = in_chunk + data.len() as u64;
        let sectors = self.touched(in_chunk, data.len() as u64);
        let file_len = self.storage.len()?;
        let states = self.chunk_sector_states(state, chunk, sectors.clone(), file_len)?;
        let mut tail = self.load_tail(state, chunk, slot)?;
        // The rest of a sector that becomes visible with this write must not show old bytes.
        if states[0] != 1 {
            let from = self.position(phys, sectors.start * block)?;
            let to = self.position(phys, in_chunk)?;
            self.put_zeros(&mut state.pending, from..to)?;
        }
        if states[states.len() - 1] != 1 {
            let from = self.position(phys, end)?;
            let to = self.position(phys, sectors.end * block)?;
            self.put_zeros(&mut state.pending, from..to)?;
        }
        self.put(&mut state.pending, data, self.position(phys, in_chunk)?)?;
        tail.mark(sectors);
        state.pending.tail = Some(tail);
        Ok(())
    }

    /// First write to the short last chunk, or the first one after it was discarded.
    fn start_short(
        &self,
        state: &mut State,
        chunk: u64,
        slot: &Slot,
        in_chunk: u64,
        data: &[u8],
    ) -> Result<(), Error> {
        let sectors = self.touched(in_chunk, data.len() as u64);
        if let ChunkState::Partial(phys) = self.saved_state(state, slot)? {
            // Discarded since the last flush. The entry on disk still combines the old physical
            // chunk with the bitmap slice that is about to be rewritten. With a new physical
            // chunk, no order of writing the two would be safe: the new states would uncover
            // old bytes of the old chunk. So the old chunk is wiped and stays in use.
            let mut tail = self.load_tail(state, chunk, slot)?;
            let start = self.position(phys, 0)?;
            let len = self.geometry.size % self.geometry.chunk_size;
            self.put_zeros(&mut state.pending, start..self.position(phys, len)?)?;
            self.put(&mut state.pending, data, start + in_chunk)?;
            tail.reset(sectors);
            state.pending.tail = Some(tail);
            state.pending.released.retain(|&p| p != phys);
            let entry = ChunkState::Partial(phys).encode();
            set_entry(state, slot.table, slot.data_index, entry);
            return Ok(());
        }

        let (_, table) = self.locate(state, chunk)?;
        let has_bitmap = table.is_some_and(|t| t.entries[slot.bitmap_index] != 0);
        // Everything that can fail comes before the first change in memory.
        let old_tail = if has_bitmap {
            Some(self.load_tail(state, chunk, slot)?)
        } else {
            None
        };
        let new = self.append_chunks(state, slot, !has_bitmap)?;
        let mut tail = match (old_tail, new.bitmap) {
            (None, Some(bitmap)) => TailBitmap {
                new_chunk: true,
                ..self.empty_tail(chunk, slot, bitmap)?
            },
            (Some(tail), _) => tail,
            (None, None) => unreachable!("a missing bitmap chunk was just appended"),
        };
        self.write_new(state, &new, in_chunk, data)?;
        self.publish(state, slot, &new, ChunkState::Partial(new.data))?;
        tail.reset(sectors);
        state.pending.tail = Some(tail);
        state.pending.tail_first = true;
        Ok(())
    }

    /// Bitmap states of `sectors` of the partial chunk `chunk`.
    fn chunk_sector_states(
        &self,
        state: &State,
        chunk: u64,
        sectors: Range<u64>,
        file_len: u64,
    ) -> Result<Vec<u8>, Error> {
        match self.locate(state, chunk)? {
            (_, Some(table)) => self.sector_states(state, table, chunk, sectors, file_len),
            (_, None) => Err(Error::Corrupt("partial chunk without table".into())),
        }
    }

    /// State of a chunk according to the table in the file. A table that was never written
    /// consists of zeros there, so its chunks count as never written.
    ///
    /// Without a failed flush that is the durable state. After one it is what that flush has
    /// written or was about to write, durable or not. The next flush makes it durable with its
    /// first sync, before it writes any other metadata.
    fn saved_state(&self, state: &State, slot: &Slot) -> Result<ChunkState, Error> {
        let table = decode_ref(state.directory[slot.table], "directory")?;
        let Some(table) = table else {
            return Ok(ChunkState::Uninitialized);
        };
        let mut raw = [0; 8];
        let off = self.position(table, 8 * slot.data_index as u64)?;
        match &state.pending.interrupted {
            Some((start, sector)) if (*start..*start + SECTOR as u64).contains(&off) => {
                raw.copy_from_slice(&sector[(off - start) as usize..][..8]);
            }
            _ => self.storage.read_exact_at(&mut raw, off)?,
        }
        ChunkState::decode(u64::from_be_bytes(raw))
    }

    /// The bitmap of the short last chunk `chunk`, from memory or from its bitmap chunk.
    fn load_tail(&self, state: &State, chunk: u64, slot: &Slot) -> Result<TailBitmap, Error> {
        if let Some(tail) = &state.pending.tail {
            return Ok(tail.clone());
        }
        let bitmap = match self.locate(state, chunk)? {
            (_, Some(table)) => decode_ref(table.entries[slot.bitmap_index], "bitmap")?,
            (_, None) => None,
        }
        .ok_or_else(|| Error::Corrupt("partial chunk without bitmap chunk".into()))?;
        let mut tail = self.empty_tail(chunk, slot, bitmap)?;
        tail.sectors = self.read_padded(tail.offset, tail.sectors.len())?;
        Ok(tail)
    }

    /// The bitmap of the short last chunk `chunk` in a bitmap chunk that contains only zeros.
    fn empty_tail(&self, chunk: u64, slot: &Slot, bitmap: u64) -> Result<TailBitmap, Error> {
        let lead = (slot.bitmap_offset % SECTOR as u64) as usize;
        let len = (self.geometry.chunk_size / self.geometry.group_chunks) as usize;
        Ok(TailBitmap {
            chunk,
            offset: self.position(bitmap, slot.bitmap_offset - lead as u64)?,
            sectors: vec![0; (lead + len).next_multiple_of(SECTOR)],
            slice: lead..lead + len,
            changed: BTreeSet::new(),
            new_chunk: false,
        })
    }

    // ---- new chunks ----

    /// Extend the file by a data chunk and, where missing, a table and a bitmap chunk.
    fn append_chunks(
        &self,
        state: &mut State,
        slot: &Slot,
        with_bitmap: bool,
    ) -> Result<NewChunks, Error> {
        let with_table = state.directory[slot.table] == 0;
        if with_table {
            // Found out now rather than in the flush that must save the new table.
            next_version(state)?;
        }
        let old_len = self.storage.len()?;
        // Rounded up: the file may end inside a chunk that is in use.
        let mut next = old_len.div_ceil(self.geometry.chunk_size);
        let mut take = || {
            next += 1;
            next - 1
        };
        let table = with_table.then(&mut take);
        let bitmap = with_bitmap.then(&mut take);
        let data = take();
        let end = self.position(next, 0)?;
        self.modify(&mut state.pending, |s| s.set_len(end))?;
        state.pending.appended = true;
        Ok(NewChunks {
            old_len,
            table,
            bitmap,
            data,
        })
    }

    /// Write the first data into the data chunk of `new`. If that fails, the new chunks are cut
    /// off again, so whoever gets their numbers next finds zeros. If there is no room even for
    /// that, they stay behind unreferenced and their numbers are not used again. Any other
    /// failure to do so poisons the image.
    fn write_new(
        &self,
        state: &mut State,
        new: &NewChunks,
        in_chunk: u64,
        data: &[u8],
    ) -> Result<(), Error> {
        let off = self.position(new.data, in_chunk)?;
        let result = self.put(&mut state.pending, data, off);
        if result.is_err() && !state.pending.poisoned {
            // The caller learns about the first error; `modify` notes a serious second one.
            let _ = self.modify(&mut state.pending, |s| s.set_len(new.old_len));
        }
        result
    }

    /// Enter `new` into the state in memory. Only called when its data is written.
    fn publish(
        &self,
        state: &mut State,
        slot: &Slot,
        new: &NewChunks,
        entry: ChunkState,
    ) -> Result<(), Error> {
        let t = slot.table;
        if let Some(table) = new.table {
            let entries = vec![0; table_entry_count(&self.geometry)?];
            state.tables[t] = OnceLock::from(Table { entries });
            state.directory[t] = table;
            state.pending.new_tables.insert(t);
        }
        if let Some(bitmap) = new.bitmap {
            set_entry(state, t, slot.bitmap_index, bitmap);
        }
        set_entry(state, t, slot.data_index, entry.encode());
        Ok(())
    }

    // ---- discarding in one chunk ----

    fn release_chunk(&self, state: &mut State, chunk: u64) -> Result<(), Error> {
        let (slot, table) = self.locate(state, chunk)?;
        let Some(table) = table else { return Ok(()) };
        match ChunkState::decode(table.entries[slot.data_index])? {
            ChunkState::Uninitialized | ChunkState::Unmapped => {}
            ChunkState::Full(p) | ChunkState::Partial(p) => {
                state.pending.released.push(p);
                let entry = ChunkState::Unmapped.encode();
                set_entry(state, slot.table, slot.data_index, entry);
            }
        }
        Ok(())
    }

    /// Overwrite `range` (bytes within the chunk) with zeros where it holds data.
    fn zero_in_chunk(&self, state: &mut State, chunk: u64, range: Range<u64>) -> Result<(), Error> {
        let (slot, table) = self.locate(state, chunk)?;
        let Some(table) = table else { return Ok(()) };
        match ChunkState::decode(table.entries[slot.data_index])? {
            ChunkState::Uninitialized | ChunkState::Unmapped => Ok(()),
            ChunkState::Full(p) => {
                let bytes = self.position(p, range.start)?..self.position(p, range.end)?;
                self.put_zeros(&mut state.pending, bytes)
            }
            ChunkState::Partial(p) => {
                let block = self.geometry.block_size;
                let sectors = self.touched(range.start, range.end - range.start);
                let file_len = self.storage.len()?;
                let states = self.sector_states(state, table, chunk, sectors.clone(), file_len)?;
                for (allocated, run) in sector_runs(&states) {
                    if allocated {
                        let from = (sectors.start + run.start as u64) * block;
                        let to = (sectors.start + run.end as u64) * block;
                        let from = self.position(p, from.max(range.start))?;
                        let to = self.position(p, to.min(range.end))?;
                        self.put_zeros(&mut state.pending, from..to)?;
                    }
                }
                Ok(())
            }
        }
    }

    // ---- flush ----

    fn flush_state(&self, state: &mut State) -> Result<(), Error> {
        if !state.pending.has_metadata() {
            if state.pending.unsynced {
                self.sync(&mut state.pending)?;
                state.pending.unsynced = false;
            }
            return Ok(());
        }
        // 0. Complete the sector at which the previous flush ran out of room, so that the next
        // sync cannot make a torn one durable. What it refers to was synced by that flush.
        if let Some((off, sector)) = state.pending.interrupted {
            self.put_sector(&mut state.pending, &sector, off)?;
        }
        if state.pending.appended {
            self.repair_inactive_directory(state)?;
        }
        // 1. The data, and the length of the file including all new chunks.
        self.sync(&mut state.pending)?;
        if state.pending.appended {
            state.pending.stale_directory.clear();
        }
        // 2. Tables and bitmaps. Tables that are new are still unknown to the directory.
        self.flush_tables(state)?;
        self.sync(&mut state.pending)?;
        // 3. The directory, if it changed.
        if !state.pending.new_tables.is_empty() {
            self.flush_directory(state)?;
        }

        // Everything is durable.
        let pending = &mut state.pending;
        pending.unsynced = false;
        pending.tables.clear();
        pending.new_tables.clear();
        pending.tail_first = false;
        if let Some(tail) = &mut pending.tail {
            tail.changed.clear();
            tail.new_chunk = false;
        }
        // 4. Nothing on disk refers to the released chunks any more. Failing to punch them only
        // wastes space.
        for p in std::mem::take(&mut pending.released) {
            let _ = self.punch(p);
        }
        Ok(())
    }

    fn punch(&self, phys: u64) -> Result<(), Error> {
        let start = self.position(phys, 0)?;
        let present = self.storage.len()?.saturating_sub(start);
        let len = present.min(self.geometry.chunk_size);
        Ok(self.storage.punch_hole(start, len)?)
    }

    /// Write the changed sectors of all tables and of the bitmap, without the final sync.
    fn flush_tables(&self, state: &mut State) -> Result<(), Error> {
        let short = self
            .geometry
            .slot(self.geometry.size / self.geometry.chunk_size);
        let mut tables = state.pending.tables.clone();
        let tail = state.pending.tail.clone();
        if let Some(tail) = &tail {
            for &i in &tail.changed {
                let sector = &tail.sectors.as_chunks::<SECTOR>().0[i];
                let off = tail.offset + (i * SECTOR) as u64;
                self.put_sector(&mut state.pending, sector, off)?;
            }
            // The entry that makes the short chunk partial must not become durable before its
            // bitmap states, nor before the entry of a new bitmap chunk: a partial chunk without
            // bitmap makes the whole table invalid. In a new table nothing counts yet.
            if state.pending.tail_first && !state.pending.new_tables.contains(&short.table) {
                if tail.new_chunk {
                    // If the data entry shares this sector, both arrive together. The new
                    // bitmap chunk holds zeros, the new states, or those of an earlier flush
                    // that ran out of room; whatever they show of a new data chunk is its data
                    // or zeros.
                    let sector = short.bitmap_index / WORDS;
                    self.put_table_sector(state, short.table, sector)?;
                    if let Some(changed) = tables.get_mut(&short.table) {
                        changed.remove(&sector);
                    }
                }
                self.sync(&mut state.pending)?;
            }
        }
        for (t, sectors) in tables {
            for sector in sectors {
                self.put_table_sector(state, t, sector)?;
            }
        }
        Ok(())
    }

    fn put_table_sector(&self, state: &mut State, t: usize, sector: usize) -> Result<(), Error> {
        let off = self.position(state.directory[t], (sector * SECTOR) as u64)?;
        let table = state.tables[t].get().expect("a changed table is in memory");
        let bytes = table_sector(&table.entries, sector);
        self.put_sector(&mut state.pending, &bytes, off)
    }

    /// Replace the sectors of the inactive directory copy that name chunks beyond the old end of
    /// the file by those of the active copy, but keep its version. It stays the inactive one, so
    /// it does not matter when they arrive, as long as they do before a table refers to a chunk
    /// that has got such a number.
    fn repair_inactive_directory(&self, state: &mut State) -> Result<(), Error> {
        let off = self.header.directory_offsets[1 - state.active];
        let active = state.pending.flushed_directory(state);
        for i in state.pending.stale_directory.clone() {
            let at = off + (i * SECTOR) as u64;
            let mut sector = [0; SECTOR];
            // The version, and bytes after the last entry, stay.
            sector.copy_from_slice(&self.read_padded(at, SECTOR)?);
            for (j, bytes) in sector.as_chunks_mut::<8>().0.iter_mut().enumerate() {
                if let Some(entry) = (i * WORDS + j).checked_sub(1).and_then(|t| active.get(t)) {
                    *bytes = entry.to_be_bytes();
                }
            }
            self.put_sector(&mut state.pending, &sector, at)?;
        }
        Ok(())
    }

    /// Bring the inactive directory copy up to date and make it the active one. Its first
    /// sector, which holds the version, is written last: until then the other copy counts.
    fn flush_directory(&self, state: &mut State) -> Result<(), Error> {
        let version = next_version(state)?;
        let inactive = 1 - state.active;
        let off = self.header.directory_offsets[inactive];
        let used = 8 * (state.directory.len() + 1);
        let old = self.read_padded(off, used.next_multiple_of(SECTOR))?;
        let mut new = old.clone();
        let words = std::iter::once(&version).chain(&state.directory);
        for (bytes, word) in new.as_chunks_mut::<8>().0.iter_mut().zip(words) {
            *bytes = word.to_be_bytes();
        }
        let (new, old) = (new.as_chunks::<SECTOR>().0, old.as_chunks::<SECTOR>().0);
        for (i, (sector, old)) in new.iter().zip(old).enumerate().skip(1) {
            if sector != old {
                self.put_sector(&mut state.pending, sector, off + (i * SECTOR) as u64)?;
            }
        }
        self.sync(&mut state.pending)?;
        // If this fails, nobody knows which copy counts, whatever the reason was.
        let switched = self.put(&mut state.pending, &new[0], off);
        state.pending.poisoned |= switched.is_err();
        switched?;
        self.sync(&mut state.pending)?;
        state.active = inactive;
        state.version = version;
        Ok(())
    }
}

/// The version for the next directory copy.
fn next_version(state: &State) -> Result<u64, Error> {
    state.version.checked_add(1).ok_or_else(|| {
        Error::Unsupported("the directory version cannot be increased any more".into())
    })
}
