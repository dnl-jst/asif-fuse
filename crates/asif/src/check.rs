//! Complete structural check of an image.
//!
//! The check scans the raw tables of the active directory itself and collects every problem it
//! finds instead of stopping at the first one. It never uses the validated table cache of
//! [`Image`], so a table that reading would reject is still reported on and scanned past.

use std::fmt::Display;

use crate::entry::{
    ChunkState, check_chunk_start, decode_ref, read_raw_table, read_raw_u64s, sector_state,
    with_context,
};
use crate::image::poisoned;
use crate::{Error, Geometry, Image, Storage};

/// Most problem strings kept; further ones are only counted as "omitted", so a hostile image
/// cannot exhaust memory.
pub(crate) const MAX_PROBLEMS: usize = 1000;

/// Result of [`Image::check`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Report {
    /// Logical chunks never written (status 0).
    pub uninitialized: u64,
    /// Logical chunks fully allocated (status 1).
    pub full: u64,
    /// Logical chunks discarded (status 2).
    pub unmapped: u64,
    /// Logical chunks partially allocated (status 3).
    pub partial: u64,
    /// Physical chunks inside the file that nothing references, ascending. Only the table
    /// chunks of the inactive directory are exempt; chunks reachable solely through such a
    /// table are listed.
    pub unreferenced: Vec<u64>,
    /// Structural problems found, at most 1000 followed by a "further problems omitted" line.
    pub problems: Vec<String>,
}

/// Fixed-size set of physical chunk numbers.
struct Bits(Vec<u64>);

impl Bits {
    fn new(len: usize) -> Self {
        Bits(vec![0; len.div_ceil(64)])
    }

    fn get(&self, i: u64) -> bool {
        usize::try_from(i / 64)
            .ok()
            .and_then(|w| self.0.get(w))
            .is_some_and(|w| w >> (i % 64) & 1 == 1)
    }

    /// Insert `i`; returns whether it was absent before. Out-of-range numbers are ignored.
    fn insert(&mut self, i: u64) -> bool {
        let Some(w) = usize::try_from(i / 64).ok().and_then(|w| self.0.get_mut(w)) else {
            return false;
        };
        let was = *w >> (i % 64) & 1 == 1;
        *w |= 1 << (i % 64);
        !was
    }
}

/// The text of a corruption error without the "corrupt ASIF image:" prefix.
fn message(e: Error) -> String {
    match e {
        Error::Corrupt(m) => m,
        other => other.to_string(),
    }
}

struct Checker<'a, S: Storage> {
    image: &'a Image<S>,
    geom: &'a Geometry,
    file_len: u64,
    /// Chunks of the active structure that are referenced.
    referenced: Bits,
    /// Table chunks of the inactive directory.
    inactive: Bits,
    /// Logical chunks: `ceil(size / chunk_size)`.
    logical_chunks: u64,
    report: Report,
    omitted: bool,
}

impl<'a, S: Storage> Checker<'a, S> {
    fn problem(&mut self, msg: impl Display) {
        if self.report.problems.len() < MAX_PROBLEMS {
            self.report.problems.push(msg.to_string());
        } else {
            self.omitted = true;
        }
    }

    /// Record a corruption error as a problem; I/O and other errors abort the check.
    fn absorb(&mut self, e: Error) -> Result<(), Error> {
        match e {
            Error::Corrupt(m) => {
                self.problem(m);
                Ok(())
            }
            other => Err(other),
        }
    }

    /// Validate a reference to physical chunk `p` made by `owner` and mark it referenced.
    /// Returns `true` if the reference is usable (inside the file and not seen before).
    /// Every repeated reference is a problem. Data and bitmap references (`!is_table`) may
    /// additionally not hit a table chunk of the inactive directory.
    fn claim(&mut self, p: u64, is_table: bool, owner: impl Display + Copy) -> bool {
        if let Err(e) = check_chunk_start(p, self.geom, self.file_len, owner) {
            self.problem(message(e));
            return false;
        }
        if !self.referenced.insert(p) {
            self.problem(format_args!(
                "{owner}: chunk {p} is referenced more than once"
            ));
            return false;
        }
        if !is_table && self.inactive.get(p) {
            self.problem(format_args!(
                "{owner}: chunk {p} is a table of the inactive directory"
            ));
        }
        true
    }

    fn finish(mut self) -> Report {
        if self.omitted {
            self.report.problems.push("further problems omitted".into());
        }
        self.report
    }

