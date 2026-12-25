//! Shared test helpers: in-memory storage, an image builder and skip reporting.
#![allow(dead_code)] // each integration test uses a different subset

use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use asif::Storage;
use asif::encrypted::{EncryptedStorage, EncryptionHeader, Keys, new_header};

pub const BLOCK: u64 = 512;

/// Report a skipped test visibly (stderr is shown even when the test passes with `--nocapture`
/// and, unlike `eprintln!`, is not swallowed by the harness capture).
pub fn skip(reason: &str) {
    let _ = writeln!(io::stderr(), "skipped: {reason}");
}

/// Report a test skipped because user namespaces (`unshare --user`) cannot be used here, for
/// example on Ubuntu, where AppArmor restricts them. `ASIF_REQUIRE_USERNS=1`, which CI sets,
/// makes that a failure, so such tests are never skipped unseen there.
pub fn skip_without_namespaces(reason: &str) {
    assert!(
        std::env::var_os("ASIF_REQUIRE_USERNS").is_none_or(|v| v != "1"),
        "ASIF_REQUIRE_USERNS=1, but {reason}"
    );
    skip(reason);
}

/// True if `unshare` with these options can run a program; otherwise false after reporting a
/// skip with [`skip_without_namespaces`].
pub fn namespaces_usable(options: &[&str]) -> bool {
    let run = std::process::Command::new("unshare")
        .args(options)
        .arg("true")
        .stdin(std::process::Stdio::null())
        .output();
    let reason = match run {
        Ok(o) if o.status.success() => return true,
        Ok(o) => format!(
            "unshare {} does not work here: {}",
            options.join(" "),
            String::from_utf8_lossy(&o.stderr).trim()
        ),
        Err(e) => format!("unshare cannot be started: {e}"),
    };
    skip_without_namespaces(&reason);
    false
}

/// Directory holding the Apple sample images: `ASIF_TEST_IMAGES`, else the directory that
/// contains the repository.
pub fn test_images_dir() -> PathBuf {
    match std::env::var_os("ASIF_TEST_IMAGES") {
        Some(p) => PathBuf::from(p),
        None => PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.."),
    }
}

/// Path of a sample image, or `None` (after reporting a skip) if it is missing.
pub fn sample(name: &str) -> Option<PathBuf> {
    let p = test_images_dir().join(name);
    if p.is_file() {
        Some(p)
    } else {
        skip(&format!("sample image {} not found", p.display()));
        None
    }
}

/// How the storage an image uses is built on its file: the file itself, or the decrypted view
/// of an encrypted file. Tests that take a stack run on both, with faults and crashes always
/// on the outer file.
pub trait Stack: Clone + Send + Sync + 'static {
    /// The storage the image uses, on top of a file of type `B`.
    type On<B: Storage>: Storage;
    /// The file that holds the plain image `image`.
    fn file(&self, image: Vec<u8>) -> Vec<u8>;
    /// The storage the image uses, on top of the file `base`.
    fn on<B: Storage>(&self, base: B) -> Self::On<B>;
    /// What a write to the file writes to the image: the plaintext of `op` if it is a write.
    fn plain_data(&self, op: &Op) -> Option<Vec<u8>>;
}

/// The image is the file.
#[derive(Clone)]
pub struct Plain;

impl Stack for Plain {
    type On<B: Storage> = B;
    fn file(&self, image: Vec<u8>) -> Vec<u8> {
        image
    }
    fn on<B: Storage>(&self, base: B) -> B {
        base
    }
    fn plain_data(&self, op: &Op) -> Option<Vec<u8>> {
        match op {
            Op::Write { data, .. } => Some(data.clone()),
            _ => None,
        }
    }
}

/// The image is the decrypted payload of an encrypted file, always with the same keys.
#[derive(Clone)]
pub struct Encrypted {
    header: EncryptionHeader,
    keys: [u8; 52],
}

impl Encrypted {
    pub fn new() -> Self {
        let (header, keys) = new_header(b"pw", 1000).unwrap();
        Encrypted {
            header,
            keys: *keys.to_bytes(),
        }
    }
}

