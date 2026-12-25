//! Passphrases of encrypted images: from the terminal with echo off, or from standard input.
//!
//! A passphrase never comes from the command line or the environment, and it never appears in a
//! message. It is used as the exact bytes read, without Unicode normalisation, as on macOS. Every
//! buffer that holds it is zeroed when it is dropped, also when it has to grow.

use std::fs::File;
use std::io::{self, Write};
use std::os::fd::AsFd;
use std::path::Path;

use asif::encrypted::{self, EncryptionHeader, Keys};
use asif::{AnyStorage, Error, FileStorage, Image};
use rustix::termios::{self, LocalModes, OptionalActions, SpecialCodeIndex, Termios};
use zeroize::Zeroizing;

use crate::attach::open_failure;
use crate::util::Failure;

/// Longest passphrase accepted; bounds what a stray pipe can make us hold.
const MAX_LEN: usize = 1 << 20;

/// Where the passphrase comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// `/dev/tty`, with echo off.
    Terminal,
    /// Standard input up to its end, without one trailing newline (`--stdin-passphrase`).
    Stdin,
}

/// The option `--stdin-passphrase`, for every command that may need a passphrase. Add it to a
/// command with `#[command(flatten)] passphrase: PassphraseArgs` and pass
/// `passphrase.source()` on.
#[derive(clap::Args, Debug, Clone, Copy)]
pub struct PassphraseArgs {
    /// Read the passphrase of an encrypted image from standard input, up to its end and without
    /// one trailing newline, instead of asking on the terminal
    #[arg(long)]
    stdin_passphrase: bool,
}

impl PassphraseArgs {
    pub fn source(self) -> Source {
        if self.stdin_passphrase {
            Source::Stdin
        } else {
            Source::Terminal
        }
    }
}

/// Why no passphrase was read.
enum Unread {
    /// There is no terminal to ask on.
    NoTerminal,
    Failed(Failure),
}

/// How to give the passphrase when there is no terminal, after the path of the image: for an
/// image that exists, [`crate::attach::open_failure`] says that it is encrypted first.
pub const NO_TERMINAL: &str = "there is no terminal to ask for the passphrase on; give it with \
                               --stdin-passphrase";

/// Read the passphrase for the new image `target`: on the terminal twice, and both must match.
/// Empty passphrases are refused, and so are control characters typed on the terminal (see
/// [`refuse_control_characters`]). A passphrase from standard input is taken as it is.
pub fn read_new(target: &Path, source: Source) -> Result<Zeroizing<Vec<u8>>, Failure> {
    let read = |prompt| {
        read_any(source, prompt).map_err(|u| match u {
            Unread::NoTerminal => {
                Failure::at(target, format!("to be encrypted, but {NO_TERMINAL}"))
            }
            Unread::Failed(f) => f,
        })
    };
    let first = read("New passphrase: ")?;
    if source == Source::Terminal {
        refuse_control_characters(&first)?;
        let second = read("Repeat the new passphrase: ")?;
        if first != second {
            return Err(Failure::Message("the passphrases do not match".into()));
        }
    }
    Ok(first)
}

/// Refuse a typed passphrase with a control character in it. A key that is no editing key here,
/// such as a habitual Ctrl-W, would put an invisible byte into it, which nobody could type again
/// on another terminal or on the Mac.
fn refuse_control_characters(passphrase: &[u8]) -> Result<(), Failure> {
    if passphrase.iter().any(|&b| b < 0x20 || b == 0x7f) {
        return Err(Failure::Message(
            "the passphrase contains a control character, as typed with Tab, Esc or a key such \
             as Ctrl-W; type it without"
                .into(),
        ));
    }
    Ok(())
}

/// Every passphrase is read here. Before it is, this process stops dumping core for good, so
/// neither the passphrase nor the keys made from it can end up in a core file.
fn read_any(source: Source, prompt: &str) -> Result<Zeroizing<Vec<u8>>, Unread> {
    crate::serve::forbid_core_dumps().map_err(Unread::Failed)?;
    match source {
        Source::Terminal => from_terminal(prompt),
        Source::Stdin => {
            let all = read_to_end(io::stdin().as_fd()).map_err(|e| {
                Unread::Failed(Failure::Message(format!(
                    "cannot read the passphrase from standard input: {e}"
                )))
            })?;
            strip_newline(all).map_err(Unread::Failed)
        }
    }
}

