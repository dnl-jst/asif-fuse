# Encrypted ASIF Images Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Read, write (behind `--experimental-write`) and create the encrypted ASIF images that macOS makes with `diskutil image create blank --encrypt`.

**Architecture:** An encrypted image is the `encrcdsa` v2 container around an ordinary ASIF file. A new `EncryptedStorage<S>` implements the existing `asif::Storage` trait (hides the 16 KiB header, AES-256-CBC per 512-byte block), so the ASIF code, its crash-safe write order, FUSE and mounting stay unchanged. `AnyStorage` (plain or encrypted) lets the command line treat both kinds alike; one `open_image` entry point asks for the passphrase through a callback.

**Tech Stack:** Rust (MSRV 1.89, edition as in the workspace), RustCrypto `aes`, `cbc`, `hmac`, `sha1`, `pbkdf2`, plus `zeroize`; existing `rustix`, `fuser`, `clap`, `proptest`.

**Spec:** `docs/superpowers/specs/2026-12-25-encrypted-images-design.md` (approved 2026-12-25). Black-box evidence: `/home/dj/projects/asif-linux/mac-encrypted/findings.md` (outside the repository; Task 1 turns it into `docs/format-encryption.md`).

## Global Constraints

- Everything in the repository in English. Commits end with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.
- `unsafe_code = "forbid"` stays for the whole workspace; no `unsafe` anywhere.
- No Apple-made image, header or fragment of one in the repository; no Dissect (AGPL) code; no decompiled Apple code. The macOS samples in `/home/dj/projects/asif-linux/mac-encrypted/` are read-only and stay outside the repository.
- Cryptography only from the RustCrypto crates named above, one consistent generation (all on the same `cipher`/`digest` major), building on Rust 1.89 and for musl. No primitive written by hand.
- The passphrase never on the command line, in the environment, in state or status files, in messages, or in `Debug` output. Keys are zeroized on drop and never `Debug`/`Display`.
- asif never writes plaintext of an encrypted image or its keys to a file of its own (temporary, state, status, log). `to-raw` writes plaintext only to the target the user names.
- Format values exactly as in the spec: magic `encrcdsa`, version 2, block size 512, data offset 0x4000, data cipher `0x80000001`/256 bits/mode 5/IV size 16, IV generator `0x5b`/160 bits, passphrase key entry type 1 at 0x1dc with size 0x268, PBKDF2 = 103, wrap `0x80000001`/192 bits/padding 7/mode 6, wrapped blob 64 bytes, unwrapped = AES key (32) | HMAC key (20) | `CKIE` | 0x00. KEK = PBKDF2-HMAC-SHA1(passphrase bytes, salt, iterations, 24 bytes); wrap IV = 8 stored bytes + 8 zero bytes; block n IV = first 16 bytes of HMAC-SHA1(HMAC key, n as u32 big endian).
- Passphrase bytes are used exactly as read, no Unicode normalisation. Creating uses 300 000 iterations.
- `mlock` is not used (it needs `unsafe` in rustix); the server sets `RLIMIT_CORE` to 0 instead (ruling, spec said mlock only "where allowed").
- Tests: skips are reported with `common::skip` (written to stderr so libtest shows them); `ASIF_REQUIRE_FUSE=1` / `ASIF_REQUIRE_USERNS=1` turn skips into failures in CI.
- Heavy commands run inside `systemd-run --user --scope -q -p MemoryMax=6G -p MemorySwapMax=0 -p CPUQuota=600% -p OOMPolicy=continue timeout ... nice ...`, at most `-j2`; never build in `/tmp`. Never use `sudo`.
- Before every commit: `cargo fmt --check`, `cargo clippy --workspace --all-targets --locked -- -D warnings`, and the tests of the touched crates pass.

## Review Focus

