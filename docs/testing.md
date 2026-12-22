# Testing log

Results of tests that need root and therefore do not run as part of `cargo test`.

## APFS baseline (2026-12-21)

Purpose: confirm that the Linux APFS module can read and write the sample volume before asif-fuse is involved. The input was a scratch copy of Apple's own RAW conversion of the 256 MB sample image.

| Component | Version |
|---|---|
| Kernel | 7.3.9-1-cachyos |
| linux-apfs-rw | 0.3.22 |
| apfsprogs | 0.2.1 |

Commands, with `LOOP` being the device printed by `losetup`:

```sh
losetup --find --show --partscan --read-only copy.raw
mount -t apfs -o ro "${LOOP}p1" /mnt/test
sha256sum -c sample.sha256
umount /mnt/test && losetup -d "$LOOP"

losetup --find --show --partscan copy.raw
mount -t apfs -o readwrite "${LOOP}p1" /mnt/test
# write a 5 MB file, unmount, attach read-only again, compare
apfsck "${LOOP}p1"
```

| Check | Result |
|---|---|
| Read-only mount, 506 checksums | all OK, including the non-ASCII file name |
| New 5 MB file after remounting | identical |
| The 506 original files after writing | all OK |
| `apfsck` after writing | OK |

The files are owned by uid and gid 99 on disk, so `asif mount` has to map ownership to the calling user. Not covered here: asif-fuse itself, large images, and reading the modified volume on macOS.

## Read-only mounts through asif-fuse

Run on 2026-12-21: 9 of 9 tests passed, none skipped, nothing left behind. The tests took 2.9 s.

Purpose: `asif mount` and `asif unmount` with real loop devices and the real APFS driver. Everything that works without root is part of `cargo test`: the order of all steps, the rollback and a crash at every step (simulated system, `mount.rs`), and failures up to the loop device (user namespace, `tests/mount.rs`).

```sh
sudo scripts/root-tests.sh root-tests.log
# with the sample images somewhere else
sudo ASIF_TEST_IMAGES=/some/dir scripts/root-tests.sh root-tests.log
```

The script builds as the calling user, needs the sample images next to the repository or in `ASIF_TEST_IMAGES` (set behind `sudo`, which does not pass on the environment), and takes at most 15 minutes for the tests. It only removes processes, mounts and loop devices that belong to its own temporary directory. Its last line is `PASSED` only if every test ran; otherwise it names the number of skipped tests. With `ASIF_REQUIRE_ALL=1` behind `sudo`, skipped tests count as failures.

| Component | Version |
|---|---|
| Kernel | 7.3.9-1-cachyos |
| linux-apfs-rw | 0.3.22 |
| util-linux | 2.42.4 |
| Commit | 190e05c |

| Check | Result |
|---|---|
| `klein.asif`: 506 checksums, options `ro,nosuid,nodev`, read-only loop device, owner mapping | OK |
| `gross.asif`: the same | OK |
| `--keep-owner` and no sudo variables: stored owner 99 | OK |
| Busy file system: unmount fails, everything stays usable, retry works | OK |
| Forced mount failure: no loop device, no FUSE mount left | OK |
| Killed server: cleaned up by `unmount` and by the next `mount` | OK |
| Killed `asif mount`, before and after the loop device is recorded: cleaned up by `unmount` | OK |
| Replaced loop device: left alone by `unmount` | OK |
| `asif attach` as root | OK |

Not covered by this run: the apfs-fuse backend (not installed), util-linux before 2.40, other kernels. Writing: see the next section.

## Read-write mounts through asif-fuse

Run on 2026-12-21 at commit f07a274, on the same system as above: 21 of 21 tests passed (the nine above and twelve for writing), none skipped, nothing left behind. The tests took 24 s. No Mac has read an image written this way yet.

Tested without root, as part of `cargo test`:

- The order of saving and unmounting, and a failure and a crash at every step (simulated system, `mount.rs`).
- A real server that serves a writable mount, with `losetup` replaced: a crash of `asif mount` before and after the server is recorded, a server that dies, a full disk below the image (user namespace, `tests/mount.rs`).
- That the server saves an APFS commit before it answers, at every possible crash (simulated disk, `fs.rs`) and with a killed server (`tests/attach.rs`).

`sudo scripts/root-tests.sh root-tests.log` runs the old and the new tests. All of them write only to copies in the private directory of the script. Lines that begin with `|` show what the kernel and the driver did.

