# Changelog

All notable changes to asif-fuse are listed here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow
[Semantic Versioning](https://semver.org/).

A release needs an entry `## [VERSION] - YYYY-MM-DD` whose version matches the tag; the release
workflow refuses the tag otherwise and uses the text of the entry as the release notes. See
[MAINTAINING.md](MAINTAINING.md#releases).

## [Unreleased]

### Added

- Encrypted images, as `diskutil image create blank --encrypt` makes them (AES-256, unlocked
  with a passphrase): `info`, `check`, `to-raw`, `attach` and `mount` read them.
- Writing to encrypted images with `--experimental-write`. Experimental; keep backup copies.
- `asif create --encrypt` and `asif from-raw --encrypt`: new encrypted images.
- The passphrase is asked for on the terminal, or read from standard input with
  `--stdin-passphrase`.
- The round trip in CI includes encrypted images.

### Changed

- Encrypted images are faster: in one session on a laptop, `from-raw --encrypt` went from 229 to
  854 MB/s, writing into a new image through `attach` from 240 to 652 MB/s, `to-raw` from 832 to
  1340 MB/s and reading through `attach` from about 1250 to 1790–2260 MB/s. See
  [docs/testing.md](docs/testing.md#performance).

## [0.1.0] - 2026-12-25

The first version.

### Added

- `asif info` and `asif check`: the header, geometry and chunk counters of an image, and a check
  of its complete structure that lists every problem.
- `asif to-raw` and `asif from-raw`: conversion to a sparse raw image, and from a raw image or a
  block device to a new ASIF image.
- `asif create`: new images, empty or with a partition table and an APFS volume (with
  `mkfs.apfs` from apfsprogs).
- `asif attach`: the content of an image as the file `DIR/disk.raw` through FUSE, without root.
- `asif mount` and `asif unmount`: the APFS volume of an image through a loop device and
  linux-apfs-rw or apfs-fuse (needs root).
- Writing to images with `--experimental-write`. Experimental; keep backup copies.
- Man pages and completions for bash, zsh and fish.
- Static binaries for x86_64 and aarch64, `.deb` and `.rpm` packages, and a PKGBUILD for the AUR.
- A round trip in CI: images that macOS creates, asif writes to on Linux or creates there, are
  checked again on macOS with Apple's tools.
