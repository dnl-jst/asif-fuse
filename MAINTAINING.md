# Maintaining asif-fuse

What keeps the project healthy, how often, what runs by itself, and what needs a person. No
times for answers or fixes are promised to anyone (see [SECURITY.md](SECURITY.md)); the intervals
below are what the maintainer aims for.

## Checklist

| What | Interval | Automated | Needs a person |
|---|---|---|---|
| Dependency updates | monthly | Dependabot opens one pull request per ecosystem with all minor and patch updates (Cargo in `/` and `/fuzz`, GitHub Actions, the base images of the test containers), and one per major update. CI runs on each. Nothing is merged automatically. | Read the changelogs, above all of `fuser`, `rustix`, `nix` and `clap`; merge when CI passes. Major updates may need code changes. |
| Security advisories | weekly | `cargo audit` in CI (Mondays) for both lock files. A failure sends the usual GitHub notification. | Update the affected crate, or record why the advisory does not apply. |
| Fuzzing finds | weekly | 10 minutes per target in CI (Mondays), 90 seconds per target on every pull request. A crash fails the job and keeps the input as the artifact `fuzz-<target>`. | Reproduce with `cargo +nightly fuzz run <target> <file>`, turn the input into a regression test in `crates/asif/tests/`, then fix (see "Bugs" below). |
| Mutation testing | monthly | All mutants in 16 shards (`mutants.yml`, the 3rd of each month); missed mutants fail the run. On pull requests the mutants of the changed lines, for information only. | For each missed mutant: write the missing test, or, if no test can tell it apart, add it to `.cargo/mutants.toml` with the reason and to the list in [docs/testing.md](docs/testing.md#mutation-testing). |
| New macOS versions | each major release (usually in autumn) and when a point release changes disk images | Partly: `macos-roundtrip.yml` runs monthly, on pushes to `main` and on pull requests that change `crates/**` or `ci/**`, on the runner `macos-26` (see [docs/testing.md](docs/testing.md#round-trip-on-macos-in-ci)). | When GitHub offers a runner with the new macOS, run `gh workflow run macos-roundtrip.yml -f macos_runner=<label>`; once it passes, replace `macos-26` everywhere in the workflow. Without such a runner, check by hand following [docs/macos-verification.md](docs/macos-verification.md). Record the result in docs/testing.md and update the README. |
| New kernel and `linux-apfs-rw` versions | when a new version reaches the maintainer's computer, at least every three months | No: CI has neither root nor the APFS module. | Run `sudo scripts/root-tests.sh root-tests.log` on the new version and record versions and result in [docs/testing.md](docs/testing.md); update "Tested with" in the README. |
| Distribution releases | when Debian, Ubuntu LTS, Fedora, Alpine or openSUSE Leap release a new version | Dependabot updates the digests of the pinned base images. | Change the tag in `FROM` of `packaging/containers/*/Dockerfile`, check the package names again (see "Package names" below), and run `scripts/container-tests.sh`. |
| Rust toolchain of the containers | with each Rust release that matters (every six weeks at most) | No. | Raise `RUST_VERSION` in `scripts/container-tests.sh`. Raising `rust-version` in `Cargo.toml` also changes the container `msrv` and the CI matrix in `ci.yml`. |
| Issues | as time allows | The templates ask for versions and the output of `asif info` and `asif check`, and warn against private data. | Triage; data loss first (see below). Never ask for images with private data. |
| Releases | when there is something worth releasing | `release.yml` checks, tests, builds, installs and creates a draft. | Everything in "Releases" below, including publishing the draft and the AUR. |
| Scheduled workflows still running | monthly | No. | **GitHub disables scheduled workflows in public repositories after 60 days without activity in the repository.** Then the weekly fuzzing and audit and the monthly mutation run stop silently. Look at the Actions tab; re-enable a disabled workflow there ("Enable workflow") or push a commit. |

## Bugs

Every bug first gets a test that shows it, then the fix (see [CONTRIBUTING.md](CONTRIBUTING.md)).
Bugs that need root to show are covered by `scripts/root-tests.sh`, run before the fix is merged.

## Data loss

A report that an image or files in it were damaged or lost comes first.

1. **Protect the reporter's data.** Make sure they stopped writing and kept a copy of the image
   (the data loss template asks for this). Do not ask for images with private data; if the
   reporter chooses to share one privately, never add it to the repository and delete it when
   done.
2. **Reproduce.** From the commands, versions and the output of `asif info` and `asif check`,
   reproduce the damage, ideally with an image made for the purpose (`asif create`, the test
   builder in `crates/asif/tests/common/`, the simulated disk for crashes).
3. **Failing test.** Write a test that fails because of the bug: in the library tests if the
   image format or the write path is involved, in `crates/asif-cli/tests/` for the command line,
   in `scripts/root-tests.sh` if it needs root. Commit it with the fix, not after.
4. **Fix**, with the usual review, and run all tests including the root tests.
5. **Release** a patch version promptly (see "Releases"), with a `Fixed` entry in the changelog
   that says which versions and which operations were affected.
6. **Warn users.** Say in the release notes and in a pinned issue which versions and operations
   are affected, how to check an image (`asif check`, and on a Mac
   [docs/macos-verification.md](docs/macos-verification.md)), and what to do with a damaged one.
   If someone could cause the damage on purpose, publish a GitHub security advisory instead of
   the issue. Update the warnings in the README if the risk changed.

## Releases

The release workflow (`.github/workflows/release.yml`) runs for every pushed tag `v*`:

1. `check`: `scripts/release-check.sh` refuses the tag unless it is `v` plus the version in
   `[workspace.package]` of `Cargo.toml` and `CHANGELOG.md` has a non-empty entry
   `## [VERSION] - YYYY-MM-DD`. That entry becomes the release notes.
2. `tests`: all of `ci.yml` (tests on stable and 1.89, coverage, audit, lint, the container tests
   and the packages for x86_64, the PKGBUILD).
3. `build`: on x86_64 and on aarch64 runners, `scripts/container-tests.sh package` builds a
   static (musl) binary and from it a tarball, a `.deb` and an `.rpm`;
   `scripts/container-tests.sh install` installs both packages on Debian stable and oldstable,
   Ubuntu LTS, Fedora and openSUSE Leap and runs `asif`.
4. `attest`: only after `tests` and `build` have passed, each of the six files gets a build
   provenance attestation. They are public at once, so a failing tag gets none.
5. `release`: only if all of that passed, a **draft** release with the six files and
   `SHA256SUMS`, marked as a pre-release if the tag has a pre-release suffix (`v0.2.0-rc.1`).
   This is the only job with permission to write to the repository.

Nothing is published to crates.io or the AUR automatically.

### Checklist

1. `main` is green, and the root tests and a check on a Mac are recent enough for what changed.
2. Set the version in `[workspace.package]` of `Cargo.toml`, run `cargo build` so that
   `Cargo.lock` follows, and set `pkgver` (and `pkgrel=1`) in `packaging/aur/PKGBUILD`.
3. In `CHANGELOG.md`, rename `## [Unreleased]` to `## [VERSION] - YYYY-MM-DD` and start a new,
   empty `## [Unreleased]` above it. Check locally: `scripts/release-check.sh vVERSION`.
4. Commit (`release: VERSION`) through a pull request and merge it.
5. Tag the merge commit and push the tag:

   ```sh
   git switch main && git pull
   git tag -a vVERSION -m "asif-fuse VERSION"
   git push origin vVERSION
   ```

6. Wait for the release workflow. If it fails, fix the cause on `main`, delete the tag
   (`git push --delete origin vVERSION && git tag -d vVERSION`) and tag again. Never move or
   reuse the tag of a published release.
7. Review the draft on GitHub: two tarballs, two `.deb`, two `.rpm`, `SHA256SUMS`, and the notes.
   Optionally check a file: `sha256sum -c SHA256SUMS --ignore-missing` and
   `gh attestation verify asif-fuse_VERSION_amd64.deb --repo dnl-jst/asif-fuse`.
8. Publish the draft.
9. Update the AUR package (below).

### AUR

The AUR package is uploaded by the maintainer with their own AUR account; no workflow has access
to it. `scripts/container-tests.sh aur` checks `packaging/aur/PKGBUILD` with `namcap`, builds it
from a source archive of `HEAD`, checks and installs the result in an Arch Linux container.

Once: create an account on <https://aur.archlinux.org>, add an SSH key to it, and clone the
(empty) package: `git clone ssh://aur@aur.archlinux.org/asif-fuse.git aur-asif-fuse`. The name
is not claimed yet (checked on 2026-12-25), so the README tells Arch users to build
`packaging/aur/PKGBUILD` from this repository instead. After the first upload, change the Arch
Linux section of the README to point to the AUR package.

For each release, after publishing it on GitHub (Arch Linux with `base-devel`, `namcap` and
`pacman-contrib` for `updpkgsums`):

```sh
cd aur-asif-fuse
cp ../asif-fuse/packaging/aur/PKGBUILD .
updpkgsums                         # downloads the release archive and writes its sha256
makepkg --printsrcinfo > .SRCINFO
makepkg --cleanbuild --syncdeps    # or in a clean chroot: extra-x86_64-build (devtools)
namcap PKGBUILD asif-fuse-*.pkg.tar.zst
git add PKGBUILD .SRCINFO
git commit -m "Update to VERSION"
git push
```

Then copy the checksum back into `packaging/aur/PKGBUILD` of this repository.

### Package names

The `.deb` depends on `fuse3`, `util-linux`, `mount` (Debian and Ubuntu put `losetup` and `mount`
there) and `kmod`, recommends `apfs-dkms` and suggests `apfsprogs`. The `.rpm` depends on `fuse3`,
`util-linux` and `kmod`, recommends `apfs-fuse` (only Fedora has it) and suggests `apfsprogs`
(only openSUSE has it). Neither Fedora nor openSUSE packages the kernel module. The PKGBUILD uses
the Arch names: `linux-apfs-rw-dkms` and `apfsprogs` from `extra`, `apfs-fuse-git` from the AUR.

`scripts/container-tests.sh install` fails if a distribution no longer offers a recommended or
suggested package that the script expects there. To check names by hand, in a container of the
distribution:

```sh
apt-get update && apt-cache policy apfs-dkms apfsprogs mount     # Debian, Ubuntu
dnf repoquery apfs-fuse apfsprogs; dnf search apfs               # Fedora
zypper refresh && zypper search apfs                             # openSUSE
pacman -Sy && pacman -Ss apfs                                    # Arch Linux
curl -s 'https://aur.archlinux.org/rpc/v5/search/apfs?by=name'   # AUR
```

## Repository settings

These are set by the maintainer in the GitHub settings; no workflow changes them.

- **Private vulnerability reporting:** Settings → Advanced Security → Private vulnerability
  reporting → Enable. [SECURITY.md](SECURITY.md) relies on it.
- **Branch protection for `main`** (a ruleset or a classic rule): require a pull request,
  require the status checks of `ci.yml` (`test (stable)`, `test (1.89)`, `coverage`, `audit`,
  `lint workflows and scripts`, `containers (...)` for each container, `packages`), block force
  pushes and deletion. The mutation job on pull requests is informational and must not be
  required.
- **Tags:** a ruleset that lets only the maintainer create, move or delete tags `v*`, since a tag
  starts a release.
- **Dependabot:** turn on Dependabot alerts and security updates (Settings → Advanced Security);
  the monthly version updates come from `.github/dependabot.yml`.
- **Actions:** Settings → Actions → General → Workflow permissions: "Read repository contents and
  packages permissions". The release job asks for `contents: write` itself.
- **Labels:** create the label `data-loss`, which the data loss template assigns (`bug` exists
  by default).
