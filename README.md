<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/logo-dark.jpg">
    <source media="(prefers-color-scheme: light)" srcset="docs/assets/logo-light.jpg">
    <img alt="asif-fuse logo: a penguin next to a stack of disks above a drive bay" src="docs/assets/logo-light.jpg" width="320">
  </picture>
</p>

> [!WARNING]
> **Experimental.** asif-fuse is young software that works on disk images. Reading is the
> default; writing is behind `--experimental-write` and can destroy data. Keep backup copies.

# asif-fuse

Read, write, create and convert **ASIF** disk images (Apple Sparse Image Format, introduced
with macOS 26) on Linux. The command `asif` shows the content of an image as a raw disk file
through FUSE, and `asif mount` goes on to mount the APFS volume in it.

Images that macOS encrypts with a passphrase (`diskutil image create blank --encrypt`) can be
read, written (experimental) and created; see [Encrypted images](#encrypted-images).

Not affiliated with or endorsed by Apple Inc.

## No warranty

This program comes with **absolutely no warranty**. Use it entirely at your own risk.
It can lose or damage data, including the images you open with it and, when you write,
the files inside them. **Make backup copies** before you use it on anything you care about,
and keep them until you have checked the result.

See sections 15 ("Disclaimer of Warranty") and 16 ("Limitation of Liability") of the
[GNU General Public License](LICENSE).

## Built with AI

The implementation, the tests and the documentation of asif-fuse were written entirely by AI
(Claude, through [Claude Code](https://claude.com/claude-code)) under the direction of the
maintainer. The code reviews during development were done by AI as well. The logo was
generated with AI (Google Gemini).

What a person checked, or what ran on real hardware, is only this:

- The maintainer ran the tests that need root (`scripts/root-tests.sh`) on their own Linux
  computer: real loop devices, the real APFS kernel driver, reading and writing. The results,
  versions and dates are in [docs/testing.md](docs/testing.md).
- The maintainer checked images written by asif-fuse **once on a real Mac** (macOS 27.3, arm64,
  on 2026-12-22): Apple's tools read, verified and wrote to all of them. See
  [On a Mac](docs/testing.md#on-a-mac).

Everything else is automated tests, run by the AI during development and by CI. How the
project was built, including what went wrong, is described in
[docs/development-process.md](docs/development-process.md). Human review is very welcome;
see [CONTRIBUTING.md](CONTRIBUTING.md).

## What it does

| Command | What it does | Root |
|---|---|---|
| `asif info IMAGE` | size, geometry and chunk counters | no |
| `asif check IMAGE` | checks the complete structure and lists every problem; changes nothing | no |
| `asif to-raw IMAGE TARGET` | converts to a sparse raw disk image | no |
| `asif from-raw [--encrypt] SOURCE IMAGE` | converts a raw disk image or a block device to a new image | no |
| `asif create --size SIZE [--apfs NAME] [--encrypt] IMAGE` | creates a new image, empty or with an APFS volume | no |
| `asif attach IMAGE DIR` | shows the content of the image as the file `DIR/disk.raw` | no |
| `asif mount IMAGE DIR` | mounts the APFS volume in the image on `DIR` | yes |
| `asif unmount DIR` | undoes `attach` or `mount` and stops the server | for `mount` |

Everything is read-only unless you pass `--experimental-write` to `attach` or `mount`.
`create` and `from-raw` make new files and never touch existing ones without `--force`.

## Requirements

- Linux with FUSE (`/dev/fuse`) and `fusermount3` (package `fuse3` on most distributions).
- To build: Rust 1.89 or newer. No C libraries are needed.
- For `asif mount`: root, `losetup` and `mount` from util-linux, the loop driver, and one of
  - the kernel module [linux-apfs-rw](https://github.com/linux-apfs/linux-apfs-rw), which
    reads and writes (needed for `--experimental-write`), or
  - [apfs-fuse](https://github.com/sgan81/apfs-fuse), which only reads.
- For `asif create --apfs`: `mkfs.apfs` from
  [apfsprogs](https://github.com/linux-apfs/apfsprogs). No root needed.

Tested with: kernel 7.3.9, linux-apfs-rw 0.3.22, apfsprogs 0.2.1, util-linux 2.42.4 on x86_64
(the root tests). CI runs the tests without root on Ubuntu 24.04, and in containers on Debian
stable and oldstable, Ubuntu LTS, Fedora, Alpine and with Rust 1.89, where FUSE and user
namespaces are not available. apfs-fuse, older util-linux versions and other kernels have not been
tested with the real driver.

## Installation

There is no release yet; until the first one, build from source (see "From source" below). From
the first [release](https://github.com/dnl-jst/asif-fuse/releases) on, each release has static
binaries for x86_64 and aarch64 (they run on any Linux distribution) and packages built
from them. The packages contain the program, man pages (`man asif`), completions for bash, zsh
and fish, the license and this README. They depend on `fuse3`, util-linux (on Debian and Ubuntu
also `mount`) and `kmod`; the APFS driver and apfsprogs are only recommended or suggested, under
the names each distribution uses, as far as it has them.

To check a download: `sha256sum -c SHA256SUMS --ignore-missing`, and for the build provenance
`gh attestation verify FILE --repo dnl-jst/asif-fuse`. Use the file names of the release in the
commands below (they are for version 0.1.0 on x86_64).

### Debian and Ubuntu

```sh
sudo apt install ./asif-fuse_0.1.0_amd64.deb
```

apt also installs the recommended `apfs-dkms` (the kernel module linux-apfs-rw, for
`asif mount`) unless told not to. For `asif create --apfs`: `sudo apt install apfsprogs`.

### Fedora

```sh
sudo dnf install ./asif-fuse-0.1.0-1.x86_64.rpm
```

dnf also installs the recommended `apfs-fuse`, which lets `asif mount` mount read-only. Fedora has
no package of linux-apfs-rw or apfsprogs (checked for Fedora 45); build them from source for
writing and for `asif create --apfs`.

### openSUSE

```sh
sudo zypper install --allow-unsigned-rpm ./asif-fuse-0.1.0-1.x86_64.rpm
```

For `asif create --apfs`: `sudo zypper install apfsprogs`. openSUSE's main repositories have no
package of linux-apfs-rw or apfs-fuse (checked for Leap 16.0 and Tumbleweed); build one of them
from source for `asif mount`.

### Arch Linux

asif-fuse is not in the AUR yet; a package there may follow after the first release. Until this
README links to it, an AUR package of that name is not from this project. From the first release
on, [packaging/aur/PKGBUILD](packaging/aur/PKGBUILD) in this repository builds the release from
source:

```sh
git clone https://github.com/dnl-jst/asif-fuse.git
cd asif-fuse/packaging/aur
makepkg -si
```

The optional dependencies are `linux-apfs-rw-dkms` and `apfsprogs` from `extra` and
`apfs-fuse-git` from the AUR.

### Other distributions

```sh
tar -xzf asif-fuse-0.1.0-x86_64-linux-musl.tar.gz
cd asif-fuse-0.1.0-x86_64-linux-musl
sudo install -m 0755 asif /usr/local/bin/asif
sudo install -m 0644 man/*.1 /usr/local/share/man/man1/
```

Install `fusermount3` (often in a package `fuse3`), util-linux and kmod as well.

### From source

```sh
git clone https://github.com/dnl-jst/asif-fuse.git
cd asif-fuse
cargo build --release --locked
# the program is target/release/asif; for example:
sudo install -m 0755 target/release/asif /usr/local/bin/asif
```

`cargo install --path crates/asif-cli --locked` works too, but puts `asif` into
`~/.cargo/bin`, which `sudo` usually does not search. For `asif mount`, call it by its full
path then: `sudo ~/.cargo/bin/asif mount ...`. `asif __generate-docs DIR` writes the man pages
and completions into `DIR`.

### Secure Boot and module signing

linux-apfs-rw is a kernel module from outside the kernel. With Secure Boot, the kernel only loads
modules signed with a key it trusts, so an unsigned module fails to load (`modprobe apfs` reports
"Key was rejected by service") and `asif mount` says that the kernel does not know APFS. DKMS
packages can sign the module with a Machine Owner Key (MOK), which you enroll once with
`mokutil --import` and confirm at the next boot; see your distribution's documentation on DKMS and
Secure Boot. `asif attach` and apfs-fuse need no kernel module.

### Why there is no Flatpak

Flatpak runs programs in a sandbox, and asif-fuse needs exactly what the sandbox withholds: a FUSE
mount visible outside it for `asif attach`, and root, loop devices and kernel mounts for
`asif mount`. A Flatpak would either not work or need so many exceptions that the sandbox would
mean nothing.

## Usage

### Look at an image

```sh
asif info disk.asif
asif check disk.asif          # exit status 0 only if no problem was found
```

### Convert

```sh
asif to-raw disk.asif disk.raw          # sparse: unallocated parts take no room
asif from-raw disk.raw copy.asif        # zeros take no room in the image
asif from-raw /dev/sdX copy.asif        # a block device as source
```

The target must not exist; `--force` replaces it. If `asif` is killed while it replaces a
file, a file named `.asif-new-*` can be left next to the target. **It can hold your old file**:
look at it before you delete it.

### Create

```sh
asif create --size 1g empty.asif               # k, m, g, t: powers of 1024
asif create --size 300m --apfs Data data.asif  # GPT and an APFS volume called Data
```

An empty image has no partition table. To use it, attach it writable and partition
`DIR/disk.raw` with the tool of your choice.

### Mount the APFS volume (root)

```sh
mkdir -p ~/mnt/disk
sudo asif mount disk.asif ~/mnt/disk
ls ~/mnt/disk
sudo asif unmount ~/mnt/disk
```

`asif mount` serves the image through FUSE, sets up a loop device with partition scanning,
finds the APFS partition, and mounts it with `ro,nosuid,nodev`. If any step fails, the earlier
ones are undone. Options:

- `--partition N` if the image does not have exactly one APFS partition,
- `--volume N` for another volume in the APFS container (default 0),
- `--keep-owner` to show the stored owners instead of giving every file to the user who
  called `sudo` (see [Owners](#owners)).

Use a mount directory that only you (and root) can change. If another user could replace it
with a symbolic link while `asif mount` runs, the file system could appear somewhere else for
a moment; this is detected and undone, but not prevented.

### Attach without root

```sh
mkdir -p ~/mnt/raw
asif attach disk.asif ~/mnt/raw      # ~/mnt/raw/disk.raw is the content of the image
asif unmount ~/mnt/raw
```

`attach` runs the server in the background; `--foreground` keeps it in the terminal until
you press Ctrl-C or unmount. This is useful for tools that read disk images, or, with
`--experimental-write`, to partition and format an empty image (for example with `sfdisk`
and `mkfs.ext4`).

## Encrypted images

asif-fuse works with ASIF images encrypted with a passphrase, as
`diskutil image create blank --encrypt` makes them (AES-256). `info`, `check`, `to-raw`,
`attach` and `mount` accept them and ask for the passphrase, writing works with
`--experimental-write` as for plain images, and `create` and `from-raw` make new encrypted
images with `--encrypt`. The format is described in
[docs/format-encryption.md](docs/format-encryption.md).

```sh
asif create --encrypt --size 1g secret.asif      # asks for a new passphrase twice
asif from-raw --encrypt disk.raw secret.asif
asif check secret.asif                           # asks for the passphrase
sudo asif mount secret.asif ~/mnt/disk
```

What has been checked: images made by macOS decrypt to the same bytes as macOS's own
conversion to RAW. In the round trip in CI, macOS opened five encrypted images that asif-fuse
had created or written to, read the expected content from them and found their APFS volumes
intact ([docs/testing.md](docs/testing.md#round-trip-on-macos-in-ci)). The root tests with
encrypted APFS volumes passed on Linux
([docs/testing.md](docs/testing.md#encrypted-images-with-root)).

### The passphrase

- It is asked for on the terminal, with echo off.
- With `--stdin-passphrase` it is read from standard input instead, for scripts: everything up
  to the end, without one trailing newline. With `create` and `from-raw` the option needs
  `--encrypt`, and the passphrase is not asked for twice.
- It is never taken from the command line or the environment.
- Empty passphrases are refused. A new passphrase typed on a terminal may not contain control
  characters (Tab included); one from standard input is taken as given.
- Passphrases are compared byte for byte, without Unicode normalisation, like macOS does it. A
  letter with an accent that is composed differently (NFC and NFD) does not match. Typed text
  is usually composed (NFC) on both systems.

```sh
asif to-raw --stdin-passphrase secret.asif disk.raw < passphrase-file
```

### Security

- **No integrity protection.** Apple's format encrypts but does not authenticate. Someone who
  can change the image file can change the decrypted data, block by block and in a controlled
  way within a block, without knowing the passphrase, and nothing notices. The encryption
  protects confidentiality only.
- **`to-raw` writes plaintext** to the target you name. Anyone who can read that file can read
  the data without the passphrase. The target is readable only by you (mode 0600). It is
  written as a hidden `.asif-new-*` file next to the target and renamed at the end, so a
  `to-raw` that is killed (SIGKILL, power loss) can leave that file behind, with plaintext.
- **`create --encrypt --apfs`** lets `mkfs.apfs` format a scratch file next to the image
  (mode 0600) and copies it in encrypted. That file holds the freshly formatted, empty volume
  in plaintext (its name and UUIDs, no data of yours) and is removed afterwards; a kill
  (SIGKILL) can leave it behind.
- While an image is attached or mounted, whoever can read the mount can read the content, as
  for a plain image.
- **Keys in memory.** The keys are held in the memory of the `asif` process, for `attach` and
  `mount` in the server until it ends. Before `asif` reads a passphrase or receives keys, it
  switches core dumps off for itself: it sets the core size limit to 0 and makes itself not
  dumpable (`PR_SET_DUMPABLE`), so a program that receives core dumps through a pipe
  (systemd-coredump, apport), which ignores the size limit, gets no dump either. Other
  processes of your user then cannot read its memory or trace it; root still can. The memory
  is **not locked** (no `mlock`), so it can be written to swap.
- **Swap and kernel caches are outside asif's control.** Decrypted data passes through the
  kernel's page cache and, for `mount`, the loop device and the APFS driver, and any of it can
  end up in swap, as can the keys. Use encrypted swap (or none) if that matters.
- New images get random keys; they are stored in the header, encrypted with a key derived from
  your passphrase with 300 000 iterations of PBKDF2, a number in the range macOS uses (macOS
  adjusts it to the computer). This slows down guessing, but does not make a weak passphrase
  strong.

## Writing (experimental)

```sh
cp disk.asif disk-backup.asif
sudo asif mount --experimental-write disk.asif ~/mnt/disk
# ... change files ...
sudo asif unmount ~/mnt/disk       # exit status 0 only if everything was saved
asif check disk.asif
```

Writing to an APFS volume goes through **two experimental layers**: asif-fuse, which writes
the image, and the APFS driver linux-apfs-rw, whose write support its authors call
experimental themselves. Damage can come from either. **Only write to an image of which you
have a backup copy.**

What is known:

- **Checked with Apple's tools on macOS, in CI and once by hand.** A round trip in CI
  ([details](docs/testing.md#round-trip-on-macos-in-ci)) has macOS 26 create images, asif
  write to them on Linux (raw blocks through `asif attach`, files through `asif mount`) and
  create new ones (`create`, `create --apfs`, `from-raw`), and then macOS check all of them:
  `diskutil image info` reads them, Apple's view of the whole content (its conversion to RAW,
  or the attached disk for an image of 136 GB) is byte-identical to what was written, `diskutil verifyVolume` passes, every file checksum matches, and macOS can write
  to them and mount them again. It runs on changes to the code and monthly. The maintainer
  also checked images once on a real Mac (macOS 27.3, see
  [docs/testing.md](docs/testing.md#on-a-mac)). These checks cover the cases they try, not
  every possible image or way of writing: writing stays experimental. To check an image of
  your own on a Mac: [docs/macos-verification.md](docs/macos-verification.md).
- Changes are saved at least every 5 seconds, on `fsync`, and on unmount. The Linux APFS
  driver never asks its disk to flush, so the server saves before and after every APFS
  superblock it receives; see [How changes reach the image](docs/testing.md#how-changes-reach-the-image).
- `asif unmount` checks every layer and has a non-zero exit status, with a message naming the
  image, if anything may have been lost. Do not ignore it.
- The image grows while you write. Keep enough space free on the disk that holds it: APFS
  does not know when there is no more room below it.
- Deleted files do not make the image smaller: the APFS driver does not support `fstrim`
  ("the discard operation is not supported"), and asif-fuse never shrinks the file.
- After a failed write or save, asif-fuse refuses all further changes; unmount, check the
  image and mount it again. A full disk is the exception: the server keeps the changes in
  memory and waits until space is freed. For an encrypted image that only holds if the old
  ciphertext of the damaged blocks could be written back; on copy-on-write file systems
  (btrfs, ZFS) that write usually fails too when the disk is full, and then the encrypted
  image refuses further changes where a plain one would have waited for space. The same
  happens if the disk is full when an encrypted image saves: the zeros for its new space are
  only written then. The tables in the file stay as last saved, so newly allocated data is not
  in it; changes to existing data may already be. Check the image.

## Owners

APFS stores numeric owners, and macOS uses 99 for files whose owner does not matter.

- By default, `asif mount` shows every file as owned by the user who called `sudo`.
  `--keep-owner` shows the stored owners.
- Files and folders that you **create** on Linux are stored with your Linux user and group
  ids (often 1000), or 0 if root creates them. Existing files keep their stored owner when you
  change them. `chown` is only stored with `--keep-owner`.
- New volumes from `asif create --apfs` have a root folder owned by 99:99, so a Mac user can
  write to it. Apple's own images have a root folder owned by 0:0 (mode 0755).
- macOS ignores owners on attached disk images by default ("Owners: Disabled"), so there
  everything belongs to the user of the Mac. With ownership turned on, files created on Linux
  belong to an unknown user (1000 is not a Mac user) and can be read but not changed, and the
  root folder of Apple's images is not writable for the Mac user. This was observed in the
  Mac check of 2026-12-22.

Details: [Owners](docs/testing.md#owners) in docs/testing.md.

## Limits

- **Not supported:** images unlocked with a certificate or a recovery key instead of a
  passphrase; changing the passphrase, or adding and removing keys; encrypted DMG,
  sparsebundle and sparseimage files; APFS volumes encrypted with FileVault; growing or
  shrinking images; operating systems other than Linux. Images whose header has flags that
  asif-fuse does not know are refused.
- No own APFS driver: `mount` depends on linux-apfs-rw or apfs-fuse.
- If the primary GPT of an image is damaged, `mount` fails and undoes everything: Linux
  ignores the backup table unless booted with the `gpt` option.
- `asif create` only accepts sizes that are a multiple of 512 bytes; the message names the
  size Apple's tools would use instead. The largest image is 4 PiB minus 1 MiB.
- `from-raw` from a block device with sectors other than 512 bytes warns that a partition
  table will not fit the image.
- Speed has not been a goal: FUSE and a loop device add layers.
- A kill during `--force` can leave a `.asif-new-*` file (see [Convert](#convert)).

## Testing

`cargo test --workspace` runs everything that needs no root, including FUSE tests and tests
in user namespaces. Without FUSE or user namespaces those tests report themselves as skipped;
`ASIF_REQUIRE_FUSE=1` and `ASIF_REQUIRE_USERNS=1` make that a failure, as in CI;
`ASIF_REQUIRE_TTY_TOOLS=1` does the same for the terminal tests, which need `script` and
`setsid` from util-linux. Some tests use Apple's
sample images, which are not in this repository; they report themselves as skipped without
them. The tests that need root are run with `sudo scripts/root-tests.sh LOG`; read the script
before you run it. `scripts/container-tests.sh` runs the tests on other distributions and builds
and installs the packages, with plain docker and without privileges. [docs/testing.md](docs/testing.md) records what was run, when, on which
system, and with which result, including fuzzing, mutation testing and coverage, and
[how to run each of them](docs/testing.md#how-to-run-the-tests).

## Support

There is **no guaranteed support**. Issues are read as time allows, without promised response
times; please use the issue templates, and never attach images with private data. Security
problems go through private reporting, see [SECURITY.md](SECURITY.md).

## Documentation

- [CHANGELOG.md](CHANGELOG.md): the changes of each release
- [SECURITY.md](SECURITY.md): reporting security problems
- [MAINTAINING.md](MAINTAINING.md): maintenance, releases and packages
- [docs/testing.md](docs/testing.md): what was tested, how, and the results
- [docs/macos-verification.md](docs/macos-verification.md): checking an image on a Mac
- [docs/format-sources.md](docs/format-sources.md): where the knowledge of the format comes from
- [docs/format-encryption.md](docs/format-encryption.md): the format of encrypted images
- [docs/development-process.md](docs/development-process.md): how the project was built
- [docs/superpowers/specs/2026-12-21-asif-fuse-design.md](docs/superpowers/specs/2026-12-21-asif-fuse-design.md): the design
- [docs/superpowers/specs/2026-12-25-encrypted-images-design.md](docs/superpowers/specs/2026-12-25-encrypted-images-design.md): the design of encrypted images

## License

Licensed under the
[GNU General Public License, version 3 or later](LICENSE) (`GPL-3.0-or-later`).

Not affiliated with or endorsed by Apple Inc. Apple, macOS and APFS are trademarks of
Apple Inc.
