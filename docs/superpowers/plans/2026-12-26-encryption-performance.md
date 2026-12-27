# Faster Encrypted Images Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Make encrypted images several times faster: keys set up once, zeros in new space written lazily, crypto of large runs spread over threads.

**Architecture:** All code changes are inside `crates/asif/src/encrypted/storage.rs` (`EncryptedStorage<S>`). The `Storage` trait, the ASIF writer, the format and the command line stay unchanged. A benchmark script joins `scripts/`, and the numbers go into `docs/testing.md`.

**Tech Stack:** Rust (MSRV 1.89), existing RustCrypto `aes` 0.9, `cbc` 0.2, `hmac` 0.13, `sha1` 0.11 (all with `zeroize`), `std::thread::scope`, `proptest`.

**Spec:** `docs/superpowers/specs/2026-12-26-encryption-performance-design.md` (approved 2026-12-26).

## Global Constraints

- No new dependencies (also none in dev-dependencies); threads only from `std::thread::scope`.
- `unsafe_code = "forbid"` stays; crypto only through the RustCrypto crates; CBC chaining stays in `cbc` (no hand-made interleaving of chains).
- The bytes of the image file at every `sync_data` must be exactly what they are today (encrypted zeros in every block that was grown into and not written).
- The torn-block protection in `write_blocks` (snapshot of the old ciphertext, restore, otherwise an error that is no "no room") stays unchanged.
- Key material lives only in types that zeroize on drop (`Aes256` with `aes/zeroize`, `Hmac<Sha1>` whose `Sha1Core` zeroizes with `sha1/zeroize`); no `Debug` for anything holding it.
- Everything in the repository is in English. Commit trailer: `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`; commits as the repo's configured user.
- Heavy commands run inside `systemd-run --user --scope -q -p MemoryMax=6G -p MemorySwapMax=0 -p CPUQuota=600% -p OOMPolicy=continue timeout <s> nice ...`, at most `-j2`, never under `/tmp`. Never `sudo`. Never push.
- Checks before every commit: `cargo fmt --all --check`, `cargo clippy --workspace --all-targets --locked -- -D warnings`, and the tests named in the task.

## Review Focus

1. A process that grows an encrypted image and is killed before `sync_data`: on reopen the file must be valid (shorter, never a header plus a non-whole number of blocks) — pinned by the reopen check in Task 2's property test and the existing crash tests on encrypted storage.
2. A write into the lazy range that lands after a gap (FUSE threads answer out of order): the gap must read as zeros before and after `sync_data` — Task 2, `write_after_a_gap_in_the_lazy_range`.
3. `punch_hole` and `set_len` shrinking that reach into the lazy range: no zeros get written there, and the length stays right — Task 2, `shrinking_inside_the_lazy_range` and the model property test with `Sync` ops.
4. Runs just below, at and above the parallel threshold, and runs not starting at block 0: same bytes as the serial code — Task 3, `parallel_and_serial_crypto_agree`.
5. A full disk during the zeros that `sync_data` writes: the error reaches the caller (the ASIF flush poisons then) and no torn block stays — Task 2, `sync_failure_is_reported` plus the existing fault tests run on encrypted storage.

---

### Task 1: Keys set up once

**Files:**
- Modify: `crates/asif/src/encrypted/storage.rs` (struct fields, `new`, `iv`, `encrypt`, `decrypt`)

**Interfaces:**
- Consumes: `Keys::aes_key() -> &[u8; 32]`, `Keys::hmac_key() -> &[u8; 20]` (crate-private, `keys.rs`).
- Produces: `EncryptedStorage` fields `cipher: Aes256` and `mac: Hmac<Sha1>` (keyed once in `new`); the field `keys` goes away (the `Keys` passed to `new` is dropped, and so zeroized, at the end of `new`). `encrypt(&self, n: u64, block: &mut [u8]) -> io::Result<()>` and `decrypt(...)` keep their signatures. Task 3 relies on `cipher` and `mac` being `Sync`.