impl Default for Encrypted {
    fn default() -> Self {
        Self::new()
    }
}

impl Stack for Encrypted {
    type On<B: Storage> = EncryptedStorage<B>;
    fn file(&self, image: Vec<u8>) -> Vec<u8> {
        let file = MemStorage::new(self.header.serialize());
        self.on(file.clone()).write_all_at(&image, 0).unwrap();
        file.bytes()
    }
    fn on<B: Storage>(&self, base: B) -> EncryptedStorage<B> {
        EncryptedStorage::new(base, &self.header, Keys::from_bytes(&self.keys)).unwrap()
    }
    /// Writes of the encrypted storage are whole blocks after the header; others are `None`.
    fn plain_data(&self, op: &Op) -> Option<Vec<u8>> {
        let Op::Write { off, data } = op else {
            return None;
        };
        let start = off.checked_sub(self.header.data_offset)?;
        if !start.is_multiple_of(512) || !data.len().is_multiple_of(512) || data.is_empty() {
            return None;
        }
        let file = MemStorage::new(self.header.serialize());
        file.write_all_at(data, *off).unwrap();
        let mut plain = vec![0; data.len()];
        self.on(file).read_exact_at(&mut plain, start).unwrap();
        Some(plain)
    }
}

#[derive(Default)]
struct Inner {
    data: Vec<u8>,
    log: Vec<(u64, usize)>,
    /// Reads overlapping this byte range fail with EIO.
    fail: Option<(u64, u64)>,
}

/// In-memory [`Storage`]; clones share the same bytes.
#[derive(Clone, Default)]
pub struct MemStorage(Arc<Mutex<Inner>>);

impl MemStorage {
    pub fn new(data: Vec<u8>) -> Self {
        MemStorage(Arc::new(Mutex::new(Inner {
            data,
            ..Inner::default()
        })))
    }
    pub fn bytes(&self) -> Vec<u8> {
        self.0.lock().unwrap().data.clone()
    }
    /// All `(offset, len)` read calls since the last [`clear_log`](Self::clear_log).
    pub fn read_log(&self) -> Vec<(u64, usize)> {
        self.0.lock().unwrap().log.clone()
    }
    pub fn clear_log(&self) {
        self.0.lock().unwrap().log.clear();
    }
    /// Make every read overlapping `start..end` fail with an I/O error.
    pub fn fail_reads(&self, start: u64, end: u64) {
        self.0.lock().unwrap().fail = Some((start, end));
    }
    pub fn poke(&self, off: usize, bytes: &[u8]) {
        self.0.lock().unwrap().data[off..off + bytes.len()].copy_from_slice(bytes);
    }
}

impl Storage for MemStorage {
    fn len(&self) -> io::Result<u64> {
        Ok(self.0.lock().unwrap().data.len() as u64)
    }
    fn read_exact_at(&self, buf: &mut [u8], off: u64) -> io::Result<()> {
        let mut g = self.0.lock().unwrap();
        g.log.push((off, buf.len()));
        let end = off + buf.len() as u64;
        if let Some((s, e)) = g.fail
            && off < e
            && end > s
        {
            return Err(io::Error::from_raw_os_error(5));
        }
        if end > g.data.len() as u64 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        buf.copy_from_slice(&g.data[off as usize..end as usize]);
        Ok(())
    }
    fn write_all_at(&self, buf: &[u8], off: u64) -> io::Result<()> {
        let mut g = self.0.lock().unwrap();
        let end = off as usize + buf.len();
        if g.data.len() < end {
            g.data.resize(end, 0);
        }
        g.data[off as usize..end].copy_from_slice(buf);
        Ok(())
    }
    fn set_len(&self, len: u64) -> io::Result<()> {
        self.0.lock().unwrap().data.resize(len as usize, 0);
        Ok(())
    }
    fn sync_data(&self) -> io::Result<()> {
        Ok(())
    }
    fn punch_hole(&self, off: u64, len: u64) -> io::Result<()> {
        let mut g = self.0.lock().unwrap();
        let end = ((off + len) as usize).min(g.data.len());
        if (off as usize) < end {
            g.data[off as usize..end].fill(0);
        }
        Ok(())
    }
}