1. A write beyond the current end of an encrypted image, or one that starts or ends inside a 512-byte block: the gap and the untouched bytes of the block must read back exactly (gap = zeros). Test: Task 2, `writes_past_the_end_fill_the_gap_with_zeros` and the proptest model.
2. Two threads writing different bytes of the same 512-byte block at the same time (FUSE does this): neither write may be lost. Test: Task 2, `concurrent_writes_to_one_block_keep_both`.
3. A passphrase on stdin with or without a trailing newline, with `\r\n`, or empty: exactly one trailing `\n` is removed, `\r` is kept, empty is refused with a message. Test: Task 4, `stdin_passphrase_strips_one_newline` and `empty_passphrase_is_refused`.
4. An encrypted image opened for writing while another process has it open: refused with the same `Locked` error as a plain image. Test: Task 3, `encrypted_image_is_locked_like_a_plain_one`.
5. A truncated or damaged encrypted file (shorter than the header, payload not a multiple of 512, garbage key entry): an error, never a panic or garbage data. Tests: Task 1 `truncated_and_damaged_headers_are_errors`, Task 2 `odd_payload_length_is_corrupt`, and the fuzz target.

---

### Task 1: Encryption header, keys and unlocking (library)

**Files:**
- Create: `crates/asif/src/encrypted/mod.rs`, `crates/asif/src/encrypted/header.rs`, `crates/asif/src/encrypted/keys.rs`
- Modify: `crates/asif/src/lib.rs`, `crates/asif/src/error.rs`, `crates/asif/Cargo.toml` (crypto crates, `zeroize`; rustix feature `rand`)
- Create: `fuzz/fuzz_targets/encryption_header.rs`, register it in `fuzz/Cargo.toml`
- Create: `docs/format-encryption.md` (the format, from the findings note; no sample paths, no Apple bytes)
- Test: unit tests in the new files

**Interfaces:**
- Produces:
  - `pub const MAGIC: &[u8; 8] = b"encrcdsa";`, `pub const BLOCK: usize = 512;`
  - `pub struct EncryptionHeader { pub uuid: [u8; 16], pub data_offset: u64, /* passphrase entries */ }` with `pub fn parse(raw: &[u8]) -> Result<Self, Error>` (raw = the first `data_offset` bytes, at least 0x4000), `pub fn serialize(&self) -> Vec<u8>` (exactly `data_offset` bytes), `pub fn read<S: Storage>(storage: &S) -> Result<Self, Error>`
  - `pub struct PassphraseEntry { pub iterations: u32, pub salt: [u8; 20], pub wrap_iv: [u8; 8], pub wrapped: [u8; 64] }`
  - `pub struct Keys` (AES key 32, HMAC key 20; `Zeroize` + `ZeroizeOnDrop`; no `Debug`, no `Clone`): `pub fn unlock(header: &EncryptionHeader, passphrase: &[u8]) -> Result<Keys, Error>`, `pub fn to_bytes(&self) -> Zeroizing<[u8; 52]>`, `pub fn from_bytes(bytes: &[u8; 52]) -> Keys`
  - `pub fn new_header(passphrase: &[u8], iterations: u32) -> Result<(EncryptionHeader, Keys), Error>` (fresh random keys, salt, wrap IV, UUID from `rustix::rand::getrandom`); internally `new_header_with(passphrase, iterations, secrets: Secrets)` for deterministic tests
  - `pub fn is_encrypted(first_bytes: &[u8]) -> bool`
  - `Error::Encrypted` ("encrypted ASIF image; a passphrase is needed") and `Error::WrongPassphrase` ("wrong passphrase")
- Re-export from `lib.rs`: `asif::encrypted::{...}` as a public module.

- [ ] **Step 1: Write the failing tests** in `header.rs`/`keys.rs`:
  - `header_round_trip`: `new_header_with(b"pw", 1000, fixed)` → `serialize()` is 0x4000 bytes, starts with `encrcdsa`, `u32` at 8 = 2, at 0x34 = 512, `u64` at 0x40 = 0x4000, entry table at 0x48 = (1; type 1, 0x1dc, 0x268); `parse(serialize())` equals the original; every byte not covered by a field is zero.
  - `unlock_finds_the_keys`: keys from `new_header_with` equal `unlock(&header, b"pw")`.
  - `wrong_passphrase_is_reported`: `unlock(&header, b"pW")` → `Err(Error::WrongPassphrase)`.
  - `unwrapped_blob_needs_ckie`: a header whose blob decrypts with valid padding but without `CKIE` → `WrongPassphrase`.
  - `unsupported_fields_are_refused`: for each of version 1, block size 4096, data offset 0x4001 (not a multiple of 512), data offset 0x400 (inside the key entry), cipher `0x80000002`, key bits 128, IV generator `0x5c`, KDF 104, wrap bits 128, padding 0, mode 5, blob length 48, salt length 33 → `Err(Error::Unsupported(_))` naming the field.
  - `other_entry_types_are_skipped`: two entries, type 2 first then a valid type 1 → unlock works; only type 2 → `Unsupported("no passphrase entry")`.
  - `truncated_and_damaged_headers_are_errors`: inputs of length 0, 8, 0x1dc, 0x3fff; an entry offset/size beyond the header → `Corrupt`/`NotAsif`, no panic.
  - `known_answer`: fixed passphrase `b"asif-test-passphrase-1"`, fixed salt `[1..=20]`, iterations 1000, fixed wrap IV, fixed keys → the serialized wrapped blob equals a constant you compute once with the code and cross-check with `openssl enc -aes-192-cbc` and Python `hashlib.pbkdf2_hmac` (write the cross-check command into a comment).