/// Everything on `fd` up to its end. Read directly, not through the buffer of `io::stdin`, which
/// would keep a copy.
fn read_to_end(fd: impl AsFd) -> io::Result<Zeroizing<Vec<u8>>> {
    let mut all = Zeroizing::new(Vec::new());
    let mut chunk = Zeroizing::new([0u8; 256]);
    loop {
        let n = rustix::io::retry_on_intr(|| rustix::io::read(&fd, &mut chunk[..]))?;
        if n == 0 {
            return Ok(all);
        }
        append(&mut all, &chunk[..n])?;
    }
}

/// Append `bytes`, growing `buf` without leaving a copy behind in freed memory.
fn append(buf: &mut Zeroizing<Vec<u8>>, bytes: &[u8]) -> io::Result<()> {
    let needed = buf.len() + bytes.len();
    if needed > MAX_LEN {
        return Err(io::Error::other(format!(
            "the passphrase is longer than {MAX_LEN} bytes"
        )));
    }
    if needed > buf.capacity() {
        let mut bigger = Zeroizing::new(Vec::with_capacity(needed.max(64).next_power_of_two()));
        bigger.extend_from_slice(buf);
        *buf = bigger;
    }
    buf.extend_from_slice(bytes);
    Ok(())
}

/// The passphrase in what was read from standard input: all of it without one trailing newline.
/// A carriage return stays, it may be part of the passphrase.
fn strip_newline(mut all: Zeroizing<Vec<u8>>) -> Result<Zeroizing<Vec<u8>>, Failure> {
    if all.last() == Some(&b'\n') {
        all.pop();
    }
    if all.is_empty() {
        return Err(Failure::Message(
            "the passphrase on standard input is empty".into(),
        ));
    }
    Ok(all)
}

/// Puts the terminal settings back when dropped, on every way out of [`from_terminal`].
struct Restore<'a> {
    tty: &'a File,
    saved: Termios,
}

impl Drop for Restore<'_> {
    fn drop(&mut self) {
        // Nothing more can be done if this fails.
        let _ = termios::tcsetattr(self.tty, OptionalActions::Flush, &self.saved);
    }
}

/// Ask on `/dev/tty`, with echo off.
///
/// The line is read byte by byte with canonical mode and signal keys off, and edited here. So
/// Ctrl-C arrives as a byte, not as a signal that would end the process with echo still off: it
/// ends the reading like an interruption, after the settings are back. Other signals, sent from
/// elsewhere, keep their default effect.
fn from_terminal(prompt: &str) -> Result<Zeroizing<Vec<u8>>, Unread> {
    let mut tty = File::options()
        .read(true)
        .write(true)
        .open("/dev/tty")
        .map_err(|_| Unread::NoTerminal)?;
    let failed = |e: io::Error| {
        Unread::Failed(Failure::Message(format!(
            "cannot read the passphrase from the terminal: {e}"
        )))
    };
    let saved = termios::tcgetattr(&tty).map_err(|e| failed(e.into()))?;
    let keys = EditKeys::of(&saved);
    let mut quiet = saved.clone();
    quiet.local_modes -= LocalModes::ECHO | LocalModes::ICANON | LocalModes::ISIG;
    quiet.special_codes[SpecialCodeIndex::VMIN] = 1;
    quiet.special_codes[SpecialCodeIndex::VTIME] = 0;
    // Flush: what was typed before the prompt was shown, and echoed, does not count.
    termios::tcsetattr(&tty, OptionalActions::Flush, &quiet).map_err(|e| failed(e.into()))?;
    let restore = Restore { tty: &tty, saved };

    (&tty).write_all(prompt.as_bytes()).map_err(failed)?;
    let read = read_line(&tty, &keys);
    drop(restore);
    // The Enter that ended the line was not echoed.
    let _ = tty.write_all(b"\n");
    match read.map_err(failed)? {
        (_, End::Interrupt) => Err(Unread::Failed(Failure::Interrupted)),
        (line, End::Enter) if !line.is_empty() => Ok(line),
        // A hangup is no passphrase, whatever was typed before it.
        (_, End::Enter | End::Hangup) => Err(Unread::Failed(Failure::Message(
            "no passphrase given".into(),
        ))),
    }
}