| Check | Result |
|---|---|
| New files on copies of `klein.asif` and `gross.asif`: 200 small files, 20 MB, 110 MB (`klein` only), sparse, odd and decomposed names, deep directories, renamed and deleted files; compared after another mount, with all 506 original checksums | OK |
| Existing files overwritten, truncated, extended, renamed, deleted | OK |
| Owners in the image with and without `--keep-owner` | OK |
| `fsync`, then the server is killed: `unmount` reports it, the file is complete | OK |
| Server killed in the middle of writing: the file system is sound, synced files are complete | OK |
| Full disk below the image: programs and `unmount` get errors, synced files are complete | OK |
| Loop device passes flushes and discards on | OK |
| Server exempt from write-back (`PR_SET_IO_FLUSHER`) | OK |
| File system in use or detached with `umount -l`: the server stays | OK |
| Killed `asif mount`: `unmount` saves | OK |
| Driver that falls back to reading: refused | OK |

After each of them `asif check` must find no problem, and `apfsck` nothing that it does not find in the original. Both held. After a killed server or a full disk, `apfsck -c` also reports "the filesystem was not unmounted cleanly", which is true and expected.

`apfsck` stops at its first error, and the untouched `gross.asif` already has one: "Allocation zone: invalid range.", which belongs to the space manager. For copies of `gross.asif` this comparison is therefore incomplete, and the log says `INCOMPLETE`. It still covers the trees of files, extents and object maps: deliberate damage there was found in both samples alike. It does not cover the queues of freed blocks and the allocation bitmaps. `klein.asif` passes completely. The options `-c` and `-w` are only compared where the original passes, and only shown. `-u` is not used, as `apfsck` does not support the document ids of either sample.

To narrow this gap, the tests read the free space data themselves: for every chunk the number of free blocks must match its bitmap, and the sum must match the space manager. This works for both samples. It does **not** notice a block that is in use but marked as free while another one is marked as used, or a wrong bitmap whose counts were changed along with it. Nor does it read the queues of freed blocks. For `gross.asif` nothing checks these, except that the contents of all files are compared.

`scripts/root-tests.sh` ends the tests after 15 minutes. If they wait for a server that does not answer, not even `SIGKILL` ends them, so the script then kills the servers in its private directory. The same happens after Ctrl-C or when the terminal is closed. If processes remain even so, it reports their pids, keeps the directory and ends.

### How changes reach the image

The following comes from reading the source of linux-apfs-rw 0.3.22. The root tests with a killed server and with a full disk agree with it.

The driver never sends a flush to its disk, not for `fsync`, `sync` or `umount`. It writes all blocks of a transaction, waits for the answers, and then writes a new container superblock. The server keeps the allocation of new chunks in memory until the next save, at most 5 seconds. Without further measures a killed server could leave a new superblock whose data is missing. So the server saves everything before it writes a block with the magic number of a container superblock, and once more after it. Thus `fsync` in APFS means that the image is saved.

If a write of the driver fails, for example because the disk below the image is full, the server refuses all later superblocks, so the last complete transaction stays valid. The driver then makes the volume read-only and gives up everything since that transaction. The programs only learn this from `fsync` or their next change, so `asif unmount` checks every layer: it writes back the file system, looks whether it is still writable, saves the block devices, and asks the server. If anything may be lost, the exit status is not zero and the message names the image.

Keep enough space free on the disk that holds the image: it grows while files are written, and APFS does not know when there is no more room.

The driver has no support for `fstrim` ("the discard operation is not supported"). Deleted files therefore do not make the image smaller.

`asif mount` sets `PR_SET_IO_FLUSHER` for the server of a writable mount. When memory is short, the kernel could otherwise make the server wait for memory that only becomes free once the server has written the changes of the APFS file system. The flag is meant for exactly such programs. It needs `CAP_SYS_RESOURCE`, which root has; if it cannot be set, `asif mount` prints a warning and the server works without it.

### Owners

This also comes from the source, and the root test `owners_that_end_up_in_the_image` confirmed it. On the image, numbers are stored, and macOS uses 99 for files whose owner does not matter.

| | Default (owner is the user of sudo) | `--keep-owner` |
|---|---|---|
| New file or directory | uid and gid of the process that creates it | the same |
| Existing file, after writing or `chmod` | stored owner stays (99 in the sample images) | the same |
| After `chown` | no lasting effect: the driver only changes it until the unmount | the new owner is stored |
| Permissions after `chmod` | stored | stored |

What that means on a Mac (expected from the documented behaviour of macOS, not tested):