/// One mutating call on a [`SimStorage`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Op {
    Write { off: u64, data: Vec<u8> },
    SetLen(u64),
    Sync,
    Punch { off: u64, len: u64 },
}

impl Op {
    /// Apply the operation to a plain byte image.
    pub fn apply(&self, file: &mut Vec<u8>) {
        match self {
            Op::Write { off, data } => {
                let (start, end) = (*off as usize, *off as usize + data.len());
                if file.len() < end {
                    file.resize(end, 0);
                }
                file[start..end].copy_from_slice(data);
            }
            Op::SetLen(len) => file.resize(*len as usize, 0),
            Op::Sync => {}
            Op::Punch { off, len } => {
                let end = ((off + len) as usize).min(file.len());
                if (*off as usize) < end {
                    file[*off as usize..end].fill(0);
                }
            }
        }
    }
}

/// An injected failure: the error number, and how many bytes of a write still get through.
#[derive(Clone, Copy, Debug)]
pub struct Fault {
    pub errno: i32,
    pub written: usize,
}

type FaultRule = Box<dyn FnMut(&Op) -> Option<Fault> + Send>;

#[derive(Default)]
struct SimInner {
    /// Content before the first logged operation.
    initial: Vec<u8>,
    ops: Vec<Op>,
    /// Indexes in `ops` of writes that were cut short.
    short: Vec<usize>,
    rule: Option<FaultRule>,
}

/// Simulated disk: a [`MemStorage`] that logs every mutating call in order, can make chosen ones
/// fail, and knows what a crash may leave. Failed calls are not logged, except for the bytes a
/// short write still stored.
///
/// Two assumptions about real disks:
/// - An overwrite of one aligned 512-byte sector is never cut short, neither by a crash nor by an
///   error. The write procedure relies on that for its metadata sectors (see the design). If a
///   test cuts such a write short anyway, a crash drops the sector, but a later sync still makes
///   the half sector durable, so a retry has to replace it.
/// - Changes stay loose after a failed sync, and a later successful one makes them durable. Linux
///   is worse: it may drop them after the error and report success the next time. No test can
///   show that here; the image must therefore not trust any sync after a failed one.
#[derive(Clone, Default)]
pub struct SimStorage {
    pub mem: MemStorage,
    inner: Arc<Mutex<SimInner>>,
}

impl SimStorage {
    pub fn new(data: Vec<u8>) -> Self {
        SimStorage {
            inner: Arc::new(Mutex::new(SimInner {
                initial: data.clone(),
                ..SimInner::default()
            })),
            mem: MemStorage::new(data),
        }
    }
    pub fn bytes(&self) -> Vec<u8> {
        self.mem.bytes()
    }
    pub fn ops(&self) -> Vec<Op> {
        self.inner.lock().unwrap().ops.clone()
    }
    pub fn op_count(&self) -> usize {
        self.inner.lock().unwrap().ops.len()
    }
    /// The operations logged since the last call, removing them from the log. What they did
    /// counts as durable from now on.
    pub fn take_ops(&self) -> Vec<Op> {
        let mut g = self.inner.lock().unwrap();
        g.initial = self.mem.bytes();
        g.short.clear();
        std::mem::take(&mut g.ops)
    }
    /// What the disk may hold after a crash now: everything before the last `sync_data`, and
    /// different subsets of the sectors written and of the length and hole changes since then.
    pub fn crash_images(&self, seed: u64) -> impl Iterator<Item = Vec<u8>> {
        let mut now = None;
        self.for_each_crash(|_, state| now = Some(state.clone()));
        let now = now.expect("there is always a state before the first operation");
        let subsets = now.subsets(seed).into_iter();
        subsets.map(move |keep| now.image(&keep))
    }
    /// Call `visit` for a crash before the first logged operation and after each of them, with
    /// the number of operations until then.
    pub fn for_each_crash(&self, mut visit: impl FnMut(usize, &CrashState)) {
        let g = self.inner.lock().unwrap();
        let (ops, short) = (g.ops.clone(), g.short.clone());
        let mut state = CrashState {
            synced: g.initial.clone(),
            current: g.initial.clone(),
            loose: vec![],
        };
        drop(g);
        visit(0, &state);
        for (i, op) in ops.iter().enumerate() {
            state.apply(op, short.contains(&i));
            visit(i + 1, &state);
        }
    }
    /// Ask `rule` before every mutating call whether it fails.
    pub fn fail_if(&self, rule: impl FnMut(&Op) -> Option<Fault> + Send + 'static) {
        self.inner.lock().unwrap().rule = Some(Box::new(rule));
    }
    /// Let the first `n` mutating calls pass and fail exactly the next one.
    pub fn fail_nth(&self, n: usize, errno: i32) {
        let mut seen = 0;
        self.fail_if(move |_| {
            seen += 1;
            (seen == n + 1).then_some(Fault { errno, written: 0 })
        });
    }
    pub fn heal(&self) {
        self.inner.lock().unwrap().rule = None;
    }