- [ ] **Step 2: Run** `cargo test -p asif encrypted` → FAIL (module missing).
- [ ] **Step 3: Implement** the module and the two error variants (Display texts as above; add them to the existing `display_messages` test). Parsing never trusts lengths: every slice is bounds-checked.
- [ ] **Step 4: Cross-check once against the macOS samples** (not committed): a `#[ignore]` test `unlocks_macos_samples` that reads `$ASIF_TEST_ENCRYPTED/enc-none-a.asif` (P1 `asif-test-passphrase-1`), `enc-none-p2.asif` (P2 `zweite-test-phrase-2`) and `proben-umlaut/enc-nfc.asif` style files if present, skips with `common::skip`-style message when the variable is unset, and checks unlock succeeds and the wrong one fails. Run: `ASIF_TEST_ENCRYPTED=/home/dj/projects/asif-linux/mac-encrypted/entpackt/proben cargo test -p asif encrypted -- --ignored` → PASS.
- [ ] **Step 5: Fuzz target** `encryption_header`: `parse(data)` and, if it parses, `unlock(&h, b"x")` must not panic. Run 60 s locally: `cargo +nightly fuzz run --target x86_64-unknown-linux-gnu encryption_header -- -max_total_time=60`. Add it to the fuzz matrix in `.github/workflows/ci.yml`.
- [ ] **Step 6: Write `docs/format-encryption.md`**: layout tables, algorithms, the non-normalisation finding, how it was verified (macOS 27.3.1, sample method), and what is refused. Link it from `docs/format-sources.md`.
- [ ] **Step 7: Run all asif tests, fmt, clippy; commit** `feat(asif): parse encrypted image headers and unlock their keys`.

### Task 2: `EncryptedStorage` and `AnyStorage` (library)

**Files:**
- Create: `crates/asif/src/encrypted/storage.rs`
- Modify: `crates/asif/src/encrypted/mod.rs`, `crates/asif/src/storage.rs` (`AnyStorage`), `crates/asif/src/lib.rs`
- Test: unit tests in `storage.rs`; `crates/asif/tests/encrypted.rs` (ignored sample test)

**Interfaces:**
- Consumes: Task 1 `EncryptionHeader`, `Keys`, `BLOCK`.
- Produces:
  - `pub struct EncryptedStorage<S: Storage>`; `pub fn new(inner: S, header: &EncryptionHeader, keys: Keys) -> Result<Self, Error>` (checks the outer length: ≥ data offset and payload a multiple of 512, else `Corrupt`); `impl<S: Storage> Storage for EncryptedStorage<S>`; `pub fn into_inner(self) -> S`.
  - `pub enum AnyStorage { Plain(FileStorage), Encrypted(EncryptedStorage<FileStorage>) }` with `impl Storage` by delegation and `pub fn is_encrypted(&self) -> bool`.
- Length rule (ruling: the format stores whole blocks only): the inner length is always a multiple of 512. A write that ends past the end extends the inner length to the end rounded up to 512; `set_len(n)` sets `n` rounded up to 512. The bytes between the requested and the rounded length read as zeros. Document this deviation from the `Storage` contract on the type; ASIF files are chunk-sized, so the ASIF code never notices.
- Semantics (from the spec): `len` = outer − data offset; reads decrypt touched blocks; partial-block writes read-modify-write; writes past the end first fill the gap with encrypted zero blocks; `set_len` growing appends encrypted zero blocks, shrinking truncates; `punch_hole` writes encrypted zeros; `sync_data` passes through; the header is never written. Concurrency: read-modify-write of a block is serialized against other writers of the same block (builder chooses per-block or striped locks).

