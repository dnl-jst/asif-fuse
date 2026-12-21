mod common;

use std::collections::BTreeMap;
use std::fs::File;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier};

use asif::{ChunkState, Error, Geometry, Image, Storage, sector_state};
use common::*;
use proptest::prelude::*;

const CS: usize = 32768;
const CS64: u64 = CS as u64;
const SECTORS: u64 = CS64 / 512;
const EIO: i32 = 5;
const ENOSPC: i32 = 28;

// ---- helpers ----

/// A builder whose directory copies have different versions, as writing requires. Copy 1 is
/// active. Default size: 8 chunks of 32 KiB; default address space: two tables.
fn builder() -> ImageBuilder {
    ImageBuilder::new().dir_versions(4, 5)
}

fn writable(b: ImageBuilder) -> (Recorder, Image<Recorder>) {
    writable_bytes(b.build())
}

fn writable_bytes(bytes: Vec<u8>) -> (Recorder, Image<Recorder>) {
    let rec = Recorder::new(bytes);
    let img = Image::from_storage_writable(rec.clone()).unwrap();
    (rec, img)
}

fn refused(b: ImageBuilder) -> Error {
    match Image::from_storage_writable(b.build_storage()) {
        Ok(_) => panic!("image was accepted for writing"),
        Err(e) => e,
    }
}

fn read<S: Storage>(img: &Image<S>, off: u64, len: usize) -> Vec<u8> {
    let mut buf = vec![0xCC; len];
    let n = img.read_at(&mut buf, off).unwrap();
    buf.truncate(n);
    buf
}

fn read_all<S: Storage>(img: &Image<S>) -> Vec<u8> {
    read(img, 0, img.size() as usize)
}

fn assert_same(got: &[u8], want: &[u8], what: &str) {
    assert_eq!(got.len(), want.len(), "{what}: length");
    if let Some(i) = (0..got.len()).find(|&i| got[i] != want[i]) {
        panic!(
            "{what}: first difference at {i}: {:#x} instead of {:#x}",
            got[i], want[i]
        );
    }
}

/// Open the stored bytes afresh and require a clean structure and the given content.
fn reopen(rec: &Recorder, want: &[u8]) -> Image<MemStorage> {
    let img = Image::from_storage(MemStorage::new(rec.bytes())).unwrap();
    assert_eq!(img.check().unwrap().problems, [""; 0]);
    assert_same(&read_all(&img), want, "reopened image");
    img
}

fn is_io(r: Result<(), Error>, errno: i32) {
    match r {
        Err(Error::Io(e)) => assert_eq!(e.raw_os_error(), Some(errno), "{e}"),
        other => panic!("expected errno {errno}, got {other:?}"),
    }
}

fn u64_at(bytes: &[u8], off: usize) -> u64 {
    u64::from_be_bytes(bytes[off..off + 8].try_into().unwrap())
}

fn put_u64(bytes: &mut [u8], off: usize, v: u64) {
    bytes[off..off + 8].copy_from_slice(&v.to_be_bytes());
}

fn phys<S: Storage>(img: &Image<S>, chunk: u64) -> u64 {
    match img.chunk_state(chunk).unwrap() {
        ChunkState::Full(p) | ChunkState::Partial(p) => p,
        other => panic!("chunk {chunk} is {other:?}"),
    }
}

/// Physical chunk `p` of the stored file; bytes past its end are missing.
fn physical(rec: &Recorder, p: u64) -> Vec<u8> {
    let bytes = rec.bytes();
    let start = (p as usize * CS).min(bytes.len());
    bytes[start..(start + CS).min(bytes.len())].to_vec()
}

/// Sector states of `chunk` in the stored bitmap of 32 KiB images (one group per table).
fn stored_states(rec: &Recorder, table_chunk: u64, chunk: u64) -> Vec<u8> {
    let bytes = rec.bytes();
    let bitmap = u64_at(&bytes, table_chunk as usize * CS + 2048 * 8) as usize;
    assert_ne!(bitmap, 0, "no bitmap chunk");
    let start = bitmap * CS + (chunk % 2048) as usize * 16;
    let slice = &bytes[start..start + 16];
    (0..64)
        .map(|s| sector_state(slice[s / 4], (s % 4) as u8))
        .collect()
}

/// No physical chunk contains 0xEE any more. Only what lies beyond the logical end of the
/// short last chunk of 10 sectors may.
fn assert_no_stale_bytes(rec: &Recorder) {
    for (p, chunk) in rec.bytes().chunks(CS).enumerate() {
        assert!(!chunk[..5120].contains(&0xEE), "stale bytes in chunk {p}");
    }
}

fn kinds(ops: &[Op]) -> String {
    ops.iter()
        .map(|o| match o {
            Op::Write { .. } => 'w',
            Op::SetLen(_) => 'l',
            Op::Sync => 'S',
            Op::Punch { .. } => 'p',
        })
        .collect()
}

