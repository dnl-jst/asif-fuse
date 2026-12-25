//! Writes, discards, saves and failures of the disk in any order, on valid images. The content
//! always matches a model, the check finds nothing wrong after saving, and after a failed
//! operation every crash state opens, passes the check and keeps all sectors that were not
//! touched since the last save.
#![no_main]

mod input;

use asif::{CreateOptions, Image, create};
use input::Input;
use input::common::{Fault, MemStorage, SimStorage, pseudo_random};
use libfuzzer_sys::fuzz_target;

const SECTOR: u64 = 512;

fn read_all<S: asif::Storage>(image: &Image<S>) -> Vec<u8> {
    let mut all = vec![0xEE; image.size() as usize];
    let n = image
        .read_at(&mut all, 0)
        .expect("a sound image can be read");
    assert_eq!(n, all.len());
    all
}

fn assert_sound<S: asif::Storage>(image: &Image<S>, when: &str) {
    let report = image.check().expect("the check runs");
    assert_eq!(report.problems, Vec::<String>::new(), "{when}");
}

struct Run {
    storage: SimStorage,
    image: Image<SimStorage>,
    /// What the image holds now.
    model: Vec<u8>,
    /// What it held at the last save, and the sectors changed since then.
    saved: Vec<u8>,
    touched: Vec<bool>,
}

impl Run {
    fn new(file: Vec<u8>) -> Run {
        let storage = SimStorage::new(file);
        let image = Image::from_storage_writable(storage.clone()).expect("a valid image opens");
        let model = read_all(&image);
        let sectors = model.len().div_ceil(SECTOR as usize);
        Run {
            storage,
            image,
            saved: model.clone(),
            model,
            touched: vec![false; sectors],
        }
    }

    fn touch(&mut self, off: u64, len: u64) {
        if len > 0 {
            let sectors = off / SECTOR..(off + len).div_ceil(SECTOR);
            self.touched[sectors.start as usize..sectors.end as usize].fill(true);
        }
    }

    fn saved_now(&mut self) {
        self.storage.take_ops();
        self.saved = self.model.clone();
        self.touched.fill(false);
    }

    /// After a failure: every state a crash may leave is sound and keeps what was saved. Goes
    /// on with the last of them.
    fn crash(&mut self, seed: u64) {
        self.storage.heal();
        let mut last = None;
        for file in self.storage.crash_images(seed).take(2) {
            let image = Image::from_storage(MemStorage::new(file.clone())).expect("opens");
            assert_sound(&image, "after a crash");
            let found = read_all(&image);
            for (s, touched) in self.touched.iter().enumerate() {
                let range = s * SECTOR as usize..((s + 1) * SECTOR as usize).min(found.len());
                if !touched {
                    assert!(
                        found[range.clone()] == self.saved[range],
                        "sector {s} changed"
                    );
                }
            }
            last = Some(file);
        }
        *self = Run::new(last.expect("there is always a crash state"));
    }
}

fuzz_target!(|data: &[u8]| {
    let mut input = Input::new(data);
    let file = if input.byte() & 1 == 0 {
        input::small_image(&mut input, 4096, true).0
    } else {
        let storage = MemStorage::default();
        let options = CreateOptions {
            sector_count: 1 + input.u16() % 4096,
            uuid: [1; 16],
            stable_uuid: [2; 16],
        };
        create(storage.clone(), &options).expect("a new image");
        storage.bytes()
    };
    let image = Image::from_storage(MemStorage::new(file.clone())).expect("a valid image");
    if image.active_directory().is_ok_and(|(_, v)| v == 5) {
        return; // equal versions: refused for writing, as `read.rs` and `write.rs` test
    }
    let mut run = Run::new(file);
    let size = run.model.len() as u64;
    let chunk = run.image.geometry().chunk_size;
    for _ in 0..48 {
        if input.is_empty() {
            break;
        }
        let op = input.byte();
        let off = input.u32() % size;
        let len = (input.u32() % (3 * chunk)).min(size - off);
        let result = match op % 8 {
            0..=2 => {
                let data = pseudo_random(input.u64(), len as usize);
                run.touch(off, len);
                let r = run.image.write_at(&data, off);
                if r.is_ok() {
                    run.model[off as usize..(off + len) as usize].copy_from_slice(&data);
                }
                r
            }
            3 => {
                run.touch(off, len);
                let r = run.image.discard(off, len);
                if r.is_ok() {
                    run.model[off as usize..(off + len) as usize].fill(0);
                }
                r
            }
            4 => {
                let r = run.image.flush();
                if r.is_ok() {
                    assert_sound(&run.image, "after saving");
                    run.saved_now();
                }
                r
            }
            5 => {
                let mut found = vec![0; len as usize];
                run.image.read_at(&mut found, off).expect("reading works");
                assert!(found[..] == run.model[off as usize..(off + len) as usize]);
                Ok(())
            }
            6 => {
                // Save, close, open again.
                let r = run.image.flush();
                if r.is_ok() {
                    run.saved_now();
                    let again = Image::from_storage_writable(run.storage.clone()).expect("opens");
                    run.image = again;
                    assert!(read_all(&run.image) == run.model, "after opening again");
                }
                r
            }
            _ => {
                // One of the next operations on the disk fails, maybe after a part of a write.
                let (n, errno, written) =
                    (input.byte() % 8, 5, usize::from(input.byte() % 3) * 256);
                let mut seen = 0;
                run.storage.fail_if(move |_| {
                    seen += 1;
                    (seen == u32::from(n) + 1).then_some(Fault { errno, written })
                });
                Ok(())
            }
        };
        if result.is_err() {
            run.crash(input.u64());
        }
    }
    run.storage.heal();
    if run.image.flush().is_err() {
        run.crash(0);
    }
    assert_sound(&run.image, "at the end");
    assert!(read_all(&run.image) == run.model, "at the end");
    let again = Image::from_storage(run.storage.clone()).expect("opens");
    assert!(read_all(&again) == run.model, "opened again");
});