- [ ] **Step 1: Write the failing tests** (in-memory `Storage` under it, e.g. the existing test `MemStorage` pattern):
  - `decrypted_view_matches_a_plain_model`: proptest, sequences of `write_all_at(random offset < 3 MiB, random len ≤ 70 000)`, `set_len`, `punch_hole`, `read_exact_at`; the decrypted view always equals a plain `Vec<u8>` model, and `len()` equals the model length.
  - `writes_past_the_end_fill_the_gap_with_zeros`: empty payload, write 3 bytes at 1000 → `len()` = 1024, bytes 0..1000 and 1003..1024 read as zero, 1000..1003 as written.
  - `set_len_grows_with_zeros_and_shrinks`: grow to 4096 → zeros; the raw outer bytes of that range are NOT all zero (they are ciphertext); shrink to 512.
  - `punch_hole_reads_as_zeros_and_keeps_the_length`.
  - `odd_payload_length_is_corrupt`: outer length 0x4000 + 100 → `new` fails with `Corrupt`.
  - `block_iv_is_derived_from_the_block_number`: two identical plaintext blocks at block 0 and block 5 give different ciphertext; re-encrypting block 5 gives the same ciphertext (deterministic per block).
  - `concurrent_writes_to_one_block_keep_both`: 8 threads × 1000 rounds, thread i writes byte i of block 7 repeatedly with value `round as u8`; at the end each byte i equals the last round written by thread i.
  - `set_len_rounds_up_to_whole_blocks`: `set_len(1000)` → `len()` = 1024, all zeros.
- [ ] **Step 2: Run** `cargo test -p asif encrypted::storage` → FAIL.
- [ ] **Step 3: Implement** `EncryptedStorage` and `AnyStorage`. Use `cbc::Encryptor/Decryptor<aes::Aes256>` with `NoPadding` per block and `Hmac<Sha1>` for the IV.
- [ ] **Step 4: Sample comparison** `crates/asif/tests/encrypted.rs`, `#[ignore]`: with `ASIF_TEST_ENCRYPTED` set, open `enc-daten.asif` and `enc-apfs.asif` through `EncryptedStorage` + `Image::from_storage`, read the whole logical disk and compare with `enc-daten.raw` / `enc-apfs.raw` byte for byte. Run it with the variable as in Task 1 → PASS.
- [ ] **Step 5: fmt, clippy, all asif tests; commit** `feat(asif): encrypted storage layer`.

### Task 3: Opening, creating, and the write path on encrypted storage (library)

**Files:**
- Modify: `crates/asif/src/image.rs`, `crates/asif/src/write.rs`, `crates/asif/src/create.rs`, `crates/asif/src/lib.rs`
- Test: `crates/asif/tests/encrypted.rs`, `crates/asif/tests/crash.rs` (or a new `crates/asif/tests/encrypted_crash.rs`)

**Interfaces:**
- Consumes: Tasks 1–2.
- Produces:
  - `Image::open`, `Image::from_file`, `Image::open_writable` return `Err(Error::Encrypted)` for a file starting with `encrcdsa` (before any lock decision changes; locking stays as is).
  - `pub fn open_image(path: &Path, writable: bool, unlock: &mut dyn FnMut(&EncryptionHeader) -> Result<Keys, Error>) -> Result<Image<AnyStorage>, Error>`: opens and locks the file exactly like `Image::open`/`open_writable` (shared/exclusive, regular-file check for writing), then plain → `Image::from_storage[_writable](AnyStorage::Plain(..))`, encrypted → `EncryptionHeader::read`, `unlock(&header)?`, `EncryptedStorage::new`, `AnyStorage::Encrypted`.
  - `pub fn create_encrypted<S: Storage>(storage: S, passphrase: &[u8], iterations: u32) -> Result<EncryptedStorage<S>, Error>`: writes `new_header` and returns an empty encrypted storage; `asif::create` then runs on top. `pub const CREATE_ITERATIONS: u32 = 300_000;`

