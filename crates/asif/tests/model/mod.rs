//! Random sequences of writes, discards and saves against a model, and the ordering rules of
//! saving, shared by `write.rs` and `variants.rs`.
#![allow(dead_code)] // each test file uses a different subset

use std::collections::BTreeMap;

use asif::{Error, Geometry, Image, Storage};
use proptest::prelude::*;

use crate::common::*;

pub const ENOSPC: i32 = 28;

pub fn writable_bytes(bytes: Vec<u8>) -> (SimStorage, Image<SimStorage>) {
    let rec = SimStorage::new(bytes);
    let img = Image::from_storage_writable(rec.clone()).unwrap();
    (rec, img)
}

pub fn read<S: Storage>(img: &Image<S>, off: u64, len: usize) -> Vec<u8> {
    let mut buf = vec![0xCC; len];
    let n = img.read_at(&mut buf, off).unwrap();
    buf.truncate(n);
    buf
}

pub fn read_all<S: Storage>(img: &Image<S>) -> Vec<u8> {
    read(img, 0, img.size() as usize)
}

pub fn assert_same(got: &[u8], want: &[u8], what: &str) {
    assert_eq!(got.len(), want.len(), "{what}: length");
    if let Some(i) = (0..got.len()).find(|&i| got[i] != want[i]) {
        panic!(
            "{what}: first difference at {i}: {:#x} instead of {:#x}",
            got[i], want[i]
        );
    }
}

pub fn is_io(r: Result<(), Error>, errno: i32) {
    match r {
        Err(Error::Io(e)) => assert_eq!(e.raw_os_error(), Some(errno), "{e}"),
        other => panic!("expected errno {errno}, got {other:?}"),
    }
}