    /// Remember the table chunks of the inactive directory. Its entries are stale data: bad
    /// ones are ignored.
    fn scan_inactive(&mut self, offset: u64, count: usize) -> Result<(), Error> {
        let raw = match read_raw_u64s(
            &self.image.storage,
            offset,
            count + 1,
            self.file_len,
            "inactive directory",
        ) {
            Ok(v) => v,
            Err(e) => return self.absorb(e),
        };
        for &entry in &raw[1..] {
            if let Ok(Some(p)) = decode_ref(entry, "")
                && check_chunk_start(p, self.geom, self.file_len, "").is_ok()
            {
                self.inactive.insert(p);
            }
        }
        Ok(())
    }

    /// Count the logical chunks of an absent table as never written.
    fn count_absent(&mut self, table: u64) {
        let first = table.saturating_mul(self.geom.chunks_per_table);
        if first < self.logical_chunks {
            let n = (self.logical_chunks - first).min(self.geom.chunks_per_table);
            self.report.uninitialized += n;
        }
    }

    fn scan_table(&mut self, t: usize, phys: u64) -> Result<(), Error> {
        let geom = self.geom;
        let storage = &self.image.storage;
        let entries = match read_raw_table(storage, geom, phys, self.file_len) {
            Ok(v) => v,
            Err(e) => return self.absorb(with_context(e, format_args!("table {t}"))),
        };
        self.check_table_tail(t, phys, entries.len())?;
        let n = usize::try_from(geom.group_chunks)
            .map_err(|_| Error::Corrupt("group size overflow".into()))?;
        let table_base = (t as u64).saturating_mul(geom.chunks_per_table);
        for (g, group) in entries.chunks_exact(n + 1).enumerate() {
            let group_base =
                table_base.saturating_add((g as u64).saturating_mul(geom.group_chunks));
            self.scan_group(t, g, group_base, group)?;
        }
        Ok(())
    }

    /// The bytes of the table chunk after the last group must be zero. Bytes past the end of
    /// the file are not judged (a table at the very end of the file may be cut short).
    fn check_table_tail(&mut self, t: usize, phys: u64, entry_count: usize) -> Result<(), Error> {
        let start = phys.saturating_mul(self.geom.chunk_size) + 8 * entry_count as u64;
        let end =
            (phys.saturating_mul(self.geom.chunk_size) + self.geom.chunk_size).min(self.file_len);
        if end <= start {
            return Ok(());
        }
        let mut tail = vec![0u8; (end - start) as usize];
        self.image.storage.read_exact_at(&mut tail, start)?;
        if tail.iter().any(|&b| b != 0) {
            self.problem(format_args!(
                "table {t}: non-zero bytes after the last group"
            ));
        }
        Ok(())
    }

    fn scan_group(
        &mut self,
        t: usize,
        g: usize,
        group_base: u64,
        group: &[u64],
    ) -> Result<(), Error> {
        let (data, bitmap) = group.split_at(group.len() - 1);
        let mut needs_bitmap = false;
        // (index in group, physical chunk) of partial chunks to judge once the bitmap is known.
        let mut partials: Vec<(usize, u64)> = vec![];
        for (k, &raw) in data.iter().enumerate() {
            // `format_args!` is lazy: nothing is allocated unless a problem is recorded.
            let ctx = format_args!("table {t} group {g} entry {k}");
            let logical = group_base + (k as u64) < self.logical_chunks;
            let state = match ChunkState::decode(raw) {
                Ok(s) => s,
                Err(e) => {
                    self.problem(message(with_context(e, ctx)));
                    continue;
                }
            };
            match state {
                ChunkState::Uninitialized => self.report.uninitialized += u64::from(logical),
                ChunkState::Unmapped => self.report.unmapped += u64::from(logical),
                ChunkState::Full(p) => {
                    self.report.full += u64::from(logical);
                    if self.claim(p, false, ctx)
                        && !self.backed_by_file(p, self.required_len(group_base + k as u64))
                    {
                        self.problem(format_args!(
                            "{ctx}: full chunk {p} is truncated by end of file"
                        ));
                    }
                }
                ChunkState::Partial(p) => {
                    self.report.partial += u64::from(logical);
                    needs_bitmap = true;
                    if self.claim(p, false, ctx) {
                        partials.push((k, p));
                    }
                }
            }
        }
        let ctx = format_args!("table {t} group {g} bitmap");
        let bitmap = match decode_ref(bitmap[0], ctx) {
            Err(e) => {
                self.problem(message(e));
                None
            }
            Ok(Some(b)) => self.claim(b, false, ctx).then_some(b),
            Ok(None) => {
                if needs_bitmap {
                    self.problem(format_args!(
                        "{ctx}: missing although a partial chunk needs it"
                    ));
                }
                None
            }
        };
        if let Some(b) = bitmap {
            for (k, p) in partials {
                let ctx = format_args!("table {t} group {g} entry {k}");
                self.judge_partial(ctx, group_base + k as u64, k, p, b)?;
            }
        }
        Ok(())
    }

