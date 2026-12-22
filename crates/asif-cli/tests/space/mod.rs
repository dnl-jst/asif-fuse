//! An independent check of the free space data of an APFS container.
//!
//! `apfsck` stops at its first error, and it has one for the untouched `gross.asif` before it
//! looks at the allocation bitmaps. This only compares numbers that must agree: the free blocks
//! that the space manager counts, those that it counts per chunk, and the bits in each bitmap.
//! It does not know which blocks are really in use.

use std::ops::Range;

use asif::{Image, Storage};

const BLOCK: usize = 4096;
const NX_SUPERBLOCK: u16 = 1;
const SPACEMAN: u32 = 5;
const CHECKPOINT_MAP: u16 = 12;

/// Reads blocks of a container.
pub trait Blocks {
    fn read(&self, block: u64, count: usize) -> Vec<u8>;
}

/// The container in the APFS partition of a disk image with 512-byte sectors.
pub struct Container<S: Storage>(pub Image<S>, pub u64);

impl<S: Storage> Container<S> {
    pub fn new(image: Image<S>) -> Self {
        const APFS: [u8; 16] = [
            0xef, 0x57, 0x34, 0x7c, 0, 0, 0xaa, 0x11, 0xaa, 0x11, 0, 0x30, 0x65, 0x43, 0xec, 0xac,
        ];
        let mut table = vec![0; 128 * 128];
        image.read_at(&mut table, 1024).unwrap();
        let entry = table.chunks(128).find(|e| e[..16] == APFS);
        let first = u64_at(entry.expect("no APFS partition"), 32);
        Container(image, first * 512)
    }
}

impl<S: Storage> Blocks for Container<S> {
    fn read(&self, block: u64, count: usize) -> Vec<u8> {
        let mut data = vec![0; count * BLOCK];
        let got = self.0.read_at(&mut data, self.1 + block * BLOCK as u64);
        assert_eq!(
            got.unwrap(),
            data.len(),
            "block {block:#x} is behind the end"
        );
        data
    }
}

fn u32_at(data: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(data[at..at + 4].try_into().unwrap())
}

fn u64_at(data: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(data[at..at + 8].try_into().unwrap())
}

/// Type of an object without its flags.
fn kind(object: &[u8]) -> u16 {
    u32_at(object, 24) as u16
}

/// Whether the checksum (Fletcher, 64 bits) at the start of an object is right.
fn is_valid(object: &[u8]) -> bool {
    const M: u64 = u32::MAX as u64;
    let (mut a, mut b) = (0, 0);
    for word in object[8..].chunks(4) {
        a = (a + u64::from(u32_at(word, 0))) % M;
        b = (b + a) % M;
    }
    let low = M - (a + b) % M;
    let high = M - (a + low) % M;
    u64_at(object, 0) == high << 32 | low
}

/// What was compared.
#[derive(Debug, PartialEq, Eq)]
pub struct Space {
    /// The transaction that was looked at, the last complete one.
    pub transaction: u64,
    pub free_blocks: u64,
    /// Where the bitmaps are.
    pub bitmaps: Vec<u64>,
}

fn object(blocks: &impl Blocks, block: u64, count: usize, what: &str) -> Result<Vec<u8>, String> {
    let data = blocks.read(block, count);
    if !is_valid(&data) {
        return Err(format!("{what} in block {block:#x} has a wrong checksum"));
    }
    Ok(data)
}

/// An object of `count` blocks at `block` in the ring `area`, read across its end.
fn ring_object(
    blocks: &impl Blocks,
    area: &Range<u64>,
    block: u64,
    count: usize,
) -> Result<Vec<u8>, String> {
    let what = "the space manager";
    if !area.contains(&block) || count as u64 > area.end - area.start {
        return Err(format!(
            "{what} in block {block:#x} is not in the checkpoint area"
        ));
    }
    let len = area.end - area.start;
    let parts = (0..count as u64).map(|i| area.start + (block - area.start + i) % len);
    let data: Vec<u8> = parts.flat_map(|b| blocks.read(b, 1)).collect();
    if !is_valid(&data) {
        return Err(format!("{what} in block {block:#x} has a wrong checksum"));
    }
    Ok(data)
}