    fn run(&self, op: Op) -> io::Result<()> {
        let mut g = self.inner.lock().unwrap();
        let fault = g.rule.as_mut().and_then(|r| r(&op));
        let op = match (fault, op) {
            (None, op) => op,
            (Some(f), Op::Write { off, mut data }) if f.written > 0 => {
                data.truncate(f.written);
                Op::Write { off, data }
            }
            (Some(f), _) => return Err(io::Error::from_raw_os_error(f.errno)),
        };
        match &op {
            Op::Write { off, data } => self.mem.write_all_at(data, *off)?,
            Op::SetLen(len) => self.mem.set_len(*len)?,
            Op::Sync => self.mem.sync_data()?,
            Op::Punch { off, len } => self.mem.punch_hole(*off, *len)?,
        }
        if fault.is_some() {
            let index = g.ops.len();
            g.short.push(index);
        }
        g.ops.push(op);
        fault.map_or(Ok(()), |f| Err(io::Error::from_raw_os_error(f.errno)))
    }
}

impl Storage for SimStorage {
    fn len(&self) -> io::Result<u64> {
        self.mem.len()
    }
    fn read_exact_at(&self, buf: &mut [u8], off: u64) -> io::Result<()> {
        self.mem.read_exact_at(buf, off)
    }
    fn write_all_at(&self, buf: &[u8], off: u64) -> io::Result<()> {
        self.run(Op::Write {
            off,
            data: buf.to_vec(),
        })
    }
    fn set_len(&self, len: u64) -> io::Result<()> {
        self.run(Op::SetLen(len))
    }
    fn sync_data(&self) -> io::Result<()> {
        self.run(Op::Sync)
    }
    fn punch_hole(&self, off: u64, len: u64) -> io::Result<()> {
        self.run(Op::Punch { off, len })
    }
}

/// A disk with a volatile cache at one point of time.
#[derive(Clone)]
pub struct CrashState {
    /// Content at the last sync.
    synced: Vec<u8>,
    /// Content that a program sees.
    current: Vec<u8>,
    /// Changes since the last sync, and whether they are a torn metadata sector. A disk does not
    /// tear sectors, so such a one is dropped at a crash; but it must be replaced before the next
    /// sync, which would make it durable.
    loose: Vec<(Op, bool)>,
}

impl CrashState {
    fn apply(&mut self, op: &Op, short: bool) {
        op.apply(&mut self.current);
        match op {
            Op::Sync => {
                for (op, _) in self.loose.drain(..) {
                    op.apply(&mut self.synced);
                }
            }
            // The disk gets whole sectors with their content at that time.
            Op::Write { off, data } => {
                let last = off + data.len() as u64;
                let torn = short && data.len() < 512;
                for pos in (off / 512 * 512..last).step_by(512) {
                    let start = pos as usize;
                    let end = (start + 512).min(self.current.len());
                    let data = self.current[start..end].to_vec();
                    self.loose.push((Op::Write { off: pos, data }, torn));
                }
            }
            other => self.loose.push((other.clone(), false)),
        }
    }