- [ ] **Step 1: Write the failing tests:**
  - `plain_open_refuses_encrypted_files`: a file made with `create_encrypted` + `asif::create` → `Image::open` gives `Error::Encrypted`.
  - `open_image_reads_plain_and_encrypted`: same content written through both kinds reads back equal; the callback is not called for plain images.
  - `open_image_passes_the_callback_error`: callback returns `WrongPassphrase` → that error.
  - `encrypted_image_is_locked_like_a_plain_one`: one `open_image(.., true, ..)` held, a second writable open → `Error::Locked`; a read-only open while the writer holds it → `Error::Locked` as for plain images.
  - `created_encrypted_image_round_trips`: `create_encrypted(file, b"pw", 1000)` + `asif::create`, write data, `flush`, reopen with `open_image` and `b"pw"` → same data; `check()` reports no problems.
  - Crash safety: run the existing crash/model test harness once more with the fault-injection storage (`common::SimStorage`) *below* `EncryptedStorage` (faults on the outer file). The same invariants as for plain images must hold (after any injected failure and reopen: old or new state, never garbage). Reuse the harness by making it generic over a storage constructor rather than copying it.
- [ ] **Step 2: Run** → FAIL.
- [ ] **Step 3: Implement.** In `write.rs`, `punch_hole` calls already go through `Storage`; nothing in the write order changes. If any write-path code reads raw file bytes outside `Storage`, route it through `Storage`.
- [ ] **Step 4: Run all asif tests (including `--ignored` sample tests with the variable set); fmt, clippy; commit** `feat(asif): open and create encrypted images`.

### Task 4: Passphrase input and read-only commands (CLI)

**Files:**
- Create: `crates/asif-cli/src/passphrase.rs`
- Modify: `crates/asif-cli/src/main.rs` (flag `--stdin-passphrase` on `info`, `check`, `to-raw`, `attach`, `mount`, `create`, `from-raw`), `info.rs`, `check.rs`, `to_raw.rs`, `attach.rs` (`open_failure` maps `Encrypted`/`WrongPassphrase`)
- Test: unit tests in `passphrase.rs`; `crates/asif-cli/tests/cli.rs`

**Interfaces:**
- Consumes: Task 3 `asif::open_image`, `Error::{Encrypted, WrongPassphrase}`.
- Produces:
  - `pub enum Source { Terminal, Stdin }`; `pub fn read(source: Source, prompt: &str) -> Result<Zeroizing<Vec<u8>>, Failure>`; `pub fn read_new(source: Source) -> Result<Zeroizing<Vec<u8>>, Failure>` (terminal: asks twice, must match; both: refuses empty).
  - `pub fn unlocker(image: &Path, source: Source) -> impl FnMut(&EncryptionHeader) -> Result<Keys, asif::Error>`: reads once, unlocks; on `WrongPassphrase` with non-ASCII input the CLI message adds the byte-for-byte hint.
  - Terminal reading opens `/dev/tty`, turns echo off with `rustix::termios` and restores it on every path (including Ctrl-C: restore in a guard; SIGINT handling as elsewhere in the CLI). No terminal and no `--stdin-passphrase` → error `IMAGE is encrypted; give the passphrase on a terminal or with --stdin-passphrase`.
  - Messages (with `IMAGE` = the path as given): wrong passphrase → `asif: IMAGE: wrong passphrase` (exit 1); non-ASCII addition: `; passphrases are compared byte for byte, so a differently composed accented letter does not match`.
- `info` on an encrypted image without a usable passphrase source still prints `File:`, `Encrypted:   yes (AES-256, encrcdsa v2, UUID ...)` and stops with the error; with a passphrase it prints everything as for a plain image plus that line.

- [ ] **Step 1: Write the failing tests:**
  - `stdin_passphrase_strips_one_newline`: `b"pw\n"` → `pw`; `b"pw\n\n"` → `pw\n`; `b"pw\r\n"` → `pw\r`; `b"pw"` → `pw`.
  - `empty_passphrase_is_refused`: `b""` and `b"\n"` → error.
  - CLI (`cli.rs`), on images made with the library in a temp dir: `check --stdin-passphrase` with the right passphrase → exit 0; wrong → exit 1 and stderr exactly `asif: PATH: wrong passphrase\n`; non-ASCII wrong passphrase → the hint; encrypted image without the flag, stdin from `/dev/null`: if the test process cannot open `/dev/tty` (as in CI), assert the "give the passphrase" error; otherwise skip with `common::skip`; `to-raw` of an encrypted image equals `to-raw` of the same content as a plain image; `info` lines as specified; plain images never read stdin (feed garbage on stdin to `check` of a plain image → exit 0).