// ---- the ordering rules, asserted on a recorded log ----

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum Region {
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
fn assert_order(before: &[u8], ops: &[Op]) {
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
fn metadata_chunks(file: &[u8], geom: &Geometry) -> Vec<u64> {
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

// ---- every state ----

fn four_states() -> (ImageBuilder, Vec<u8>) {
    let old = pseudo_random(1, CS);
    let partial = pseudo_random(2, CS);
    let states: Vec<u8> = (0..64).map(|s| [1, 0, 2, 1][s % 4]).collect();
    let mut model = vec![0; 8 * CS];
    model[CS..2 * CS].copy_from_slice(&old);
    for s in (0..64).filter(|&s| states[s] == 1) {
        let r = s * 512..(s + 1) * 512;
        model[3 * CS..][r.clone()].copy_from_slice(&partial[r]);
    }
    let b = builder()
        .full(1, &old)
        .unmapped(2)
        .partial(3, &partial, &states);
    (b, model)
}

#[test]
fn write_to_each_state() {
    for (in_chunk, len) in [(0, CS), (0, 512), (1000, 5000), (CS - 7, 7), (511, 2)] {
        let (b, mut model) = four_states();
        let (rec, img) = writable(b);
        let (full, partial) = (phys(&img, 1), phys(&img, 3));
        for chunk in 0..4 {
            let data = pseudo_random(10 + chunk as u64, len);
            let off = chunk * CS + in_chunk;
            img.write_at(&data, off as u64).unwrap();
            model[off..off + len].copy_from_slice(&data);
        }
        assert_same(&read_all(&img), &model, "before flush");
        img.flush().unwrap();
        assert_same(&read_all(&img), &model, "after flush");
        let img = reopen(&rec, &model);
        for chunk in 0..4 {
            assert!(matches!(
                img.chunk_state(chunk).unwrap(),
                ChunkState::Full(_)
            ));
        }
        // Allocated chunks are written in place.
        assert_eq!((phys(&img, 1), phys(&img, 3)), (full, partial));
        assert_eq!(img.chunk_state(4).unwrap(), ChunkState::Uninitialized);
    }
}

#[test]
fn write_across_all_states_at_once() {
    let (b, mut model) = four_states();
    let (rec, img) = writable(b);
    let data = pseudo_random(5, 4 * CS);
    img.write_at(&data, 700).unwrap();
    model[700..700 + 4 * CS].copy_from_slice(&data);
    assert_same(&read_all(&img), &model, "before flush");
    img.flush().unwrap();
    reopen(&rec, &model);
}

#[test]
fn partial_to_full_hides_stale() {
    let states: Vec<u8> = (0..64).map(|s| [0, 1, 2][s % 3]).collect();
    let b = builder().partial(0, &[0xEE; CS], &states);
    let (rec, img) = writable(b);
    let p = phys(&img, 0);
    img.write_at(&[7; 100], 50).unwrap();
    let mut model = vec![0; 8 * CS];
    for s in (0..64).filter(|s| s % 3 == 1) {
        model[s * 512..(s + 1) * 512].fill(0xEE);
    }
    model[50..150].fill(7);
    assert_same(&read_all(&img), &model, "before flush");
    img.flush().unwrap();
    let img = reopen(&rec, &model);
    assert_eq!(img.chunk_state(0).unwrap(), ChunkState::Full(p));
    // The physical chunk itself no longer holds stale bytes either.
    assert_same(&physical(&rec, p), &model[..CS], "physical chunk");
    // The bitmap is not touched by the conversion.
    assert_eq!(stored_states(&rec, 1, 0), states);
}

#[test]
fn partial_to_full_extends_a_truncated_chunk() {
    // The file ends after sector 9 of the partial chunk; the rest is state 0.
    let b = builder()
        .partial(0, &[0xEE; CS], &[1; 10])
        .truncate_last_chunk(5120);
    let (rec, img) = writable(b);
    let p = phys(&img, 0);
    img.write_at(&[3; 10], 20_000).unwrap();
    img.flush().unwrap();
    let mut model = vec![0; 8 * CS];
    model[..5120].fill(0xEE);
    model[20_000..20_010].fill(3);
    let img = reopen(&rec, &model);
    assert_eq!(img.chunk_state(0).unwrap(), ChunkState::Full(p));
    assert_eq!(rec.bytes().len(), (p as usize + 1) * CS);
}

#[test]
fn failed_conversion_leaves_the_chunk_partial() {
    let states: Vec<u8> = (0..64).map(|s| (s % 2) as u8).collect();
    let b = || builder().partial(0, &[0xEE; CS], &states);
    let mut model = vec![0; 8 * CS];
    for s in (0..64).filter(|s| s % 2 == 1) {
        model[s * 512..(s + 1) * 512].fill(0xEE);
    }
    let (rec, img) = writable(b());
    img.write_at(&[9; 2048], 0).unwrap();
    let steps = rec.op_count();
    assert!(steps > 32, "{steps}");
    for step in 0..steps {
        let (rec, img) = writable(b());
        rec.fail_nth(step, ENOSPC);
        is_io(img.write_at(&[9; 2048], 0), ENOSPC);
        assert!(matches!(
            img.chunk_state(0).unwrap(),
            ChunkState::Partial(_)
        ));
        assert_same(&read_all(&img), &model, "after the failure");
        rec.heal();
        img.write_at(&[9; 2048], 0).unwrap();
        let mut now = model.clone();
        now[..2048].fill(9);
        img.flush().unwrap();
        reopen(&rec, &now);
    }
}

#[test]
fn torn_data_of_a_failed_conversion_never_shows() {
    // The data write stores 700 bytes and then fails: sector 0 (state 0) now holds 0x99.
    let (rec, img) = writable(builder().partial(0, &[0xEE; CS], &[0, 0, 1]));
    rec.fail_if(|op| match op {
        Op::Write { data, .. } if data[0] == 0x99 => Some(Fault {
            errno: ENOSPC,
            written: 700,
        }),
        _ => None,
    });
    is_io(img.write_at(&[0x99; 1024], 0), ENOSPC);
    rec.heal();
    let mut model = vec![0; 8 * CS];
    model[1024..1536].fill(0xEE);
    assert_same(&read_all(&img), &model, "after the failure");
    img.write_at(&[1; 5], 5000).unwrap();
    model[5000..5005].fill(1);
    assert_same(&read_all(&img), &model, "after the next conversion");
    img.flush().unwrap();
    reopen(&rec, &model);
}

// ---- short last logical chunk ----

/// Size 2 chunks + 10 sectors, so chunk 2 is short.
const SHORT: u64 = 2 * SECTORS + 10;
const TAIL: usize = 2 * CS;

fn short(b: ImageBuilder) -> ImageBuilder {
    b.size_sectors(SHORT)
}

#[test]
fn short_last_chunk_stays_partial() {
    // Existing partial chunk: sectors 0 = data, 1 = stale, 2 = stale. Beyond the logical end the
    // states are arbitrary and stay as they are.
    let mut states = vec![1, 0, 2, 0, 0, 0, 0, 0, 0, 0, 2, 2, 1];
    let b = short(builder()).partial(2, &[0xEE; CS], &states);
    let (rec, img) = writable(b);
    let p = phys(&img, 2);
    // Ends inside sector 1 and starts inside sector 0.
    img.write_at(&[5; 300], (TAIL + 400) as u64).unwrap();
    let mut model = vec![0; SHORT as usize * 512];
    model[TAIL..TAIL + 512].fill(0xEE);
    model[TAIL + 400..TAIL + 700].fill(5);
    assert_same(&read_all(&img), &model, "before flush");
    img.flush().unwrap();
    let again = reopen(&rec, &model);
    assert_eq!(again.chunk_state(2).unwrap(), ChunkState::Partial(p));
    states[1] = 1;
    states.resize(64, 0);
    assert_eq!(stored_states(&rec, 1, 2), states);

    // All logical sectors written: still partial, as Apple does it.
    img.write_at(&[6; 5120], TAIL as u64).unwrap();
    model[TAIL..].fill(6);
    img.flush().unwrap();
    let again = reopen(&rec, &model);
    assert_eq!(again.chunk_state(2).unwrap(), ChunkState::Partial(p));
    states[..10].fill(1);
    assert_eq!(stored_states(&rec, 1, 2), states);
}

#[test]
fn partial_sector_writes_zero_the_rest_of_the_sector() {
    // Sector 1 is stale; a write strictly inside it, then one spanning 3 (tail) to 5 (head).
    let b = short(builder()).partial(2, &[0xEE; CS], &[0; 10]);
    let (rec, img) = writable(b);
    let mut model = vec![0; SHORT as usize * 512];
    for (off, len) in [(600, 10), (3 * 512 + 500, 12 + 512 + 3)] {
        img.write_at(&vec![4; len], (TAIL + off) as u64).unwrap();
        model[TAIL + off..TAIL + off + len].fill(4);
        assert_same(&read_all(&img), &model, "before flush");
    }
    img.flush().unwrap();
    reopen(&rec, &model);
    let mut want = vec![0; 64];
    [1, 3, 4, 5].iter().for_each(|&s: &usize| want[s] = 1);
    assert_eq!(stored_states(&rec, 1, 2), want);
}

#[test]
fn short_last_chunk_gets_a_bitmap_chunk() {
    for b in [short(builder()), short(builder()).unmapped(2)] {
        let (rec, img) = writable(b);
        img.write_at(&[8; 100], (TAIL + 5000) as u64).unwrap();
        let mut model = vec![0; SHORT as usize * 512];
        model[TAIL + 5000..TAIL + 5100].fill(8);
        assert_same(&read_all(&img), &model, "before flush");
        img.flush().unwrap();
        let img = reopen(&rec, &model);
        assert!(matches!(
            img.chunk_state(2).unwrap(),
            ChunkState::Partial(_)
        ));
        let mut want = vec![0; 64];
        want[9] = 1;
        assert_eq!(stored_states(&rec, 1, 2), want);
        assert_eq!(img.check().unwrap().unreferenced, [0; 0]);
    }
}

#[test]
fn stale_bitmap_slice_is_rewritten_not_merged() {
    // The group has a bitmap chunk whose slice for chunk 2 holds old states, even invalid ones.
    // The slices of the neighbours share its sector and must survive.
    for entry in [0, STATUS_UNMAPPED] {
        let b = short(builder())
            .partial(1, &[0xAA; CS], &[1, 2, 1])
            .set_bitmap(2, &[0xFF, 0x55, 0xAA, 0x55, 0xFF, 0xFF, 0, 0x55])
            .set_bitmap(3, &[0xE4; 16])
            .raw_entry(2, entry);
        let (rec, img) = writable(b);
        img.write_at(&[1; 512], (TAIL + 1024) as u64).unwrap();
        let mut model = vec![0; SHORT as usize * 512];
        model[CS..CS + 512].fill(0xAA);
        model[CS + 1024..CS + 1536].fill(0xAA);
        model[TAIL + 1024..TAIL + 1536].fill(1);
        assert_same(&read_all(&img), &model, "before flush");
        img.flush().unwrap();
        reopen(&rec, &model);
        let mut want = vec![0; 64];
        want[2] = 1;
        assert_eq!(stored_states(&rec, 1, 2), want);
        assert_eq!(stored_states(&rec, 1, 1)[..4], [1, 2, 1, 0]);
        assert_eq!(stored_states(&rec, 1, 3), [0, 1, 2, 3].repeat(16));
    }
}

#[test]
fn short_last_chunk_that_is_full_stays_full() {
    let b = short(builder())
        .full(2, &[0xEE; CS])
        .truncate_last_chunk(5120);
    let (rec, img) = writable(b);
    let p = phys(&img, 2);
    let len = rec.bytes().len();
    img.write_at(&[2; 700], (TAIL + 5120 - 700) as u64).unwrap();
    img.discard(TAIL as u64, 100).unwrap();
    img.flush().unwrap();
    let mut model = vec![0; SHORT as usize * 512];
    model[TAIL..].fill(0xEE);
    model[TAIL..TAIL + 100].fill(0);
    model[TAIL + 5120 - 700..].fill(2);
    let img = reopen(&rec, &model);
    assert_eq!(img.chunk_state(2).unwrap(), ChunkState::Full(p));
    assert_eq!(rec.bytes().len(), len);
}

#[test]
fn full_overwrite_of_a_truncated_tail_like_apple() {
    // The file ends with the logical size, in the middle of the last physical chunk.
    let b = short(builder())
        .partial(2, &[0xEE; CS], &[1, 1, 0, 0, 1, 1, 1, 1, 1, 1, 2, 2, 2])
        .truncate_last_chunk(5120);
    let (rec, img) = writable(b);
    let len = rec.bytes().len();
    let data = pseudo_random(3, 5120);
    img.write_at(&data, TAIL as u64).unwrap();
    img.flush().unwrap();
    let mut model = vec![0; TAIL];
    model.extend(&data);
    reopen(&rec, &model);
    assert_eq!(rec.bytes().len(), len, "payload size is unchanged");
    let mut want = vec![1; 10];
    want.extend([2, 2, 2]);
    want.resize(64, 0);
    assert_eq!(stored_states(&rec, 1, 2), want);
}

#[test]
fn size_of_a_single_sector() {
    let (rec, img) = writable(builder().size_sectors(1));
    img.write_at(&[1; 3], 509).unwrap();
    assert!(matches!(img.write_at(&[1; 4], 509), Err(Error::OutOfRange)));
    let mut model = vec![0; 512];
    model[509..].fill(1);
    img.flush().unwrap();
    let again = reopen(&rec, &model);
    assert!(matches!(
        again.chunk_state(0).unwrap(),
        ChunkState::Partial(_)
    ));
    img.discard(0, 512).unwrap();
    img.flush().unwrap();
    let again = reopen(&rec, &[0; 512]);
    assert_eq!(again.chunk_state(0).unwrap(), ChunkState::Unmapped);
}

#[test]
fn failed_write_to_the_short_chunk_keeps_its_states() {
    let b = short(builder()).partial(2, &[0xEE; CS], &[1, 0, 0]);
    let (rec, img) = writable(b);
    rec.fail_if(|op| match op {
        Op::Write { data, .. } if data[0] == 0x99 => Some(Fault {
            errno: ENOSPC,
            written: 900,
        }),
        _ => None,
    });
    is_io(img.write_at(&[0x99; 1024], (TAIL + 512) as u64), ENOSPC);
    rec.heal();
    let mut model = vec![0; SHORT as usize * 512];
    model[TAIL..TAIL + 512].fill(0xEE);
    assert_same(&read_all(&img), &model, "after the failure");
    // A later write into the damaged sector must not uncover the leftovers.
    img.write_at(&[1; 10], (TAIL + 600) as u64).unwrap();
    model[TAIL + 600..TAIL + 610].fill(1);
    img.flush().unwrap();
    reopen(&rec, &model);
}

// ---- allocation ----

#[test]
fn append_after_truncated_file() {
    // Table 1, bitmap 2, data 3; the file ends inside chunk 3.
    let b = builder()
        .partial(0, &[0xEE; CS], &[1; 3])
        .truncate_last_chunk(1536);
    let (rec, img) = writable(b);
    img.write_at(&[1; 10], CS64).unwrap();
    assert_eq!(img.chunk_state(1).unwrap(), ChunkState::Full(4));
    assert_eq!(rec.bytes().len(), 5 * CS, "extended at once");
    img.write_at(&[2; 10], 2 * CS64).unwrap();
    assert_eq!(img.chunk_state(2).unwrap(), ChunkState::Full(5));
    img.flush().unwrap();
    let mut model = vec![0; 8 * CS];
    model[..1536].fill(0xEE);
    model[CS..CS + 10].fill(1);
    model[2 * CS..2 * CS + 10].fill(2);
    reopen(&rec, &model);
}

#[test]
fn failed_new_chunk_is_never_visible_and_zero_when_reused() {
    let (rec, img) = writable(builder().full(0, &[1; CS]));
    let len = rec.bytes().len();
    rec.fail_if(|op| {
        matches!(op, Op::Write { .. }).then_some(Fault {
            errno: ENOSPC,
            written: 20_000,
        })
    });
    is_io(img.write_at(&[0x99; CS], 3 * CS64), ENOSPC);
    assert_eq!(img.chunk_state(3).unwrap(), ChunkState::Uninitialized);
    assert_eq!(rec.bytes().len(), len, "the new chunk is given back");
    rec.heal();
    let mut model = vec![0; 8 * CS];
    model[..CS].fill(1);
    assert_same(&read_all(&img), &model, "after the failure");
    img.write_at(&[5; 4], 4 * CS64 + 100).unwrap();
    model[4 * CS + 100..4 * CS + 104].fill(5);
    img.flush().unwrap();
    reopen(&rec, &model);
}

#[test]
fn chunk_that_cannot_be_given_back_is_leaked() {
    let (rec, img) = writable(builder().full(0, &[1; CS]));
    let len = rec.bytes().len() as u64;
    rec.fail_if(move |op| {
        let fails = match op {
            Op::Write { .. } => true,
            Op::SetLen(l) => *l == len,
            _ => false,
        };
        fails.then_some(Fault {
            errno: ENOSPC,
            written: 20_000,
        })
    });
    is_io(img.write_at(&[0x99; CS], 3 * CS64), ENOSPC);
    rec.heal();
    img.write_at(&[5; 4], 3 * CS64).unwrap();
    assert_eq!(img.chunk_state(3).unwrap(), ChunkState::Full(4));
    img.flush().unwrap();
    let mut model = vec![0; 8 * CS];
    model[..CS].fill(1);
    model[3 * CS..3 * CS + 4].fill(5);
    let img = reopen(&rec, &model);
    assert_eq!(img.check().unwrap().unreferenced, [3]);
}

#[test]
fn full_disk_returns_enospc() {
    let old = pseudo_random(1, CS);
    let (rec, img) = writable(builder().full(0, &old));
    let before = rec.bytes();
    rec.fail_if(|op| {
        matches!(op, Op::SetLen(_)).then_some(Fault {
            errno: ENOSPC,
            written: 0,
        })
    });
    for _ in 0..2 {
        is_io(img.write_at(&[1; 10], CS64), ENOSPC);
        assert_eq!(rec.bytes(), before);
        assert_eq!(read(&img, 0, CS), old);
    }
    // Not poisoned: allocated chunks can still be written and saved.
    img.write_at(&[7; 10], 0).unwrap();
    img.flush().unwrap();
    rec.heal();
    img.write_at(&[1; 10], CS64).unwrap();
    img.flush().unwrap();
    let mut model = vec![0; 8 * CS];
    model[..CS].copy_from_slice(&old);
    model[..10].fill(7);
    model[CS..CS + 10].fill(1);
    reopen(&rec, &model);
}

#[test]
fn full_disk_in_the_middle_of_a_write_keeps_the_finished_chunks() {
    let (rec, img) = writable(builder().full(0, &[1; CS]));
    let mut extended = 0;
    rec.fail_if(move |op| {
        extended += usize::from(matches!(op, Op::SetLen(_)));
        (extended > 1).then_some(Fault {
            errno: ENOSPC,
            written: 0,
        })
    });
    is_io(img.write_at(&[2; 3 * CS], 0), ENOSPC);
    rec.heal();
    img.flush().unwrap();
    let mut model = vec![0; 8 * CS];
    model[..2 * CS].fill(2);
    reopen(&rec, &model);
}

// ---- tables and the directory ----

/// Two tables of logical space (2048 chunks each), as few bytes as possible allocated.
fn two_tables() -> ImageBuilder {
    builder().size_sectors(2 * 2048 * SECTORS)
}

#[test]
fn new_table_switches_directory() {
    let (rec, img) = writable(two_tables().dir_versions(5, 4));
    assert_eq!(img.active_directory().unwrap(), (0, 5));
    let before = rec.bytes();

    img.write_at(&[1; 10], 0).unwrap();
    assert_eq!(img.active_directory().unwrap(), (0, 5), "only after flush");
    img.flush().unwrap();
    assert_eq!(img.active_directory().unwrap(), (1, 6));
    let first = rec.bytes();
    assert_eq!(first[0x200..0x400], before[0x200..0x400], "old copy");
    assert_eq!(u64_at(&first, 0x4000), 6);
    assert_eq!((u64_at(&first, 0x4008), u64_at(&first, 0x4010)), (1, 0));

    // The second new table goes to the other copy, which also catches up on the first one.
    img.write_at(&[2; 10], 2048 * CS64).unwrap();
    img.flush().unwrap();
    assert_eq!(img.active_directory().unwrap(), (0, 7));
    let second = rec.bytes();
    assert_eq!(second[0x4000..0x4200], first[0x4000..0x4200], "old copy");
    assert_eq!(u64_at(&second, 0x200), 7);
    assert_eq!((u64_at(&second, 0x208), u64_at(&second, 0x210)), (1, 3));

    let img = Image::from_storage(MemStorage::new(second)).unwrap();
    assert_eq!(img.check().unwrap().problems, [""; 0]);
    assert_eq!(read(&img, 0, 11), [1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0]);
    assert_eq!(read(&img, 2048 * CS64, 10), [2; 10]);
}

#[test]
fn directory_stays_when_no_table_is_new() {
    let (rec, img) = writable(builder().unmapped(0));
    let before = rec.bytes();
    img.write_at(&[1; 10], 0).unwrap();
    img.flush().unwrap();
    assert_eq!(img.active_directory().unwrap(), (1, 5));
    assert_eq!(rec.bytes()[..CS], before[..CS]);
}

/// 200 tables: the directory covers four sectors.
fn many_tables() -> ImageBuilder {
    let sectors = 200 * 2048 * SECTORS;
    builder().max_sectors(sectors).size_sectors(sectors)
}

#[test]
fn directory_of_several_sectors_is_written_head_last() {
    let (rec, img) = writable(many_tables());
    let before = rec.bytes();
    let at = |t: u64| t * 2048 * CS64;
    img.write_at(&[1; 10], at(150)).unwrap();
    img.flush().unwrap();
    let ops = rec.take_ops();
    assert_order(&before, &ops);
    // Data, S, table, S, directory sector 2, S, directory sector 0, S.
    assert_eq!(kinds(&ops), "lwSwSwSwS");
    let offsets: Vec<u64> = ops
        .iter()
        .filter_map(|o| match o {
            Op::Write { off, .. } => Some(*off),
            _ => None,
        })
        .collect();
    // Entry 150 is word 151 of the directory: sector 2.
    assert_eq!(offsets, [2 * CS64, CS64, 0x200 + 1024, 0x200]);

    // The other copy lacks table 150: it must be brought up to date with it.
    let before = rec.bytes();
    img.write_at(&[2; 10], at(199)).unwrap();
    img.flush().unwrap();
    let ops = rec.take_ops();
    assert_order(&before, &ops);
    assert_eq!(kinds(&ops), "lwSwSwwSwS");
    let img = Image::from_storage(MemStorage::new(rec.bytes())).unwrap();
    assert_eq!(img.active_directory().unwrap(), (1, 7));
    assert_eq!(img.check().unwrap().problems, [""; 0]);
    assert_eq!(read(&img, at(150), 10), [1; 10]);
    assert_eq!(read(&img, at(199), 10), [2; 10]);
}

#[test]
fn garbage_in_the_inactive_directory_is_replaced() {
    let mut bytes = many_tables().full(0, &[1; CS]).build();
    for o in (0x208..0x200 + 8 * 201).step_by(8) {
        put_u64(&mut bytes, o, 0xDEAD_BEEF_DEAD_BEEF);
    }
    let beyond = bytes[0x200 + 8 * 201..0x4000].to_vec();
    let (rec, img) = writable_bytes(bytes);
    img.write_at(&[2; 10], 2048 * CS64).unwrap();
    img.flush().unwrap();
    let bytes = rec.bytes();
    assert_eq!(u64_at(&bytes, 0x200), 6);
    assert_eq!((u64_at(&bytes, 0x208), u64_at(&bytes, 0x210)), (1, 3));
    assert!(bytes[0x218..0x200 + 8 * 201].iter().all(|&b| b == 0));
    assert_eq!(bytes[0x200 + 8 * 201..0x4000], beyond[..]);
    let img = Image::from_storage(MemStorage::new(bytes)).unwrap();
    assert_eq!(img.check().unwrap().problems, [""; 0]);
}

#[test]
fn directory_version_overflow_is_refused_before_anything_changes() {
    let b = two_tables()
        .full(0, &[1; CS])
        .dir_versions(u64::MAX - 1, u64::MAX);
    let (rec, img) = writable(b);
    let before = rec.bytes();
    match img.write_at(&[1; 10], 2048 * CS64) {
        Err(Error::Unsupported(m)) => assert!(m.contains("directory version"), "{m}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(rec.bytes(), before);
    // Nothing else needs a new version.
    img.write_at(&[1; 10], CS64).unwrap();
    img.flush().unwrap();
    assert_eq!(img.active_directory().unwrap(), (1, u64::MAX));
}

#[test]
fn several_groups_and_tables() {
    // 1 MiB chunks: 63 groups of 2048 chunks per table.
    const MIB: u64 = 1 << 20;
    let per_table = 63 * 2048;
    let b = ImageBuilder::with_chunk_size(MIB)
        .dir_versions(1, 2)
        .size_sectors((2 * per_table - 1) * 2048 + 76);
    let last = 2 * per_table - 1;
    let (rec, img) = writable(b);
    let before = rec.bytes();
    let chunks = [0, 2047, 2048, per_table - 1, per_table, last];
    for (i, &c) in chunks.iter().enumerate() {
        img.write_at(&[i as u8 + 1; 1000], c * MIB + 300).unwrap();
    }
    img.flush().unwrap();
    assert_order(&before, &rec.ops());
    let img = Image::from_storage(MemStorage::new(rec.bytes())).unwrap();
    let report = img.check().unwrap();
    assert_eq!(report.problems, [""; 0]);
    assert_eq!((report.full, report.partial), (5, 1));
    assert_eq!(report.unreferenced, [0; 0]);
    for (i, &c) in chunks.iter().enumerate() {
        let mut want = vec![0; 2000];
        want[300..1300].fill(i as u8 + 1);
        assert_eq!(read(&img, c * MIB, 2000), want, "chunk {c}");
    }
}

// ---- discard ----

#[test]
fn discard_whole_and_part() {
    let b = builder()
        .full(0, &[0xAA; CS])
        .full(1, &[0xBB; CS])
        .partial(2, &[0xEE; CS], &[1, 0, 1, 2, 1])
        .partial(3, &[0xDD; CS], &[1; 64]);
    let (rec, img) = writable(b);
    let before = rec.bytes();
    let (p0, p1, p2) = (phys(&img, 0), phys(&img, 1), phys(&img, 2));
    let p3 = phys(&img, 3);

    // Whole: chunks 0 and 3. Part: 1 unaligned, and 2 across allocated and stale sectors.
    img.discard(0, CS64).unwrap();
    img.discard(3 * CS64, CS64).unwrap();
    img.discard(CS64 + 100, 1000).unwrap();
    img.discard(2 * CS64 + 200, 1000).unwrap();
    let mut model = vec![0; 8 * CS];
    model[CS..2 * CS].fill(0xBB);
    model[CS + 100..CS + 1100].fill(0);
    model[2 * CS..2 * CS + 200].fill(0xEE);
    model[2 * CS + 1200..2 * CS + 1536].fill(0xEE);
    model[2 * CS + 2048..2 * CS + 2560].fill(0xEE);
    assert_same(&read_all(&img), &model, "before flush");
    assert_eq!(physical(&rec, p0), [0xAA; CS], "hole only after flush");
    assert_eq!(physical(&rec, p3), [0xDD; CS], "hole only after flush");

    img.flush().unwrap();
    assert_order(&before, &rec.ops());
    assert_eq!(physical(&rec, p0), [0; CS]);
    assert_eq!(physical(&rec, p3), [0; CS]);
    let bytes = rec.bytes();
    assert_eq!(u64_at(&bytes, CS), 0x8000_0000_0000_0000);
    assert_eq!(u64_at(&bytes, CS + 3 * 8), 0x8000_0000_0000_0000);
    let img = reopen(&rec, &model);
    assert_eq!(img.chunk_state(1).unwrap(), ChunkState::Full(p1));
    assert_eq!(img.chunk_state(2).unwrap(), ChunkState::Partial(p2));
    // Only allocated bytes were zeroed; stale sectors were not touched.
    assert_eq!(physical(&rec, p2)[512..1024], [0xEE; 512]);
}

#[test]
fn discard_never_allocates_and_skips_empty_chunks() {
    let (rec, img) = writable(two_tables().unmapped(1));
    let before = rec.bytes();
    img.discard(0, img.size()).unwrap();
    img.discard(100, 3 * CS64).unwrap();
    img.discard(2048 * CS64 + 5, 100).unwrap();
    assert!(!img.is_dirty());
    img.flush().unwrap();
    assert_eq!(rec.ops(), []);
    assert_eq!(rec.bytes(), before);
    assert_eq!(img.chunk_state(0).unwrap(), ChunkState::Uninitialized);
}

#[test]
fn discard_of_the_short_last_chunk_counts_as_whole() {
    for full in [false, true] {
        let b = short(builder());
        let b = if full {
            b.full(2, &[0xEE; CS])
        } else {
            b.partial(2, &[0xEE; CS], &[1; 10])
        };
        let (rec, img) = writable(b);
        let p = phys(&img, 2);
        // Not to the end: part.
        img.discard(TAIL as u64, 5119).unwrap();
        assert_eq!(phys(&img, 2), p);
        img.discard(TAIL as u64, 5120).unwrap();
        assert_eq!(img.chunk_state(2).unwrap(), ChunkState::Unmapped);
        img.flush().unwrap();
        let img = reopen(&rec, &vec![0; SHORT as usize * 512]);
        assert_eq!(img.chunk_state(2).unwrap(), ChunkState::Unmapped);
        assert!(physical(&rec, p).iter().all(|&b| b == 0));
    }
}

#[test]
fn discard_everything_in_a_huge_image_is_fast() {
    // 4 PiB of 1 MiB chunks: absent tables must be skipped as a whole.
    let sectors = 0x800_0000_0000;
    let b = ImageBuilder::with_chunk_size(1 << 20)
        .dir_offsets(0x200, 0x41400)
        .dir_versions(1, 2)
        .max_sectors(sectors)
        .size_sectors(sectors)
        .full(5, &[1; 100]);
    let (rec, img) = writable(b);
    let start = std::time::Instant::now();
    img.discard(0, img.size()).unwrap();
    img.flush().unwrap();
    assert!(start.elapsed().as_secs() < 20, "{:?}", start.elapsed());
    let img = Image::from_storage(MemStorage::new(rec.bytes())).unwrap();
    assert_eq!(img.chunk_state(5).unwrap(), ChunkState::Unmapped);
}

#[test]
fn discard_then_write_same_chunk() {
    for flush_between in [false, true] {
        let (rec, img) = writable(builder().full(0, &[0xEE; CS]));
        let before = rec.bytes();
        let old = phys(&img, 0);
        img.discard(0, CS64).unwrap();
        if flush_between {
            img.flush().unwrap();
        }
        img.write_at(&[1; 10], 100).unwrap();
        let mut model = vec![0; 8 * CS];
        model[100..110].fill(1);
        assert_same(&read_all(&img), &model, "before flush");
        assert_ne!(phys(&img, 0), old, "the old chunk is still on record");
        img.flush().unwrap();
        assert_order(&before, &rec.ops());
        reopen(&rec, &model);
        assert_eq!(physical(&rec, old), [0; CS]);
    }
}

#[test]
fn discard_then_write_the_short_last_chunk() {
    for flush_between in [false, true] {
        for full in [false, true] {
            let b = short(builder());
            let states = [1, 0, 2, 1, 0, 0, 0, 1, 1, 0, 2, 1];
            let b = if full {
                b.full(2, &[0xEE; CS])
            } else {
                b.partial(2, &[0xEE; CS], &states)
            };
            let (rec, img) = writable(b);
            let before = rec.bytes();
            img.discard(TAIL as u64, 5120).unwrap();
            if flush_between {
                img.flush().unwrap();
            }
            img.write_at(&[1; 600], (TAIL + 1024) as u64).unwrap();
            let mut model = vec![0; SHORT as usize * 512];
            model[TAIL + 1024..TAIL + 1624].fill(1);
            assert_same(&read_all(&img), &model, "before flush");
            img.flush().unwrap();
            assert_order(&before, &rec.ops());
            let again = reopen(&rec, &model);
            assert!(matches!(
                again.chunk_state(2).unwrap(),
                ChunkState::Partial(_)
            ));
            assert_no_stale_bytes(&rec);
            // The slice is rewritten as a whole, also beyond the logical end.
            let mut want = vec![0; 64];
            want[2..4].fill(1);
            assert_eq!(stored_states(&rec, 1, 2), want);
            // And the chunk goes on working.
            img.write_at(&[2; 100], TAIL as u64).unwrap();
            img.flush().unwrap();
            model[TAIL..TAIL + 100].fill(2);
            reopen(&rec, &model);
        }
    }
}

#[test]
fn repeated_discard_and_write_without_flush() {
    let b = short(builder())
        .full(0, &[0xEE; CS])
        .partial(2, &[0xEE; CS], &[1, 0, 1]);
    let (rec, img) = writable(b);
    let before = rec.bytes();
    let mut model = vec![0; SHORT as usize * 512];
    for i in 1..5u8 {
        for start in [0, TAIL] {
            img.discard(start as u64, 5120.max(CS as u64 * u64::from(start == 0)))
                .unwrap();
            let at = start + i as usize * 700;
            img.write_at(&[i; 100], at as u64).unwrap();
            model[start..(start + CS).min(SHORT as usize * 512)].fill(0);
            model[at..at + 100].fill(i);
        }
        assert_same(&read_all(&img), &model, "before flush");
    }
    img.flush().unwrap();
    assert_order(&before, &rec.ops());
    let img = reopen(&rec, &model);
    assert_no_stale_bytes(&rec);
    // Everything released on the way was given back as holes.
    for p in img.check().unwrap().unreferenced {
        assert!(physical(&rec, p).iter().all(|&b| b == 0), "chunk {p}");
    }
}

#[test]
fn chunk_allocated_and_discarded_without_flush() {
    let (rec, img) = writable(builder().unmapped(1));
    img.write_at(&[0x99; CS], 0).unwrap();
    let p = phys(&img, 0);
    img.discard(0, CS64).unwrap();
    assert_eq!(physical(&rec, p), [0x99; CS]);
    img.flush().unwrap();
    assert_eq!(physical(&rec, p), [0; CS]);
    let img = reopen(&rec, &[0; 8 * CS]);
    assert_eq!(img.chunk_state(0).unwrap(), ChunkState::Unmapped);
}

#[test]
fn failing_hole_punch_is_harmless() {
    let (rec, img) = writable(builder().full(0, &[1; CS]).full(1, &[2; CS]));
    img.discard(0, 2 * CS64).unwrap();
    rec.fail_if(|op| {
        matches!(op, Op::Punch { .. }).then_some(Fault {
            errno: EIO,
            written: 0,
        })
    });
    img.flush().unwrap();
    assert!(!img.is_dirty());
    img.write_at(&[3; 10], 0).unwrap();
    img.flush().unwrap();
    let mut model = vec![0; 8 * CS];
    model[..10].fill(3);
    reopen(&rec, &model);
}

// ---- ranges ----

#[test]
fn out_of_range_changes_nothing() {
    let (rec, img) = writable(short(builder()).full(1, &[1; CS]));
    let before = rec.bytes();
    let size = img.size();
    for (off, len) in [
        (size - 1, 2),
        (size, 1),
        (size + 1, 1),
        (u64::MAX, 2),
        (0, size + 1),
    ] {
        let data = vec![9; len as usize];
        let w = img.write_at(&data, off);
        assert!(matches!(w, Err(Error::OutOfRange)), "write {off} {len}");
        let d = img.discard(off, len);
        assert!(matches!(d, Err(Error::OutOfRange)), "discard {off} {len}");
    }
    let d = img.discard(1, u64::MAX);
    assert!(matches!(d, Err(Error::OutOfRange)), "{d:?}");
    assert!(!img.is_dirty());
    assert_eq!(rec.ops(), []);
    assert_eq!(rec.bytes(), before);
}

#[test]
fn empty_ranges_are_no_ops() {
    let (rec, img) = writable(builder().full(1, &[1; CS]));
    for off in [0, CS64, img.size(), u64::MAX] {
        img.write_at(&[], off).unwrap();
        img.discard(off, 0).unwrap();
    }
    assert!(!img.is_dirty());
    img.flush().unwrap();
    assert_eq!(rec.ops(), []);
}

#[test]
fn metadata_area_beyond_the_logical_size_is_untouched() {
    let meta = pseudo_random(77, CS);
    let b = builder()
        .partial(4000, &meta, &[1, 1, 2])
        .partial(2047, &[0xEE; CS], &[1, 2, 0]);
    let (rec, img) = writable(b.size_sectors(3 * SECTORS + 5));
    let (p, q) = (phys(&img, 4000), phys(&img, 2047));
    img.write_at(&vec![1; img.size() as usize], 0).unwrap();
    img.flush().unwrap();
    assert_eq!(read_all(&img), vec![1; img.size() as usize]);
    img.discard(0, img.size()).unwrap();
    img.flush().unwrap();
    let after = Image::from_storage(MemStorage::new(rec.bytes())).unwrap();
    assert_eq!(after.chunk_state(4000).unwrap(), ChunkState::Partial(p));
    assert_eq!(after.chunk_state(2047).unwrap(), ChunkState::Partial(q));
    assert_eq!(physical(&rec, p), meta);
    assert_eq!(physical(&rec, q), [0xEE; CS]);
    assert_eq!(after.check().unwrap().problems, [""; 0]);
}

// ---- flush ----

#[test]
fn flush_writes_only_what_changed_in_order() {
    let b = builder().full(0, &[1; CS]).full(70, &[1; CS]);
    let (rec, img) = writable(b.size_sectors(100 * SECTORS));
    let before = rec.bytes();
    // Nothing happened: nothing is done.
    img.flush().unwrap();
    assert_eq!(kinds(&rec.ops()), "");
    // In place: a single sync, once.
    img.write_at(&[2; 10], 0).unwrap();
    img.flush().unwrap();
    assert_eq!(kinds(&rec.take_ops()), "wS");
    img.flush().unwrap();
    assert_eq!(kinds(&rec.ops()), "");
    // Entries 1 and 63 share a table sector, 64 is in the next one, 70 (in it) is released.
    let start = rec.bytes();
    for c in [1, 63, 64] {
        img.write_at(&[3; 10], c * CS64).unwrap();
    }
    img.discard(70 * CS64, CS64).unwrap();
    img.flush().unwrap();
    let ops = rec.take_ops();
    assert_eq!(kinds(&ops), "lwlwlwSwwSp");
    assert_order(&start, &ops);
    assert_eq!(rec.bytes()[..CS], before[..CS], "header and directories");
    img.flush().unwrap();
    assert_eq!(kinds(&rec.ops()), "");
}

#[test]
fn bitmap_becomes_durable_before_the_entry_that_needs_it() {
    // Without a bitmap chunk so far, a lone data entry would make the table invalid.
    let (rec, img) = writable(short(builder()).unmapped(0));
    let before = rec.bytes();
    img.write_at(&[1; 10], TAIL as u64).unwrap();
    img.flush().unwrap();
    let ops = rec.take_ops();
    assert_order(&before, &ops);
    // Bitmap slice and bitmap entry, sync, data entry.
    assert_eq!(kinds(&ops), "lwSwwSwS");
    // Later changes of the same chunk need no extra step.
    img.write_at(&[1; 10], (TAIL + 1024) as u64).unwrap();
    img.flush().unwrap();
    assert_eq!(kinds(&rec.take_ops()).matches('S').count(), 2);
}

#[test]
fn is_dirty_until_flushed() {
    let (rec, img) = writable(builder().full(0, &[1; CS]).full(1, &[1; CS]));
    assert!(!img.is_dirty());
    let steps: [&dyn Fn() -> Result<(), Error>; 5] = [
        &|| img.write_at(&[1], 0),            // in place
        &|| img.write_at(&[1], 3 * CS64),     // new chunk
        &|| img.discard(10, 10),              // zeros in place
        &|| img.discard(CS64, CS64),          // entry only
        &|| img.write_at(&[1; 2 * CS], CS64), // several chunks
    ];
    for (i, step) in steps.iter().enumerate() {
        step().unwrap();
        assert!(img.is_dirty(), "step {i}");
        img.flush().unwrap();
        assert!(!img.is_dirty(), "step {i}");
    }
    img.write_at(&[1], 0).unwrap();
    rec.fail_nth(0, EIO);
    is_io(img.flush(), EIO);
    assert!(img.is_dirty(), "a failed flush saved nothing");
}

#[test]
fn dropping_does_not_flush() {
    let (rec, img) = writable(builder().full(0, &[1; CS]));
    img.write_at(&[2; 10], CS64).unwrap();
    drop(img);
    assert_eq!(kinds(&rec.ops()), "lw");
    let mut model = vec![0; 8 * CS];
    model[..CS].fill(1);
    let img = reopen(&rec, &model);
    assert_eq!(img.check().unwrap().unreferenced, [3]);
}

#[test]
fn check_of_a_dirty_image_sees_the_saved_state() {
    let (_, img) = writable(two_tables().full(0, &[1; CS]));
    img.write_at(&[2; 10], 2048 * CS64).unwrap();
    img.discard(0, CS64).unwrap();
    let report = img.check().unwrap();
    assert_eq!(report.problems, [""; 0]);
    assert_eq!((report.full, report.unmapped), (1, 0));
    assert_eq!(report.unreferenced, [3, 4]);
    img.flush().unwrap();
    let report = img.check().unwrap();
    assert_eq!((report.full, report.unmapped), (1, 1));
    assert_eq!(report.unreferenced, [2]);
}

// ---- failures ----

const EDQUOT: i32 = 122;
const EFBIG: i32 = 27;

/// Whether `op` is the write that makes the inactive directory copy of `img` the active one.
fn is_switch(op: &Op, bytes: &[u8]) -> bool {
    let dirs = [u64_at(bytes, 0x10), u64_at(bytes, 0x18)];
    let versions = dirs.map(|d| u64_at(bytes, d as usize));
    matches!(op, Op::Write { off, data } if dirs.contains(off) && data.len() >= 8
        && u64_at(data, 0) == versions[0].max(versions[1]).wrapping_add(1))
}

/// Flush while the `n`th call that is neither a sync nor the switch of the directory finds no
/// room, `written` bytes of it still arriving. Returns whether the flush was complete, because
/// it had fewer such calls or only punching a hole failed.
fn flush_without_room(rec: &Recorder, img: &Image<Recorder>, n: usize, written: usize) -> bool {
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

/// The parts of [`busy_image`] that are ever written.
fn busy_windows() -> Vec<(u64, usize)> {
    vec![(0, 5 * CS), (2047 * CS64, CS + 5120)]
}

/// Changes of every kind, including a new table, a new bitmap chunk and holes.
fn busy_changes(img: &Image<Recorder>) {
    img.write_at(&[1; 5000], 100).unwrap();
    img.discard(CS64, CS64).unwrap();
    img.write_at(&[2; 100], 3 * CS64 + 700).unwrap();
    img.write_at(&[3; 700], 2048 * CS64 + 600).unwrap();
}

/// Table 0 exists, table 1 (one short chunk) does not. The directory covers four sectors; the
/// inactive copy differs from the active one in sector 0, where it names the first chunk to be
/// allocated, in sector 2, where it names the sixth (chunk 1 gets it when
/// `flush_without_room_can_be_retried` goes on writing), and in sector 3, which holds garbage.
fn busy_image() -> ImageBuilder {
    let b = builder()
        .max_sectors(200 * 2048 * SECTORS)
        .size_sectors(2048 * SECTORS + 10)
        .full(1, &[0xEE; CS])
        .partial(3, &[0xEE; CS], &[1, 0, 2, 1]);
    let next = b.chunk_count();
    b.raw_dir_entry(0, 7, next)
        .raw_dir_entry(0, 150, next + 5)
        .raw_dir_entry(0, 199, u64::MAX)
}

/// The operations of an undisturbed flush of `busy_changes`, and the image before it.
fn busy_flush() -> (Vec<Op>, Vec<u8>) {
    let (rec, img) = writable(busy_image());
    let before = rec.bytes();
    busy_changes(&img);
    let written = rec.op_count();
    let at_flush = rec.bytes();
    img.flush().unwrap();
    let ops = rec.ops();
    assert_order(&before, &ops);
    let mut ops = ops[written..].to_vec();
    ops.retain(|o| !matches!(o, Op::Punch { .. }));
    // Repairs, S, tables, S, directory, S, switch, S.
    let kinds = kinds(&ops);
    assert!(
        kinds.starts_with("wwSw") && kinds.ends_with("SwSwS"),
        "{kinds}"
    );
    (ops, at_flush)
}

#[test]
fn io_error_poisons() {
    let (ops, at_flush) = busy_flush();
    for (step, op) in ops.iter().enumerate() {
        for errno in [EIO, ENOSPC, EDQUOT] {
            if errno != EIO && *op != Op::Sync && !is_switch(op, &at_flush) {
                continue; // see `flush_without_room_can_be_retried`
            }
            let (rec, img) = writable(busy_image());
            let saved = read_windows(&img, &busy_windows());
            busy_changes(&img);
            let model = read_windows(&img, &busy_windows());
            rec.take_ops();
            rec.fail_nth(step, errno);
            is_io(img.flush(), errno);
            rec.heal();
            let after = rec.op_count();
            assert_eq!(after, step, "nothing runs after the failure");
            let poisoned = |r| assert!(matches!(r, Err(Error::Poisoned)), "{r:?}");
            poisoned(img.write_at(&[1], 0));
            poisoned(img.discard(0, 10));
            poisoned(img.flush());
            assert_eq!(rec.op_count(), after, "no further access");
            assert!(img.is_dirty());
            let got = read_windows(&img, &busy_windows());
            assert_same(&got, &model, "in-memory view");
            // The file itself is valid and holds every sector in its old or its new state.
            let disk = Image::from_storage(MemStorage::new(rec.bytes())).unwrap();
            assert_eq!(disk.check().unwrap().problems, [""; 0], "step {step}");
            let got = read_windows(&disk, &busy_windows());
            assert_old_or_new(&got, &[&saved, &model], "disk");
        }
    }
}

#[test]
fn failed_sync_without_metadata_poisons_too() {
    for errno in [EIO, ENOSPC, EDQUOT] {
        let (rec, img) = writable(builder().full(0, &[1; CS]));
        img.write_at(&[2; 10], 0).unwrap();
        rec.fail_nth(0, errno);
        is_io(img.flush(), errno);
        rec.heal();
        assert!(matches!(img.flush(), Err(Error::Poisoned)));
    }
}

#[test]
fn flush_without_room_can_be_retried() {
    let (ops, at_flush) = busy_flush();
    let plain = |o: &&Op| **o != Op::Sync && !is_switch(o, &at_flush);
    let steps = ops.iter().filter(plain).count();
    // Two repairs, the bitmap, three table sectors and one of the directory.
    assert_eq!(steps, 7);
    for step in 0..steps {
        for written in [0, 100, 511] {
            let (rec, img) = writable(busy_image());
            let windows = busy_windows();
            let content = |img: &Image<Recorder>| read_windows(img, &busy_windows());
            let mut history = History::of_windows(&rec, &content(&img), windows);
            busy_changes(&img);
            let model = content(&img);
            // One snapshot for all changes would be too coarse for crashes between them.
            history.step(&model);
            assert!(!flush_without_room(&rec, &img, step, written));
            assert_same(&content(&img), &model, "after the failure");
            history.step(&model);
            // More of everything, partly undoing what the failed flush tried to save.
            img.discard(0, CS64).unwrap();
            history.step(&content(&img));
            img.write_at(&[4; 900], 300).unwrap();
            history.step(&content(&img));
            img.write_at(&[5; 2000], CS64 + 100).unwrap();
            assert_eq!(phys(&img, 1), busy_image().chunk_count() + 5);
            history.step(&content(&img));
            img.discard(3 * CS64 + 100, 2000).unwrap();
            history.step(&content(&img));
            img.discard(2048 * CS64, 5120).unwrap();
            history.step(&content(&img));
            img.write_at(&[6; 100], 2048 * CS64 + 1100).unwrap();
            history.step(&content(&img));
            img.write_at(&[7; 100], 2047 * CS64).unwrap();
            history.step(&content(&img));
            // It may fail again, at the same or another step.
            assert!(!flush_without_room(&rec, &img, step / 2, written));
            history.step(&content(&img));
            history.flush(&img);
            assert!(!img.is_dirty());
            history.assert_crash_safe((step * 1000 + written) as u64);
        }
    }
}

#[test]
fn flush_of_the_short_chunk_without_room_can_be_retried() {
    let states = [1, 0, 2, 0, 1, 1];
    let at = |sector: usize| (TAIL + sector * 512) as u64;
    for kind in 0..5 {
        for follow_up in 0..5 {
            for step in 0.. {
                let written = [0, 7, 100, 135][(step + follow_up) % 4];
                let b = short(builder());
                let b = match kind {
                    0 => b,
                    1 => b.unmapped(0),
                    2 => b.partial(2, &[0xEE; CS], &states),
                    3 => b.full(2, &[0xEE; CS]),
                    _ => b.set_bitmap(2, &[0xFF; 16]),
                };
                let (rec, img) = writable(b);
                let mut history = History::new(&rec, &read_all(&img));
                if follow_up % 2 == 0 {
                    img.discard(at(0), 5120).unwrap();
                    history.step(&read_all(&img));
                }
                img.write_at(&[7; 700], at(1) + 88).unwrap();
                history.step(&read_all(&img));
                if flush_without_room(&rec, &img, step, written) {
                    let in_place = kind == 3 && follow_up % 2 == 1;
                    assert!(step >= 1 || in_place, "kind {kind}: only {step} steps");
                    break;
                }
                history.step(&read_all(&img));
                if follow_up == 1 {
                    img.write_at(&[8; 700], at(4) + 88).unwrap();
                    history.step(&read_all(&img));
                }
                if follow_up >= 2 {
                    img.discard(at(0), 5120).unwrap();
                    history.step(&read_all(&img));
                }
                if follow_up == 4 && flush_without_room(&rec, &img, step, written) {
                    history.step(&read_all(&img));
                    history.flushed.push(history.steps.len() - 1);
                } else {
                    history.step(&read_all(&img));
                }
                if follow_up >= 3 {
                    img.write_at(&[9; 700], at(6) + 88).unwrap();
                    history.step(&read_all(&img));
                }
                history.flush(&img);
                history.assert_crash_safe((step * 100 + follow_up * 10 + kind) as u64);
            }
        }
    }
}

#[test]
fn torn_entry_of_the_short_chunk_is_never_trusted() {
    // The new entry names chunk 0x101 or later. Cut in its last byte, the sector on disk names
    // chunk 0x100, which belongs to somebody else and must not be touched by the next write.
    let mut b = short(builder()).unmapped(2);
    while b.chunk_count() < 0x100 {
        b.alloc_chunk();
    }
    let b = b.full(0, &[0xAB; CS]).set_bitmap(2, &[]);
    let (rec, img) = writable(b);
    assert_eq!(phys(&img, 0), 0x100);
    img.write_at(&[1; 10], TAIL as u64).unwrap();
    assert!(phys(&img, 2) > 0x100);
    // Entry 2 of the table ends at byte 24 of its first sector.
    let mut hits = 0;
    rec.fail_if(move |op| {
        hits += usize::from(matches!(op, Op::Write { off, .. } if *off == CS64));
        (hits == 1).then_some(Fault {
            errno: ENOSPC,
            written: 23,
        })
    });
    is_io(img.flush(), ENOSPC);
    rec.heal();
    assert_eq!(u64_at(&rec.bytes(), CS + 16), STATUS_PARTIAL | 0x100);
    img.discard(TAIL as u64, 5120).unwrap();
    img.write_at(&[2; 10], TAIL as u64).unwrap();
    img.flush().unwrap();
    let mut model = vec![0; SHORT as usize * 512];
    model[..CS].fill(0xAB);
    model[TAIL..TAIL + 10].fill(2);
    reopen(&rec, &model);
}

#[test]
fn failure_to_give_a_chunk_back_poisons_unless_there_is_no_room() {
    let (rec, img) = writable(builder().full(0, &[1; CS]));
    let len = rec.bytes().len() as u64;
    rec.fail_if(move |op| {
        let errno = match op {
            Op::Write { .. } => ENOSPC,
            Op::SetLen(l) if *l == len => EIO,
            _ => return None,
        };
        Some(Fault { errno, written: 0 })
    });
    is_io(img.write_at(&[2; 10], CS64), ENOSPC);
    rec.heal();
    assert!(matches!(img.write_at(&[2; 10], 0), Err(Error::Poisoned)));
    assert!(matches!(img.flush(), Err(Error::Poisoned)));
    assert_eq!(read(&img, 0, CS), [1; CS]);
}

// ---- stale entries of the inactive directory ----

#[test]
fn stale_inactive_entry_does_not_become_a_reference() {
    let b = builder().full(0, &[1; CS]);
    let next = b.chunk_count();
    let (rec, img) = writable(b.raw_dir_entry(0, 1, next));
    let before = rec.bytes();
    img.write_at(&[2; 10], CS64).unwrap();
    assert_eq!(phys(&img, 1), next);
    img.flush().unwrap();
    assert_eq!(img.active_directory().unwrap(), (1, 5), "no switch");
    assert_order(&before, &rec.ops());
    let mut model = vec![0; 8 * CS];
    model[..CS].fill(1);
    model[CS..CS + 10].fill(2);
    reopen(&rec, &model);
    writable_bytes(rec.bytes());
}

#[test]
fn stale_inactive_entries_are_harmless_at_every_crash_point() {
    // Directory words of sectors 0, 0 and 2; the last one with an additional far value.
    for entry in [1, 62, 150] {
        for ahead in 0..5 {
            for table_1 in [false, true] {
                let b = builder()
                    .max_sectors(200 * 2048 * SECTORS)
                    .size_sectors(2049 * SECTORS)
                    .full(0, &[0xEE; CS]);
                let value = b.chunk_count() + ahead;
                let b = b
                    .raw_dir_entry(0, entry, value)
                    .raw_dir_entry(0, 151, u64::MAX >> 9);
                let (rec, img) = writable(b);
                let windows = vec![(0, 5 * CS), (2048 * CS64, CS)];
                let content =
                    |img: &Image<Recorder>| read_windows(img, &[(0, 5 * CS), (2048 * CS64, CS)]);
                let mut history = History::of_windows(&rec, &content(&img), windows);
                // In place only: the directory is left alone.
                img.write_at(&[1; 100], 50).unwrap();
                history.step(&content(&img));
                history.flush(&img);
                for c in 1..4u8 {
                    img.write_at(&[c; 600], u64::from(c) * CS64).unwrap();
                    history.step(&content(&img));
                    if table_1 && c == 2 {
                        img.write_at(&[9; 600], 2048 * CS64).unwrap();
                        history.step(&content(&img));
                    }
                    history.flush(&img);
                }
                let version = if table_1 { 6 } else { 5 };
                assert_eq!(img.active_directory().unwrap().1, version);
                assert_order(&history.initial, &rec.ops());
                history.assert_crash_safe(ahead);
                writable_bytes(rec.bytes());
            }
        }
    }
}

#[test]
fn repairing_the_inactive_directory_changes_only_stale_sectors() {
    let b = many_tables().full(0, &[1; CS]);
    let next = b.chunk_count();
    // Garbage with high bits is no chunk number and stays, unless it is in a repaired sector.
    let b = b
        .raw_dir_entry(0, 150, next + 1)
        .raw_dir_entry(0, 151, u64::MAX)
        .raw_dir_entry(0, 199, u64::MAX);
    let (rec, img) = writable(b);
    let before = rec.bytes();
    // Without an allocation nothing is repaired.
    img.write_at(&[2; 10], 0).unwrap();
    img.discard(100, 100).unwrap();
    img.discard(0, CS64).unwrap();
    img.flush().unwrap();
    assert_eq!(rec.bytes()[..CS], before[..CS]);
    img.write_at(&[2; 10], CS64).unwrap();
    rec.take_ops();
    img.flush().unwrap();
    assert_eq!(kinds(&rec.take_ops()), "wSwS");
    let bytes = rec.bytes();
    let mut want = before[..CS].to_vec();
    want[0x200 + 1024..0x200 + 1536].fill(0); // like the active copy
    assert_same(&bytes[..CS], &want, "chunk 0");
    // Only once.
    img.write_at(&[3; 10], 2 * CS64).unwrap();
    rec.take_ops();
    img.flush().unwrap();
    assert_eq!(kinds(&rec.take_ops()), "SwS");
    // A later switch brings the copy fully up to date.
    img.write_at(&[4; 10], 150 * 2048 * CS64).unwrap();
    img.flush().unwrap();
    assert_eq!(img.active_directory().unwrap(), (0, 6));
    let bytes = rec.bytes();
    for t in 0..200 {
        let want = match t {
            0 => 1,
            150 => phys(&img, 150 * 2048) - 1,
            _ => 0,
        };
        assert_eq!(u64_at(&bytes, 0x208 + 8 * t), want, "entry {t}");
    }
    let img = Image::from_storage(MemStorage::new(bytes)).unwrap();
    assert_eq!(img.check().unwrap().problems, [""; 0]);
}

#[test]
fn io_errors_while_writing_poison_too() {
    // Design: "abort of all further write accesses after an I/O error".
    let (rec, img) = writable(builder().full(0, &[1; CS]));
    img.write_at(&[2; 10], CS64).unwrap();
    rec.fail_nth(0, EIO);
    is_io(img.write_at(&[3; 10], 0), EIO);
    let count = rec.op_count();
    assert!(matches!(img.write_at(&[3], 0), Err(Error::Poisoned)));
    assert!(matches!(img.flush(), Err(Error::Poisoned)));
    assert_eq!(rec.op_count(), count);
    assert_eq!(read(&img, CS64, 10), [2; 10]);
    assert_eq!(read(&img, 0, 10), [1; 10]);
}

#[test]
fn io_error_in_a_new_chunk_stops_all_access() {
    let (rec, img) = writable(builder().full(0, &[1; CS]));
    // The extension succeeds, the data write fails; not even the length is touched again.
    rec.fail_nth(1, EIO);
    is_io(img.write_at(&[3; 10], CS64), EIO);
    assert_eq!(kinds(&rec.ops()), "l");
    assert_eq!(img.chunk_state(1).unwrap(), ChunkState::Uninitialized);
    assert!(matches!(img.flush(), Err(Error::Poisoned)));
}

#[test]
fn read_errors_during_a_write_change_nothing() {
    let b = short(builder()).partial(2, &[1; CS], &[1; 3]);
    let (rec, img) = writable(b);
    // Table 1 cannot be loaded.
    rec.mem.fail_reads(CS64, 2 * CS64);
    is_io(img.write_at(&[1; 10], 0), EIO);
    is_io(img.discard(TAIL as u64, 100), EIO);
    // The bitmap (chunk 2) cannot be loaded.
    rec.mem.fail_reads(2 * CS64, 3 * CS64);
    is_io(img.write_at(&[1; 10], TAIL as u64), EIO);
    assert_eq!(rec.ops(), []);
    assert!(!img.is_dirty());
    rec.mem.fail_reads(0, 0);
    img.write_at(&[1; 10], TAIL as u64).unwrap();
    img.flush().unwrap();
}

// ---- opening ----

fn temp_image(b: ImageBuilder) -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.asif");
    std::fs::write(&path, b.build()).unwrap();
    (dir, path)
}

fn is_locked<T>(r: Result<T, Error>) {
    assert!(matches!(r, Err(Error::Locked)), "{:?}", r.err());
}

#[test]
fn second_writer_is_locked_out() {
    let (_dir, path) = temp_image(builder().full(0, &[1; CS]));
    let writer = Image::open_writable(&path).unwrap();
    is_locked(Image::open_writable(&path));
    is_locked(Image::open(&path));
    is_locked(Image::from_file(File::open(&path).unwrap()));
    writer.write_at(&[2; 10], 0).unwrap();
    writer.flush().unwrap();
    drop(writer);

    let reader = Image::open(&path).unwrap();
    let second = Image::open(&path).unwrap();
    is_locked(Image::open_writable(&path));
    drop(reader);
    is_locked(Image::open_writable(&path));
    drop(second);
    let writer = Image::open_writable(&path).unwrap();
    assert_eq!(read(&writer, 0, 10), [2; 10]);
}

#[test]
fn open_writable_wants_a_regular_writable_file() {
    match Image::open_writable(Path::new("/dev/null")) {
        Err(Error::Unsupported(m)) => assert!(m.contains("regular file"), "{m}"),
        other => panic!("{:?}", other.err()),
    }
    let (dir, path) = temp_image(builder());
    for p in [dir.path().to_path_buf(), dir.path().join("missing")] {
        let r = Image::open_writable(&p);
        assert!(matches!(r, Err(Error::Io(_))), "{:?}", r.err());
    }
    assert!(!dir.path().join("missing").exists());
    std::fs::write(&path, b"no image").unwrap();
    let r = Image::open_writable(&path);
    assert!(matches!(r, Err(Error::NotAsif)), "{:?}", r.err());
    assert_eq!(std::fs::read(&path).unwrap(), b"no image");
}

#[test]
fn readonly_image_rejects_writes() {
    let rec = Recorder::new(builder().full(0, &[1; CS]).build());
    let img = Image::from_storage(rec.clone()).unwrap();
    for r in [
        img.write_at(&[1], 0),
        img.write_at(&[], 0),
        img.discard(0, CS64),
        img.discard(0, 0),
    ] {
        assert!(matches!(r, Err(Error::ReadOnly)), "{r:?}");
    }
    img.flush().unwrap();
    assert!(!img.is_dirty());
    assert_eq!(rec.ops(), []);
}

#[test]
fn problems_block_writable_open() {
    let shared = || builder().full(0, &[1; CS]).raw_entry(1, STATUS_FULL | 2);
    match refused(shared()) {
        Error::Corrupt(m) => {
            assert!(m.contains("table 0 group 0 entry 1"), "{m}");
            assert!(m.contains("(1 problem found"), "{m}");
        }
        e => panic!("{e:?}"),
    }
    match refused(shared().raw_entry(5, STATUS_FULL | 2)) {
        Error::Corrupt(m) => {
            assert!(m.contains("table 0 group 0 entry 1"), "first one: {m}");
            assert!(m.contains("(2 problems found"), "{m}");
        }
        e => panic!("{e:?}"),
    }
    let many = (0..1500).fold(builder(), |b, c| b.raw_entry(c, STATUS_FULL));
    match refused(many) {
        Error::Corrupt(m) => assert!(m.contains("(more than 1000 problems found"), "{m}"),
        e => panic!("{e:?}"),
    }
    // Reading stays possible.
    Image::from_storage(shared().build_storage()).unwrap();
}

#[test]
fn ambiguous_or_unaligned_directories_block_writable_open() {
    match refused(builder().dir_versions(5, 5)) {
        Error::Corrupt(m) => assert!(m.contains("equal versions"), "{m}"),
        e => panic!("{e:?}"),
    }
    // A directory that shares a sector with other data cannot be replaced safely.
    for (a, b) in [(0x210, 0x4000), (0x200, 0x4008)] {
        match refused(builder().dir_offsets(a, b)) {
            Error::Unsupported(m) => assert!(m.contains("not aligned"), "{m}"),
            e => panic!("{e:?}"),
        }
    }
}

#[test]
fn real_file_round_trip() {
    let (_dir, path) = temp_image(short(builder()).full(0, &[0xEE; CS]));
    let img = Image::open_writable(&path).unwrap();
    let data = pseudo_random(4, CS + 5120);
    img.write_at(&data, CS64).unwrap();
    img.discard(0, CS64).unwrap();
    img.flush().unwrap();
    drop(img);
    let img = Image::open(&path).unwrap();
    assert_eq!(img.check().unwrap().problems, [""; 0]);
    let mut model = vec![0; CS];
    model.extend(&data);
    assert_same(&read_all(&img), &model, "file");
}

// ---- crash points ----

/// Every 512-byte sector must equal the same sector of one of the `versions`.
fn assert_old_or_new(got: &[u8], versions: &[&Vec<u8>], what: &str) {
    for (i, sector) in got.chunks(512).enumerate() {
        let r = i * 512..i * 512 + sector.len();
        assert!(
            versions.iter().any(|v| v[r.clone()] == *sector),
            "{what}: sector {i} was never written like this (starts with {:?})",
            &sector[..4]
        );
    }
}

/// Library calls on a recorded image with the logical content after each of them.
struct History {
    initial: Vec<u8>,
    rec: Recorder,
    /// Content after each step, and the log length at that point.
    steps: Vec<(usize, Vec<u8>)>,
    /// Steps that ended with a completed flush.
    flushed: Vec<usize>,
    /// The parts of the image that `steps` holds.
    windows: Vec<(u64, usize)>,
}

fn read_windows<S: Storage>(img: &Image<S>, windows: &[(u64, usize)]) -> Vec<u8> {
    let parts = windows.iter().map(|&(off, len)| read(img, off, len));
    parts.collect::<Vec<_>>().concat()
}

impl History {
    fn new(rec: &Recorder, model: &[u8]) -> Self {
        Self::of_windows(rec, model, vec![(0, model.len())])
    }

    /// For images too large to be compared as a whole: `model` and the content passed to
    /// `step` are the `windows` one after the other.
    fn of_windows(rec: &Recorder, model: &[u8], windows: Vec<(u64, usize)>) -> Self {
        History {
            windows,
            initial: rec.bytes(),
            rec: rec.clone(),
            steps: vec![(0, model.to_vec())],
            flushed: vec![0],
        }
    }

    fn step(&mut self, model: &[u8]) {
        self.steps.push((self.rec.op_count(), model.to_vec()));
    }

    fn flush(&mut self, img: &Image<Recorder>) {
        img.flush().unwrap();
        let model = self.steps.last().unwrap().1.clone();
        self.step(&model);
        self.flushed.push(self.steps.len() - 1);
    }

    /// Cut the log after every operation and drop different subsets of the sectors and other
    /// changes since the last sync. Whatever is left must open, have no problems and hold every
    /// sector as of the last completed flush or later.
    fn assert_crash_safe(&self, seed: u64) {
        let ops = self.rec.ops();
        let (Some(last), Some(saved)) = (self.steps.last(), self.flushed.last()) else {
            unreachable!()
        };
        if *saved == self.steps.len() - 1 {
            let img = Image::from_storage(MemStorage::new(self.rec.bytes())).unwrap();
            assert_eq!(img.check().unwrap().problems, [""; 0]);
            let got = read_windows(&img, &self.windows);
            assert_same(&got, &last.1, "reopened image");
        }
        let short = self.rec.short_writes();
        let (mut current, mut synced) = (self.initial.clone(), self.initial.clone());
        // Changes since the last sync, and whether they are a torn metadata sector. A disk does
        // not tear sectors, so such a one is dropped at a crash; but it must be replaced before
        // the next sync, which would make it durable.
        let mut loose: Vec<(Op, bool)> = vec![];
        for cut in 0..=ops.len() {
            if cut > 0 {
                ops[cut - 1].apply(&mut current);
                match &ops[cut - 1] {
                    Op::Sync => loose.drain(..).for_each(|o| o.0.apply(&mut synced)),
                    // The disk gets whole sectors with their content at that time.
                    Op::Write { off, data } => {
                        let last = off + data.len() as u64;
                        let torn = short.contains(&(cut - 1)) && data.len() < 512;
                        for pos in (off / 512 * 512..last).step_by(512) {
                            let start = pos as usize;
                            let end = (start + 512).min(current.len());
                            let data = current[start..end].to_vec();
                            loose.push((Op::Write { off: pos, data }, torn));
                        }
                    }
                    other => loose.push((other.clone(), false)),
                }
            }
            // The step running at the cut, and the last flush that had completed before it.
            let now = self.steps.iter().position(|s| s.0 >= cut).unwrap();
            let base = self.flushed.iter().rfind(|&&f| self.steps[f].0 <= cut);
            let versions: Vec<_> = self.steps[*base.unwrap().min(&now)..=now]
                .iter()
                .map(|s| &s.1)
                .collect();
            let n = loose.len();
            let mut subsets: Vec<Vec<bool>> = vec![vec![false; n], vec![true; n]];
            for i in (0..n).step_by(n / 12 + 1).chain(n.checked_sub(1)) {
                subsets.push((0..n).map(|k| k == i).collect());
                subsets.push((0..n).map(|k| k != i).collect());
            }
            for r in 0..4 {
                let bits = pseudo_random(seed ^ (cut as u64) << 8 ^ r, n);
                subsets.push(bits.iter().map(|b| b & 1 == 1).collect());
            }
            for keep in subsets {
                let mut file = synced.clone();
                for ((op, torn), keep) in loose.iter().zip(&keep) {
                    if *keep && !torn {
                        op.apply(&mut file);
                    }
                }
                let what = format!("crash after {cut} of {} ({})", ops.len(), kinds(&ops));
                let img = Image::from_storage(MemStorage::new(file))
                    .unwrap_or_else(|e| panic!("{what}: {e}"));
                assert_eq!(img.check().unwrap().problems, [""; 0], "{what}");
                assert_old_or_new(&read_windows(&img, &self.windows), &versions, &what);
            }
        }
    }
}

type Change<'a> = (&'a str, u64, usize);

/// Run `changes` ("w"rite, "d"iscard, "f"lush) and check every crash point.
fn crash_scenario(b: ImageBuilder, changes: &[Change]) {
    let (rec, img) = writable(b);
    let mut model = read_all(&img);
    let mut history = History::new(&rec, &model);
    for (i, &(kind, off, len)) in changes.iter().enumerate() {
        let range = off as usize..off as usize + len;
        match kind {
            "w" => {
                let data = vec![i as u8 + 1; len];
                img.write_at(&data, off).unwrap();
                model[range].copy_from_slice(&data);
                history.step(&model);
            }
            "d" => {
                img.discard(off, len as u64).unwrap();
                model[range].fill(0);
                history.step(&model);
            }
            _ => history.flush(&img),
        }
    }
    assert_order(&history.initial, &rec.ops());
    history.assert_crash_safe(changes.len() as u64);
}

#[test]
fn crash_points_with_new_tables_and_all_states() {
    let (b, _) = four_states();
    crash_scenario(
        b,
        &[
            ("w", 100, 600),
            ("w", CS64 + 600, 1000),
            ("w", 3 * CS64 + 300, 3000),
            ("f", 0, 0),
            ("d", CS64, CS),
            ("w", CS64 + 512, 512),
            ("f", 0, 0),
            ("d", 0, 4 * CS),
            ("f", 0, 0),
            ("w", 0, CS),
        ],
    );
    crash_scenario(
        builder(),
        &[("w", 5, 2000), ("f", 0, 0), ("w", CS64, 10), ("f", 0, 0)],
    );
}

#[test]
fn crash_points_of_the_short_last_chunk() {
    const T: u64 = TAIL as u64;
    let changes = [
        ("w", T + 700, 1000),
        ("f", 0, 0),
        ("d", T, 5120),
        ("w", T + 1024, 700),
        ("w", T + 4000, 1000),
        ("f", 0, 0),
        ("d", T, 5120),
        ("f", 0, 0),
        ("w", T + 512, 100),
        ("d", T, 5120),
        ("w", T, 1500),
        ("f", 0, 0),
    ];
    let stale = [0xFF, 0x5A, 0xA5, 0xFF];
    let states = [1, 0, 2, 0, 1, 1, 0, 0, 1, 2, 2, 1];
    for b in [
        // No table, no bitmap chunk, stale (invalid) slice, existing data of both kinds.
        short(builder()),
        short(builder()).unmapped(0),
        short(builder()).set_bitmap(2, &stale),
        short(builder()).full(2, &[0xEE; CS]),
        short(builder()).full(2, &[0xEE; CS]).set_bitmap(2, &stale),
        short(builder()).partial(2, &[0xEE; CS], &states),
        short(builder())
            .partial(2, &[0xEE; CS], &states)
            .truncate_last_chunk(4608),
    ] {
        crash_scenario(b, &changes);
    }
}

#[test]
fn crash_points_when_entry_and_bitmap_share_a_table_sector() {
    // 1 MiB chunks, group 1: data entry 4096 and bitmap entry 4097 are in the same sector.
    const MIB: u64 = 1 << 20;
    let b = || {
        ImageBuilder::with_chunk_size(MIB)
            .dir_versions(1, 2)
            .size_sectors(4095 * 2048 + 3)
            .unmapped(0)
    };
    for b in [b(), b().set_bitmap(4095, &[0xFF; 512])] {
        let (rec, img) = writable(b);
        let last = 4095 * MIB;
        let mut history = History::new(&rec, &[0; 1536]);
        img.write_at(&[1; 600], last).unwrap();
        let mut tail = vec![0; 1536];
        tail[..600].fill(1);
        history.step(&tail);
        history.flush(&img);
        // Whole images are too large to compare; judge structure and the tail only.
        let ops = rec.ops();
        assert_order(&history.initial, &ops);
        for cut in 0..=ops.len() {
            let start = ops[..cut].iter().rposition(|o| *o == Op::Sync);
            let start = start.map_or(0, |i| i + 1);
            for skip in start..=cut {
                let mut file = history.initial.clone();
                for (i, op) in ops[..cut].iter().enumerate() {
                    if i != skip {
                        op.apply(&mut file);
                    }
                }
                let img = Image::from_storage(MemStorage::new(file)).unwrap();
                assert_eq!(img.check().unwrap().problems, [""; 0], "{cut} {skip}");
                let got = read(&img, last, 1536);
                assert_old_or_new(&got, &[&vec![0; 1536], &tail], "tail");
            }
        }
    }
}

#[test]
fn failed_steps_of_a_short_chunk_write_are_retried_and_crash_safe() {
    // Fail every single step of the first write after a discard, for every kind of old chunk.
    let states = [1, 0, 2, 0, 1, 1];
    for kind in 0..4 {
        for step in 0.. {
            let b = short(builder());
            let b = match kind {
                0 => b,
                1 => b.partial(2, &[0xEE; CS], &states),
                2 => b.full(2, &[0xEE; CS]),
                _ => b.set_bitmap(2, &[0xFF; 16]),
            };
            let (rec, img) = writable(b);
            let mut model = read_all(&img);
            let mut history = History::new(&rec, &model);
            img.discard(TAIL as u64, 5120).unwrap();
            model[TAIL..].fill(0);
            history.step(&model);
            rec.fail_nth(step, ENOSPC);
            let result = img.write_at(&[7; 700], (TAIL + 600) as u64);
            rec.heal();
            if result.is_ok() {
                assert!(step >= 2, "kind {kind}: only {step} steps");
                break;
            }
            is_io(result, ENOSPC);
            assert_same(&read_all(&img), &model, "after the failure");
            history.step(&model);
            img.write_at(&[8; 700], (TAIL + 1600) as u64).unwrap();
            model[TAIL + 1600..TAIL + 2300].fill(8);
            history.step(&model);
            history.flush(&img);
            assert_order(&history.initial, &rec.ops());
            history.assert_crash_safe(step as u64);
        }
    }
}

// ---- concurrency ----

#[test]
fn readers_see_only_whole_operations() {
    // Every write and discard covers one whole chunk with a single value, so a reader must never
    // see two values in one chunk, nor the stale 0xEE bytes.
    let states: Vec<u8> = (0..64).map(|s| (s % 3) as u8).collect();
    let mut b = builder().size_sectors(2049 * SECTORS);
    for c in 0..4 {
        b = b.partial(c, &[0xEE; CS], &states);
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.asif");
    std::fs::write(&path, b.build()).unwrap();
    let img = Arc::new(Image::open_writable(&path).unwrap());
    let chunks = [0, 1, 2, 3, 4, 2048];
    let (stop, start) = (AtomicBool::new(false), Barrier::new(5));
    std::thread::scope(|scope| {
        let readers: Vec<_> = (0..4usize)
            .map(|t| {
                let (img, stop, start) = (&img, &stop, &start);
                scope.spawn(move || {
                    start.wait();
                    let (mut buf, mut rounds) = (vec![0; CS], 0);
                    while !stop.load(Ordering::Relaxed) || rounds < 100 {
                        let c = chunks[(t + rounds) % chunks.len()];
                        img.read_at(&mut buf, c * CS64).unwrap();
                        let uniform = buf.iter().all(|&b| b == buf[0] && b != 0xEE);
                        let initial = buf
                            .chunks(512)
                            .zip(&states_of_initial())
                            .all(|(s, &st)| s.iter().all(|&b| b == if st == 1 { 0xEE } else { 0 }));
                        assert!(uniform || initial, "torn read of chunk {c}");
                        rounds += 1;
                    }
                })
            })
            .collect();
        start.wait();
        for i in 0..1500u32 {
            let c = chunks[i as usize * 7 % 6];
            if i % 5 == 4 {
                img.discard(c * CS64, CS64).unwrap();
            } else {
                img.write_at(&[(i % 200) as u8 + 1; CS], c * CS64).unwrap();
            }
            if i % 11 == 0 {
                img.flush().unwrap();
            }
        }
        stop.store(true, Ordering::Relaxed);
        readers.into_iter().for_each(|r| r.join().unwrap());
    });
    img.flush().unwrap();
    assert_eq!(img.check().unwrap().problems, [""; 0]);
    // The last operation on every chunk decides.
    for (k, c) in chunks.into_iter().enumerate() {
        let last = (0..1500u32).rfind(|i| *i as usize * 7 % 6 == k).unwrap();
        let want = if last % 5 == 4 {
            0
        } else {
            (last % 200) as u8 + 1
        };
        assert_same(&read(&img, c * CS64, CS), &[want; CS], "final content");
    }
}

fn states_of_initial() -> Vec<u8> {
    (0..64).map(|s| (s % 3) as u8).collect()
}

#[test]
fn concurrent_writers_to_different_chunks() {
    let (rec, img) = writable(builder().size_sectors(33 * SECTORS + 7));
    let barrier = Barrier::new(4);
    std::thread::scope(|scope| {
        for t in 0..4u64 {
            let (img, barrier) = (&img, &barrier);
            scope.spawn(move || {
                barrier.wait();
                for c in (t..33).step_by(4) {
                    img.write_at(&[c as u8 + 1; CS], c * CS64).unwrap();
                    if c % 3 == 0 {
                        img.flush().unwrap();
                    }
                }
            });
        }
    });
    img.write_at(&[99; 7 * 512], 33 * CS64).unwrap();
    img.flush().unwrap();
    let mut model: Vec<u8> = (0..33).flat_map(|c| [c as u8 + 1; CS]).collect();
    model.extend([99; 7 * 512]);
    reopen(&rec, &model);
}

// ---- random sequences against a model ----

/// Logical content by chunk; missing chunks are zero.
struct Model {
    cs: u64,
    size: u64,
    chunks: BTreeMap<u64, Vec<u8>>,
}

impl Model {
    fn write(&mut self, off: u64, data: &[u8]) {
        for (i, &b) in data.iter().enumerate() {
            let pos = off + i as u64;
            let chunk = self.chunks.entry(pos / self.cs);
            chunk.or_insert_with(|| vec![0; self.cs as usize])[(pos % self.cs) as usize] = b;
        }
    }

    fn compare<S: Storage>(&self, img: &Image<S>, what: &str) {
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
enum Step {
    /// Anchor chunk, offset and length in 1/1000 of a chunk, alignment, seed.
    Write(usize, u64, u64, Align, u64),
    Discard(usize, u64, u64, Align),
    Flush,
    /// Flush that finds no room at the given call, with this many bytes still written.
    Full(usize, usize),
    Reopen,
}

#[derive(Clone, Copy, Debug)]
enum Align {
    Byte,
    Sector,
    Chunk,
}

#[derive(Clone, Debug)]
struct Setup {
    cs: u64,
    block: u64,
    /// Whole chunks before the last one, and the sectors in the last one (0: none).
    chunks: u64,
    tail_sectors: u64,
    tables: u64,
    /// Entries of the inactive directory beyond the end of the file: table, distance.
    stale: Vec<(usize, u64)>,
}

impl Setup {
    fn size(&self) -> u64 {
        self.chunks * self.cs + self.tail_sectors * self.block
    }

    /// Chunks to work on: around the start, group and table borders, and the end.
    fn anchors(&self) -> Vec<u64> {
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

    fn range(&self, anchor: usize, off: u64, len: u64, align: Align) -> (u64, u64) {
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
fn build(setup: &Setup, kinds: &[u8], truncate: bool, seed: u64) -> (Vec<u8>, Model) {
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

fn stale() -> impl Strategy<Value = Vec<(usize, u64)>> {
    prop::collection::vec((0usize..3, 0u64..6), 0..3)
}

fn run_random(setup: &Setup, kinds: &[u8], truncate: bool, seed: u64, steps: &[Step]) {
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

fn step() -> impl Strategy<Value = Step> {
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
fn tail_sectors(per_chunk: u64) -> impl Strategy<Value = u64> {
    prop_oneof![Just(0), Just(1), 1..per_chunk]
}

/// 512-byte sectors, 32 KiB chunks, one group per table, up to three tables.
fn small_setup() -> impl Strategy<Value = Setup> {
    let chunks = prop_oneof![1u64..6, 2046u64..2051, 4095u64..4100];
    (chunks, tail_sectors(64), stale()).prop_map(|(chunks, tail_sectors, stale)| Setup {
        stale,
        cs: CS64,
        block: 512,
        chunks,
        tail_sectors,
        tables: 3,
    })
}

/// 4096-byte sectors: one group of 16384 chunks per table of 144 KiB.
fn block_4096_setup() -> impl Strategy<Value = Setup> {
    let chunks = prop_oneof![1u64..4, 16_383u64..16_386];
    (chunks, tail_sectors(36), stale()).prop_map(|(chunks, tail_sectors, stale)| Setup {
        stale,
        cs: 147_456,
        block: 4096,
        chunks,
        tail_sectors,
        tables: 2,
    })
}

/// Two groups per table (64 KiB would hold three; 36 KiB holds exactly two).
fn two_groups_setup() -> impl Strategy<Value = Setup> {
    let chunks = prop_oneof![2046u64..2051, 4094u64..4099];
    (chunks, tail_sectors(72), stale()).prop_map(|(chunks, tail_sectors, stale)| Setup {
        stale,
        cs: 36_864,
        block: 512,
        chunks,
        tail_sectors,
        tables: 2,
    })
}

fn kinds_strategy() -> impl Strategy<Value = Vec<u8>> {
    prop::collection::vec(0u8..5, 9)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(96))]

    #[test]
    fn random_ops_match_model(
        setup in small_setup(),
        kinds in kinds_strategy(),
        truncate: bool,
        seed: u64,
        steps in prop::collection::vec(step(), 1..25),
    ) {
        run_random(&setup, &kinds, truncate, seed, &steps);
    }

    #[test]
    fn random_ops_match_model_with_two_groups_per_table(
        setup in two_groups_setup(),
        kinds in kinds_strategy(),
        truncate: bool,
        seed: u64,
        steps in prop::collection::vec(step(), 1..25),
    ) {
        run_random(&setup, &kinds, truncate, seed, &steps);
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(32))]

    #[test]
    fn random_ops_match_model_with_4096_byte_sectors(
        setup in block_4096_setup(),
        kinds in kinds_strategy(),
        truncate: bool,
        seed: u64,
        steps in prop::collection::vec(step(), 1..15),
    ) {
        run_random(&setup, &kinds, truncate, seed, &steps);
    }

    /// Random sequences on a small image, crashed at every operation.
    #[test]
    fn random_ops_survive_crashes(
        kinds in kinds_strategy(),
        tail in tail_sectors(64),
        truncate: bool,
        seed: u64,
        stale in stale(),
        steps in prop::collection::vec(step(), 1..8),
    ) {
        let (cs, block, chunks, tables) = (CS64, 512, 2, 2);
        let setup = Setup { cs, block, chunks, tail_sectors: tail, tables, stale };
        let (bytes, _) = build(&setup, &kinds, truncate, seed);
        let (rec, img) = writable_bytes(bytes);
        let mut model = read_all(&img);
        let mut history = History::new(&rec, &model);
        for step in &steps {
            match step {
                Step::Write(a, off, len, align, seed) => {
                    let (off, len) = setup.range(*a, *off, *len, *align);
                    let data = pseudo_random(*seed, len as usize);
                    img.write_at(&data, off).unwrap();
                    model[off as usize..(off + len) as usize].copy_from_slice(&data);
                    history.step(&model);
                }
                Step::Discard(a, off, len, align) => {
                    let (off, len) = setup.range(*a, *off, *len, *align);
                    img.discard(off, len).unwrap();
                    model[off as usize..(off + len) as usize].fill(0);
                    history.step(&model);
                }
                Step::Full(n, written) => {
                    let complete = flush_without_room(&rec, &img, *n, *written);
                    history.step(&model);
                    if complete {
                        history.flushed.push(history.steps.len() - 1);
                    }
                }
                Step::Flush | Step::Reopen => history.flush(&img),
            }
        }
        history.flush(&img);
        history.assert_crash_safe(seed);
    }
}

// ---- Apple sample image ----

#[test]
fn writes_to_a_copy_of_klein() {
    use std::io::Read;
    let (Some(asif), Some(gz)) = (sample("klein.asif"), sample("klein.raw.gz")) else {
        return;
    };
    let mut model = vec![];
    flate2::read::GzDecoder::new(File::open(gz).unwrap())
        .read_to_end(&mut model)
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("copy.asif");
    // Not fs::copy: the original may be read-only, and so would be the copy.
    std::io::copy(
        &mut File::open(&asif).unwrap(),
        &mut File::create(&path).unwrap(),
    )
    .unwrap();

    let mut img = Image::open_writable(&path).unwrap();
    assert_eq!(img.size(), model.len() as u64);
    let cs = img.geometry().chunk_size;
    let metadata = (img.header().metadata_chunk, |img: &Image| {
        let mut entry = (
            img.chunk_state(img.header().metadata_chunk).unwrap(),
            vec![],
        );
        let ChunkState::Partial(p) = entry.0 else {
            panic!("metadata chunk is {:?}", entry.0)
        };
        let file = std::fs::read(&path).unwrap();
        entry.1 = file[(p * cs) as usize..((p + 1) * cs) as usize].to_vec();
        entry
    });
    let before = metadata.1(&img);

    // Two chunks of every state, plus the end of the image.
    let chunks = img.size().div_ceil(cs);
    let mut targets: Vec<u64> = vec![chunks - 1];
    let state = |img: &Image, c| std::mem::discriminant(&img.chunk_state(c).unwrap());
    let mut seen = std::collections::HashMap::new();
    for c in 0..chunks {
        let count = seen.entry(state(&img, c)).or_insert(0);
        if *count < 2 {
            targets.push(c);
        }
        *count += 1;
    }
    assert!(seen.len() >= 3, "states in the sample: {}", seen.len());

    let size = img.size();
    for round in 0..3u64 {
        for (i, &c) in targets.iter().enumerate() {
            let seed = round * 100 + i as u64;
            let r = pseudo_random(seed, 8);
            let at = u64::from(u32::from_le_bytes(r[..4].try_into().unwrap())) % cs;
            let off = (c * cs + at).min(size - 1);
            let len = (u64::from(r[4]) * 5000 + 1).min(size - off);
            let range = off as usize..(off + len) as usize;
            if r[5].is_multiple_of(3) {
                img.discard(off, len).unwrap();
                model[range].fill(0);
            } else {
                let data = pseudo_random(seed + 7, len as usize);
                img.write_at(&data, off).unwrap();
                model[range].copy_from_slice(&data);
            }
        }
        // One whole chunk is discarded per round.
        let c = targets[1 + round as usize];
        img.discard(c * cs, cs).unwrap();
        model[(c * cs) as usize..((c + 1) * cs) as usize].fill(0);
        assert_same(&read_all(&img), &model, "live");
        img.flush().unwrap();
        drop(img);
        img = Image::open_writable(&path).unwrap();
        assert_same(&read_all(&img), &model, "reopened");
        assert!(metadata.1(&img) == before, "metadata chunk changed");
    }
}