    /// Which of the loose changes arrive: none, all, single ones, all but single ones, and
    /// random ones.
    fn subsets(&self, seed: u64) -> Vec<Vec<bool>> {
        let n = self.loose.len();
        let mut subsets = vec![vec![false; n], vec![true; n]];
        for i in (0..n).step_by(n / 12 + 1).chain(n.checked_sub(1)) {
            subsets.push((0..n).map(|k| k == i).collect());
            subsets.push((0..n).map(|k| k != i).collect());
        }
        for r in 0..4 {
            let bits = pseudo_random(seed ^ r, n);
            subsets.push(bits.iter().map(|b| b & 1 == 1).collect());
        }
        subsets.sort_unstable();
        subsets.dedup();
        subsets
    }

    fn image(&self, keep: &[bool]) -> Vec<u8> {
        let mut file = self.synced.clone();
        for ((op, torn), keep) in self.loose.iter().zip(keep) {
            if *keep && !torn {
                op.apply(&mut file);
            }
        }
        file
    }

    /// What the disk may hold after a crash, see [`SimStorage::crash_images`].
    pub fn images(&self, seed: u64) -> impl Iterator<Item = Vec<u8>> {
        let subsets = self.subsets(seed).into_iter();
        subsets.map(|keep| self.image(&keep))
    }
}

/// Bitmap state value helpers (two bits per sector).
pub fn bitmap_bytes(states: &[u8]) -> Vec<u8> {
    let mut v = vec![0u8; states.len().div_ceil(4)];
    for (i, &s) in states.iter().enumerate() {
        v[i / 4] |= (s & 3) << (2 * (i % 4));
    }
    v
}

pub const STATUS_FULL: u64 = 1 << 62;
pub const STATUS_UNMAPPED: u64 = 2 << 62;
pub const STATUS_PARTIAL: u64 = 3 << 62;

/// Builds ASIF images, by default with 512-byte sectors. With the default 32 KiB chunk size one table holds
/// exactly one group (2048 data chunks), so table `t` covers logical chunks `t*2048..`.
/// With 1 MiB chunks a table holds 63 groups.
pub struct ImageBuilder {
    chunk_size: u64,
    block: u64,
    sector_count: u64,
    max_sector_count: u64,
    dir_offsets: [u64; 2],
    versions: [u64; 2],
    dirs: [BTreeMap<usize, u64>; 2],
    /// table index -> (physical chunk, entries)
    tables: BTreeMap<usize, (u64, Vec<u64>)>,
    /// Contents of all physical chunks by number; `chunks[0]` is the header chunk. New chunks
    /// are appended on demand.
    chunks: Vec<Vec<u8>>,
    truncate_to: Option<u64>,
    last_partial_len: Option<u64>,
}

impl Default for ImageBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl ImageBuilder {
    pub fn new() -> Self {
        Self::with_chunk_size(32768)
    }

    pub fn with_chunk_size(chunk_size: u64) -> Self {
        Self::with_geometry(chunk_size, BLOCK)
    }

    pub fn with_geometry(chunk_size: u64, block: u64) -> Self {
        let mut b = ImageBuilder {
            chunk_size,
            block,
            sector_count: 0,
            max_sector_count: 0,
            dir_offsets: [0x200, 0x4000],
            versions: [1, 1],
            dirs: [BTreeMap::new(), BTreeMap::new()],
            tables: BTreeMap::new(),
            chunks: vec![vec![0u8; chunk_size as usize]],
            truncate_to: None,
            last_partial_len: None,
        };
        // Two tables worth of address space by default.
        let per_table = b.chunks_per_table() * chunk_size / block;
        b.max_sector_count = 2 * per_table;
        b.sector_count = 8 * chunk_size / block;
        b
    }

