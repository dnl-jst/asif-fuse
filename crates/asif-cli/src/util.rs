//! Small helpers shared by the commands: failures, size formatting and stdout output.

use std::fmt::{self, Display};
use std::io::{self, Write};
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