- Files with owner 99 seem to belong to whoever looks at them. That does not change by editing them on Linux.
- New files from Linux carry the Linux user id, often 1000, and those that root creates carry 0. The first user of a Mac has 501, so such files belong to an unknown user there. With the usual permissions they can be read, but not changed, and a file with mode 0600 cannot be read.
- Disk images are often mounted with "Ignore ownership on this volume". Then everything belongs to the user, whatever is stored.

## New images

The layout of new images is compared byte by byte with both sample images as part of `cargo test`: the header, the directory copy that Apple has not replaced since, the metadata and their table and bitmap, and the partition table. `cargo test` also runs `sfdisk --verify` on the partition table and `apfsck` on volumes of `mkfs.apfs`, if these programs are installed.

### What `mkfs.apfs` stores about the computer

Found by comparing two volumes with the same UUIDs that different users had created under different host names, with apfsprogs 0.2.1. Only the following differs:

- the user and group who call it, as the owner of the two directories that a volume begins with, `root` and `private-dir`. `asif create` changes both to 99:99 before the volume gets into the image, so that everybody can write to it. In the sample images, the files and folders that were created on the Mac have 99:99, but these two directories have 0:0;
- the time of creation. It stays.

It also stores its own name, `mkapfs by eafer ()`, which stays, and random UUIDs. Host name, user name and paths are not in it.

Run on 2026-12-22 at commit e4d71be with `sudo scripts/root-tests.sh`: all 24 root tests passed, including these three, none skipped, nothing left behind. `apfsck`, also with `-c` and `-w`, found nothing in the new volumes after writing.

| Test | Checks | Result |
|---|---|---|
| `a_new_apfs_volume_can_be_used` | `asif create --size 300m --apfs`, mounted writable twice, files compared after each mount, `asif check`, `apfsck`, counts of free blocks, owners with and without `--keep-owner` | OK |
| `a_large_new_apfs_volume_can_be_used` | the same with 200 GiB, which needs more than one table | OK |
| `block_devices_are_sources_but_never_targets` | `asif from-raw` from a loop device; `create` and `from-raw` refuse one as target; a warning for sectors of 4096 bytes | OK |

## On a Mac

Run once on 2026-12-22 on macOS 27.3 (arm64), with the bundle that `mac-test/1-linux-paket.sh` (outside this repository) built at commit e4d71be. All images were copies. Five images were checked:

| Image | Made |
|---|---|
| `klein-linux`, `gross-linux` | Apple's samples, then files changed, renamed, deleted and added through `asif mount --experimental-write` |
| `neu` (300 MiB), `neu-gross` (200 GiB) | `asif create --apfs`, then files added the same way |
| `aus-raw` | `asif from-raw` of Apple's RAW conversion of `klein` |

| Check on the Mac | Result |
|---|---|
| `diskutil image info` reads all five | OK; its counters match `asif info` |
| `diskutil image create from --format RAW` of `klein-linux`, `neu`, `aus-raw` | byte-identical to `asif to-raw` |
| Mounted with `diskutil image attach`, all checksums written on Linux | OK (591, 591, 105, 105, 506) |
| `diskutil verifyVolume` before and after the Mac wrote to it | OK for all five |
| The Mac writes 53 files, ejects, mounts again: all checksums | OK |
| Back on Linux: `asif check` of the images the Mac wrote to | no problems |

With ownership ignored, which is what `diskutil image attach` does by default ("Owners: Disabled"), the user of the Mac could create, change and read everything. With ownership honoured (`diskutil enableOwnership`):

- in the root folder of Apple's samples (owner 0:0, mode 0755) the user of the Mac could not create files; in the root folder of volumes from `asif create` (99:99) it could;
- files and folders created on Linux carry the Linux user's ids (here 1000) and could be read but not changed, as expected.

That the Mac reads what it wrote back on Linux through APFS is not tested yet (it needs root).

Apple's tools also created three empty images (`--fs none`, 200 MB, 1 TB and a size that is not a multiple of four sectors). They show what the samples could not:

- the first directory copy starts at version 0 **with the entry for table 33288**, like the second copy, and not empty;
- an unused image is four chunks long;
- a size that is not a multiple of 512 is rounded down to whole sectors.

Compared byte by byte with an image from `asif create` of the same size, the only differences were the two UUIDs and that entry of the first directory copy. `asif create` now writes the entry too, and `cargo test` compares every unused Apple image that it finds next to the repository (any ASIF file of four chunks, up to two directory levels down) with a new image that has the same size and UUIDs: they are identical. `asif create` still refuses sizes that are not a multiple of 512, and its message names the size Apple's tools would use instead.
