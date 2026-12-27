# Testing log

How to run each kind of test, followed by the results of tests that do not run as part of
`cargo test`: those that need root, the runs on a Mac, fuzzing, mutation testing, coverage and the
container tests.

## How to run the tests

All commands run from the root of the repository.

**Without root**, everything that `cargo test` can do on this computer. Tests that need FUSE, user
namespaces, `mkfs.apfs`, e2fsprogs or Apple's sample images report `skipped: <reason>` without
them; the two variables turn missing FUSE or user namespaces into failures, as in CI, and
`ASIF_REQUIRE_TTY_TOOLS=1` does the same for the terminal tests, which need `script` and `setsid`
from util-linux:

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
ASIF_REQUIRE_FUSE=1 ASIF_REQUIRE_USERNS=1 ASIF_REQUIRE_TTY_TOOLS=1 cargo test --workspace --locked
# Apple's sample images somewhere else than next to the repository:
ASIF_TEST_IMAGES=/some/dir cargo test --workspace --locked
```

**In containers** (`scripts/container-tests.sh --help` explains everything): the tests on Debian
stable and oldstable, Ubuntu LTS, Fedora, Alpine and with the minimum Rust version; the static
binary and the packages; installing them on Debian, Ubuntu, Fedora and openSUSE; the PKGBUILD on
Arch Linux. Needs only `docker` (rootful or rootless), never `--privileged`; results go to
`target/containers/`. CI runs the same commands.

```sh
scripts/container-tests.sh                        # everything
scripts/container-tests.sh test                   # all test containers
scripts/container-tests.sh test alpine msrv       # some of them
scripts/container-tests.sh package                # static binary, tarball, .deb, .rpm
scripts/container-tests.sh install                # needs "package" first
scripts/container-tests.sh aur                    # namcap and makepkg on Arch Linux
```

**With root** (loop devices and the real APFS driver; read the script before you run it):

```sh
sudo scripts/root-tests.sh root-tests.log
sudo ASIF_TEST_IMAGES=/some/dir scripts/root-tests.sh root-tests.log
```

**Encrypted samples from macOS:** see [below](#encrypted-samples-from-macos).

**Fuzzing** (nightly compiler and `cargo install cargo-fuzz`; findings go to `fuzz/artifacts/`):

```sh
cargo +nightly fuzz run open_read -- -max_total_time=600
cargo +nightly fuzz run write_ops -- -max_total_time=600
cargo +nightly fuzz run encryption_header -- -max_total_time=600
cargo +nightly fuzz run open_read fuzz/artifacts/open_read/crash-...   # reproduce a finding
```

**Mutation testing** (`cargo install cargo-mutants`; the mutants judged equivalent are excluded
in `.cargo/mutants.toml`; results in `mutants.out/`):

```sh
cargo mutants --workspace --list                  # what would be mutated
cargo mutants --workspace                         # all; many hours
cargo mutants --package asif                      # the library only
cargo mutants --workspace --file crates/asif-cli/src/gpt.rs
git diff main... > changes.diff && cargo mutants --workspace --in-diff changes.diff
```

**Round trip on macOS** (GitHub Actions only, `.github/workflows/macos-roundtrip.yml`; see
[Round trip on macOS in CI](#round-trip-on-macos-in-ci)). Runs on its own on pushes to `main`,
on pull requests that change `crates/**` or `ci/**`, and monthly; by hand with the GitHub CLI:

```sh
gh workflow run macos-roundtrip.yml                              # macos-26
gh workflow run macos-roundtrip.yml -f macos_runner=macos-27     # another macOS runner label
gh workflow run macos-roundtrip.yml -f corrupt=true              # control test: must fail
```

The Linux part runs locally too, given images from a Mac in `DIR/apple`; the header of
`ci/modify-linux.sh` explains the steps. `tools`, `module` and `files` need sudo; `tools`
installs `/usr/sbin/mkfs.apfs`, so run those three only on a throwaway system:

```sh
cargo build --release --locked
for step in raw block new check; do ci/modify-linux.sh "$step" target/roundtrip; done
```

**Coverage** (`cargo install cargo-llvm-cov`, and `rustup component add llvm-tools-preview`):

```sh
cargo llvm-cov clean --workspace
cargo llvm-cov --workspace --locked --summary-only
cargo llvm-cov --workspace --locked --show-missing-lines
cargo llvm-cov --workspace --locked --html           # target/llvm-cov/html/index.html
```

### Encrypted samples from macOS

Two ignored tests of the library read encrypted images that macOS made. The samples are Apple's
output and stay **outside the repository**; `cargo test` does not need them.

```sh
ASIF_TEST_ENCRYPTED=/some/dir ASIF_TEST_ENCRYPTED_UMLAUT=/other/dir \
  cargo test -p asif --locked -- --ignored macos_samples --nocapture
```

The images are made with `diskutil image create blank --encrypt --stdinpassphrase`; the RAW
files are macOS's own conversion of the same images (`diskutil image create from
--stdinpassphrase --format RAW`). The test passphrases are written into the tests.

| Variable | Files in the directory | Test |
|---|---|---|
| `ASIF_TEST_ENCRYPTED` | `enc-daten`, `enc-apfs` and `enc-none-a`, each as `.asif` and `.raw` | `reads_macos_samples_like_macos`: the decrypted logical disk is byte-identical to the RAW file |
| `ASIF_TEST_ENCRYPTED` | `enc-none-a.asif` and `enc-none-p2.asif` (the second with the second passphrase) | `unlocks_macos_samples`: the right passphrase unlocks, the wrong one does not, and the parsed header serialises to the same bytes |
| `ASIF_TEST_ENCRYPTED_UMLAUT` (optional) | `enc-nfc.asif` and `enc-nfd.asif`, the same non-ASCII passphrase in NFC and NFD bytes | `unlocks_macos_samples`: each opens only with its own form |

Without the variables the tests report themselves as skipped.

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

Run on 2026-12-22 at commit e4d71be and again on 2026-12-25 at commit eb79070 with `sudo scripts/root-tests.sh`: each time all 24 root tests passed, including these three, none skipped, nothing left behind. `apfsck`, also with `-c` and `-w`, found nothing in the new volumes after writing.

| Test | Checks | Result |
|---|---|---|
| `a_new_apfs_volume_can_be_used` | `asif create --size 300m --apfs`, mounted writable twice, files compared after each mount, `asif check`, `apfsck`, counts of free blocks, owners with and without `--keep-owner` | OK |
| `a_large_new_apfs_volume_can_be_used` | the same with 200 GiB, which needs more than one table | OK |
| `block_devices_are_sources_but_never_targets` | `asif from-raw` from a loop device; `create` and `from-raw` refuse one as target; a warning for sectors of 4096 bytes | OK |

## Encrypted images with root

Two root tests for images encrypted like macOS does it, run by `sudo scripts/root-tests.sh` together with all others. The passphrase goes in with `--stdin-passphrase`; the helpers of the other root tests (`asif check`, the mounts, the attach behind `apfsck`) add it when a test sets one. Nothing else in the script changed. Without root, `cargo test` checks the rest: the free space data of a new encrypted volume (`free_space_of_a_new_volume_is_consistent`, which also unlocks it in the test itself), attach, write, a wrong passphrase and core dumps (`tests/attach.rs`, `tests/cli.rs`).

Run on 2026-12-25 at commit 6318889 with `sudo scripts/root-tests.sh`: all 26 root tests passed, including these two, none skipped, nothing left behind. The tests took 86 s. `apfsck`, also with `-c` and `-w`, found nothing in the new encrypted volume after writing.

| Test | Checks | Result |
|---|---|---|
| `encrypted_apfs_mounts_reads_and_writes` | `asif create --encrypt --apfs --size 300m`, `mount --experimental-write --stdin-passphrase`, the files of `a_new_apfs_volume_can_be_used` written and compared, `unmount`; then `asif check`, the counts of free blocks and `apfsck`, also with `-c` and `-w`, each against a copy of the new image, and `-c` and `-w` must exit with 0; a piece of a written file is not in the image file in plain text; mounted read-only again, files and names compared | OK |
| `encrypted_mount_with_wrong_passphrase_leaves_nothing` | `mount`, `mount --experimental-write`, `attach` and `attach --experimental-write` with a wrong passphrase: exit status 1, only `IMAGE: wrong passphrase`, no loop device on the image (neither in `/sys/block/loop*/loop/backing_file` nor in `losetup --associated`), no mount, no server, no state, an empty mount directory and an unchanged image; then `attach` with the right passphrase works | OK |

`loops_on(image)` only finds loop devices on the image file itself. A loop device on the `disk.raw` of a decrypting server would have a different backing file; the check of all loop devices on files below the directory of the test (`assert_nothing_left`) is what rules that out. The write test asserts that `apfsck -c` and `-w` exit with 0 on the written image, beyond the comparison with the original that the other tests do.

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

## Round trip on macOS in CI

`.github/workflows/macos-roundtrip.yml` repeats the check [on a Mac](#on-a-mac) automatically,
with GitHub's macOS runners. Three jobs, connected by artifacts that hold only artificial data
(random bytes and generated text) and are kept for one day:

1. **create** (`macos-26`, `ci/make-fixtures-macos.sh`): Apple's `diskutil image create blank
   --format ASIF` creates `apple-files` (256 MB, APFS: random data, 300 small files, empty files,
   accented names, symbolic links, a deep directory), `apple-deleted` (the same, plus files that
   were written and deleted again), `apple-large` (500 GB nominal size, APFS) and `apple-blank`
   (136 GB nominal size, `--fs none`). With `--encrypt --stdinpassphrase` it creates
   `apple-enc-files` (256 MB, APFS, the same files as `apple-files`, with the non-ASCII
   passphrase) and `apple-enc-blank` (64 MB, `--fs None`). For each APFS image a list of the
   checksums of all files, checked again after mounting a second time; for the two small plain
   ones Apple's conversion to RAW, and for the two encrypted ones the checksum and size of
   Apple's conversion of the decrypted content (`diskutil image create from --stdinpassphrase
   --format RAW`). The encrypted images must start with `encrcdsa`, and
   `apple-enc-files` must not hold a text written to its volume in plain.
2. **linux** (`ubuntu-24.04`, `ci/modify-linux.sh`, one step each):
   - `raw`: `asif to-raw` of Apple's images is byte-identical to Apple's RAW conversion; for the
     encrypted ones `asif to-raw --stdin-passphrase` has the checksum and size of Apple's.
   - `block`, without APFS and without root: through `asif attach --experimental-write`,
     patterns are written into a copy of `apple-blank` (aligned and unaligned), ranges discarded
     (whole chunks and parts of one), the last sectors written and the last one discarded, and
     ranges written across the end of the first table (126 GiB) and behind it, so that the image
     gets a second table. The same operations on a sparse file give the expected content; `asif
     to-raw` must match it, and its checksum goes to macOS. Fewer patterns go into a copy of the
     encrypted `apple-enc-blank` (64 000 000 bytes, so the last chunk is partial) the same way.
   - `new`: `asif create` of 64 MiB with patterns the same way; `asif from-raw` of Apple's RAW
     conversion of `apple-files` (the round trip back through `asif to-raw` is compared with
     `cmp`), whose files must then be Apple's. Both again encrypted: `linux-enc-blank` from
     `asif create --encrypt`, `linux-enc-from-raw` from `asif from-raw --encrypt`.
   - `tools` and `module`: mkfs.apfs of apfsprogs (commit `3721463`, v0.2.1) and the kernel
     module linux-apfs-rw (commit `80f5db0`, v0.3.22) are built from source for the runner.
     mkfs.apfs is installed as `/usr/sbin/mkfs.apfs`, since asif looks for programs only in
     `/usr/sbin`, `/usr/bin`, `/sbin` and `/bin`; Ubuntu 24.04's own package is a snapshot from
     2023. If
     the module cannot be built or loaded for the runner's kernel, this step fails on its own;
     the file level is skipped, and the other images still go to macOS.
   - `files`, with `sudo asif mount --experimental-write`: in copies of the four APFS images
     from macOS (the encrypted one with `--stdin-passphrase`), a file is appended to, a range
     inside another overwritten, a file and a directory with an accented name renamed, 50 files
     deleted, one truncated, one empty file filled, and a directory of new files of all kinds
     added; `asif create --apfs` of 300 MiB gets the same new files, and so does `linux-enc-apfs`
     from `asif create --encrypt --apfs`, with the non-ASCII passphrase. A new list of checksums
     for each, compared on a read-only mount.
     For Apple's images, every file that Linux did not touch must still have Apple's checksum
     and every deleted file must be gone, and the new 12 MB file must have the checksum of the
     pattern computed off the volume; otherwise damage that a write did elsewhere would go into
     the list and macOS would agree with it.
   - `check`: `asif check` of every image, Apple's and Linux's.
3. **verify** (`macos-26`, `ci/verify-macos.sh`): `diskutil image info` of every image. For the
   images without a file system and for the one from `from-raw`, Apple's view of the whole
   content must have the recorded checksum: through `diskutil image create from --format RAW` up
   to 8 GiB; the 136 GB image would not fit on the runner's disk as a raw file, so it is
   attached and its disk device read instead. Every APFS image, including those created on
   Linux, is mounted with `diskutil image attach`: all checksums, `diskutil verifyVolume`, then
   macOS writes 22 files, ejects, mounts again, and all checksums, its own included, and
   `diskutil verifyVolume` must pass again. The five encrypted images (names with `-enc-`) get
   their passphrase on standard input in every command (`--stdinpassphrase`) and are checked the
   same way; `diskutil image info` must report "Is Encrypted: 1" for them and not for the
   others. All twelve images that the Linux job must deliver, with their lists, have to be
   there; one missing (because a step under Linux failed) fails verify too, instead of making
   the check smaller.

The test passphrases are in `ci/test-passphrases.sh`: `asif-ci-passphrase-1`, and
`Prüfung-äöüß-ci` as NFC bytes written with `printf` octal escapes, for `apple-enc-files` (made on
macOS, written to on Linux) and `linux-enc-apfs` (made on Linux), so that a non-ASCII passphrase
goes both ways. They reach `diskutil` and `asif` only on standard input, never as an argument or
in the environment, and without a trailing newline.

The runner label of both macOS jobs is an input of the manual run (default `macos-26`), so a new
macOS release can be tried without changing the file. The monthly run shows changes of the
runners, such as a new kernel for which linux-apfs-rw does not build.

**Control test:** with the input `corrupt` (`gh workflow run macos-roundtrip.yml -f
corrupt=true`) the Linux job changes one byte of `linux-blank` and one of the decrypted content
of `linux-enc-blank`, through `asif attach`, after their checksums were recorded
(`ci/modify-linux.sh corrupt`). `asif check` still passes, since the structure is intact, but
**verify must fail** with a wrong content checksum for both images: look for both in the log.
A run with `corrupt` that passes, or one in which only one of the two fails, means the round
trip does not check what it should.

Results (2026-12-25, `macos-26` runner, commit 1dc33c0): run 51707725718 passed, "7 images: 59
passed, 0 failed" on macOS, after Linux had passed every step including the file level with
linux-apfs-rw. The control test, run 51710048709 with `corrupt=true`, failed as it must: create
and Linux passed, verify found `linux-blank` with "content is 31e71a…, expected d0af72…" (58
passed, 1 failed). These runs were before the encrypted images were added.

With the encrypted images (2026-12-25, `macos-26` runner, commit 6318889): run 51850884412
passed, "12 images: 102 passed, 0 failed" on macOS. `asif to-raw` of Apple's two encrypted
images was identical to Apple's conversion, and all five encrypted images from Linux were
reported as encrypted and had the expected content. The run after the merge into `main`
(51864243317, commit a3021a0) passed the same way. The control test, run 51864430475 with
`corrupt=true` at commit a3021a0, failed as it must: create and Linux passed, verify found both
`linux-blank` and `linux-enc-blank` with "content is 31e71a…, expected d0af72…" (100 passed,
2 failed).

## More tests without root (Task 11)

Everything in this section runs without root. The fuzzing, mutation and coverage runs were done on 2026-12-22 and 2026-12-23 on the system above (12 cores, 15 GB of memory), each in a `systemd-run --user --scope` with at most 6 GB of memory.

### Differential, variants, stress, ext4

- **Differential** (`crates/asif/tests/differential.rs`): the library and an independent reader, `asif_read.py` (kept next to the sample images, not in this repository), must agree on the state, the physical chunk and a SHA-256 of the content of chunks: every chunk of `klein.asif`, all allocated chunks and 1000 random empty chunks of `gross.asif`, and, in 50 random undamaged images of the test builder, every chunk with data, the first, the last and 50 others. Without the reader or `python3` the tests are reported as skipped.
- **Variants** (`crates/asif/tests/variants.rs`): the random reading and writing tests compared with a model, with 4096-byte sectors, two chunk groups per table, Apple's 1 MiB chunks across two tables, and images of one sector, exactly one chunk and one chunk and one sector, in each of these geometries.
- **Stress** (`crates/asif/tests/stress.rs`): eight threads write, read, discard and save at the same time, each in its own range. The ranges are not aligned to chunks, so neighbours share chunks, and they cross the border between two tables. Afterwards the content matches the model and `check` finds nothing. 5 seconds by default, longer with `ASIF_STRESS_SECS`.
- **ext4** (`crates/asif-cli/tests/attach.rs`, `files_that_debugfs_places_in_ext4_survive_attaching_again` and `ext4_round_trip`): our layer under a file system other than APFS. An empty image is attached writable, gets `mkfs.ext4 -F`, `debugfs -w` places files in it with many small writes, it is detached, `asif check` finds nothing, and after attaching it again `e2fsck -fn` finds nothing and every file is byte-identical. Without the e2fsprogs tools the tests are reported as skipped.

### Fuzzing

Two targets in `fuzz/` (`cargo +nightly fuzz run <target>`; the corpus and findings stay out of the repository):

- `open_read`: any bytes, or a small image of the test builder with damaged bytes and maybe cut short, are opened, checked and read. Never a panic, a hang or a huge allocation; where the check finds nothing wrong, reading works and chunks without data read as zeros.
- `write_ops`: on a valid small image, or on one from `create`, up to 48 writes, discards, reads, saves, reopenings and failures of the simulated disk in any order. The content always matches a model, the check finds nothing wrong after saving, and after a failed operation every crash state that the simulated disk can produce opens, passes the check and keeps every sector that was not touched since the last save.

| Target | Time | Runs | Result |
|---|---|---|---|
| `open_read` | 601 s | 345,412 (574/s) | no finding, at most 32 MB of memory |
| `write_ops` | 602 s | 3,746 (6/s) | no finding, at most 455 MB of memory |

`write_ops` is slow because every save runs the full check and every failure builds and checks crash states; `cargo fuzz` also builds with AddressSanitizer by default. A first run of `write_ops` reported a "slow unit" of 7198 s. The system journal shows that the computer was suspended for exactly that time (15:53:51 to 17:53:49); the input itself runs in about 0.2 s, so it was no finding.

### Mutation testing

`cargo mutants` (27.1) changes one operator, condition or return value at a time and runs the tests; a mutant that no test notices is "missed". A timeout counts as noticed.

**Library (`crates/asif`)**, all 722 mutants: 666 caught, 7 timeouts, 35 that do not compile, 14 missed. Seven of the 14 were real gaps and are now caught by new tests (checked by running them again):

| Mutant | New test |
|---|---|
| `header.rs`: block size check with `&&` instead of `\|\|` | `rejects_bad_sizes` now uses block sizes 0, 513 and 1000 with a chunk size that is a multiple of them, and requires the block size message |
| `image.rs`: end of a sector run computed with `+` | `unallocated_sectors_of_a_partial_chunk_are_never_read`: the stored bytes of unallocated sectors are never read |
| `write.rs`: "more than 1000 problems" at exactly 1000 | `problems_block_writable_open` with exactly 1000 problems |
| `flush.rs`: offset of a changed bitmap sector (two mutants) | `short_chunk_states_in_the_second_sector_of_their_slice`: the states of the short last chunk cross a sector |
| `flush.rs`: length of the directory copy (two mutants) | `directory_whose_last_entry_starts_a_sector`: 64 tables, so the last entry starts the second sector |

The other seven cannot be told apart by any test:

- `entry.rs` (two), `write.rs` `mark_allocated`, `storage.rs` `punch_hole`: `|` replaced by `^` where the two sides have no bit in common (status and chunk number, cleared and set state bits, two separate flags).
- `check.rs` `count_absent`: `<` replaced by `<=` adds a count of 0 in the equal case.
- `write.rs` `fill_up`: `<` replaced by `<=` sets the file length to the length it already has.
- `storage.rs`: `sync_data` replaced by `Ok(())`. Only a power failure shows the difference. The order of writes and syncs is tested with the simulated disk (`crash.rs`), which records every sync.

**Command line (`crates/asif-cli`)**: the modules whose behaviour can be judged without root: `output.rs`, `util.rs`, `gpt.rs`, `state.rs`, `create.rs`, `from_raw.rs`, `to_raw.rs`, `info.rs`, `check.rs` and `main.rs`. Each mutant first ran against the unit tests and `tests/cli.rs` (and `tests/mount.rs` for the first four); every mutant missed there ran again against all tests without root.

| Modules | Mutants | Caught | Timeouts | Do not compile | Missed in the end |
|---|---|---|---|---|---|
| `output.rs`, `util.rs`, `gpt.rs`, `state.rs` | 408 | 351 | 1 | 46 | 10 |
| `create.rs`, `from_raw.rs`, `to_raw.rs`, `info.rs`, `check.rs`, `main.rs` | 122 | 106 | 11 | 4 | 1 |

New tests for the real gaps: the limits of a partition table (one usable block, 1024 entries, entries in the last block, a disk of two blocks); `--force` to a new name when a file gets there first or the rename fails; a target that is a symbolic link to itself or cannot be opened; descriptors of the state directory, its lock and claims are not inherited (`O_CLOEXEC`); neither claims nor records follow a planted symbolic link; a longer leftover temporary record; only the live session of the image counts as serving it; the mode in the message about an unsafe state directory; more than sixteen unreferenced chunks in `asif check`.

The 11 that remain cannot be told apart, or only by timing:

- Nine times `|` replaced by `^` where the two sides have no bit in common: open flags and modes in `state.rs` (`^` binds more tightly than `|`, so the value stays the same), the halves of `le64` in `gpt.rs`, the version bits of `random_uuid` after they were cleared.
- `human_size`: the limit of the unit loop is never reached, as no `u64` reaches 1024 EiB.
- `from_raw.rs`: where a write is cut at the end of an image chunk. A different cut writes the same bytes in other pieces.

Not run: `attach.rs`, `serve.rs`, `fs.rs`, `mount.rs`, `mounts.rs`, `volume.rs` and `system.rs`. Most of what they do is only checked by the root tests (`scripts/root-tests.sh`), so a surviving mutant there cannot be judged without root, and their tests without root take about 150 s per mutant, which would have meant more than 12 hours for their roughly 740 mutants.

### Coverage

`cargo llvm-cov --workspace` without root, after `cargo llvm-cov clean --workspace` (the counts include the unit tests inside the source files):

| Crate | Lines | Not run | Covered |
|---|---|---|---|
| `asif` | 1946 | 51 | 97.4% |
| `asif-cli` | 7973 | 317 | 96.0% |
| Together | 9919 | 368 | 96.3% |

What is not run, grouped:

- **Checks that cannot fail after earlier checks** (most of the library's lines that are not run, listed one by one below): overflow checks behind values that the header and the geometry have already limited (chunks of at most 64 MiB, a bounded number of sectors), "partial chunk without bitmap chunk" and "without table" where the table was already validated, a poisoned lock, which needs a panic while it is held.
- **Paths that need root**: block devices as source (`from_raw.rs`), real loop devices and kernel mounts (`mount.rs`, `mounts.rs`, `system.rs`), the APFS driver. These are run by `scripts/root-tests.sh`, see above.
- **Failures of the system that tests do not provoke**: a failed write, sync or rename of the output, `getrandom`, installing a signal handler, reading the mount table or `/proc`, a closed standard output in some places.
- **Races**: a source that changes its size between two checks, a file that appears between the last check and the rename, a server that ends while it is asked.
- **Test code**: messages of assertions that hold, and branches that report a skipped test (no holes in the temporary directory, `mkfs.apfs` missing, permissions that root ignores).

The summary above counts 51 lines of the library as not run, but `cargo llvm-cov --show-missing-lines` names only 32 distinct lines (`check.rs` 5, `entry.rs` 5, `geometry.rs` 3, `header.rs` 1, `image.rs` 8, `storage.rs` 5, `write.rs` 5) from the same run. Where the difference of 19 comes from (how llvm-cov counts lines in its summary) was not investigated. Every one of the 32 named lines is listed here:

| Line | Why it is not run |
|---|---|
| `check.rs:57` | `Bits::insert` of a chunk number beyond the file: every number is checked against the length of the file first (`check_chunk_start`). |
| `check.rs:69` | `message` of an error that is not `Corrupt`: it only receives errors of `decode_ref`, which are always `Corrupt`. |
| `check.rs:178` | The chunks of a group, four times the block size, always fit in `usize`. |
| `check.rs:360` | The number of chunks of the file always fits in a 64-bit `usize`. |
| `check.rs:379` | A directory entry with high bits set: opening refuses such a directory (`validate_directory`), and writing never stores one. |
| `entry.rs:97` | A table fills at most one chunk of at most 64 MiB, so its entries always fit. |
| `entry.rs:110`, `entry.rs:113` | Size and end of a range of entries: the count is bounded as above, and the offset is that of a chunk inside the file. |
| `entry.rs:132` | Offset of a table: its chunk number was checked to lie inside the file. |
| `entry.rs:145` | Like `check.rs:178`. |
| `geometry.rs:62`, `geometry.rs:65` | Chunks per table and their bytes: bounded by the 64 MiB chunk limit of `Header::parse`, as the comment there says. |
| `geometry.rs:81` | Length of the directory: the number of tables follows from a maximum size that `Header::parse` limits. |
| `header.rs:209` | Message of a test assertion that holds. |
| `image.rs:96-98` | `poisoned`: a lock is only poisoned by a panic while it is held. |
| `image.rs:116` | The number of tables always fits in a 64-bit `usize`. |
| `image.rs:288`, `image.rs:295` | Physical offset of a read: the chunk number was checked to lie inside the file, so the offset cannot overflow. |
| `image.rs:323` | Partial chunk without bitmap chunk: `validate_table` refuses such a table when it is loaded. |
| `image.rs:380` | Message of a test assertion that holds. |
| `storage.rs:145-146`, `148`, `150-151` | A test that reports itself as skipped where the file system cannot punch holes; the one used can. |
| `write.rs:326` | Position in a chunk: chunk numbers lie inside the file or just behind its end. |
| `write.rs:522` | `unreachable!`: a missing bitmap chunk was appended just before. |
| `write.rs:542` | Sector states of a partial chunk without a table: only asked for chunks whose entry, in a loaded table, says partial. |
| `write.rs:575`, `write.rs:577` | Bitmap of the short last chunk without table or bitmap chunk: only loaded when its validated table says that it is partial, which requires a bitmap chunk. |

`flush.rs` is now completely run. Its one line that was not run belonged to a case that cannot happen: a new bitmap chunk for the short last chunk whose table had no pending change. `publish` records the new bitmap entry as a change of that table, and only a successful save clears both. The branch became an `expect` that names this rule. Removing the de-duplication there makes `a_new_bitmap_chunk_of_the_short_chunk_and_other_table_changes` fail (the bitmap sector is then written twice).

## Container tests (2026-12-23)

`scripts/container-tests.sh all` on the system above (rootful docker 29.10.2, x86_64), from
commit `7c9bc8b`: every step passed. No container had FUSE or user namespaces, and none had
`mkfs.apfs` or Apple's sample images, so in each of the six test containers 158 of the 620
tests that passed reported themselves as skipped. They are not counted as run; the tests behind
them run in CI on Ubuntu 24.04 (FUSE, user namespaces) and with root (`scripts/root-tests.sh`).

| Container | System | Rust | util-linux | cargo test |
|---|---|---|---|---|
| `debian-stable` | Debian 13 (trixie) | 1.100.1 | 2.41.5 | 620 passed, 158 of them skipped |
| `debian-oldstable` | Debian 12 (bookworm) | 1.100.1 | 2.38.1 | 620 passed, 158 of them skipped |
| `ubuntu-lts` | Ubuntu 26.04.1 LTS | 1.100.1 | 2.41.3 | 620 passed, 158 of them skipped |
| `fedora` | Fedora 45 | 1.100.1 | 2.42.4 | 620 passed, 158 of them skipped |
| `alpine` | Alpine 3.25 (musl) | 1.100.1 | 2.42.4 | 620 passed, 158 of them skipped |
| `msrv` | Debian 13 (trixie) | 1.89.0 | 2.41.5 | 620 passed, 158 of them skipped |

The skip reports in `debian-stable`: 106 times no `/dev/fuse`, 13 times no `mkfs.apfs`, 14 times
no user namespace, 25 times a missing sample image or reference reader. The other containers
have the same, except that in two of them the parallel test output cut the text of one report.

The first run on Alpine found four tests that expected glibc's wording of `EIO` and `ELOOP`
("Input/output error", "Too many levels of symbolic links"); musl says "I/O error" and "Symbolic
link loop". The tests now compare the error numbers. The first runs on Debian and Fedora failed
because the base images lack `kill`, `pkill`, `script`, `setpriv` and `fallocate`, which the tests
call; the Dockerfiles install them.

Packages, built from the static x86_64 binary (`static-pie linked`, no program interpreter, no
shared libraries):

| Step | Result |
|---|---|
| `package` | `asif-fuse-0.1.0-x86_64-linux-musl.tar.gz`, `asif-fuse_0.1.0_amd64.deb`, `asif-fuse-0.1.0-1.x86_64.rpm` |
| `install` on Debian 13, Debian 12, Ubuntu 26.04 | `.deb` installed with its dependencies, `asif --version`, `asif create --size 16m`, `asif check` and `asif info` work, all files present, removed again; `apfs-dkms` and `apfsprogs` are offered by all three |
| `install` on Fedora 45 | the same with the `.rpm`; `apfs-fuse` is offered |
| `install` on openSUSE Leap 16.0 | the same with the `.rpm`; `apfsprogs` is offered |
| `aur` on Arch Linux | `namcap PKGBUILD`: nothing. `makepkg` with `check()` from a `git archive` of HEAD: built and tested. `namcap` on the package: four warnings and no error (the static binary "uses" no `ld-linux`, and `fuse3`, `util-linux` and `kmod` are programs it calls, not libraries it links). Installed, used and removed with pacman. |

Not run here: the aarch64 packages (the release workflow builds and installs them on an aarch64
runner). A cross build of the binary for `aarch64-unknown-linux-musl` with `rust-lld` in the
package container was statically linked.

## Performance

Speed of plain and encrypted images, measured on 2026-12-26 before and after three changes to
encrypted images: the keys are set up once per image, new encrypted space is no longer written
twice, and the crypto of runs of 256 KiB and more is spread over up to
four threads (at least 128 KiB each; shorter runs stay serial). "Before" is commit `3ea8307`.
A write into new space of an encrypted image holds off all other access until it is stored, so
reads of existing data wait for it.

**Machine:** i5-1235U (2 P + 8 E cores), NVMe with LUKS and btrfs, Linux 7.4.0-5-cachyos.
**Method:** 2 GiB of random data, warm page cache, release build, median of three rounds.
`scripts/bench.sh` runs every case except `mount`; the script needs no root, and its header
explains how to use it:

```sh
cargo build --release --locked
head -c 2G /dev/urandom > data.raw
scripts/bench.sh data.raw work
```

The timings of this laptop flip between two speeds, so single runs vary, sometimes by a factor of
two. All numbers are MB/s.

Before:

| | plain | encrypted |
|---|---|---|
| `from-raw` | 2080 | 130 |
| `to-raw` | 1990 | 547 |
| `attach`, read | 905–1270 | 470–520 |
| `attach`, write into a new image | 530 | 104 |
| `attach`, overwrite | 530 | 152 |
| `mount`, write | 312 | 138–155 |
| `mount`, read | 2830–3060 | 1370–1450 |

The `mount` numbers come from a script outside the repository that runs as root, with
linux-apfs-rw built from master `9b5630a`, since 0.3.22 does not build on kernel 7.4. They come
from two rounds, not three, shown as a range (both plain writes were about 312).

After (`attach`, read: `dd` with blocks of 1 MiB and of 128 KiB):

| | plain | encrypted |
|---|---|---|
| `from-raw` | 3470 | 933 |
| `to-raw` | 3650 | 1820 |
| `attach`, read | 4170–5700 | 1840–2290 |
| `attach`, write into a new image | 1440 | 771 |
| `attach`, overwrite | 1460 | 612 |

`mount` after the change is still to be measured (it needs root).

The two tables are from different sessions, and even plain images, whose speed these changes do
not aim at, are far faster in the second one. So do not read the gain off them. For that, the old
and the new build were also run in turns in one session (five rounds each, median):

| | plain, before / after | encrypted, before / after |
|---|---|---|
| `from-raw` | 3010 / 2730 | 229 / 854 |
| `to-raw` | 2930 / 2390 | 832 / 1340 |
| `attach`, read | 3490–4350 / 3560–4920 | 1240–1270 / 1790–2260 |
| `attach`, write into a new image | 1170 / 1260 | 240 / 652 |
| `attach`, overwrite | 1270 / 1250 | 389 / 534 |

The differences between the plain columns show how much the measurements scatter. The design
aimed for reading encrypted images (`to-raw`, `attach`) within about 1.5 times the time of plain
ones; that is not reached (about 1.6 to 2.8 times here, 1.8 to 3.1 times in the "after" table).
It also aimed for `from-raw --encrypt` and writes into new encrypted images at least 3 times as
fast as before: `from-raw` reaches that (3.7 times in the same session), writing into a new image
just not (2.7 times).

**A full disk and the deferred zeros.** Because the zeros of new space in an encrypted image are
written at the next sync, a disk that is full at that moment makes the flush fail, which poisons
the image: the server accepts no more writes. The tables in the file stay as last synced, so
newly allocated data is not in it; changes to existing data may already be. Check the image.
Before, only the one write that grew the file failed. Data writes themselves still fail with "no
room" as before.
