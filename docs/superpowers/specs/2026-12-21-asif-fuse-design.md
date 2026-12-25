# Design: asif-fuse, an ASIF driver for Linux

As of: 2026-12-21. Status: approved on 2026-12-21.
Project name `asif-fuse` **[User]**, command `asif` **[Proposal]**. `HANDOFF.md` and the sample images are in the parent folder,
outside the repository.
Markers: **[User]** = decided by the client, **[Proposal]** = determination made in this design, open to correction.

## Purpose

Mount ASIF images (Apple Sparse Image Format, macOS 26 and later) on Linux and work with the files inside them
**[User]**. The project should be good enough to share with others on GitHub **[User]**.
Research did not turn up a finished Linux tool for this. The concrete everyday purpose is not
stated; the assumption is occasional mounting on the desktop, not maximum speed.

## Goals

- Reading: correct, verified against Apple's own RAW output.
- Writing: only with the explicit switch `--experimental-write` **[User]**. The default is read-only.
- Create new images **[User]**: empty, from a RAW file, or with an APFS volume. Without
  `--experimental-write`, since no existing data is affected; existing files are not replaced
  **[Proposal]**.
- The README labels the driver as experimental **[User]**.
- Open-source license **[User]**; GPL-3.0-or-later **[Proposal]**.
- The entire project in English, no German anywhere **[User]**.
- The README states clearly: no warranty of any kind, use at your own risk **[User]**.

## Non-goals

- A custom APFS driver, kernel module, graphical interface, other operating systems.
- Growing or shrinking images.
- Encrypted ASIF containers (not investigated; rejected if recognizable).
- ublk or NBD integration in the first version. The library must not rule them out.

## What would count as failure

- Wrong data without an error message, in particular stale data from unallocated sectors.
- An image that can no longer be read on the Mac after writing.
- Write access without it having been explicitly requested.

## Approaches

- **A: FUSE + loop (chosen [User]).** The image appears as a virtual RAW file, and loop turns it into a
  block device. Runs almost everywhere; one more layer, hence somewhat slower.
- **B: ublk.** Direct block device, probably faster; needs a newer kernel and usually root.
- **C: NBD.** Proven and usable with QEMU; needs an additional client program.

Language: Rust **[User]**.

## Structure

Cargo workspace with two packages **[Proposal]**:

- `asif`: library. Format logic without any FUSE dependency: open, `size`, `read_at`, `write_at`, `discard`, `flush`,
  `check`. No `unsafe`. Reading is thread-safe through position-based accesses.
- `asif-cli`: program `asif` with FUSE integration, loop and mount control.

### Commands

    asif info    IMAGE                                   header data and allocation
    asif check   IMAGE                                   verify structure, changes nothing
    asif to-raw  IMAGE TARGET                            sparse RAW copy
    asif create  --size SIZE [--apfs NAME] IMAGE         new image
    asif from-raw SOURCE IMAGE                           convert a RAW file
    asif attach  [--experimental-write] IMAGE DIR        only the virtual file DIR/disk.raw, no root
    asif mount   [--experimental-write] IMAGE DIR        everything up to the file system
    asif unmount DIR                                     release everything in reverse order

`info` and `mount` were shown to the user; `check`, `to-raw`, `attach`, `unmount` are **[Proposal]**.

### Creating images

Like Apple's own, a new image has chunks of 1 MiB, sectors of 512 bytes and a maximum size of 2^43 sectors in its header. It
consists of four chunks: header and directories, the table for the metadata, the metadata, and their bitmap. Only the sector
count depends on the size. The metadata is the last logical chunk of the maximum size, so an image can have at most 4 PiB
minus 1 MiB. Both UUIDs are random.

`--apfs` writes a GPT with one partition from LBA 40 to the last multiple of 4 KiB before the backup table, as `diskutil` does.
`mkfs.apfs` creates the volume in a temporary sparse file next to the image, so no root is needed. It accepts containers from
512 KiB, hence images from 561664 bytes. It makes the calling user the owner of the volume's first two directories. `asif`
changes that to 99:99, for which macOS shows whoever looks, and refuses any volume whose structures are not as expected.

