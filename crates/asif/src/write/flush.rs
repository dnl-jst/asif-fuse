//! `flush`: the order in which changes reach the disk.

use std::collections::BTreeSet;

use super::{Pending, SECTOR, WORDS, is_out_of_space, next_version};
use crate::entry::{decode_ref, read_raw_u64s};
use crate::image::{State, poisoned};
use crate::{Error, Image, Storage};

/// Sector `index` of a table, as stored.
fn table_sector(entries: &[u64], index: usize) -> [u8; SECTOR] {
    let mut out = [0; SECTOR];
    let words = &entries[index * WORDS..entries.len().min((index + 1) * WORDS)];
    for (bytes, word) in out.as_chunks_mut::<8>().0.iter_mut().zip(words) {
        *bytes = word.to_be_bytes();
    }
    out
}

impl<S: Storage> Image<S> {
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

    /// The sectors of the inactive directory copy that name chunks beyond the end of the file.
    pub(super) fn stale_directory_sectors(&self) -> Result<BTreeSet<usize>, Error> {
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
                    // Written now, so not again below. `publish` recorded the new bitmap entry
                    // as a change of this table, and a successful flush clears both together.
                    // Never panic here: the image lock is held, and a panic would poison it
                    // and lose every change still in memory.
                    debug_assert!(
                        tables.contains_key(&short.table),
                        "the new bitmap entry is a pending change"
                    );
                    tables.entry(short.table).or_default().remove(&sector);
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
