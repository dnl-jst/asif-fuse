# Design: encrypted ASIF images

As of: 2026-12-25. Status: approved on 2026-12-25 (builder check done).
Markers as in the first design: **[User]** = decided by the client, **[Proposal]** = determination
made in this design, open to correction. Builds on `2026-12-21-asif-fuse-design.md`.

## Purpose

asif-fuse should work with the encrypted ASIF images that macOS creates with
`diskutil image create blank --encrypt` and a passphrase **[User]**: read existing ones, write to
them behind `--experimental-write` like to plain images **[User]**, and create new encrypted
images **[User]**. The client's Mac is the reference **[User]**.

## Goals

- Every command that reads an image (`info`, `check`, `to-raw`, `attach`, `mount`) accepts
  encrypted images and asks for the passphrase **[User]** (reading), **[Proposal]** (which
  commands).
- Writing through `attach --experimental-write` and `mount --experimental-write`, with the same
  crash-safety order as for plain images **[User]**.
- `asif create --encrypt` and `asif from-raw --encrypt` create encrypted images that macOS opens
  with the passphrase **[User]** (create), **[Proposal]** (from-raw, which costs nothing extra).
- Verified against macOS in CI, as for plain images **[Proposal]**.

## Non-goals

- Changing the passphrase, adding or removing keys **[User]**.
- Images unlocked by a certificate or a key in the keychain, and any other key entry than a
  passphrase **[Proposal]**: refused with a clear message, read-only or not.
- Encrypted DMG, sparsebundle or sparseimage files, although they use the same container
  **[Proposal]**: only the payload ASIF is supported; anything else inside is refused.
- Integrity protection beyond what the format has (see Security) **[Proposal]**.

## What would count as failure

- Plaintext of an encrypted image or its keys written to a file by asif: a temporary file, a
  state file, a log, a core dump **[Proposal]**. Swap and the kernel's caches (page cache, loop
  device, APFS driver) are outside asif's control; the README says so and points to encrypted
  swap **[Proposal]**.
- The passphrase or the keys visible to other users or other processes: command line,
  environment, `/proc`, error messages **[Proposal]**.
- An image that macOS can no longer open after asif wrote to it or created it.
- A wrong passphrase that is not reported as such, or that leads to garbage being served.

## The format (black-box findings)

From sample images made on macOS 27.3.1 with known test passphrases; details and the evidence in
the findings note outside the repository (`mac-encrypted/findings.md`), to be written up as
`docs/format-encryption.md` in the repository **[Proposal]**. The container is the classic
`encrcdsa` version 2 that encrypted DMGs use; its layout is publicly documented (vfdecrypt,
dmg2img, libfvde notes), so this is not reverse engineering of Apple code. One difference from
DMGs: the key is wrapped with AES-192 instead of 3DES.

- File = 16 KiB header + the encrypted bytes of a complete, ordinary ASIF file. The ASIF file is
  unchanged by encryption: same tables, same metadata chunk. Encrypted file size = data offset +
  inner size, exactly.
- Header (big endian): `encrcdsa`, version 2, data cipher AES-256 (algorithm `0x80000001`, 256
  bits, mode 5, IV size 16), IV generator HMAC-SHA1 (`0x5b`, 160 bits), a UUID, block size 512,
  data size 0, data offset 0x4000, and a table of key entries (in all samples: one entry, type 1 =
  passphrase, at 0x1dc, 0x268 bytes).
- Passphrase entry: PBKDF2 (103), iterations (250 000 to 303 030 in the samples, varies per
  image), 20-byte salt, 8-byte wrap IV, wrap algorithm AES-192-CBC with PKCS#7 padding, 64-byte
  wrapped blob.
- The passphrase goes into PBKDF2 as the exact bytes given, without Unicode normalisation: an
  image created with "Prüfung-äöüß-1" in NFC bytes opens only with NFC bytes, one created with
  NFD bytes only with NFD bytes (checked on macOS and with the spike).
- Unwrap: KEK = PBKDF2-HMAC-SHA1(passphrase, salt, iterations, 24 bytes); blob =
  AES-192-CBC-decrypt(KEK, IV = 8 stored bytes + 8 zero bytes); result = AES-256 key (32) |
  HMAC-SHA1 key (20) | `CKIE` | 0x00. A wrong passphrase shows as bad padding or a missing `CKIE`.
- Data: block n (n = 0 at the data offset, 512 bytes each) is AES-256-CBC with IV = the first 16
  bytes of HMAC-SHA1(HMAC key, n as u32 big endian), no padding.