/// Read and edit one line typed on `fd`, byte by byte.
fn read_line(fd: impl AsFd, keys: &EditKeys) -> io::Result<(Zeroizing<Vec<u8>>, End)> {
    let mut line = Zeroizing::new(Vec::new());
    loop {
        let mut byte = [0u8];
        let n = rustix::io::retry_on_intr(|| rustix::io::read(&fd, &mut byte))?;
        if n == 0 {
            return Ok((line, End::Hangup));
        }
        if let Some(end) = edit(&mut line, byte[0], keys)? {
            return Ok((line, end));
        }
    }
}

/// The editing keys of the terminal; 0 for a key that is switched off.
struct EditKeys {
    interrupt: u8,
    quit: u8,
    erase: u8,
    kill: u8,
    end_of_file: u8,
}

impl EditKeys {
    fn of(t: &Termios) -> Self {
        let code = |index| t.special_codes[index];
        EditKeys {
            interrupt: code(SpecialCodeIndex::VINTR),
            quit: code(SpecialCodeIndex::VQUIT),
            erase: code(SpecialCodeIndex::VERASE),
            kill: code(SpecialCodeIndex::VKILL),
            end_of_file: code(SpecialCodeIndex::VEOF),
        }
    }
}

/// How a line typed on the terminal ended.
#[derive(Debug, PartialEq, Eq)]
enum End {
    Enter,
    Interrupt,
    /// The terminal went away (end of file): not a finished line.
    Hangup,
}

/// Apply one typed `byte` to `line`; `Some` once the line is finished.
fn edit(line: &mut Zeroizing<Vec<u8>>, byte: u8, keys: &EditKeys) -> io::Result<Option<End>> {
    let is = |key: u8| key != 0 && byte == key;
    if is(keys.interrupt) || is(keys.quit) {
        return Ok(Some(End::Interrupt));
    }
    if byte == b'\n' || byte == b'\r' || is(keys.end_of_file) {
        return Ok(Some(End::Enter));
    }
    if is(keys.erase) || byte == 0x7f || byte == 0x08 {
        // A whole character: its continuation bytes and its first byte.
        while line.pop().is_some_and(|b| b & 0xC0 == 0x80) {}
    } else if is(keys.kill) {
        line.clear();
    } else {
        append(line, &[byte])?;
    }
    Ok(None)
}

/// Unlocks an encrypted image with a passphrase from `source`, for [`asif::open_image`], and
/// turns the errors into messages that name the image.
pub struct Unlocker<'a> {
    image: &'a Path,
    source: Source,
    /// A failure that says more than the [`Error`] given to `open_image`.
    failure: Option<Failure>,
}

impl<'a> Unlocker<'a> {
    pub fn new(image: &'a Path, source: Source) -> Self {
        Unlocker {
            image,
            source,
            failure: None,
        }
    }

    /// Read the passphrase once and unlock the image whose encryption header is `header`.
    pub fn unlock(&mut self, header: &EncryptionHeader) -> Result<Keys, Error> {
        let prompt = format!("Passphrase for {}: ", self.image.display());
        let passphrase = match read_any(self.source, &prompt) {
            Ok(p) => p,
            // `open_failure` says that the image is encrypted and how to give the passphrase.
            Err(Unread::NoTerminal) => return Err(Error::Encrypted),
            Err(Unread::Failed(f)) => {
                self.failure = Some(f);
                return Err(Error::Encrypted);
            }
        };
        let result = encrypted::unlock(header, &passphrase);
        if matches!(result, Err(Error::WrongPassphrase)) && !passphrase.is_ascii() {
            self.failure = Some(Failure::at(
                self.image,
                "wrong passphrase; passphrases are compared byte for byte, so a differently \
                 composed accented letter does not match",
            ));
        }
        result
    }