- [ ] **Step 2: Run** → FAIL.
- [ ] **Step 3: Implement**; switch `info`, `check`, `to-raw` to `asif::open_image`. The help of `to-raw` says that for an encrypted image it writes the decrypted content.
- [ ] **Step 4: Tests, fmt, clippy; commit** `feat(cli): passphrases and reading encrypted images`.

### Task 5: Attaching and mounting encrypted images (CLI, server)

**Files:**
- Modify: `crates/asif-cli/src/serve.rs` (`start`, `run_background`, `run_foreground`, `Server::launch`), `attach.rs`, `mount.rs`, `fs.rs` (`Disk<S>` used with `AnyStorage`), `main.rs` (hidden `__serve --keys-on-stdin`)
- Test: `crates/asif-cli/tests/attach.rs`, `crates/asif-cli/tests/mount.rs`

**Interfaces:**
- Consumes: Tasks 3–4.
- Produces: `serve::start(image: &Path, fuse_dir: &Path, access: Access, keys: Option<&Keys>) -> Result<u32>`. With keys, the child gets `--keys-on-stdin`, its stdin is a pipe, `start` writes the 52 bytes of `keys.to_bytes()` and closes the pipe; without keys stdin stays `/dev/null`. The server reads exactly 52 bytes from stdin before anything else (before `close_inherited_descriptors`), builds `Keys::from_bytes`, zeroizes the buffer, then reopens stdin as `/dev/null` as today. The server sets `RLIMIT_CORE` soft and hard to 0 (`rustix::process::setrlimit`) when it holds keys. `attach` and `mount` unlock in the command (wrong passphrase fails before any server, loop device or state file exists) and pass the keys; `mount` unlocks once and uses the keys both for `gpt::locate` and the server.

- [ ] **Step 1: Write the failing tests** (attach.rs, as a normal user with FUSE):
  - `encrypted_image_attaches_and_reads`: attach with `--stdin-passphrase` → `disk.raw` content equals the plaintext; unmount clean.
  - `encrypted_image_takes_writes`: `--experimental-write`, write 5000 bytes at chunk 1, unmount, reopen with the library → data there, `check` clean.
  - `wrong_passphrase_starts_nothing`: exit 1, `assert_nothing_left()`, no state file.
  - `keys_are_not_visible_in_proc`: while attached, the server's `/proc/PID/cmdline` and `/proc/PID/environ` contain neither the passphrase nor any 8-byte window of the key bytes (get the keys through the library in the test), and `/proc/PID/limits` shows `Max core file size 0`.
  - `no_plaintext_file_in_the_state_dir`: after attach + write + unmount, no file below the test's state dir or the image's directory contains a 64-byte window of the written plaintext (except `disk.raw` inside the mount while attached).
  - `--foreground` with an encrypted image works the same (keys in-process).
- [ ] **Step 2: Run** → FAIL.
- [ ] **Step 3: Implement.** Everything else about records, unmount and saving stays unchanged.
- [ ] **Step 4: Tests (attach suite three times in a row, alone), fmt, clippy; commit** `feat(cli): attach and mount encrypted images`.

### Task 6: Creating encrypted images (CLI)

**Files:**
- Modify: `crates/asif-cli/src/create.rs`, `crates/asif-cli/src/from_raw.rs`, `main.rs` (`--encrypt` on `create` and `from-raw`)
- Test: `crates/asif-cli/tests/cli.rs`

**Interfaces:**
- Consumes: Task 3 `create_encrypted`, `CREATE_ITERATIONS`; Task 4 `passphrase::read_new`.
- Produces: `create --encrypt [--stdin-passphrase] [--apfs NAME] --size SIZE IMAGE` and `from-raw --encrypt [--stdin-passphrase] SOURCE IMAGE`. `new_image` returns `Image<AnyStorage>`. The APFS scratch file of `create --apfs` holds only the empty file system made by `mkfs.apfs` before it is copied in; it is a temporary next to the target as today and must be removed on every path (it contains no user data, but the plan keeps it short-lived).

