//! Turns the bytes of the fuzzer into images and operations.
#![allow(dead_code)] // each target uses a different part

#[path = "../../crates/asif/tests/common/mod.rs"]
#[allow(dead_code, unused_imports)]
pub mod common;

use common::{ImageBuilder, STATUS_FULL, STATUS_PARTIAL, STATUS_UNMAPPED, pseudo_random};

/// Reads numbers from the input; past its end everything is 0.
pub struct Input<'a>(&'a [u8]);

impl<'a> Input<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Input(data)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn byte(&mut self) -> u8 {
        let Some((&first, rest)) = self.0.split_first() else {
            return 0;
        };
        self.0 = rest;
        first
    }

    fn number(&mut self, bytes: usize) -> u64 {
        (0..bytes).fold(0, |n, _| n << 8 | u64::from(self.byte()))
    }

    pub fn u16(&mut self) -> u64 {
        self.number(2)
    }

    pub fn u32(&mut self) -> u64 {
        self.number(4)
    }

    pub fn u64(&mut self) -> u64 {
        self.number(8)
    }

    /// Everything that is left.
    pub fn rest(&mut self) -> &'a [u8] {
        std::mem::take(&mut self.0)
    }
}

/// An image with small chunks, at most `max_sectors` long, with a few chunks of each kind.
/// Unless `valid`, also entries without a chunk number. Returns the image and the size of its
/// chunks.
pub fn small_image(input: &mut Input, max_sectors: u64, valid: bool) -> (Vec<u8>, u64) {
    // Multiples of 2048 that hold one chunk group of 512-byte sectors: 18 KiB to 32 KiB.
    let chunk_size = 2048 * (9 + u64::from(input.byte() % 8));
    let per_chunk = chunk_size / 512;
    let sectors = 1 + input.u16() % max_sectors;
    let chunks = sectors.div_ceil(per_chunk);
    // A little more address space, sometimes another table.
    let spare = [0, 1, 2048 * per_chunk][usize::from(input.byte() % 3)];
    // Equal versions can be read, but not written.
    let versions = [(1, 2), (2, 1), (5, 5)][usize::from(input.byte() % 3)];
    let mut b = ImageBuilder::with_chunk_size(chunk_size)
        .size_sectors(sectors)
        .max_sectors(sectors + spare)
        .dir_versions(versions.0, versions.1);
    for _ in 0..input.byte() % 8 {
        let chunk = input.u16() % chunks;
        let seed = input.u64();
        b = match input.byte() % 5 {
            0 => b.full(chunk, &pseudo_random(seed, chunk_size as usize)),
            1 => {
                let states: Vec<u8> = (0..per_chunk).map(|_| input.byte() % 3).collect();
                b.partial(chunk, &pseudo_random(seed, chunk_size as usize), &states)
            }
            2 => b.unmapped(chunk),
            3 => {
                let status = if valid {
                    [0, STATUS_UNMAPPED, 0, STATUS_UNMAPPED]
                } else {
                    [0, STATUS_FULL, STATUS_UNMAPPED, STATUS_PARTIAL]
                };
                b.raw_entry(chunk, status[seed as usize % 4])
            }
            _ => b.full(chunk, &[]),
        };
    }
    (b.build(), chunk_size)
}

/// Change some bytes, mostly in the metadata at the start, and maybe cut the file short.
pub fn damage(file: &mut Vec<u8>, input: &mut Input) {
    for _ in 0..input.byte() % 8 {
        let at = input.u32();
        let at = if at & 1 == 0 { at % 0x8000 } else { at };
        let len = file.len() as u64;
        if len > 0 {
            file[(at % len) as usize] = input.byte();
        }
    }
    if input.byte() == 0xFF {
        let keep = input.u32() % (file.len() as u64 + 1);
        file.truncate(keep as usize);
    }
}
