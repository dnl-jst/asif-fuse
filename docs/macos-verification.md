# Checking an image on a Mac

asif-fuse writes ASIF images on Linux. Whether macOS accepts them is what matters in the end.
These steps check an image written on Linux on a Mac with macOS 26 or later, and then check
on Linux an image that the Mac wrote to. They were run once on 2026-12-22 on macOS 27.3; the
results are in [testing.md](testing.md#on-a-mac).

Work only on copies. If something fails, keep the image and the output: it is a bug report.

## 1. On Linux: prepare the image and its checksums

Write to a copy, unmount, and check the structure:

```sh
cp original.asif test.asif
sudo asif mount --experimental-write test.asif ~/mnt/test
# ... change, add, rename, delete files ...
```

Before unmounting, record a checksum of every file, with paths relative to the volume:

```sh
(cd ~/mnt/test && find . -type f -print0 | LC_ALL=C sort -z | xargs -0 sha256sum) > test.sha256
sudo asif unmount ~/mnt/test
asif check test.asif
asif info test.asif > test.info
```

`asif unmount` and `asif check` must both have exit status 0. If the image has no file system
(an image you wrote with `asif attach --experimental-write`), record the checksum of the whole
content instead:

```sh
asif to-raw test.asif test.raw && sha256sum test.raw
```

Copy `test.asif`, `test.sha256` and `test.info` to the Mac.

## 2. On the Mac: read and verify

```sh
diskutil image info test.asif
```

It must read the image without error. Its sizes and chunk counters should match `test.info`.

For an image without a file system, compare Apple's conversion with the checksum from Linux:

```sh
diskutil image create from --format RAW test.asif test.raw
shasum -a 256 test.raw
```

For an image with an APFS volume:

```sh
diskutil image attach test.asif
```

Note the volume that appears, here `/Volumes/TEST`, and the disk, here `/dev/disk4`. Then:

```sh
diskutil verifyVolume /Volumes/TEST
(cd /Volumes/TEST && shasum -a 256 -c /path/to/test.sha256)
```

`verifyVolume` must report that the volume appears to be OK, and every line of `shasum` must
end in `OK`. macOS may add files of its own, such as `.fseventsd`; they are not in the list
and do not matter.

Optional: ownership. Attached images ignore owners by default ("Owners: Disabled" in
`diskutil info /Volumes/TEST`). To see how the stored owners behave, run
`sudo diskutil enableOwnership /Volumes/TEST`, try to create and change files, then
`sudo diskutil disableOwnership /Volumes/TEST`. See [Owners](../README.md#owners) for what to
expect.

## 3. On the Mac: write, then check again

```sh
echo "written on the Mac" > /Volumes/TEST/from-mac.txt
cp -R /some/folder /Volumes/TEST/
(cd /Volumes/TEST && find . \( -name .fseventsd -o -name .Spotlight-V100 -o -name .Trashes \
  -o -name .TemporaryItems \) -prune -o -type f ! -name .DS_Store -print0 \
  | xargs -0 shasum -a 256) > after-mac.sha256
diskutil eject /Volumes/TEST
```

Attach it once more and check both lists and the volume:

```sh
diskutil image attach test.asif
(cd /Volumes/TEST && shasum -a 256 -c /path/to/test.sha256)
(cd /Volumes/TEST && shasum -a 256 -c /path/to/after-mac.sha256)
diskutil verifyVolume /Volumes/TEST
diskutil eject /Volumes/TEST
```

The folders that macOS manages itself (`.fseventsd`, `.Spotlight-V100`, `.Trashes`,
`.TemporaryItems`) and `.DS_Store` files are left out of the list, as they can change between
two mounts.

## 4. Back on Linux: check what the Mac wrote

Copy `test.asif` and `after-mac.sha256` back to Linux:

```sh
asif check test.asif
sudo asif mount test.asif ~/mnt/test
(cd ~/mnt/test && sha256sum -c /path/to/after-mac.sha256)
sudo asif unmount ~/mnt/test
```

`asif check` must find no problem. The mount is read-only here, so nothing changes the image.
(On 2026-12-22 only `asif check` was run on the images the Mac had written to; reading their
files back through APFS on Linux has not been done yet.)

`sha256sum -c` reads the `shasum` list unchanged: both use the same format.

## Images made on Linux

Run the same steps for images that asif-fuse created:

```sh
asif create --size 300m --apfs TEST new.asif     # then mount it writable and add files
asif from-raw disk.raw from-raw.asif             # from a raw disk image
```

For a `from-raw` image, `diskutil image create from --format RAW` on the Mac must produce a
file identical to the raw disk image it was made from (when that raw image has the full size;
compare `asif to-raw` output if in doubt).

## Encrypted images

The same steps work for encrypted images; every command then needs the passphrase. Without
`--stdin-passphrase`, `asif` asks for it on the terminal. In scripts, give it to `asif` and
`diskutil` on standard input, never as an argument (`ps` shows arguments):

```sh
asif create --encrypt --size 300m --apfs TEST new.asif           # asks twice
asif from-raw --encrypt disk.raw from-raw.asif
asif to-raw --stdin-passphrase test.asif test.raw < passphrase-file
sudo asif mount --experimental-write --stdin-passphrase test.asif ~/mnt/test < passphrase-file
```

On the Mac:

```sh
diskutil image info --stdinpassphrase test.asif < passphrase-file
diskutil image attach --stdinpassphrase test.asif < passphrase-file
diskutil image create from --stdinpassphrase --format RAW test.asif test.raw < passphrase-file
```

`diskutil image info` must show "Is Encrypted: 1" under "Encryption Info". `asif` removes one
trailing newline from what it reads; `diskutil` was only tried with a passphrase without one
(`printf '%s' "$PASSPHRASE" | diskutil ...`), so write the file that way. A passphrase with
characters beyond ASCII must be the same bytes on both sides: macOS does not normalise it, so a
passphrase typed as NFC does not open an image created with the NFD form, and the other way
round.

`asif to-raw` of an encrypted image writes the decrypted content; delete the raw file when done.
The round trip in CI ([testing.md](testing.md#round-trip-on-macos-in-ci)) does all of this with
five encrypted images.
