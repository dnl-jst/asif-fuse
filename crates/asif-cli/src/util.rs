//! Small helpers shared by the commands: failures, size formatting and stdout output.

use std::fmt::{self, Display};
use std::io::{self, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

/// Why a command did not succeed.
#[derive(Debug)]
pub enum Failure {
    /// A message for the user; printed as `asif: <message>`.
    Message(String),
    /// No attached image is recorded for this directory.
    NoSession(PathBuf),
    /// Standard output was closed by the reader; exit quietly.
    BrokenPipe,
    /// The user pressed Ctrl-C where it arrives as a key, not as a signal: at the passphrase
    /// prompt. Ends like a shell reports SIGINT.
    Interrupted,
}

/// Result of the operations behind the commands.
pub type Result<T> = std::result::Result<T, Failure>;

impl Failure {
    /// A failure that concerns `path`: `<path>: <reason>`.
    pub fn at(path: &Path, reason: impl Display) -> Self {
        Failure::Message(format!("{}: {reason}", path.display()))
    }
}

impl Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Failure::Message(m) => f.write_str(m),
            Failure::NoSession(p) => write!(f, "{}: nothing is attached here", p.display()),
            Failure::BrokenPipe => f.write_str("standard output closed"),
            Failure::Interrupted => f.write_str("interrupted"),
        }
    }
}

/// Write `text` to standard output without ever panicking.
pub fn emit(text: impl AsRef<[u8]>) -> Result<()> {
    let mut out = io::stdout().lock();
    out.write_all(text.as_ref())
        .and_then(|()| out.flush())
        .map_err(|e| match e.kind() {
            io::ErrorKind::BrokenPipe => Failure::BrokenPipe,
            _ => Failure::Message(format!("cannot write to standard output: {e}")),
        })
}

/// The parts of `data` that consist of blocks with anything but zeros, as large as possible. The
/// last block may be shorter.
pub fn nonzero_runs(data: &[u8], block: usize) -> impl Iterator<Item = Range<usize>> {
    let is_zero = |range: &Range<usize>| data[range.clone()].iter().all(|&b| b == 0);
    let mut blocks = (0..data.len())
        .step_by(block)
        .map(move |start| start..data.len().min(start + block));
    std::iter::from_fn(move || {
        let first = blocks.find(|b| !is_zero(b))?;
        let last = blocks.by_ref().take_while(|b| !is_zero(b)).last();
        Some(first.start..last.map_or(first.end, |b| b.end))
    })
}

/// A random UUID (version 4) from the kernel, in the usual order of the digits.
pub fn random_uuid() -> Result<[u8; 16]> {
    use rustix::rand::{GetRandomFlags, getrandom};
    let mut id = [0; 16];
    // So few bytes are always delivered at once, if at all.
    let n = getrandom(&mut id, GetRandomFlags::empty())
        .map_err(|e| Failure::Message(format!("cannot get random numbers: {e}")))?;
    if n != id.len() {
        return Err(Failure::Message("got too few random numbers".into()));
    }
    id[6] = id[6] & 0x0F | 0x40;
    id[8] = id[8] & 0x3F | 0x80;
    Ok(id)
}

/// Report `message` on standard error as `asif: <message>`; a closed stderr is ignored
/// (`eprintln!` would panic).
pub fn print_error(message: &str) {
    let _ = writeln!(io::stderr(), "asif: {message}");
}

/// Do `work`, and `tell` the user from another thread if it takes longer than `limit`.
pub fn tell_if_long<T>(limit: Duration, tell: impl FnOnce() + Send, work: impl FnOnce() -> T) -> T {
    std::thread::scope(|scope| {
        let (done, wait) = mpsc::channel::<()>();
        // Without a thread there is no message, but the work is done all the same.
        let _ = std::thread::Builder::new().spawn_scoped(scope, move || {
            if wait.recv_timeout(limit) == Err(RecvTimeoutError::Timeout) {
                tell();
            }
        });
        let result = work();
        drop(done);
        result
    })
}

/// `1536` -> `1.5 KiB`; plain bytes below 1 KiB.
pub fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["KiB", "MiB", "GiB", "TiB", "PiB", "EiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64 / 1024.0;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

/// `8-4-4-4-12` lowercase hex form of a 16-byte identifier.
pub fn format_uuid(b: &[u8; 16]) -> String {
    let hex: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_work_is_explained_while_it_lasts_and_short_work_never() {
        let (tell, told) = std::sync::mpsc::channel();
        // Only ends because of the message.
        let work = || told.recv_timeout(Duration::from_secs(10)).is_ok();
        let tell_now = || tell.send(()).unwrap();
        assert!(tell_if_long(Duration::from_millis(20), tell_now, work));

        let begin = std::time::Instant::now();
        let never = || panic!("told although the work was short");
        assert_eq!(tell_if_long(Duration::from_secs(10), never, || 7), 7);
        assert!(
            begin.elapsed() < Duration::from_secs(5),
            "waited for the limit"
        );
    }

    #[test]
    fn runs_cover_everything_but_zero_blocks() {
        let runs = |data: &[u8]| {
            let runs = nonzero_runs(data, 4).map(|r| (r.start, r.end));
            runs.collect::<Vec<_>>()
        };
        assert_eq!(runs(&[]), []);
        assert_eq!(runs(&[0; 10]), []);
        assert_eq!(runs(&[1; 10]), [(0, 10)]);
        // A single byte counts for its block, also in a shorter last one.
        let data = [
            0, 0, 0, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 1,
        ];
        assert_eq!(runs(&data), [(0, 8), (12, 16), (20, 22)]);
    }

    #[test]
    fn random_identifiers_have_version_4() {
        let ids: Vec<_> = (0..100).map(|_| random_uuid().unwrap()).collect();
        for (n, id) in ids.iter().enumerate() {
            assert_eq!((id[6] >> 4, id[8] >> 6), (4, 2), "{id:?}");
            assert!(!ids[..n].contains(id));
        }
    }

    #[test]
    fn human_size_uses_binary_units() {
        assert_eq!(human_size(0), "0 B");
        assert_eq!(human_size(1023), "1023 B");
        assert_eq!(human_size(1024), "1.0 KiB");
        assert_eq!(human_size(1536), "1.5 KiB");
        assert_eq!(human_size(256 * 1024), "256.0 KiB");
        assert_eq!(human_size(1 << 20), "1.0 MiB");
        assert_eq!(human_size(5 << 30), "5.0 GiB");
        assert_eq!(human_size(1 << 40), "1.0 TiB");
        assert_eq!(human_size(u64::MAX), "16.0 EiB");
    }

    #[test]
    fn uuid_is_grouped() {
        let b: [u8; 16] = core::array::from_fn(|i| i as u8 * 0x11);
        assert_eq!(format_uuid(&b), "00112233-4455-6677-8899-aabbccddeeff");
    }

    #[test]
    fn failure_at_names_the_path() {
        let f = Failure::at(Path::new("dir/naïve café.asif"), "broken");
        assert_eq!(f.to_string(), "dir/naïve café.asif: broken");
    }
}