Verified: two samples decrypted with these rules and converted by the existing `asif to-raw` are
byte-identical to the plaintext RAW files macOS made of them.

## Approaches

- **A: an encrypting storage layer (chosen [User]).** `EncryptedStorage<S>` implements the
  existing `asif::Storage` trait on top of the file: it hides the header, decrypts on reading and
  encrypts on writing. Everything above it stays as it is: the ASIF code, the order of writes and
  syncs that makes saving crash-safe, FUSE, attaching and mounting.
- **B: decrypt into a plaintext file and work on that.** Rejected: puts the data unencrypted on
  disk, which defeats the encryption, and needs twice the space.
- **C: encrypt only the data chunks inside the ASIF structure.** Rejected: not what macOS does;
  the whole ASIF file, metadata included, is encrypted.

Cryptography from the RustCrypto crates (`aes`, `cbc`, `hmac`, `sha1`, `pbkdf2`) and `zeroize`
**[User]** (agreed with the approach). Pure Rust, so the static musl builds and the container
tests stay as they are; OpenSSL was the alternative. No cryptographic primitive is implemented
by hand.

## Library (`crates/asif`)

New module `encrypted` **[Proposal]**:

- `EncryptionHeader`: parse and serialize the header and its passphrase entry. Parsing refuses,
  as `Error::Unsupported` with the reason: a version other than 2, a block size other than 512,
  a data offset that is not a multiple of 512 or lies inside the header, data cipher or IV
  generator other than the values above, and an image without any usable passphrase entry.
  Entries of other types are skipped, not refused, as long as one passphrase entry works
  **[Proposal]**: the header is never rewritten, so they stay intact.
- `Keys`: the AES key and the HMAC key, zeroized on drop, never `Debug`/`Display`.
- `unlock(&EncryptionHeader, passphrase: &[u8]) -> Result<Keys, Error>`: tries each passphrase
  entry; `Error::WrongPassphrase` if none unwraps.
- `EncryptedStorage<S: Storage>`: `from(storage, header, keys)`. Semantics against the
  `Storage` contract:
  - `len` = outer length minus the data offset. An outer length that is not data offset plus a
    multiple of 512 is `Corrupt`.
  - `read_exact_at`: decrypts the blocks the range touches.
  - `write_all_at`: whole blocks are encrypted and written; a partial block is read, decrypted,
    changed and written back. Writes beyond the end first fill the gap with encrypted zeros, so
    that it reads as zeros, as the contract requires.
  - `set_len`: shrinking truncates; growing appends encrypted zero blocks (raw zeros would
    decrypt to garbage).
  - `punch_hole`: writes encrypted zeros over the range instead of deallocating, because the
    contract says the range must read as zeros. Holes in the outer file would decrypt to garbage.
  - Correct under concurrent calls: two writes that share a block must not lose each other's
    bytes **[Proposal]**: a per-block or per-stripe lock around read-modify-write; the builder
    chooses.
  - `sync_data` passes through. Each 512-byte block is written independently, so the
    crash-safety argument of the plain write path carries over unchanged; the header is never
    written after creation (data size stays 0, as macOS leaves it).
- `create_encrypted(storage, passphrase, iterations) -> Result<EncryptedStorage<S>, Error>`:
  writes a header in exactly the layout of the macOS samples (same field values, key entry at
  0x1dc with size 0x268, unused bytes zero), with fresh random AES key, HMAC key, salt, wrap IV
  and UUID from the operating system (`getrandom`, already a dependency through rustix's `rand`
  or added directly). `asif::create` then runs on top of the returned storage.
- `Image::open` and `Image::open_writable` return `Error::Encrypted` for a file that starts with
  `encrcdsa`, so callers can ask for a passphrase; `Image::from_storage` is how they open it then.

Iterations when creating: 300 000 **[Proposal]**, a constant in the range macOS uses. macOS
calibrates the count to the machine; a fixed value is simpler and in the same range.

## Command line (`crates/asif-cli`)

- **Getting the passphrase [Proposal].** From the terminal (`/dev/tty`), with echo off, if there
  is one. `--stdin-passphrase` reads it from standard input instead, for scripts, like
  `diskutil --stdinpassphrase`: everything up to EOF, minus one trailing newline. Never from the
  command line or the environment. Without a terminal and without the flag: an error that names
  the flag. `create --encrypt` asks twice on a terminal and refuses an empty passphrase. Plain
  images never ask.
