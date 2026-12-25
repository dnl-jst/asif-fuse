# Where the knowledge of the format comes from

Apple has not published a specification of the Apple Sparse Image Format (ASIF). Everything
asif-fuse knows about it was learned from the outside, by looking at files ("black box"):

1. **The public specification [huven/asif-format](https://github.com/huven/asif-format)**,
   released under CC0 (public domain dedication). It describes the header, the two directory
   copies, the tables, the chunk entries and the sector bitmaps of header version 1.
2. **Sample images made with Apple's own tools on a Mac.** `diskutil image create` produced
   ASIF images with artificial content (random data, text patterns, many small files, a
   non-ASCII file name, a symbolic link), together with Apple's conversion of one of them to a
   raw disk image and SHA-256 checksums of the files inside. Notes from examining these images,
   and an independent Python reader written during that examination, were the starting point.
   Neither the images, the notes nor the reader are part of this repository; tests that need
   the images look for them next to the repository and report themselves as skipped
   otherwise.
3. **Later checks on a Mac.** On 2026-12-22, macOS 27.3 read, converted, verified and wrote to
   images made by asif-fuse, and created three empty images. Those empty images showed details
   the samples could not show (the content of the first directory copy of a new image, the
   length of an unused image, the rounding of odd sizes). See [testing.md](testing.md#on-a-mac).

What the samples showed beyond the public specification is listed in the
[design](superpowers/specs/2026-12-21-asif-fuse-design.md#format-basis), for example that the
bitmap is LSB-first and that the field at offset 0x48 is the logical chunk number of the
metadata.

Encrypted images (the `encrcdsa` container macOS puts around an ASIF file) were examined in
the same way, from samples made on a Mac with test passphrases; see
[format-encryption.md](format-encryption.md).

## What is not used

- **No code from Apple**, and no decompiled or disassembled code of Apple's software. This
  project did not look inside Apple's programs; it only used the published text of the
  specification above, the files Apple's tools produced, and how those tools behaved.
- **No code from other ASIF implementations.** In particular, nothing was taken from
  [Dissect](https://github.com/fox-it/dissect) (AGPL-3.0), whose license would not fit.
- **No third-party code is included** in this repository. The dependencies in `Cargo.toml`
  (for example `clap`, `fuser`, `rustix`) are fetched by Cargo from crates.io under their own
  licenses and are not copied into the source tree.

## APFS

asif-fuse does not read APFS for its main work; it leaves that to the kernel module
[linux-apfs-rw](https://github.com/linux-apfs/linux-apfs-rw) or to
[apfs-fuse](https://github.com/sgan81/apfs-fuse). Two places look into APFS structures
themselves, both written for this project:

- `asif create --apfs` changes the owner of the first two directories of a volume made by
  `mkfs.apfs` to 99:99 and refuses volumes whose structures are not as expected.
- Some tests compare the free space data of a volume with its bitmaps.

The owner change follows the on-disk structures that Apple documents publicly in the "Apple
File System Reference" (a document, not code), as its source code says. The free space tests
name no source for the structures they read; they only compare numbers that must agree with
each other (the free blocks that the space manager counts in total and per chunk, and the bits
in each bitmap), and they were checked by damaging those numbers on purpose. The behaviour of the Linux driver described in
[testing.md](testing.md#how-changes-reach-the-image) was learned by reading its source; none of
it was copied.
