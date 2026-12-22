//! The library and an independent reader, `asif_read.py` (kept next to the sample images), must
//! agree on the state, the physical chunk and the content of every chunk they are asked about.
//! Without the reader or `python3` the tests are skipped.

mod common;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use asif::{ChunkState, Image, Storage};
use common::*;
use sha2::{Digest, Sha256};

/// Loads the reader as a module, without anything from the current directory or the
/// environment, and answers one line per chunk number read from standard input:
/// `<chunk> <status> <physical chunk> <sha256 of the content>`.
const DRIVER: &str = r#"
import hashlib, importlib.util, sys
spec = importlib.util.spec_from_file_location("asif_read", sys.argv[1])
reader = importlib.util.module_from_spec(spec)
spec.loader.exec_module(reader)
a = reader.Asif(sys.argv[2])
for line in sys.stdin:
    n = int(line)
    status, phys = a.entry(n)
    data = a.read_chunk(n) or bytes(a.chunk)
    data = data[: max(0, min(a.chunk, a.size - n * a.chunk))]
    print(n, status, phys, hashlib.sha256(data).hexdigest())
"#;

fn reader() -> Option<PathBuf> {
    let path = test_images_dir().join("asif_read.py");
    if !path.is_file() {
        skip(&format!("reference reader {} not found", path.display()));
        return None;
    }
    if Command::new("python3").arg("-V").output().is_err() {
        skip("python3 is not installed");
        return None;
    }
    Some(path)
}

/// What the library says about `chunk`, in the reader's terms.
fn ours<S: Storage>(image: &Image<S>, chunk: u64) -> String {
    let cs = image.geometry().chunk_size;
    let (status, phys) = match image.chunk_state(chunk).unwrap() {
        ChunkState::Uninitialized => (0, 0),
        ChunkState::Full(p) => (1, p),
        ChunkState::Unmapped => (2, 0),
        ChunkState::Partial(p) => (3, p),
    };
    let mut data = vec![0xEE; cs as usize];
    let n = image.read_at(&mut data, chunk * cs).unwrap();
    let hash: String = Sha256::digest(&data[..n])
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("{chunk} {status} {phys} {hash}")
}

/// Ask the reader about `chunks` of the image in `file` and compare. Uninitialized and
/// unmapped chunks may store any physical number for the reader; only ours is checked there.
fn compare(reader: &Path, file: &Path, chunks: &[u64], what: &str) {
    let image = Image::open(file).unwrap();
    let mut child = Command::new("python3")
        .args(["-I", "-c", DRIVER])
        .arg(reader)
        .arg(file)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let list: String = chunks.iter().map(|c| format!("{c}\n")).collect();
    let mut stdin = child.stdin.take().unwrap();
    let writer = std::thread::spawn(move || stdin.write_all(list.as_bytes()).unwrap());
    let out = child.wait_with_output().unwrap();
    writer.join().unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{what}: {err}");
    let theirs = String::from_utf8(out.stdout).unwrap();
    assert_eq!(theirs.lines().count(), chunks.len(), "{what}: {err}");
    for (line, &chunk) in theirs.lines().zip(chunks) {
        let mine = ours(&image, chunk);
        let without_phys = |s: &str| {
            let f: Vec<&str> = s.split(' ').collect();
            format!("{} {} {}", f[0], f[1], f[3])
        };
        if matches!(line.split(' ').nth(1), Some("0" | "2")) {
            assert_eq!(without_phys(&mine), without_phys(line), "{what}");
        } else {
            assert_eq!(mine, line, "{what}");
        }
    }
}

fn all_chunks<S: Storage>(image: &Image<S>) -> Vec<u64> {
    (0..image.size().div_ceil(image.geometry().chunk_size)).collect()
}

#[test]
fn both_readers_agree_on_klein() {
    let (Some(reader), Some(path)) = (reader(), sample("klein.asif")) else {
        return;
    };
    let chunks = all_chunks(&Image::open(&path).unwrap());
    compare(&reader, &path, &chunks, "klein.asif");
}

/// Of the half terabyte only the allocated chunks and 1000 empty ones chosen at random.
#[test]
fn both_readers_agree_on_gross() {
    let (Some(reader), Some(path)) = (reader(), sample("gross.asif")) else {
        return;
    };
    let image = Image::open(&path).unwrap();
    let all = all_chunks(&image);
    let (mut used, mut empty) = (vec![], vec![]);
    for &c in &all {
        match image.chunk_state(c).unwrap() {
            ChunkState::Full(_) | ChunkState::Partial(_) => used.push(c),
            _ => empty.push(c),
        }
    }
    assert!(!used.is_empty() && empty.len() > 1000);
    let mut seed: u64 = 0x5EED;
    let random = (0..1000).map(|_| {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005u64)
            .wrapping_add(1_442_695_040_888_963_407);
        empty[(seed >> 33) as usize % empty.len()]
    });
    used.extend(random);
    compare(&reader, &path, &used, "gross.asif");
}

/// A random image that every reader must accept: full, partial and unmapped chunks, partial
/// chunks with all sector states and a short last chunk, in one or more tables.
fn random_image(seed: u64) -> Vec<u8> {
    let mut r = seed;
    let mut next = |n: u64| {
        r = r
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (r >> 33) % n
    };
    let cs = [32768u64, 1 << 20][next(2) as usize];
    let per_chunk = cs / 512;
    let mut b = ImageBuilder::with_chunk_size(cs);
    let per_table = b.chunks_per_table();
    // Up to three tables; the last chunk may be short.
    let chunks = 1 + next(3 * per_table.min(3000));
    let sectors = (chunks - 1) * per_chunk + 1 + next(per_chunk);
    let tables = chunks.div_ceil(per_table) + next(2);
    b = b
        .size_sectors(sectors)
        .max_sectors(tables * per_table * per_chunk);
    for _ in 0..next(12) {
        let chunk = next(chunks);
        let data = pseudo_random(next(1 << 40), cs as usize);
        b = match next(4) {
            0 => b.full(chunk, &data),
            1 => b.unmapped(chunk),
            _ => {
                let states: Vec<u8> = (0..per_chunk).map(|_| next(3) as u8).collect();
                b.partial(chunk, &data, &states)
            }
        };
    }
    b.build()
}

#[test]
fn both_readers_agree_on_random_images() {
    let Some(reader) = reader() else { return };
    let dir = tempfile::tempdir().unwrap();
    for seed in 0..50 {
        let file = dir.path().join(format!("{seed}.asif"));
        std::fs::write(&file, random_image(seed)).unwrap();
        let image = Image::open(&file).unwrap();
        assert_eq!(image.check().unwrap().problems, Vec::<String>::new());
        // Every chunk with data, the first, the last and 50 others.
        let all = all_chunks(&image);
        let mut chunks: Vec<u64> = all
            .iter()
            .copied()
            .filter(|&c| image.chunk_state(c).unwrap() != ChunkState::Uninitialized)
            .collect();
        let last = *all.last().unwrap();
        chunks.extend([0, last]);
        chunks.extend((0..50).map(|i| (i * 7919 + seed * 31) % (last + 1)));
        compare(&reader, &file, &chunks, &format!("seed {seed}"));
    }
}
