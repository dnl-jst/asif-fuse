//! Opening and reading any file: never a panic, a hang or a huge allocation. Where the check
//! finds nothing wrong, reading works; chunks without data read as zeros.
#![no_main]

mod input;

use asif::{ChunkState, Image};
use input::Input;
use input::common::MemStorage;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let mut input = Input::new(data);
    let file = if input.byte() & 1 == 0 {
        input.rest().to_vec()
    } else {
        let (mut file, _) = input::small_image(&mut input, 1 << 16, false);
        input::damage(&mut file, &mut input);
        file
    };
    let extra = input.u64();
    let Ok(image) = Image::from_storage(MemStorage::new(file)) else {
        return;
    };
    let size = image.size();
    let chunk_size = image.geometry().chunk_size;
    let _ = image.active_directory();
    let sound = image.check().is_ok_and(|r| r.problems.is_empty());
    let chunks = size.div_ceil(chunk_size);
    // Chunks can be 64 MiB; reading the start of each is enough.
    let part = chunk_size.min(1 << 16);
    let mut buf = vec![0xEE; part as usize];
    let some = (0..32).chain(chunks.saturating_sub(4)..chunks + 2);
    for chunk in some.chain([extra % chunks.max(1)]) {
        let state = image.chunk_state(chunk);
        buf.fill(0xEE);
        let read = image.read_at(&mut buf, chunk * chunk_size);
        if chunk < chunks && sound {
            assert!(state.is_ok(), "chunk {chunk}: {state:?}");
            assert!(read.is_ok(), "chunk {chunk}: {read:?}");
        }
        if let (Ok(ChunkState::Uninitialized | ChunkState::Unmapped), Ok(n)) = (&state, &read) {
            assert!(buf[..*n].iter().all(|&b| b == 0), "chunk {chunk}");
        }
    }
    // Across chunk boundaries, at any offset.
    let off = extra.rotate_left(17) % size.max(1);
    let mut long = vec![0; 2 * part as usize + 1000];
    let off = if part < chunk_size {
        off / chunk_size * chunk_size + chunk_size - part
    } else {
        off
    };
    let read = image.read_at(&mut long, off);
    if sound {
        assert!(read.is_ok(), "at {off}: {read:?}");
    }
});