    /// The failure to report for `e`, which opening the image returned.
    pub fn failure(&mut self, e: Error) -> Failure {
        self.failure
            .take()
            .unwrap_or_else(|| open_failure(self.image, e))
    }
}

/// Open `image`, plain or encrypted; an encrypted one is unlocked with a passphrase from
/// `source`. Plain images never ask and never read standard input.
pub fn open(image: &Path, writable: bool, source: Source) -> Result<Image<AnyStorage>, Failure> {
    let mut unlocker = Unlocker::new(image, source);
    asif::open_image(image, writable, &mut |h| unlocker.unlock(h)).map_err(|e| unlocker.failure(e))
}

/// The keys of `image` if it is encrypted, unlocked with a passphrase from `source`, for a
/// server that opens the image itself. `None` for a plain image, which never asks.
///
/// Before the passphrase is read, this process stops dumping core for good (see [`read_any`]),
/// so neither the passphrase nor the keys can end up in a core file.
pub fn keys(image: &Path, source: Source) -> Result<Option<Keys>, Failure> {
    let file = File::open(image).map_err(|e| open_failure(image, Error::Io(e)))?;
    let header = match EncryptionHeader::read(&FileStorage::new(file)) {
        Ok(header) => header,
        Err(Error::NotAsif) => return Ok(None),
        Err(e) => return Err(open_failure(image, e)),
    };
    let mut unlocker = Unlocker::new(image, source);
    unlocker
        .unlock(&header)
        .map(Some)
        .map_err(|e| unlocker.failure(e))
}