New files are written under a temporary name and appear only when they are complete. `--force` replaces an existing file, but
never one that is locked, such as an attached image, and never the source of the data. The new file is exchanged with the old
one, which is checked once more before it is removed. File systems that cannot exchange files leave a short moment between the
last check and the replacement.

`from-raw` also reads block devices. If their sectors do not have 512 bytes, it warns that a partition table will not fit.

### Flow of `mount`

1. Start the FUSE file system with `disk.raw` in a private runtime folder.
2. Create a loop device with partition scanning, read-only unless the write switch is given.
3. Find the APFS partition by the GPT type identifier `7C3457EF-0000-11AA-AA11-00306543ECAC`. If there are several or none:
   an error with a listing; selection via `--partition N`.
4. Mount. Read-only: kernel module `apfs` from `linux-apfs-rw`, otherwise `apfs-fuse`. Writing: only
   `linux-apfs-rw`, because `apfs-fuse` cannot write. If both are missing, the error names the required packages.

File permissions **[Proposal]**: Files from the Mac often carry a Mac user ID (99 or 501). `mount` therefore assigns them to the
user who called `sudo`; `--keep-owner` keeps the stored owners. Which owners end up in the image
when writing is described in `docs/testing.md`.

Multiple volumes **[Proposal]**: `--volume N`, default 0, is passed through. APFS volumes encrypted with FileVault
are not supported.

If a step fails, the previous ones are rolled back. In the first version `mount` runs with `sudo`
**[Proposal]**: A FUSE file system started by a normal user is blocked for root by default,
and loop as well as the APFS mount need root. `attach` works without it.

## Format basis

Sources: `HANDOFF.md`, the specification https://github.com/huven/asif-format (CC0) and our own inspection of the
two sample images. No code is taken from Dissect (AGPL-3.0). Additions to `HANDOFF.md`:

- The bitmap is LSB-first: sector 0 = bits 1:0. The sample images confirm this: the metadata bitmap byte 0x05
  marks exactly the two allocated first sectors.
- Bitmap value 3 is invalid and leads to an error.
- 0x46 (u16) must be 0. 0x48 (u64) is the logical chunk number of the metadata, not two fields.
- Logical size = sector count in the header; it can end in the middle of a chunk.
- The file itself can end in the middle of the last physical chunk (`klein.asif`: 39.82 chunks). This is valid
  as long as no sector marked as allocated lies beyond it.

Observed in the sample images: new chunks are appended; released chunks remain unreferenced in
the file (`gross.asif`: 13, 15, 18); the two directories differ by one version, and only the active one knows
the new tables.

### Strictness on open

Rejected are: wrong magic, version other than 1, header flags other than 0, 0x46 other than 0, invalid
chunk or sector size, references outside the file, reserved bits 55 to 61 set, status 0 or 2 with a
physical chunk number, status 1 or 3 without one. Tables are loaded and verified only on first access;
`check` and opening for writing verify all tables and additionally duplicate references.
Read errors result in an I/O error, never zeros.

## Write procedure **[Proposal]**

Guiding principle: as few state changes as possible, and never metadata before the data it belongs to.

- **New chunk** (status 0 or 2): append at the end of the file, number = file size rounded up / chunk size,
  whole chunk zero-filled (sparse), write data, set entry to status 1. A bitmap is not needed.
- **Full chunk** (1): write in place.
- **Partially allocated chunk** (3): physically zero the unallocated sectors, extend the file to the end of the chunk, write
  data, set entry to status 1. The bitmap stays unchanged and no longer counts afterwards.
- **Last logical chunk, if the size ends in the middle of it:** stays at status 3 as with Apple; here the
  bitmap is maintained, newly created if necessary.
