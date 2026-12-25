# How asif-fuse was built

This document describes how asif-fuse came about: which tools were used, what the AI did,
what a person did, how the work was checked, and what went wrong on the way. It is meant as
an honest account, not as an advertisement. Dates are from December 2026; the first commit is
from 2026-12-21.

## Who did what

**The AI** wrote all of the code, the tests, the scripts, the CI configuration and the
documentation, including this file. It also did the code reviews. The work ran in
[Claude Code](https://claude.com/claude-code); according to the `Co-Authored-By` lines of the
commits, the models were Claude Opus 5.5 (most commits), Claude Sonnet 5.5 and
Claude Sonnet 5.6 (a few).

**The maintainer** (one person) directed the project:

- chose the goal and the main decisions: Rust, FUSE plus a loop device, read-only by default,
  writing only behind `--experimental-write`, creating new images, an open-source license
  (GPL-3.0-or-later was proposed by the AI and approved), English only, a clear "no warranty"
  notice and this disclosure;
- approved or corrected the design, the plan and some later rulings (for example the scope of
  container tests and rewriting the unpublished history once); other rulings, such as the
  owner 99:99 for new volumes, were made by the coordinating AI session and recorded in its
  ledger;
- ran every test that needs root or `sudo` personally, with the script
  `scripts/root-tests.sh`; the AI never had root on that machine;
- checked images written on Linux on a real Mac once (macOS 27.3);
- made the logos (generated with Google Gemini);
- approved every push.

No person has written code in this repository.

## Workflow

The AI followed the "superpowers" skills for Claude Code, a set of written working rules:

1. **Brainstorming** with the maintainer about purpose, approaches and risks.
2. **A design spec**, approved by the maintainer:
   [docs/superpowers/specs/2026-12-21-asif-fuse-design.md](superpowers/specs/2026-12-21-asif-fuse-design.md).
   It marks which decisions came from the maintainer and which were proposals.
3. **A plan of 15 tasks** (Task 0 to Task 14):
   [docs/superpowers/plans/2026-12-21-asif-fuse.md](superpowers/plans/2026-12-21-asif-fuse.md).
4. **Subagent-driven development.** A coordinating AI session handed each task to a fresh
   implementer agent with a written brief and fixed rules (tests first, mutation checks of
   every validation, report the real test output). After each task, an independent reviewer
   agent, which had not seen the implementer's reasoning, reviewed the diff against the brief.
   Findings went back to the implementer in fix rounds until the review was clean. Most tasks
   needed one or two fix rounds.
5. **A final review of the whole branch** is planned before merging.

The coordinating session kept a ledger of every decision and finding. Decisions that only the
maintainer could make (root runs, pushes, scope changes, anything outside the repository) were
asked for, not taken.

## Where the format knowledge comes from

Only from the outside ("black box"): the public CC0 specification
[huven/asif-format](https://github.com/huven/asif-format), sample images that Apple's own tools
created on a Mac, and later observations on a Mac. No Apple code, no decompiled code and no
code from AGPL-licensed projects such as Dissect were used. Details:
[format-sources.md](format-sources.md).

## How the encryption format was analysed

Encrypted images were added on 2026-12-25, again from the outside only:

1. **Samples.** On a Mac, `diskutil image create blank --encrypt --stdinpassphrase` made small
   images with test passphrases (empty, with a data pattern, with APFS), and macOS converted
   them to RAW files. `diskutil image info` gave the cipher, key size and UUID.
2. **Hypothesis and spike.** The container around the ASIF file is the `encrcdsa` version 2 of
   encrypted DMG images, whose layout others have documented publicly. A throwaway script
   (Python and the `openssl` program, not part of the repository) checked what the samples
   suggested, including the one difference found: AES-192 instead of 3DES around the keys.
3. **Comparison with macOS.** The two samples the script decrypted and `asif to-raw` then
   converted were byte-identical to the RAW files of macOS.
4. **Passphrase bytes.** A second run made two images with the same non-ASCII passphrase, in
   NFC and in NFD bytes. macOS opens each only with its own form: it does not normalise.

The result is [format-encryption.md](format-encryption.md). No Apple code or files are in the
repository; the samples stay outside it, and tests that can use them are ignored by default
([testing.md](testing.md#encrypted-samples-from-macos)). The cryptography comes from the
RustCrypto crates only; no cryptographic primitive is implemented in this project.

## How it was tested

The layers, from cheapest to most realistic. What was actually run, when and with which
result is recorded in [testing.md](testing.md); this is only the overview.

- **Unit and property tests** of the library against small generated images, and a random
  test against a simple model of a disk.
- **Crash simulation:** a simulated disk records every write and sync; tests cut write
  sequences at every point and check that every possible state after a crash opens and loses
  nothing that was saved.
- **FUSE without root:** the real server and `asif attach`, also killed, with a full disk, and
  in user namespaces where programs like `losetup` are replaced by stand-ins.
- **Root tests** (`scripts/root-tests.sh`), run by the maintainer: real loop devices and the
  real Linux APFS driver, reading and writing, killed processes, a full disk. Three runs, the
  last with 24 of 24 tests passed.
- **A real Mac**, once, by the maintainer: macOS read, verified and wrote to five images
  made or written on Linux and converted three of them to raw images, and asif-fuse checked
  them afterwards.
- **Differential tests** against an independent Python reader of the format (kept outside the
  repository).
- **Fuzzing** of opening and reading, and of sequences of writes and failures (10 minutes per
  target, no findings).
- **Mutation testing** with `cargo mutants`, of the library and of the command-line modules
  that can be judged without root: every surviving mutant there was either answered with a new
  test or explained as indistinguishable. The server, FUSE and mount code (`attach.rs`,
  `serve.rs`, `fs.rs`, `mount.rs`, `mounts.rs`, `volume.rs`, `system.rs`, about 740 mutants)
  was not mutation-tested.
- **Coverage** with `cargo llvm-cov` (96.3% of lines without root), with a reason for each of
  the 32 lines of the library that `cargo llvm-cov --show-missing-lines` names as not run (its
  summary counts 51; the difference was not investigated).

Not done yet: an automated round trip on macOS in CI (Task 12), tests on other distributions
in containers (Task 14), mutation testing of the server, FUSE and mount code, reading what the
Mac wrote back through APFS on Linux, and human code review.

## Problems that reviews and tests found

A selection of real problems, to show what the checks were good for:

- **The Linux APFS driver never sends a flush** to its disk, not for `fsync`, `sync` or
  `umount`. Reading the driver's source showed this. A killed server could therefore have left
  a new APFS superblock whose data was not saved. The server now recognises superblock writes
  and saves before and after each of them.
- **A stale entry in the inactive directory copy** of an image cut short could later have been
  handed out as a data chunk, after which the image would have been refused for writing. Found
  by the reviewer of the write path; such entries are now neutralised before the first save
  that allocates.
- **The first directory copy of a new image** was written empty. Only the empty images that
  Apple's tools created during the Mac check showed that Apple writes one entry there. Fixed,
  and new images are now compared byte by byte with Apple's.
- **`asif from-raw --force` could destroy its own source** if the source was moved to the target
  name during the copy. Found in review; the source is now checked again before the exchange.
- **`mkfs.apfs` stored the calling user's ids** as the owner of the first two directories of a
  new volume. Found by comparing volumes made by different users; `asif create` now sets them
  to 99:99.
- A test that hung now and then under load turned out to be **a bug in the program**, not in
  the test: `attach` could wait for a server that had stopped.
- Several reviews found **tests that passed for the wrong reason**; they were rewritten and
  proven by making the code wrong on purpose.
- **The first CI run on GitHub** failed in three tests: Ubuntu restricts user namespaces, and
  its `/bin/sh` (dash) cannot redirect descriptors above 9. It also showed that tests which
  need user namespaces could be skipped there without failing the run. CI now allows user
  namespaces and treats such a skip as a failure.

## What went wrong in the process

- The machine **ran out of memory** during mutation testing: the scratch directory, a memory
  file system, held 2.1 GB of build output, and the session hung. Later a mutation run was killed
  as a whole when one mutant used too much memory. The runs were restarted with memory limits.
- A fuzz input looked like it had taken **two hours**. It had not: the laptop had been
  suspended for exactly that time, as the system journal showed. The input runs in about 0.2 s.
- During a mutation check, a deliberately broken test build left **a hanging FUSE mount that
  blocked the maintainer's shell**. Since then mutation checks run only on scratch copies, with
  time limits and a check that nothing is left mounted.
- An agent tried to run the root tests in a **virtual machine**; the safety checks of Claude
  Code denied it, and it was not worked around. Root tests stay with the maintainer.
- One implementer **wrote code before tests**, against the rules; that could not be undone and
  was compensated by mutation checks.
- One test **failed once without an explanation**; the reviewer reproduced two causes in the
  environment but no race in the program. The actual cause is unknown.
- The early design and plan were written in German. The maintainer then asked for English
  everywhere; the unpublished history was rewritten once, with approval, so that no German
  text was ever pushed.
- The repository was made public **before** it had a README, a no-warranty notice or this
  disclosure; they were written right afterwards.

## Limits of this process

- AI reviewing AI shares blind spots. Independent reviewer agents help, but they are not a
  human expert reading the code.
- Everything that needs root was run on one computer, with one kernel and one version of the
  APFS driver.
- The Mac check was done once, on one macOS version, with five images.
- The knowledge of the format comes from observation. Apple can change the format, and cases
  that no sample shows (for example other kinds of keys in encrypted images, other chunk sizes,
  images after a crash on macOS) may be handled wrongly or refused.

If you find a problem, please open an issue; see [CONTRIBUTING.md](../CONTRIBUTING.md).