/// A copy of `keys`, for [`asif::open_image`], which takes them over.
pub fn copy(keys: &Keys) -> Keys {
    Keys::from_bytes(&keys.to_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stripped(input: &[u8]) -> Result<Vec<u8>, String> {
        strip_newline(Zeroizing::new(input.to_vec()))
            .map(|p| p.to_vec())
            .map_err(|f| f.to_string())
    }

    #[test]
    fn stdin_passphrase_strips_one_newline() {
        assert_eq!(stripped(b"pw\n").unwrap(), b"pw");
        assert_eq!(stripped(b"pw\n\n").unwrap(), b"pw\n");
        assert_eq!(stripped(b"pw\r\n").unwrap(), b"pw\r");
        assert_eq!(stripped(b"pw").unwrap(), b"pw");
    }

    #[test]
    fn empty_passphrase_is_refused() {
        for input in [&b""[..], b"\n"] {
            assert_eq!(
                stripped(input).unwrap_err(),
                "the passphrase on standard input is empty"
            );
        }
    }

    #[test]
    fn stdin_is_read_to_the_end() {
        let (reader, mut writer) = std::io::pipe().unwrap();
        let data = crate::common::pseudo_random(3, 10_000);
        let expected = data.clone();
        let feeder = std::thread::spawn(move || writer.write_all(&data).unwrap());
        assert!(read_to_end(&reader).unwrap().as_slice() == expected);
        feeder.join().unwrap();
    }

    #[test]
    fn overlong_passphrases_are_refused() {
        let mut buf = Zeroizing::new(vec![0; MAX_LEN]);
        assert!(append(&mut buf, b"x").is_err());
        assert_eq!(buf.len(), MAX_LEN);
    }

    fn usual_keys() -> EditKeys {
        EditKeys {
            interrupt: 3,
            quit: 0x1c,
            erase: 0x7f,
            kill: 0x15,
            end_of_file: 4,
        }
    }

    #[test]
    fn a_hangup_does_not_submit_the_partial_line() {
        let (reader, mut writer) = std::io::pipe().unwrap();
        writer.write_all(b"partial").unwrap();
        drop(writer);
        let (_, end) = read_line(&reader, &usual_keys()).unwrap();
        assert_eq!(end, End::Hangup);

        let (reader, mut writer) = std::io::pipe().unwrap();
        writer.write_all(b"pw\nrest").unwrap();
        drop(writer);
        let (line, end) = read_line(&reader, &usual_keys()).unwrap();
        assert_eq!((line.as_slice(), end), (&b"pw"[..], End::Enter));
    }

    fn typed(bytes: &[u8]) -> (Vec<u8>, Option<End>) {
        let keys = usual_keys();
        let mut line = Zeroizing::new(Vec::new());
        for &b in bytes {
            if let Some(end) = edit(&mut line, b, &keys).unwrap() {
                return (line.to_vec(), Some(end));
            }
        }
        (line.to_vec(), None)
    }

    #[test]
    fn typing_edits_the_line_like_a_terminal() {
        assert_eq!(typed(b"pw\n"), (b"pw".to_vec(), Some(End::Enter)));
        assert_eq!(typed(b"pw\r"), (b"pw".to_vec(), Some(End::Enter)));
        assert_eq!(typed(b"pw\x04"), (b"pw".to_vec(), Some(End::Enter)));
        assert_eq!(typed(b"pX\x7fw\n"), (b"pw".to_vec(), Some(End::Enter)));
        assert_eq!(typed(b"pX\x08w\n"), (b"pw".to_vec(), Some(End::Enter)));
        assert_eq!(typed(b"\x7f\x7fpw\n"), (b"pw".to_vec(), Some(End::Enter)));
        assert_eq!(typed(b"junk\x15pw\n"), (b"pw".to_vec(), Some(End::Enter)));
        // Erasing removes a whole character, not one byte of it.
        let line = "a\u{fc}\u{20ac}".as_bytes();
        let mut keys = line.to_vec();
        keys.extend_from_slice(b"\x7f\x7fb\n");
        assert_eq!(typed(&keys), (b"ab".to_vec(), Some(End::Enter)));
        // Signal keys end the reading instead of the process.
        assert_eq!(typed(b"pw\x03"), (b"pw".to_vec(), Some(End::Interrupt)));
        assert_eq!(typed(b"pw\x1c"), (b"pw".to_vec(), Some(End::Interrupt)));
        // Other control bytes are part of the passphrase.
        assert_eq!(typed(b"a\x1ab"), (b"a\x1ab".to_vec(), None));
    }

    #[test]
    fn unreadable_images_are_io_failures_not_passphrase_requests() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.asif");
        // A directory opens, but reading it fails.
        for (image, reason) in [
            (&missing, "No such file"),
            (&dir.path().to_owned(), "directory"),
        ] {
            let e = keys(image, Source::Stdin).err().unwrap().to_string();
            assert!(e.contains(reason), "{e}");
            assert!(!e.contains("passphrase"), "{e}");
        }
        // Plain files never ask.
        let plain = dir.path().join("plain");
        std::fs::write(&plain, b"not an image").unwrap();
        assert!(keys(&plain, Source::Stdin).unwrap().is_none());
    }

    #[test]
    fn new_typed_passphrases_have_no_control_characters() {
        for ok in [&b"s3cret pass"[..], "Pr\u{fc}fung \u{20ac}~".as_bytes()] {
            assert!(refuse_control_characters(ok).is_ok(), "{ok:?}");
        }
        for bad in [
            &b"a\x17b"[..],
            b"\x00",
            b"tab\there",
            b"\x1b[A",
            b"x\x7f",
            b"\x1f",
        ] {
            let e = refuse_control_characters(bad).unwrap_err().to_string();
            assert!(e.contains("control character"), "{bad:?}: {e}");
        }
    }

    #[test]
    fn switched_off_keys_are_plain_bytes() {
        let keys = EditKeys {
            interrupt: 0,
            quit: 0,
            erase: 0,
            kill: 0,
            end_of_file: 0,
        };
        let mut line = Zeroizing::new(Vec::new());
        assert_eq!(edit(&mut line, 0, &keys).unwrap(), None);
        assert_eq!(line.as_slice(), [0]);
    }
}