pub fn u64_at(bytes: &[u8], off: usize) -> u64 {
    u64::from_be_bytes(bytes[off..off + 8].try_into().unwrap())
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Region {
    Data,
    /// Tables and bitmaps.
    Meta,
    DirectoryBody,
    DirectoryHead,
    /// A sector of the inactive directory that gets the entries of the active one.
    Repair,
}

/// Replay `ops` on `before` and assert every ordering rule of `flush`:
/// - tables and bitmaps are only written when all data and length changes are synced;
/// - directory sectors 1.. only when tables and bitmaps are synced too;
/// - directory sector 0 only when everything is synced, and a sync follows immediately;
/// - holes only when everything is synced, and only in chunks nothing references;
/// - exempt from the last two: sectors of the inactive directory that only copy entries of the
///   active one and keep the version, but no table is written before they are synced;
/// - the header and the active directory are never written;
/// - metadata is written in whole aligned 512-byte sectors, one per call.
pub fn assert_order(before: &[u8], ops: &[Op]) {
    let mut file = before.to_vec();
    let geom = Image::from_storage(MemStorage::new(file.clone()))
        .unwrap()
        .geometry()
        .clone();
    let cs = geom.chunk_size;
    // Metadata chunks never move, so the final file names all that ever existed.
    let mut end = before.to_vec();
    ops.iter().for_each(|o| o.apply(&mut end));
    let meta = metadata_chunks(&end, &geom);
    let dirs = [u64_at(&file, 0x10), u64_at(&file, 0x18)];
    let dir_len = (8 * (geom.table_count + 1)).next_multiple_of(512);

    let mut unsynced: Vec<Region> = vec![];
    for (i, op) in ops.iter().enumerate() {
        match op {
            Op::Sync => unsynced.clear(),
            Op::SetLen(_) => unsynced.push(Region::Data),
            Op::Punch { off, len } => {
                assert!(unsynced.is_empty(), "op {i}: hole before the final sync");
                let image = Image::from_storage(MemStorage::new(file.clone())).unwrap();
                let free = image.check().unwrap().unreferenced;
                assert_eq!(off % cs, 0);
                assert!(*len <= cs && free.contains(&(off / cs)), "op {i}: hole");
            }
            Op::Write { off, data } => {
                let len = data.len() as u64;
                let active =
                    usize::from(u64_at(&file, dirs[1] as usize) > u64_at(&file, dirs[0] as usize));
                let region = if off / cs == 0 {
                    let d = dirs[1 - active];
                    assert!(
                        *off >= d && off + len <= d + dir_len,
                        "op {i}: write to {off} hits the header or the active directory"
                    );
                    let same_as = |dir: u64, skip: usize| {
                        let at = (dir + off - d) as usize;
                        file[at + skip..at + data.len()] == data[skip..]
                    };
                    let skip = if *off == d { 8 } else { 0 };
                    if same_as(dirs[active], skip) && data[..skip] == file[d as usize..][..skip] {
                        Region::Repair
                    } else if *off == d {
                        Region::DirectoryHead
                    } else {
                        Region::DirectoryBody
                    }
                } else if meta.contains(&(off / cs)) {
                    Region::Meta
                } else {
                    Region::Data
                };
                if region != Region::Data {
                    assert_eq!((off % 512, len), (0, 512), "op {i}: metadata sector");
                    let harmless =
                        |u| u == region || (u == Region::Repair && region == Region::DirectoryBody);
                    assert!(
                        region == Region::Repair || unsynced.iter().all(|&u| harmless(u)),
                        "op {i}: {region:?} written before {unsynced:?} was synced"
                    );
                }
                if region == Region::DirectoryHead {
                    assert!(unsynced.is_empty(), "op {i}: directory head too early");
                    assert_eq!(ops.get(i + 1), Some(&Op::Sync), "op {i}: head not synced");
                }
                unsynced.push(region);
            }
        }
        op.apply(&mut file);
    }
}

/// All table and bitmap chunks the active directory of `file` refers to.
pub fn metadata_chunks(file: &[u8], geom: &Geometry) -> Vec<u64> {
    let cs = geom.chunk_size as usize;
    let dirs = [u64_at(file, 0x10) as usize, u64_at(file, 0x18) as usize];
    let dir = dirs[usize::from(u64_at(file, dirs[1]) > u64_at(file, dirs[0]))];
    let mut found = vec![];
    for t in 0..geom.table_count as usize {
        let table = u64_at(file, dir + 8 + 8 * t);
        if table == 0 {
            continue;
        }
        found.push(table);
        for g in 1..=geom.groups_per_table as usize {
            let index = g * (geom.group_chunks as usize + 1) - 1;
            found.push(u64_at(file, table as usize * cs + 8 * index));
        }
    }
    found.retain(|&c| c != 0);
    found
}

pub const EDQUOT: i32 = 122;

pub const EFBIG: i32 = 27;

/// Whether `op` is the write that makes the inactive directory copy of `img` the active one.
pub fn is_switch(op: &Op, bytes: &[u8]) -> bool {
    let dirs = [u64_at(bytes, 0x10), u64_at(bytes, 0x18)];
    let versions = dirs.map(|d| u64_at(bytes, d as usize));
    matches!(op, Op::Write { off, data } if dirs.contains(off) && data.len() >= 8
        && u64_at(data, 0) == versions[0].max(versions[1]).wrapping_add(1))
}

/// Flush while the `n`th call that is neither a sync nor the switch of the directory finds no
/// room, `written` bytes of it still arriving. Returns whether the flush was complete, because
/// it had fewer such calls or only punching a hole failed.
pub fn flush_without_room(
    rec: &SimStorage,
    img: &Image<SimStorage>,
    n: usize,
    written: usize,
) -> bool {
    let bytes = rec.bytes();
    let mut seen = 0;
    rec.fail_if(move |op| {
        if *op == Op::Sync || is_switch(op, &bytes) {
            return None;
        }
        seen += 1;
        let errno = [ENOSPC, EDQUOT, EFBIG][n % 3];
        (seen == n + 1).then_some(Fault { errno, written })
    });
    let result = img.flush();
    rec.heal();
    if result.is_err() {
        is_io(result, [ENOSPC, EDQUOT, EFBIG][n % 3]);
        assert!(img.is_dirty());
        return false;
    }
    true
}

/// Logical content by chunk; missing chunks are zero.
pub struct Model {
    pub cs: u64,
    pub size: u64,
    pub chunks: BTreeMap<u64, Vec<u8>>,
}

impl Model {
    pub fn write(&mut self, off: u64, data: &[u8]) {
        for (i, &b) in data.iter().enumerate() {
            let pos = off + i as u64;
            let chunk = self.chunks.entry(pos / self.cs);
            chunk.or_insert_with(|| vec![0; self.cs as usize])[(pos % self.cs) as usize] = b;
        }
    }

    /// The content of `len` bytes at `off`, cut at the end of the image.
    pub fn bytes(&self, off: u64, len: u64) -> Vec<u8> {
        let end = (off + len).min(self.size);
        (off.min(end)..end)
            .map(|pos| {
                self.chunks
                    .get(&(pos / self.cs))
                    .map_or(0, |c| c[(pos % self.cs) as usize])
            })
            .collect()
    }

    pub fn compare<S: Storage>(&self, img: &Image<S>, what: &str) {
        for (&c, want) in &self.chunks {
            let start = c * self.cs;
            let len = (self.size - start).min(self.cs) as usize;
            let got = read(img, start, self.cs as usize);
            assert_same(&got, &want[..len], &format!("{what}, chunk {c}"));
        }
        assert!(read(img, self.size, 10).is_empty());
    }
}

#[derive(Clone, Debug)]
pub enum Step {
    /// Anchor chunk, offset and length in 1/1000 of a chunk, alignment, seed.
    Write(usize, u64, u64, Align, u64),
    Discard(usize, u64, u64, Align),
    Flush,
    /// Flush that finds no room at the given call, with this many bytes still written.
    Full(usize, usize),
    Reopen,
}

#[derive(Clone, Copy, Debug)]
pub enum Align {
    Byte,
    Sector,
    Chunk,
}

#[derive(Clone, Debug)]
pub struct Setup {
    pub cs: u64,
    pub block: u64,
    /// Whole chunks before the last one, and the sectors in the last one (0: none).
    pub chunks: u64,
    pub tail_sectors: u64,
    pub tables: u64,
    /// Entries of the inactive directory beyond the end of the file: table, distance.
    pub stale: Vec<(usize, u64)>,
}

impl Setup {
    pub fn size(&self) -> u64 {
        self.chunks * self.cs + self.tail_sectors * self.block
    }

    /// Chunks to work on: around the start, group and table borders, and the end.
    pub fn anchors(&self) -> Vec<u64> {
        let n = 4 * self.block;
        let per_table = self.cs / (8 * (n + 1)) * n;
        let last = self.size().div_ceil(self.cs) - 1;
        let mut v = vec![0, 1, 2, n - 1, n, per_table - 1, per_table, last];
        v.push(last.saturating_sub(1));
        v.retain(|&c| c <= last);
        v.sort_unstable();
        v.dedup();
        v
    }

    pub fn range(&self, anchor: usize, off: u64, len: u64, align: Align) -> (u64, u64) {
        let anchors = self.anchors();
        let base = anchors[anchor % anchors.len()] * self.cs;
        let unit = match align {
            Align::Byte => 1,
            Align::Sector => self.block,
            Align::Chunk => self.cs,
        };
        let off = (base + off * self.cs / 1000) / unit * unit;
        let off = off.min(self.size() - 1);
        let len = (len * self.cs / 1000).max(1).next_multiple_of(unit);
        (off, len.min(self.size() - off))
    }
}

/// Initial state per anchor: 0..=3 as on disk, and 4 = status 0 with a stale bitmap slice.
pub fn build(setup: &Setup, kinds: &[u8], truncate: bool, seed: u64) -> (Vec<u8>, Model) {
    let space = setup.tables * {
        let n = 4 * setup.block;
        setup.cs / (8 * (n + 1)) * n * setup.cs
    };
    let mut b = ImageBuilder::with_geometry(setup.cs, setup.block)
        .dir_versions(8, 7)
        .max_sectors(space / setup.block)
        .size_sectors(setup.size() / setup.block);
    let mut model = Model {
        cs: setup.cs,
        size: setup.size(),
        chunks: BTreeMap::new(),
    };
    let sectors = (setup.cs / setup.block) as usize;
    let mut keep = None;
    for (i, &c) in setup.anchors().iter().enumerate() {
        let seed = seed ^ (i as u64) << 32;
        let logical = (setup.size() - c * setup.cs).min(setup.cs) as usize;
        model.chunks.insert(c, vec![0; setup.cs as usize]);
        match kinds[i % kinds.len()] {
            0 => {}
            1 => {
                let data = pseudo_random(seed, setup.cs as usize);
                b = b.full(c, &data);
                model.write(c * setup.cs, &data[..logical]);
                keep = Some(logical);
            }
            2 => {
                b = b.unmapped(c);
                keep = None; // the last chunk of the file may now be a table
            }
            3 => {
                let mut states: Vec<u8> =
                    pseudo_random(seed, sectors).iter().map(|b| b % 3).collect();
                if truncate {
                    states[sectors / 2..].fill(0);
                }
                b = b.partial(c, &vec![0xEE; setup.cs as usize], &states);
                let block = setup.block as usize;
                let used = logical / block;
                for s in (0..used).filter(|&s| states[s] == 1) {
                    model.write(c * setup.cs + (s * block) as u64, &vec![0xEE; block]);
                }
                let end = states[..used].iter().rposition(|&s| s == 1);
                keep = Some(end.map_or(1, |s| (s + 1) * block));
            }
            _ => {
                let slice = pseudo_random(seed, sectors.div_ceil(4));
                b = b.set_bitmap(c, &slice);
                keep = None;
            }
        }
    }
    if let (true, Some(keep)) = (truncate, keep) {
        b = b.truncate_last_chunk(keep as u64);
    }
    for &(table, ahead) in &setup.stale {
        let value = b.chunk_count() + ahead;
        b = b.raw_dir_entry(1, table % setup.tables as usize, value);
    }
    (b.build(), model)
}

pub fn stale() -> impl Strategy<Value = Vec<(usize, u64)>> {
    prop::collection::vec((0usize..3, 0u64..6), 0..3)
}

pub fn run_random(setup: &Setup, kinds: &[u8], truncate: bool, seed: u64, steps: &[Step]) {
    let (bytes, mut model) = build(setup, kinds, truncate, seed);
    let (mut rec, mut img) = writable_bytes(bytes);
    let mut opened = rec.bytes();
    // A retry first completes the interrupted write, which `assert_order` does not know. The
    // crash tests cover that.
    let mut retried = false;
    for step in steps {
        match step {
            Step::Write(a, off, len, align, seed) => {
                let (off, len) = setup.range(*a, *off, *len, *align);
                let data = pseudo_random(*seed, len as usize);
                img.write_at(&data, off).unwrap();
                model.write(off, &data);
            }
            Step::Discard(a, off, len, align) => {
                let (off, len) = setup.range(*a, *off, *len, *align);
                img.discard(off, len).unwrap();
                model.write(off, &vec![0; len as usize]);
            }
            Step::Flush => img.flush().unwrap(),
            Step::Full(n, written) => retried |= !flush_without_room(&rec, &img, *n, *written),
            Step::Reopen => {
                img.flush().unwrap();
                if !retried {
                    assert_order(&opened, &rec.ops());
                }
                retried = false;
                (rec, img) = writable_bytes(rec.bytes());
                opened = rec.bytes();
            }
        }
        model.compare(&img, "live");
    }
    img.flush().unwrap();
    assert!(!img.is_dirty());
    if !retried {
        assert_order(&opened, &rec.ops());
    }
    let img = Image::from_storage(MemStorage::new(rec.bytes())).unwrap();
    assert_eq!(img.check().unwrap().problems, [""; 0]);
    model.compare(&img, "reopened");
}

pub fn step() -> impl Strategy<Value = Step> {
    let align = prop_oneof![
        3 => Just(Align::Byte),
        2 => Just(Align::Sector),
        2 => Just(Align::Chunk),
    ];
    let place = (0usize..9, 0u64..1000, 0u64..2200, align);
    prop_oneof![
        5 => (place.clone(), any::<u64>())
            .prop_map(|((a, o, l, al), s)| Step::Write(a, o, l, al, s)),
        3 => place.prop_map(|(a, o, l, al)| Step::Discard(a, o, l, al)),
        2 => Just(Step::Flush),
        2 => (0usize..8, prop_oneof![Just(0usize), 1usize..512])
            .prop_map(|(n, written)| Step::Full(n, written)),
        1 => Just(Step::Reopen),
    ]
}

/// Sizes that end at a chunk border, after one sector, or anywhere in the last chunk.
pub fn tail_sectors(per_chunk: u64) -> impl Strategy<Value = u64> {
    prop_oneof![Just(0), Just(1), 1..per_chunk]
}

pub fn kinds_strategy() -> impl Strategy<Value = Vec<u8>> {
    prop::collection::vec(0u8..5, 9)
}