    fn n(&self) -> u64 {
        4 * self.block
    }
    fn groups_per_table(&self) -> u64 {
        self.chunk_size / (8 * (self.n() + 1))
    }
    pub fn chunks_per_table(&self) -> u64 {
        self.groups_per_table() * self.n()
    }
    pub fn chunk_size(&self) -> u64 {
        self.chunk_size
    }
    pub fn table_count(&self) -> u64 {
        (self.max_sector_count * self.block).div_ceil(self.chunks_per_table() * self.chunk_size)
    }

    pub fn size_sectors(mut self, s: u64) -> Self {
        self.sector_count = s;
        self
    }
    pub fn max_sectors(mut self, s: u64) -> Self {
        self.max_sector_count = s;
        self
    }
    /// Move the two directory copies (default 0x200 and 0x4000).
    pub fn dir_offsets(mut self, a: u64, b: u64) -> Self {
        self.dir_offsets = [a, b];
        self
    }
    pub fn dir_versions(mut self, a: u64, b: u64) -> Self {
        self.versions = [a, b];
        self
    }
    /// Cut the finished file to `len` bytes.
    pub fn truncate_file(mut self, len: u64) -> Self {
        self.truncate_to = Some(len);
        self
    }
    /// Keep only `len` bytes of the last allocated chunk (a truncated final physical chunk).
    pub fn truncate_last_chunk(mut self, len: u64) -> Self {
        self.last_partial_len = Some(len);
        self
    }

    /// Number of physical chunks so far, which is the number the next new one will get.
    pub fn chunk_count(&self) -> u64 {
        self.chunks.len() as u64
    }

    /// Append a zeroed physical chunk and return its number.
    pub fn alloc_chunk(&mut self) -> u64 {
        self.chunks.push(vec![0u8; self.chunk_size as usize]);
        (self.chunks.len() - 1) as u64
    }

    fn ensure_table(&mut self, t: usize) {
        if self.tables.contains_key(&t) {
            return;
        }
        let phys = self.alloc_chunk();
        let count = (self.groups_per_table() * (self.n() + 1)) as usize;
        self.tables.insert(t, (phys, vec![0; count]));
        self.dirs[0].insert(t, phys);
        self.dirs[1].insert(t, phys);
    }

    /// (table, data index, bitmap index, bitmap byte offset) of a logical chunk.
    fn place(&self, chunk: u64) -> (usize, usize, usize, u64) {
        let t = chunk / self.chunks_per_table();
        let i = chunk % self.chunks_per_table();
        let base = (i / self.n()) * (self.n() + 1);
        let k = i % self.n();
        (
            t as usize,
            (base + k) as usize,
            (base + self.n()) as usize,
            k * (self.chunk_size / self.n()),
        )
    }

    /// Set the raw data entry of a logical chunk.
    pub fn raw_entry(mut self, chunk: u64, raw: u64) -> Self {
        let (t, d, _, _) = self.place(chunk);
        self.ensure_table(t);
        self.tables.get_mut(&t).unwrap().1[d] = raw;
        self
    }
    /// Set the raw bitmap entry of the group containing `chunk`.
    pub fn raw_bitmap_entry(mut self, chunk: u64, raw: u64) -> Self {
        let (t, _, b, _) = self.place(chunk);
        self.ensure_table(t);
        self.tables.get_mut(&t).unwrap().1[b] = raw;
        self
    }
    /// Set a raw directory entry in one copy (0 or 1).
    pub fn raw_dir_entry(mut self, copy: usize, table: usize, raw: u64) -> Self {
        self.dirs[copy].insert(table, raw);
        self
    }
    /// Set a raw directory entry in both copies.
    pub fn raw_dir_entry_both(self, table: usize, raw: u64) -> Self {
        self.raw_dir_entry(0, table, raw)
            .raw_dir_entry(1, table, raw)
    }

    /// Store `data` (zero padded to a chunk) in a new physical chunk; returns its number.
    pub fn put_chunk(&mut self, data: &[u8]) -> u64 {
        let p = self.alloc_chunk();
        self.chunks[p as usize][..data.len()].copy_from_slice(data);
        p
    }