- [ ] **Step 1: Baseline.** Run `cargo test -p asif --lib encrypted --locked` (in the scope). Expected: PASS. The known-answer tests `block_cipher_known_answer` and `block_iv_is_derived_from_the_block_number` pin the bytes; they must pass unchanged after this task.
- [ ] **Step 2: Implement.** In `new`, build `Aes256::new(keys.aes_key().into())` and `<Hmac<Sha1> as KeyInit>::new_from_slice(keys.hmac_key())`. `iv(n)` clones `self.mac`, updates with `n` as u32 big-endian, takes the first 16 bytes. `encrypt`/`decrypt` use `cbc::Encryptor::<Aes256>::inner_iv_init(self.cipher.clone(), &iv.into())` (and `Decryptor`). Update the struct doc comment (the keys are kept as set-up cipher and MAC state).
- [ ] **Step 3: Verify.** `cargo test -p asif --lib encrypted --locked` PASS; `cargo test -p asif --locked --test encrypted` PASS (sample tests stay ignored without the env variables).
- [ ] **Step 4: Measure (no commit of results).** Build the release CLI (`cargo build --release --locked -j2`) and run, as in the spec's table, `to-raw` of an encrypted 2 GiB image: `/home/dj/projects/asif-linux/perf/bench.sh` with `REPS=1` prints the line `to-raw enc`; note before/after in the report (before: about 547 MB/s).
- [ ] **Step 5: Commit** `perf: set up the cipher and the HMAC key once per encrypted image`.

### Task 2: Zeros in new space written lazily

**Files:**
- Modify: `crates/asif/src/encrypted/storage.rs` (new field, `len`, `read_exact_at`, `write_all_at`, `set_len`, `punch_hole`, `sync_data`, docs; tests)

