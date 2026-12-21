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