- **Passphrase bytes [Proposal].** Used exactly as read, without Unicode normalisation, because
  that is what macOS does. Terminals on both systems send NFC for typed text, so typed
  passphrases match. If unlocking fails and the passphrase contains non-ASCII characters, the
  message adds that passphrases are compared byte for byte, so a differently composed accented
  letter does not match.
- **Which commands [Proposal].** `info` shows the encryption fields of the header without a
  passphrase and everything else only after unlocking (it asks; with `--stdin-passphrase` as
  everywhere). `check`, `to-raw`, `attach`, `mount` unlock first. `to-raw` writes plaintext to
  the target the user names; the help says so. `create --encrypt [--stdin-passphrase]` and
  `from-raw --encrypt [--stdin-passphrase]`.
- **Messages.** A wrong passphrase: `IMAGE: wrong passphrase` (exit 1), nothing else. Unsupported
  variants: what was found and that it is not supported.
- **The server [Proposal].** `attach` and `mount` unlock in the command, so a wrong passphrase
  fails before anything starts, and hand the 52 bytes of keys to the `__serve` process through a
  pipe on its standard input (today `/dev/null`); `__serve` gets a flag that says keys follow.
  Never through arguments, the environment, the state directory or the status files. The server
  holds the keys in zeroizing memory, disables core dumps for itself (`RLIMIT_CORE` 0) and, where
  allowed, locks the key pages (`mlock`; failure is not an error). The command zeroizes its copy
  after the hand-over. Everything else about the server (records, unmount, saving) is unchanged.

  *Implementation note: not done — mlock needs unsafe code, which the project forbids; core dumps are switched off instead (see README).*

- **Unmount, state, status files** do not need the passphrase and never contain key material.

## Tests

- Library unit tests: header round trip; refusal of each unsupported field; wrong passphrase;
  `EncryptedStorage` against a plain in-memory storage with proptest (random reads, writes,
  partial blocks, `set_len`, `punch_hole`; the decrypted view must equal a plain model); the
  existing write and crash tests run a second time on top of `EncryptedStorage` (the fault
  injection storage below it) **[Proposal]**.
- Known-answer tests for the unwrap and the IV derivation from values the project generates
  itself, cross-checked once by hand against the macOS samples **[Proposal]**. Apple-made images
  stay outside the repository, as before.
- A local, ignored test that reads the macOS samples when `ASIF_TEST_ENCRYPTED` points to them
  and compares with Apple's RAW files, like `ASIF_TEST_IMAGES` **[Proposal]**.
- CLI end-to-end tests: attach and write with `--stdin-passphrase`, wrong passphrase, no terminal
  without the flag, the keys never in `/proc/PID/cmdline` or `/proc/PID/environ` of the server,
  no plaintext file left anywhere in the state directory.
- Root tests (`scripts/root-tests.sh`): mount an encrypted APFS image, write, `apfsck`.
- macOS round trip (`macos-roundtrip.yml`) **[Proposal]**: macOS creates encrypted images (with
  and without APFS) with a test passphrase; Linux decrypts and compares with Apple's RAW, writes
  to them, and creates its own with `create --encrypt` and `from-raw --encrypt`; macOS attaches
  all of them with the passphrase, runs `diskutil verifyVolume` and compares the files. One of
  the images in each direction uses a non-ASCII passphrase (NFC bytes).
- A fuzz target for header parsing and unlocking.

## Security notes for the README [Proposal]

- The format encrypts with AES-256-CBC per 512-byte block and has no integrity protection:
  someone who can change the image file can change the decrypted data in a controlled way
  without the passphrase being needed or the change being detected. This is a property of
  Apple's format, not of asif-fuse.
- While an image is attached, its content is readable to whoever can read the mount (as for
  plain images); the keys live in the server's memory until it ends.
- `to-raw` of an encrypted image writes plaintext.
- Decrypted data passes through the kernel's page cache and, for `mount`, the loop device and the
  APFS driver; any of it can end up in swap. Only the keys are locked in memory. Use encrypted
  swap (or none) if that matters.

  *Implementation note: not done — mlock needs unsafe code, which the project forbids; core dumps are switched off instead (see README).*

## Documentation

`docs/format-encryption.md` (the format, with the evidence), README (supported, how to give the
passphrase, the security notes), man pages and completions (from clap), CHANGELOG.

## Left to the builder

- The locking scheme of `EncryptedStorage`; caching of decrypted blocks, if any.
- How the CLI shares the "open, ask, unlock" code between commands.
- The exact flag name for keys on `__serve` (internal).
- Whether `getrandom` comes in directly or through an existing dependency.