- [ ] **Step 1: Write the failing tests:** `create --encrypt --stdin-passphrase --size 64m` → `info --stdin-passphrase` shows `Encrypted: yes`, `check` clean, the file starts with `encrcdsa`, iterations field = 300000; `from-raw --encrypt` of a 3 MiB pattern → `to-raw --stdin-passphrase` returns the pattern; `create --encrypt` with an empty passphrase on stdin → exit 1, no file left; `create --encrypt --apfs NAME` (skip without `mkfs.apfs`, required in CI) → `asif attach` shows a GPT with an APFS partition as for plain images.
- [ ] **Step 2: Run** → FAIL. **Step 3: Implement.** **Step 4: Tests, fmt, clippy; commit** `feat(cli): create encrypted images`.

### Task 7: Root tests for encrypted images

**Files:**
- Modify: `crates/asif-cli/tests/mount_root.rs`, `scripts/root-tests.sh` only if a new test needs setup, `docs/testing.md`

- [ ] **Step 1:** Add root tests (run only by the user with `sudo scripts/root-tests.sh LOG`; agents never run sudo): `encrypted_apfs_mounts_reads_and_writes` (create with `--encrypt --apfs`, `mount --experimental-write --stdin-passphrase`, write files, unmount, `apfsck` with `-c` and `-w` clean, remount and compare), `encrypted_mount_with_wrong_passphrase_leaves_nothing` (no loop device, no mount, no state).
- [ ] **Step 2:** Compile them as a normal user (`cargo test -p asif-cli --test mount_root --no-run`) and run the non-root part of the suite; they must skip cleanly without root.
- [ ] **Step 3:** Document in `docs/testing.md`; commit `test(root): encrypted images`. The controller asks the user to run the root script afterwards.

### Task 8: macOS round trip with encrypted images (CI)

**Files:**
- Modify: `.github/workflows/macos-roundtrip.yml`, `ci/make-fixtures-macos.sh`, `ci/modify-linux.sh`, `ci/verify-macos.sh`, `ci/macos-common.sh`

**Interfaces:** Test passphrases are constants in the scripts: `asif-ci-passphrase-1` and the non-ASCII `Prüfung-äöüß-ci` as NFC bytes (written with `printf` octal escapes, as in `/home/dj/projects/asif-linux/mac-encrypted/2-umlaut.sh`). Passphrases go to `diskutil` and `asif` only through stdin.

- [ ] **Step 1:** macOS side creates `apple-enc-blank.asif` (`--fs None`) and `apple-enc-files.asif` (APFS with the same file set as `apple-files`), the latter with the non-ASCII passphrase; records their plaintext RAW (`diskutil image create from --stdinpassphrase --format RAW`) checksums.
- [ ] **Step 2:** Linux side: compares `asif to-raw --stdin-passphrase` with those checksums; writes to `apple-enc-files` like to `apple-files` (through `asif mount --experimental-write --stdin-passphrase`); creates `linux-enc-blank.asif` (`create --encrypt`), `linux-enc-apfs.asif` (`create --encrypt --apfs`) and `linux-enc-from-raw.asif` (`from-raw --encrypt`).
- [ ] **Step 3:** macOS verify: attaches every encrypted image with `--stdinpassphrase`, `diskutil verifyVolume`, compares files and checksums exactly as for the plain images; the expected set of images is checked (`missing_from` style) so a missing encrypted image fails. The `corrupt=true` control run must fail for an encrypted image too.
- [ ] **Step 4:** `actionlint` and `shellcheck` (Docker image `rhysd/actionlint:1.7.7`, entrypoint `shellcheck`) clean; commit `ci: encrypted images in the macOS round trip`. The controller asks the user before pushing and starting the workflow.

### Task 9: Documentation and release notes

**Files:**
- Modify: `README.md` (support list, how to give the passphrase, the security notes from the spec verbatim in substance), `CHANGELOG.md` (`## [Unreleased]` → `### Added`), `docs/testing.md` (new tests, the sample comparison with `ASIF_TEST_ENCRYPTED`), `docs/development-process.md` (how the format was analysed: samples, spike, what was verified)
- Man pages and completions come from clap; regenerate as the existing build does and check the new flags appear.

- [ ] **Step 1:** Write the docs; README states what is not supported (certificate keys, changing passphrases, encrypted DMG/sparsebundle), the integrity limitation, `to-raw` writes plaintext, swap.
- [ ] **Step 2:** `cargo test --workspace --locked` (doc and release-check tests included); commit `docs: encrypted images`.