fn ring(base: u64, len: u32) -> Range<u64> {
    assert_eq!(base >> 63, 0, "the checkpoint area is not contiguous");
    base..base + u64::from(len)
}

pub fn check(blocks: &impl Blocks) -> Result<Space, String> {
    let first = blocks.read(0, 1);
    if &first[32..36] != b"NXSB" || u32_at(&first, 36) as usize != BLOCK {
        return Err("no container with blocks of 4096 bytes".into());
    }
    // The newest valid superblock counts, and the checkpoint map of the same transaction.
    let area = ring(u64_at(&first, 112), u32_at(&first, 104));
    let area: Vec<Vec<u8>> = area
        .map(|b| blocks.read(b, 1))
        .filter(|o| is_valid(o))
        .collect();
    let newest = area
        .iter()
        .filter(|o| kind(o) == NX_SUPERBLOCK)
        .max_by_key(|o| u64_at(o, 16))
        .ok_or("no valid superblock")?;
    let transaction = u64_at(newest, 16);
    let maps = area
        .iter()
        .filter(|o| kind(o) == CHECKPOINT_MAP && u64_at(o, 16) == transaction);
    let mut entries = maps.flat_map(|map| {
        let count = u32_at(map, 36) as usize;
        map[40..].chunks(40).take(count)
    });
    let entry = entries
        .find(|e| u32_at(e, 0) & 0xffff == SPACEMAN && u64_at(e, 24) == u64_at(newest, 152))
        .ok_or("no space manager in the checkpoint")?;
    let count = u32_at(entry, 8) as usize / BLOCK;
    // Like everything in the checkpoint data area, it can wrap around at its end.
    let data_area = ring(u64_at(newest, 120), u32_at(newest, 108));
    let manager = ring_object(blocks, &data_area, u64_at(entry, 32), count)?;

    // The main device. A second one only exists in fusion drives.
    let (total, counted) = (u64_at(&manager, 48), u64_at(&manager, 72));
    let (cibs, cabs) = (u32_at(&manager, 64) as usize, u32_at(&manager, 68) as usize);
    let list = |data: &[u8], at: usize, n: usize| -> Vec<u64> {
        (0..n).map(|i| u64_at(data, at + 8 * i)).collect()
    };
    let at = u32_at(&manager, 80) as usize;
    let mut infos = list(&manager, at, if cabs > 0 { cabs } else { cibs });
    if cabs > 0 {
        let mut below = vec![];
        for block in infos {
            let cab = object(blocks, block, 1, "a list of chunk infos")?;
            below.extend(list(&cab, 40, u32_at(&cab, 36) as usize));
        }
        infos = below;
    }
    let (mut free, mut size, mut bitmaps) = (0, 0, vec![]);
    for block in infos {
        let info = object(blocks, block, 1, "a chunk info block")?;
        for chunk in info[40..].chunks(32).take(u32_at(&info, 36) as usize) {
            let (blocks_here, free_here) = (u32_at(chunk, 16), u32_at(chunk, 20));
            let bitmap = u64_at(chunk, 24);
            let used = if bitmap == 0 {
                0
            } else {
                bitmaps.push(bitmap);
                let bits = blocks.read(bitmap, 1);
                bits.iter().map(|b| b.count_ones()).sum()
            };
            if used + free_here != blocks_here {
                return Err(format!(
                    "chunk at block {:#x}: {free_here} of {blocks_here} blocks are counted as \
                     free, but its bitmap {bitmap:#x} has {used} in use",
                    u64_at(chunk, 8)
                ));
            }
            free += u64::from(free_here);
            size += u64::from(blocks_here);
        }
    }
    if (free, size) != (counted, total) {
        return Err(format!(
            "the space manager counts {counted} of {total} blocks as free, its chunks {free} of \
             {size}"
        ));
    }
    Ok(Space {
        transaction,
        free_blocks: free,
        bitmaps,
    })
}

/// A small container in memory, made up for the cases that the samples do not have.
#[derive(Default)]
struct Made(std::collections::HashMap<u64, Vec<u8>>);

impl Blocks for Made {
    fn read(&self, block: u64, count: usize) -> Vec<u8> {
        let zero = vec![0; BLOCK];
        let blocks = block..block + count as u64;
        blocks
            .flat_map(|b| self.0.get(&b).unwrap_or(&zero).clone())
            .collect()
    }
}