**Interfaces:**
- Consumes: Task 1's struct.
- Produces: field `lazy_end: AtomicU64` — the logical payload length when it is past the inner file's payload end, else 0; changed only while `resize` is held exclusively, read while it is held shared. Semantics, with `materialized = payload_len()?` (the inner file's payload length, still checked for whole blocks):
  - `len()` = `max(materialized, lazy_end)`; an inner length that is not header plus whole blocks is still `InvalidData`.
  - `read_exact_at`: past `len()` is `UnexpectedEof`; bytes at or past `materialized` read as zeros without touching the inner storage; below it as today.
  - `write_all_at`: if the end is at or below `materialized`, as today (shared). Otherwise exclusive, as today (gap from `materialized` to the write's first block filled with encrypted zeros, then the blocks); afterwards, if `lazy_end` is not past the new inner end, set it to 0.
  - `set_len(new)` (rounded up as today): if `new < materialized`, cut the inner file and set `lazy_end = 0`; else set `lazy_end = new` if `new > materialized`, else 0. Never writes zeros.
  - `punch_hole`: zeros only over the part below `materialized`; the lazy part is zeros already.
  - `sync_data`: exclusive; `write_zeros(materialized, lazy_end, materialized)` if `lazy_end > materialized`, set `lazy_end = 0`, then `inner.sync_data()`. A failure of the zeros is returned unchanged (`write_blocks` already restores or reports a torn block).
  - `into_inner` does not materialize (documented: like a crash before a sync).
  - Struct docs: the deviation section gains one paragraph on the lazy length (what the file holds before and after `sync_data`, and that a drop without `sync_data` leaves it as if the growth had not happened).

- [ ] **Step 1: Write the failing tests** in `mod tests`. Add a byte counter to `Mem` (`written: Arc<AtomicU64>`, added to in `write_all_at`) and a `fn reopen(mem: &Mem) -> EncryptedStorage<Mem>` that builds a new storage over the same bytes with `new_header_with(b"pw", 1000, fixed_secrets())` keys.

```rust
#[test]
fn growing_set_len_writes_nothing_until_sync() {
    let (s, mem) = empty();
    s.set_len(1 << 20).unwrap();
    assert_eq!(s.len().unwrap(), 1 << 20);
    assert_eq!(mem.bytes().len(), OFFSET);
    assert_eq!(read(&s, 4096, 8192), vec![0; 8192]);
    s.sync_data().unwrap();
    assert_eq!(mem.bytes().len(), OFFSET + (1 << 20));
    // The same bytes as zeros written explicitly.
    let (eager, eager_mem) = empty();
    eager.write_all_at(&vec![0; 1 << 20], 0).unwrap();
    assert!(mem.bytes() == eager_mem.bytes());
    assert_eq!(read(&reopen(&mem), 0, 1 << 20), vec![0; 1 << 20]);
}

#[test]
fn new_space_is_encrypted_once() {
    let (s, mem) = empty();
    s.set_len(1 << 20).unwrap();
    s.write_all_at(&pattern(1 << 20, 3), 0).unwrap();
    s.sync_data().unwrap();
    assert_eq!(mem.written(), 1 << 20);
}

#[test]
fn write_after_a_gap_in_the_lazy_range() {
    let (s, mem) = empty();
    s.set_len(1 << 20).unwrap();
    s.write_all_at(b"xyz", 512 * 1024 + 7).unwrap();
    let mut model = vec![0; 1 << 20];
    model[512 * 1024 + 7..512 * 1024 + 10].copy_from_slice(b"xyz");
    assert!(read(&s, 0, 1 << 20) == model);
    s.sync_data().unwrap();
    assert!(read(&reopen(&mem), 0, 1 << 20) == model);
}

#[test]
fn shrinking_inside_the_lazy_range() {
    let (s, mem) = empty();
    s.set_len(1 << 20).unwrap();
    s.write_all_at(&[0xAB; 4096], 0).unwrap();
    s.set_len(8192).unwrap();
    assert_eq!(s.len().unwrap(), 8192);
    assert_eq!(read(&s, 4096, 4096), vec![0; 4096]);
    s.punch_hole(4096, 1 << 20).unwrap();
    assert_eq!(mem.bytes().len(), OFFSET + 4096);
    s.sync_data().unwrap();
    assert_eq!(mem.bytes().len(), OFFSET + 8192);
    assert_eq!(read(&reopen(&mem), 0, 4096), vec![0xAB; 4096]);
}

#[test]
fn a_drop_without_sync_leaves_the_file_as_before_the_growth() {
    let (s, mem) = with_payload(0);
    s.write_all_at(&[1; 1024], 0).unwrap();
    s.set_len(1 << 20).unwrap();
    drop(s);
    assert_eq!(mem.bytes().len(), OFFSET + 1024);
    assert_eq!(reopen(&mem).len().unwrap(), 1024);
}
```

  `sync_failure_is_reported`: a `Mem` variant (or a flag on `Mem`) whose `write_all_at` fails with `io::ErrorKind::StorageFull` past a given outer length; `set_len(1 << 20)`, make writes past `OFFSET + 4096` fail, then `sync_data()` returns that error kind, and `reopen(&mem)` succeeds, has a length of whole blocks, and every byte it can read is zero.

  Adjust the existing tests to the new behavior: in `set_len_grows_with_zeros_and_shrinks` call `s.sync_data().unwrap()` before the asserts on `mem.bytes()`. In `decrypted_view_matches_a_plain_model` add `Op::Sync` (weight 1) that calls `sync_data` and then checks `read(&reopen(&mem), 0, model.len()) == model`; keep the `mem` from `empty()` for that.
- [ ] **Step 2: Run them** (`cargo test -p asif --lib encrypted::storage --locked`). Expected: the new tests FAIL (inner length after `set_len` is not `OFFSET`; written bytes are 2 MiB), the others PASS.
- [ ] **Step 3: Implement** the semantics in the Interfaces block.
- [ ] **Step 4: Verify.** `cargo test -p asif --locked` (all library tests, including `tests/write.rs`, `tests/create.rs`, `tests/crash.rs`, `tests/encrypted.rs`, whose fault and crash tests run on encrypted storage too) PASS; then `cargo test --workspace --locked` PASS. If a fault test counted the outer writes of a growth, make it count the plaintext effect instead and say so in the report; do not weaken what it checks.
- [ ] **Step 5: Measure** with `REPS=1 /home/dj/projects/asif-linux/perf/bench.sh`: note `from-raw enc`, `attach write new enc` before (130, 104 MB/s) and after.
- [ ] **Step 6: Commit** `perf: write the zeros of new encrypted space only once, at the next sync`.

### Task 3: Parallel crypto of large runs

**Files:**
- Modify: `crates/asif/src/encrypted/storage.rs` (new helper, used by `read_exact_at` and `write_blocks`; tests)

**Interfaces:**
- Consumes: Task 1's `cipher: Aes256`, `mac: Hmac<Sha1>`, `iv`.
- Produces: constants `PARALLEL_MIN: usize = 64 * 1024` and `MAX_THREADS: usize = 8`; `fn crypt_run(&self, first: u64, run: &mut [u8], encrypt: bool) -> io::Result<()>` — `run` is whole blocks starting at block `first`; it checks `first + blocks <= MAX_BLOCKS` once, then with `threads = available_parallelism().map_or(1, usize::from).min(MAX_THREADS).min(run.len() / PARALLEL_MIN).max(1)` either loops serially (threads == 1) or splits `run` into `threads` contiguous parts of whole blocks and processes them in `std::thread::scope`. The closure borrows only `cipher` and `mac` (not `self`), so no `Sync` bound on `S` is needed. Every per-block loop over whole blocks in `read_exact_at` (the run of whole blocks) and `write_blocks` (the segment) calls it.

- [ ] **Step 1: Write the failing test.**

```rust
#[test]
fn parallel_and_serial_crypto_agree() {
    let (s, _) = empty();
    for (first, blocks) in [(0, 1), (5, 127), (0, 128), (3, 129), (1000, 2051)] {
        let plain = pattern(blocks * BLOCK, first as u8);
        let mut serial = plain.clone();
        for (i, b) in serial.chunks_exact_mut(BLOCK).enumerate() {
            s.encrypt(first + i as u64, b).unwrap();
        }
        let mut parallel = plain.clone();
        s.crypt_run(first, &mut parallel, true).unwrap();
        assert!(serial == parallel, "encrypt {first} +{blocks}");
        s.crypt_run(first, &mut parallel, false).unwrap();
        assert!(parallel == plain, "decrypt {first} +{blocks}");
    }
}
```
- [ ] **Step 2: Run it.** Expected: FAIL to compile (`crypt_run` missing).
- [ ] **Step 3: Implement** `crypt_run` and use it in both loops.
- [ ] **Step 4: Verify.** `cargo test -p asif --locked` and `cargo test --workspace --locked` PASS; the attach suite alone (`cargo test -p asif-cli --test attach --locked`) PASS with nothing left behind (`mount | grep asif` empty afterwards).
- [ ] **Step 5: Tune.** With `/home/dj/projects/asif-linux/perf/bench.sh` (`REPS=1`), try `PARALLEL_MIN` 32 KiB, 64 KiB, 128 KiB and `MAX_THREADS` 4 and 8 on `to-raw enc`, `attach read enc` and `from-raw enc`; keep the best (ties: the smaller thread count) and give the table in the report.
- [ ] **Step 6: Commit** `perf: spread the crypto of large encrypted runs over threads`.

### Task 4: Benchmark script and numbers

**Files:**
- Create: `scripts/bench.sh` (from `/home/dj/projects/asif-linux/perf/bench.sh`, generalized)
- Modify: `docs/testing.md` (new section `## Performance`), `CHANGELOG.md` ([Unreleased] → `### Changed`), `docs/superpowers/specs/2026-12-26-encryption-performance-design.md` (status line), `README.md` only if it states speeds of encrypted images

**Interfaces:**
- Consumes: the release CLI after Tasks 1–3.

- [ ] **Step 1: Script.** `scripts/bench.sh DATA WORKDIR` (optional env `REPS`, default 3; `ASIF`, default `target/release/asif`): the cases of the existing script (baseline `dd` read and `cp`+`sync`, `from-raw`, `to-raw` with `cmp`, `attach` read at 1M and 128k, `attach` write into a new image and overwrite, each plain and encrypted). It refuses a WORKDIR that exists and is not empty, removes only what it created, unmounts what it attached on exit (trap), runs nothing as root, and uses `LC_ALL=C`. Header comment says how to make DATA (`head -c 2G /dev/urandom > data.raw`). shellcheck clean (`docker run --rm --network none -v "$PWD":/repo:ro -w /repo --entrypoint shellcheck rhysd/actionlint:1.7.7 scripts/bench.sh`).
- [ ] **Step 2: Measure** after: `REPS=3 scripts/bench.sh /home/dj/projects/asif-linux/perf/data.raw /home/dj/projects/asif-linux/perf/work-after` (in the scope, `timeout 2400`).
- [ ] **Step 3: Document.** `docs/testing.md` `## Performance`: machine (i5-1235U, 2 P + 8 E cores, NVMe with LUKS and btrfs, kernel), method (2 GiB random data, warm page cache, median of 3), the before table (from the spec plus `mount`: write 312 / 138–155 MB/s, read 2830–3060 / 1370–1450 MB/s, measured with a root script outside the repository on linux-apfs-rw built from master `9b5630a`, since 0.3.22 does not build on kernel 7.4) and the after table, and one line that `mount` after the change is still to be measured. CHANGELOG [Unreleased] `### Changed`: encrypted images are faster, with the main numbers. Spec status: `implemented on 2026-12-26`.
- [ ] **Step 4: Commit** `docs, scripts: benchmark script and the speed of encrypted images`.