- **New table:** append a zero-filled chunk, then write the *inactive* directory copy completely with
  version + 1. This makes it the active one.
- **Discard:** whole chunks to status 2 with number 0; after saving, the old region is released as a hole.
  Partial ranges are overwritten with zeros. Released chunks are not reused; the
  nominal file size can grow, the allocated space does not permanently.

Entry changes stay in memory until `flush`. Flow of `flush`, during which writing and discard are
blocked so that no entry reaches the disk before its data:

1. Extend the file for all new chunks, including tables and bitmaps; data; `fdatasync`
2. Tables and bitmaps; `fdatasync`
3. If there are new tables: write the inactive directory without its first sector; `fdatasync`; then the first
   sector with the new version; `fdatasync`. This way a half-written copy never becomes active.
4. Holes for released chunks

`flush` runs on `fsync`, when the virtual file is closed, on unmount, on SIGTERM/SIGINT and additionally
every few seconds when changes are pending. `asif unmount` waits for the last `flush` and reports errors.
The APFS driver of Linux (`linux-apfs-rw` 0.3.22) never asks its disk for a flush, not even for `fsync` or `umount`: it waits until
its writes are answered and then writes a new container superblock. The server therefore recognises that block by its magic
number and saves before and after it, so an APFS transaction only becomes valid together with everything that it refers to.

After a crash, the state of the last `flush` applies, apart from data overwritten directly afterwards, as with
a normal hard disk. It is assumed that 512-byte writes are not torn: an overwrite of one
aligned sector arrives completely or not at all, also if it fails with an error. After a failed `fdatasync`
no later one is trusted, as Linux may have dropped the changes.

Further safeguards: exclusive lock on the file (`flock`), complete verification before the first write,
abort of all further write accesses after an I/O error, a clear warning pointing to a backup copy.

## Tests and acceptance

- Library: artificially generated mini images for every status, every bit position, edge sizes and every error case;
  random test against a simple memory model; crash test that aborts write sequences at every point, also with
  concurrent accesses;
  fuzzing of the parser.
- Apple images: `klein.asif` byte-identical to `klein.raw.gz`; `gross.asif` via `mount` against `gross.sha256`.
  Watch NFC/NFD for file names with non-ASCII (accented) characters.
- Writing: on copies, then `asif check` and comparison of the files.
- **Release criterion for writing:** an image written under Linux is verified on the Mac with
  `diskutil image info`, `attach`, `diskutil verifyVolume` and file checksums. Until then the README describes writing as unverified on macOS.
- Test as comprehensively as possible **[User]**.
- GitHub Actions **[User]**: all tests under Linux; in addition a round trip in which a macOS 26 runner creates images,
  Linux writes to them and creates its own, and macOS mounts all of them and verifies them by SHA-256. A one-time check on the user's
  Mac (macOS 27) remains.

The large images do not go into the Git repository but stay local; tests using them run only if they
are present.

## Legal **[Proposal]**

README notice "Not affiliated with or endorsed by Apple Inc.", a file on the origin of the format knowledge, no
Apple files and no decompiled code in the repository.

## Order

0. Preliminary test: does `linux-apfs-rw` build here, and does it mount the existing RAW image?

1. Library, read-only, `info`, `check`, `to-raw`
2. `attach`, `mount`, `unmount` read-only; this completes a first usable version
3. Writing with the switch
4. Creating new images
5. README, license, CI, verification on the Mac

## Risks

- `linux-apfs-rw` is itself experimental when writing; damage can come from both layers.
- Whether macOS accepts status 1 without complaint for chunks we zero-filled is to be expected according to the specification, but
  undocumented.
- `mkfs.apfs` from `apfsprogs` is experimental. Whether macOS accepts volumes created with it will only be shown by the round trip.
- Mounting APFS under Linux has not yet been tested with these images; hence step 0.

## Left to the implementer

FUSE library, cache sizes, error types, storage of the runtime state, exact text output.
