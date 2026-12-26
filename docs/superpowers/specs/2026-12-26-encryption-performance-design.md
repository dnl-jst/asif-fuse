# Faster encrypted images — design

Status: implemented on 2026-12-26.

## Why

Measured on an i5-1235U (2 P + 8 E cores), NVMe with LUKS and btrfs, 2 GiB of random data,
release build, median of three rounds (scripts outside the repository):

| | plain | encrypted |
|---|---|---|
| `from-raw` | 2080 MB/s | 130 MB/s |
| `to-raw` | 1990 MB/s | 547 MB/s |
| `attach`, read | 905–1270 MB/s | 470–520 MB/s |
| `attach`, write into a new image | 530 MB/s | 104 MB/s |
| `attach`, overwrite | 530 MB/s | 152 MB/s |

`perf` (flat profile, user space): `from-raw --encrypt` spends 56 % in serial AES-CBC encryption,
23 % in the HMAC-SHA1 IVs and about 6 % in setting up keys; `to-raw` of an encrypted image spends
47 % in HMAC-SHA1, 15 % in setting up keys and only 20 % in AES.

## Goals

1. Encrypt every byte of new space once, not twice.
2. Set up the AES key schedule and the keyed HMAC state once per image, not once per 512-byte
   block.
3. Spread the crypto of large reads and writes over several cores.

Success: `to-raw` and reads through `attach` of encrypted images within about 1.5× of plain;
`from-raw --encrypt` and writes into new encrypted images at least 3× faster than today. Numbers
before and after go into docs/testing.md.

## Non-goals

- The FUSE write path in general (about 530 MB/s also without encryption, because every write
  waits for the server). A writeback cache would help but moves errors such as a full disk to
  `fsync` and `close`; not now.
- Own crypto. CBC chaining stays in the `cbc` crate; no interleaving of several CBC chains by
  hand, though it could make serial encryption faster.
- The snapshot of the old ciphertext before a write (the torn-block protection) stays as it is.
- No new dependencies; threads come from `std::thread::scope`.

## Anti-goals

Anything that changes the bytes on disk at a sync point, weakens the torn-block protection, or
lets key material outlive the image (zeroized on drop like `Keys`).

## Design

**1. Zeros past the end are written lazily** (`EncryptedStorage` only). Today `set_len` that
grows the payload encrypts and writes zeros over the whole new range at once; the ASIF writer
grows the file for every new chunk and then writes the data over the same bytes. Instead,
`EncryptedStorage` keeps a logical length beside the length of the inner file:

- `len()` returns the logical length. Bytes between the inner file's end and it read as zeros.
- Growing `set_len` only raises the logical length. Shrinking cuts both.
- A write that starts at or past the inner end writes encrypted zeros for the gap before it (as a
  write past the end does today) and then its blocks; so sequential writes into new space never
  write zeros first.
- `sync_data` first writes encrypted zeros from the inner end to the logical length, then syncs.
  At every sync point the file is byte for byte what it is today. The ASIF flush syncs data and
  length before it writes the tables that refer to new chunks (step 1 in `flush_state`), so no
  table on disk ever refers to space that was not written.
- After a crash before a sync, the file is shorter than the logical length was: as if the growth
  had not happened, which is the state before the `set_len` and needs nothing new.

**2. Keys set up once.** `EncryptedStorage` keeps an `Aes256` (key schedule) and an
`Hmac<Sha1>` keyed once, and clones them per block (`cbc::Encryptor::inner_iv_init`, a clone of
the keyed MAC state). Both crates zeroize on drop with the features already enabled. Measured
in isolation: decryption 667 → 432 ns per block, encryption 1226 → 998 ns.

**3. Parallel crypto.** A run of whole blocks larger than a threshold (start: 64 KiB) is split
into contiguous parts, one per thread, with `std::thread::scope`; the number of threads is
`available_parallelism()`, at most 8, and never more than one per 64 KiB. Locks, the snapshot
for the torn-block protection and the I/O stay as they are; only the encrypt and decrypt loops
run in parallel. Measured in isolation with today's per-block code: 1 → 4 → 8 threads give
390 → 1550 → 3000 MB/s for encryption and 715 → 2750 → 5000 MB/s for decryption.

Chosen, after measuring: runs of at least 256 KiB are split, with at least 128 KiB per thread,
on up to 4 threads (8 was not faster).

## Tests

- The existing tests of `EncryptedStorage` (model property test, concurrency, torn blocks,
  fault injection and crash tests on encrypted storage) must pass unchanged.
- New: the logical length (reads of the lazy range give zeros; `sync_data` writes them and the
  inner file then equals what eager zeros give; shrinking inside the lazy range; a write after a
  gap inside it), a known-answer test that the cached keys give the same ciphertext as before,
  and a test that parallel and serial crypto give the same bytes for runs around the threshold.
- Benchmarks before and after with the same scripts, recorded in docs/testing.md.

## Left to the builder

The exact threshold and thread cap (to be tuned by measurement); whether the parallel split lives
in one helper used by reads and writes.
