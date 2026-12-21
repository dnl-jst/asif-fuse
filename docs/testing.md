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

Not covered by this run: the apfs-fuse backend (not installed), util-linux before 2.40, other kernels, writing.
