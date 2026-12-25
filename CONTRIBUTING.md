# Contributing

Thank you for looking at asif-fuse.

## Please know this first: it was built with AI

The implementation, the tests and the documentation of asif-fuse were written entirely by AI
(Claude, through Claude Code) under the direction of the maintainer. The code reviews during
development were done by AI as well. What a person checked, or what ran on real hardware, is
listed in the README under [Built with AI](README.md#built-with-ai) and in detail in
[docs/testing.md](docs/testing.md); [docs/development-process.md](docs/development-process.md)
describes how the work was done.

That makes **human review especially welcome**. Reading the code critically, in particular
the write path (`crates/asif/src/write.rs`, `crates/asif/src/write/flush.rs`), the server
(`crates/asif-cli/src/serve.rs`, `crates/asif-cli/src/fs.rs`) and everything that runs as root
(`crates/asif-cli/src/mount.rs`, `crates/asif-cli/src/system.rs`), is one of the most useful
contributions. An issue that says "I read X and Y looks wrong" is valuable even without a fix.

## Reports

- **Bugs:** the command, its full output, `asif --version`, your distribution, kernel and,
  for `mount`, the APFS driver and its version. Never attach images with private data.
- **Images that asif-fuse refuses or reads wrongly:** the output of `asif info` and
  `asif check`, and how the image was made (macOS version, `diskutil` command).
- **Results on a Mac:** following [docs/macos-verification.md](docs/macos-verification.md)
  on another macOS version or another kind of image is very helpful, whether it passes or not.

## Code

- Everything in English: code, comments, tests, messages, documentation, commit messages.
- Tests first. Every bug gets a test that shows it before it is fixed. A test that cannot run
  reports itself with `skipped: <reason>` on standard error and never counts as passed.
- No `unsafe` (`#![forbid(unsafe_code)]`). Values read from an image go through checked
  arithmetic; image content must never cause a panic. Read errors are errors, never zeros.
- Before a pull request:

  ```sh
  cargo fmt --all --check
  cargo clippy --workspace --all-targets --locked -- -D warnings
  cargo test --workspace --locked
  ```

  If you change anything that needs root (`mount`, `unmount`, loop devices), say whether you
  ran `sudo scripts/root-tests.sh LOG` and paste its last line. Read the script before you run
  it as root.
- Format knowledge must come from outside observation or public documents, never from Apple's
  code or from code under an incompatible license; see
  [docs/format-sources.md](docs/format-sources.md). Say where new findings come from.
- Never add Apple's images or images with real data to the repository.
- Contributions are licensed under GPL-3.0-or-later, like the project.

Contributions written with the help of AI are welcome too. Please say so in the pull request,
and say what you checked yourself.