    /// Logical chunk fully allocated with `data` (zero padded).
    pub fn full(mut self, chunk: u64, data: &[u8]) -> Self {
        self = self.raw_entry(chunk, 0); // allocate the table first: tables precede their data
        let p = self.put_chunk(data);
        self.raw_entry(chunk, STATUS_FULL | p)
    }
    /// Logical chunk marked unmapped.
    pub fn unmapped(self, chunk: u64) -> Self {
        self.raw_entry(chunk, STATUS_UNMAPPED)
    }
    /// Logical chunk partially allocated: physical content `data`, sector states `states`
    /// (one value 0..=3 per sector, missing sectors are 0).
    pub fn partial(mut self, chunk: u64, data: &[u8], states: &[u8]) -> Self {
        // Bitmap first, so the data chunk is the last physical chunk of the file.
        self = self.set_bitmap(chunk, &bitmap_bytes(states));
        let p = self.put_chunk(data);
        self.raw_entry(chunk, STATUS_PARTIAL | p)
    }
    /// Write raw bitmap bytes for `chunk`, allocating the group's bitmap chunk if needed.
    pub fn set_bitmap(mut self, chunk: u64, bytes: &[u8]) -> Self {
        let (t, _, b, off) = self.place(chunk);
        self.ensure_table(t);
        let mut bm = self.tables[&t].1[b];
        if bm == 0 {
            bm = self.alloc_chunk();
            self.tables.get_mut(&t).unwrap().1[b] = bm;
        }
        let off = off as usize;
        self.chunks[bm as usize][off..off + bytes.len()].copy_from_slice(bytes);
        self
    }

    fn header(&self) -> [u8; 512] {
        let mut h = [0u8; 512];
        h[0..4].copy_from_slice(b"shdw");
        h[4..8].copy_from_slice(&1u32.to_be_bytes());
        h[8..12].copy_from_slice(&0x200u32.to_be_bytes());
        h[0x10..0x18].copy_from_slice(&self.dir_offsets[0].to_be_bytes());
        h[0x18..0x20].copy_from_slice(&self.dir_offsets[1].to_be_bytes());
        h[0x20..0x30].copy_from_slice(&[0xAB; 16]);
        h[0x30..0x38].copy_from_slice(&self.sector_count.to_be_bytes());
        h[0x38..0x40].copy_from_slice(&self.max_sector_count.to_be_bytes());
        h[0x40..0x44].copy_from_slice(&(self.chunk_size as u32).to_be_bytes());
        h[0x44..0x46].copy_from_slice(&(self.block as u16).to_be_bytes());
        h[0x4C..0x50].copy_from_slice(&0xFFFF_FFFFu32.to_be_bytes());
        h
    }

    /// Assemble the image file.
    pub fn build(mut self) -> Vec<u8> {
        let header = self.header();
        let mut c0 = std::mem::take(&mut self.chunks[0]);
        c0[..512].copy_from_slice(&header);
        for copy in 0..2 {
            let off = self.dir_offsets[copy] as usize;
            c0[off..off + 8].copy_from_slice(&self.versions[copy].to_be_bytes());
            for (&t, &raw) in &self.dirs[copy] {
                let o = off + 8 + 8 * t;
                c0[o..o + 8].copy_from_slice(&raw.to_be_bytes());
            }
        }
        self.chunks[0] = c0;
        for (&_t, (phys, entries)) in &self.tables {
            let c = &mut self.chunks[*phys as usize];
            for (i, e) in entries.iter().enumerate() {
                c[8 * i..8 * i + 8].copy_from_slice(&e.to_be_bytes());
            }
        }
        let mut out: Vec<u8> = self.chunks.concat();
        if let Some(l) = self.last_partial_len {
            let keep = out.len() as u64 - self.chunk_size + l;
            out.truncate(keep as usize);
        }
        if let Some(l) = self.truncate_to {
            out.truncate(l as usize);
        }
        out
    }

    pub fn build_storage(self) -> MemStorage {
        MemStorage::new(self.build())
    }
}

/// Deterministic pseudo-random bytes (xorshift), never all zero or 0xEE patterns by design.
pub fn pseudo_random(seed: u64, len: usize) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        })
        .collect()
}