impl Made {
    /// Store an object with its checksum, block by block from `blocks`.
    fn put(&mut self, blocks: &[u64], mut data: Vec<u8>) {
        data.resize(blocks.len() * BLOCK, 0);
        const M: u64 = u32::MAX as u64;
        let (mut a, mut b) = (0, 0);
        for word in data[8..].chunks(4) {
            a = (a + u64::from(u32_at(word, 0))) % M;
            b = (b + a) % M;
        }
        let low = M - (a + b) % M;
        let high = M - (a + low) % M;
        data[..8].copy_from_slice(&(high << 32 | low).to_le_bytes());
        for (block, part) in blocks.iter().zip(data.chunks(BLOCK)) {
            self.0.insert(*block, part.to_vec());
        }
    }
}

fn set32(data: &mut [u8], at: usize, value: u32) {
    data[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

fn set64(data: &mut [u8], at: usize, value: u64) {
    data[at..at + 8].copy_from_slice(&value.to_le_bytes());
}

/// A container whose space manager of two blocks lies in `manager_blocks` of the checkpoint data
/// area, blocks 10 to 13.
fn made_container(manager_blocks: [u64; 2], manager_at: u64) -> Made {
    let mut made = Made::default();
    let mut superblock = vec![0; BLOCK];
    set32(&mut superblock, 24, u32::from(NX_SUPERBLOCK));
    set64(&mut superblock, 16, 5);
    superblock[32..36].copy_from_slice(b"NXSB");
    set32(&mut superblock, 36, BLOCK as u32);
    set32(&mut superblock, 104, 4);
    set32(&mut superblock, 108, 4);
    set64(&mut superblock, 112, 1);
    set64(&mut superblock, 120, 10);
    set64(&mut superblock, 152, 0x400);
    made.put(&[0], superblock.clone());
    made.put(&[1], superblock);

    let mut map = vec![0; BLOCK];
    set32(&mut map, 24, u32::from(CHECKPOINT_MAP));
    set64(&mut map, 16, 5);
    set32(&mut map, 36, 1);
    set32(&mut map, 40, SPACEMAN);
    set32(&mut map, 40 + 8, 2 * BLOCK as u32);
    set64(&mut map, 40 + 24, 0x400);
    set64(&mut map, 40 + 32, manager_at);
    made.put(&[2], map);

    // One chunk of 32768 blocks, 100 of them in use; its info in block 21, its bitmap in 20.
    let mut manager = vec![0; 2 * BLOCK];
    set32(&mut manager, 24, SPACEMAN);
    set64(&mut manager, 48, 32768);
    set32(&mut manager, 64, 1);
    set64(&mut manager, 72, 32668);
    // The list of chunk info blocks is in the second block of the manager.
    set32(&mut manager, 80, BLOCK as u32 + 16);
    set64(&mut manager, BLOCK + 16, 21);
    made.put(&manager_blocks, manager);

    let mut info = vec![0; BLOCK];
    set32(&mut info, 36, 1);
    set32(&mut info, 40 + 16, 32768);
    set32(&mut info, 40 + 20, 32668);
    set64(&mut info, 40 + 24, 20);
    made.put(&[21], info);
    let mut bitmap = vec![0; BLOCK];
    bitmap[..12].fill(0xff);
    bitmap[12] = 0x0f;
    made.0.insert(20, bitmap);
    made
}

#[test]
fn a_space_manager_of_several_blocks_is_read_where_it_is() {
    for (blocks, at) in [([11, 12], 11), ([13, 10], 13)] {
        let found = check(&made_container(blocks, at)).unwrap();
        let want = Space {
            transaction: 5,
            free_blocks: 32668,
            bitmaps: vec![20],
        };
        assert_eq!(found, want, "{blocks:?}");
    }
}

#[test]
fn a_space_manager_outside_the_checkpoint_area_is_refused() {
    for at in [9, 14, 30] {
        let e = check(&made_container([11, 12], at)).unwrap_err();
        let want = format!("block {at:#x} is not in the checkpoint area");
        assert!(e.contains(&want), "{e}");
    }
}