    /// Number of bytes of logical chunk `chunk` that must be backed by the file: all of them,
    /// except in the last logical chunk, whose tail beyond the logical size is never read.
    fn required_len(&self, chunk: u64) -> u64 {
        let cs = self.geom.chunk_size;
        if chunk < self.logical_chunks {
            cs.min(self.geom.size - chunk * cs) // chunk * cs < size here
        } else {
            cs
        }
    }

    /// Whether the first `len` bytes of physical chunk `p` lie inside the file.
    fn backed_by_file(&self, p: u64, len: u64) -> bool {
        p.checked_mul(self.geom.chunk_size)
            .and_then(|s| s.checked_add(len))
            .is_some_and(|end| end <= self.file_len)
    }

    /// Judge the bitmap slice of the claimed partial chunk `chunk` (entry `k` of its group,
    /// data at physical chunk `p`, bitmap at physical chunk `b`), wherever the chunk is. The
    /// whole slice must lie inside the file and may not contain state 3; allocated sectors
    /// must be backed by the file, except those in the tail of the last logical chunk beyond
    /// the logical size.
    fn judge_partial(
        &mut self,
        ctx: impl Display + Copy,
        chunk: u64,
        k: usize,
        p: u64,
        b: u64,
    ) -> Result<(), Error> {
        let geom = self.geom;
        let (cs, block) = (geom.chunk_size, geom.block_size);
        let sectors = cs / block;
        let required = self.required_len(chunk);
        let bytes = sectors.div_ceil(4);
        let start = b * cs + k as u64 * (cs / geom.group_chunks);
        if start + bytes > self.file_len {
            self.problem(format_args!("{ctx}: bitmap lies beyond end of file"));
            return Ok(());
        }
        let mut bits = vec![0u8; bytes as usize];
        self.image.storage.read_exact_at(&mut bits, start)?;
        let (mut state3, mut beyond) = (None, None);
        for s in 0..sectors {
            match sector_state(bits[(s / 4) as usize], (s % 4) as u8) {
                3 => state3 = state3.or(Some(s)),
                1 if s * block < required && !self.backed_by_file(p, (s + 1) * block) => {
                    beyond = beyond.or(Some(s));
                }
                _ => {}
            }
        }
        if let Some(s) = state3 {
            self.problem(format_args!("{ctx}: bitmap state 3 at sector {s}"));
        }
        if let Some(s) = beyond {
            self.problem(format_args!(
                "{ctx}: sector {s} is allocated but lies beyond end of file"
            ));
        }
        Ok(())
    }
}

impl<S: Storage> Image<S> {
    /// Check the whole structure of the image and return what was found.
    ///
    /// Problems in the image are reported in [`Report::problems`]; `Err` is returned only when
    /// the storage cannot be read. Counters cover logical chunks only; the structure of all
    /// tables of the active directory is validated, including the metadata area beyond the
    /// logical size. The content of the metadata chunk is not parsed.
    ///
    /// The check looks at the file. Changes that were not [flushed](Image::flush) yet are not
    /// part of it; chunks allocated for them are listed as unreferenced. After a failed flush
    /// the check sees what that flush has written, whether or not it is durable.
    pub fn check(&self) -> Result<Report, Error> {
        // Held to the end, so that no flush changes the structure during the scan.
        let state = self.state.read().map_err(poisoned)?;
        let file_len = self.storage.len()?;
        let geom = &self.geometry;
        let (active, directory) = (state.active, state.pending.flushed_directory(&state));
        let file_chunks = file_len.div_ceil(geom.chunk_size);
        let nbits = usize::try_from(file_chunks)
            .map_err(|_| Error::Corrupt("file has too many chunks".into()))?;
        let mut c = Checker {
            image: self,
            geom,
            file_len,
            referenced: Bits::new(nbits),
            inactive: Bits::new(nbits),
            logical_chunks: geom.size.div_ceil(geom.chunk_size),
            report: Report::default(),
            omitted: false,
        };

        c.scan_inactive(self.header.directory_offsets[1 - active], directory.len())?;

        // Claim all table chunks first, then scan every distinct table once.
        let mut tables = vec![];
        for (t, &raw) in directory.iter().enumerate() {
            let ctx = format_args!("directory entry {t}");
            match decode_ref(raw, ctx) {
                Err(e) => c.problem(message(e)),
                Ok(None) => c.count_absent(t as u64),
                Ok(Some(p)) => {
                    if c.claim(p, true, ctx) {
                        tables.push((t, p));
                    }
                }
            }
        }
        for (t, p) in tables {
            c.scan_table(t, p)?;
        }

        c.report.unreferenced = (1..file_chunks)
            .filter(|&n| !c.referenced.get(n) && !c.inactive.get(n))
            .collect();
        Ok(c.finish())
    }
}
