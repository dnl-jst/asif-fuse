//! Everything outside this process that the commands work with: external programs, the kernel's
//! view of devices and mounts, the server and the recorded state. [`crate::mount`] only uses the
//! [`System`] trait, so its sequence of steps can be tested without root.

use std::ffi::{OsStr, OsString};
use std::fs::{File, OpenOptions};
use std::io::{self, ErrorKind, Read};
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use asif::encrypted::Keys;
use rustix::fs::{OFlags, major, minor};
use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};

use crate::attach;
use crate::fs::Access;
use crate::mounts::{self, MountEntry, MountIdentity};
use crate::serve;
use crate::state::{self, Process, Session, StateDir, start_time};
use crate::util::{Failure, Result, print_error, tell_if_long};

/// Where external programs are looked up. We run as root, so the caller has no say in it.
const PROGRAM_DIRS: &str = "/usr/sbin:/usr/bin:/sbin:/bin";

/// How long to wait for the output of a program that has ended. Only programs that leave a
/// background process with our pipes behind need it.
const OUTPUT_GRACE: Duration = Duration::from_secs(1);

/// What an external program has done.
#[derive(Debug, Clone, Default)]
pub struct Output {
    pub success: bool,
    /// Like `exit status: 32`.
    pub status: String,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// A block device that is kept open.
pub trait Held {
    /// Write back what the kernel holds for the device, have the device save it, and report every
    /// failure to write since it was opened.
    fn sync(&self) -> io::Result<()>;
}

impl Held for File {
    fn sync(&self) -> io::Result<()> {
        self.sync_all()
    }
}

pub trait System {
    /// Whether the external program `name` is installed.
    fn has_program(&self, name: &str) -> bool;
    /// Run an external program to its end, but at most for `limit`. Fails with `NotFound` if it
    /// is not installed.
    fn run(&self, name: &str, args: &[OsString], limit: Duration) -> io::Result<Output>;

    /// Read a file in /sys or /proc.
    fn read(&self, path: &Path) -> io::Result<Vec<u8>>;
    /// The names in a directory in /sys.
    fn list(&self, path: &Path) -> io::Result<Vec<OsString>>;
    /// Number (`major:minor`) of the block device `path`; `None` if there is no such device.
    fn block_device(&self, path: &Path) -> Option<String>;
    /// Keep the loop device or partition `path` open until the result is dropped. As long as it
    /// is open, the kernel does not give it to another file.
    fn hold(&self, path: &Path) -> io::Result<Box<dyn Held>>;

    /// The mount table, oldest mounts first.
    fn mounts(&self) -> io::Result<Vec<MountEntry>>;
    /// Write back all changes that the file system of exactly `mount` still holds in memory.
    fn sync(&self, mount: &MountEntry) -> io::Result<()>;
    /// Do `work`, which saves changes to `image`, and tell the user if it takes long.
    fn explain_saving<T>(&self, image: &Path, work: impl FnOnce() -> T) -> T;
    /// Unmount exactly `mount` unless it is in use. The error is a reason for the user.
    fn unmount(&self, mount: &MountEntry) -> std::result::Result<(), String>;

    fn create_dir(&self, path: &Path) -> Result<()>;
    fn remove_dir(&self, path: &Path) -> Result<()>;
    fn save(&self, s: &Session) -> Result<()>;
    fn forget(&self, s: &Session) -> Result<()>;

    /// Start a server that shows `image` at `dir`, encrypted with `keys` if given; returns once
    /// the content is accessible.
    fn start_server(
        &self,
        image: &Path,
        dir: &Path,
        writable: bool,
        keys: Option<&Keys>,
    ) -> Result<Process>;
    fn is_server_running(&self, s: &Session) -> Result<bool>;
    /// See [`attach::end_server`].
    fn end_server(&self, s: &Session, note: &dyn Fn(&str)) -> Result<Result<()>>;

    /// Whether the user wants the command to stop.
    fn is_interrupted(&self) -> bool;
    /// Time since some fixed moment.
    fn now(&self) -> Duration;
    fn sleep(&self, time: Duration);
}

/// The real system.
pub struct Host {
    interrupted: Arc<AtomicBool>,
    begin: Instant,
}

impl Host {
    pub fn new() -> Self {
        Host {
            interrupted: Arc::default(),
            begin: Instant::now(),
        }
    }

    /// From now on signals no longer end the process, but show up in
    /// [`is_interrupted`](System::is_interrupted).
    pub fn catch_signals(&self) -> Result<()> {
        for signal in [SIGINT, SIGTERM, SIGHUP] {
            signal_hook::flag::register(signal, self.interrupted.clone())
                .map_err(|e| Failure::Message(format!("cannot install signal handlers: {e}")))?;
        }
        Ok(())
    }
}

impl System for Host {
    fn has_program(&self, name: &str) -> bool {
        find_program(name).is_some()
    }

    fn run(&self, name: &str, args: &[OsString], limit: Duration) -> io::Result<Output> {
        let path = find_program(name).ok_or(ErrorKind::NotFound)?;
        run_program(&path, args, limit, &|| false)
    }

    fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
        std::fs::read(path)
    }

    fn list(&self, path: &Path) -> io::Result<Vec<OsString>> {
        std::fs::read_dir(path)?
            .map(|entry| Ok(entry?.file_name()))
            .collect()
    }

    fn block_device(&self, path: &Path) -> Option<String> {
        let meta = std::fs::metadata(path).ok()?;
        let number = meta.rdev();
        meta.file_type()
            .is_block_device()
            .then(|| format!("{}:{}", major(number), minor(number)))
    }

    fn hold(&self, path: &Path) -> io::Result<Box<dyn Held>> {
        let flags = OFlags::NONBLOCK.bits().cast_signed();
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(flags)
            .open(path)?;
        Ok(Box::new(file))
    }

    fn mounts(&self) -> io::Result<Vec<MountEntry>> {
        mounts::all()
    }

    fn sync(&self, mount: &MountEntry) -> io::Result<()> {
        match MountIdentity::at(&mount.point)? {
            Some(found) if found.entry().is_same(mount) => found.sync(),
            _ => Err(io::Error::other("the mount is no longer visible here")),
        }
    }

    fn explain_saving<T>(&self, image: &Path, work: impl FnOnce() -> T) -> T {
        let tell = || {
            print_error(&format!(
                "{}: still saving the last changes, which can take a while on a slow disk",
                image.display()
            ));
        };
        tell_if_long(serve::LONG_SAVE, tell, work)
    }

    fn unmount(&self, mount: &MountEntry) -> std::result::Result<(), String> {
        match MountIdentity::at(&mount.point) {
            Ok(Some(found)) if found.entry() == mount => found.unmount(),
            Ok(_) => Err("cannot unmount: the mount is no longer visible here".into()),
            Err(e) => Err(format!("cannot unmount: {e}")),
        }
    }

    fn create_dir(&self, path: &Path) -> Result<()> {
        StateDir::open_default()?.create_private_dir(path)
    }

    fn remove_dir(&self, path: &Path) -> Result<()> {
        StateDir::open_default()?.remove_private_dir(path)
    }

    fn save(&self, s: &Session) -> Result<()> {
        state::save(s)
    }

    fn forget(&self, s: &Session) -> Result<()> {
        state::remove(s)
    }

    fn start_server(
        &self,
        image: &Path,
        dir: &Path,
        writable: bool,
        keys: Option<&Keys>,
    ) -> Result<Process> {
        let access = if writable {
            Access::FileSystem
        } else {
            Access::ReadOnly
        };
        let pid = serve::start(image, dir, access, keys)?;
        let start_time = start_time(pid)
            .map_err(|e| Failure::Message(format!("cannot identify the server: {e}")))?;
        Ok(Process { pid, start_time })
    }

    fn is_server_running(&self, s: &Session) -> Result<bool> {
        serve::is_running(s)
    }

    fn end_server(&self, s: &Session, note: &dyn Fn(&str)) -> Result<Result<()>> {
        attach::end_server(s, note)
    }

    fn is_interrupted(&self) -> bool {
        self.interrupted.load(Ordering::Relaxed)
    }

    fn now(&self) -> Duration {
        self.begin.elapsed()
    }

    fn sleep(&self, time: Duration) {
        std::thread::sleep(time);
    }
}

fn find_program(name: &str) -> Option<PathBuf> {
    PROGRAM_DIRS
        .split(':')
        .map(|dir| Path::new(dir).join(name))
        .find(|p| {
            std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
}

/// Run a program to its end, but at most for `limit` and until `stop` returns true.
fn run_program(
    path: &Path,
    args: &[OsString],
    limit: Duration,
    stop: &dyn Fn() -> bool,
) -> io::Result<Output> {
    let mut child = Command::new(path)
        .args(args)
        // Root's programs must not follow settings of the calling user.
        .env_clear()
        .env("PATH", PROGRAM_DIRS)
        // The messages end up between our own ones.
        .env("LC_ALL", "C")
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stdout = collect(child.stdout.take());
    let stderr = collect(child.stderr.take());
    let deadline = Instant::now() + limit;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        let stopped = stop();
        if stopped || Instant::now() >= deadline {
            let _ = child.kill();
            // It only ends once the kernel lets go of it, so nobody waits for that here.
            std::thread::spawn(move || child.wait());
            return Err(if stopped {
                io::Error::new(ErrorKind::Interrupted, "was stopped")
            } else {
                let reason = format!("did not finish within {limit:?}");
                io::Error::new(ErrorKind::TimedOut, reason)
            });
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    let text = |output: Receiver<Vec<u8>>| output.recv_timeout(OUTPUT_GRACE).unwrap_or_default();
    Ok(Output {
        success: status.success(),
        status: status.to_string(),
        stdout: text(stdout),
        stderr: text(stderr),
    })
}

/// Read a pipe to its end in the background, so that the program never waits for us.
fn collect(pipe: Option<impl Read + Send + 'static>) -> Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut text = vec![];
        if let Some(mut pipe) = pipe {
            let _ = pipe.read_to_end(&mut text);
        }
        let _ = tx.send(text);
    });
    rx
}

/// Run a program with its arguments; anything but success is a failure with its messages.
pub fn run<S: AsRef<OsStr>>(sys: &impl System, command: &[S], limit: Duration) -> Result<Output> {
    let (name, args) = split(command);
    judge(&name, sys.run(&name, &args, limit))
}

/// Like [`run`], but the program is killed as soon as `stop` returns true.
pub fn run_until<S: AsRef<OsStr>>(
    command: &[S],
    limit: Duration,
    stop: &dyn Fn() -> bool,
) -> Result<Output> {
    let (name, args) = split(command);
    let path = find_program(&name).ok_or_else(|| ErrorKind::NotFound.into());
    judge(
        &name,
        path.and_then(|path| run_program(&path, &args, limit, stop)),
    )
}

fn split<S: AsRef<OsStr>>(command: &[S]) -> (String, Vec<OsString>) {
    let args = command[1..].iter().map(|a| a.as_ref().to_owned());
    (
        command[0].as_ref().to_string_lossy().into_owned(),
        args.collect(),
    )
}

fn judge(name: &str, result: io::Result<Output>) -> Result<Output> {
    let output = result.map_err(|e| {
        Failure::Message(match e.kind() {
            ErrorKind::NotFound => not_installed(name),
            _ => format!("`{name}` failed: {e}"),
        })
    })?;
    if output.success {
        return Ok(output);
    }
    let text = [&output.stderr[..], &output.stdout[..]].map(|t| {
        let text = String::from_utf8_lossy(t);
        text.trim().to_owned()
    });
    let text: Vec<String> = text.into_iter().filter(|t| !t.is_empty()).collect();
    let text = if text.is_empty() {
        "no message".into()
    } else {
        text.join("\n")
    };
    let status = output.status;
    Err(Failure::Message(format!(
        "`{name}` failed ({status}): {text}"
    )))
}

/// Fail like [`run`] if the program `name` is not installed, before anything depends on it.
pub fn require_program(sys: &impl System, name: &str) -> Result<()> {
    if sys.has_program(name) {
        return Ok(());
    }
    Err(Failure::Message(not_installed(name)))
}

fn not_installed(name: &str) -> String {
    let package = package(name);
    format!("`{name}` is not installed; it is part of {package}")
}

/// The package that usually contains the program `name`.
fn package(name: &str) -> &str {
    match name {
        "modprobe" => "kmod",
        "apfs-fuse" => "apfs-fuse",
        "mkfs.apfs" => "apfsprogs",
        _ => "util-linux",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LONG: Duration = Duration::from_secs(20);

    fn sh(script: &str, limit: Duration) -> io::Result<Output> {
        Host::new().run("sh", &["-c".into(), script.into()], limit)
    }

    #[test]
    fn programs_get_a_clean_environment_and_their_output_is_captured() {
        let o = sh("echo out; echo err >&2; exit 3", LONG).unwrap();
        assert!(!o.success);
        assert_eq!(o.status, "exit status: 3");
        assert_eq!(
            (&o.stdout[..], &o.stderr[..]),
            (&b"out\n"[..], &b"err\n"[..])
        );

        assert!(std::env::var_os("CARGO_MANIFEST_DIR").is_some());
        let o = sh("pwd; cat; env", LONG).unwrap();
        assert!(o.success);
        let text = String::from_utf8(o.stdout).unwrap();
        // Some shells set these on their own.
        let own = |l: &&str| {
            !["PWD=", "SHLVL=", "_=", "OLDPWD="]
                .iter()
                .any(|p| l.starts_with(p))
        };
        let mut lines: Vec<&str> = text.lines().filter(own).collect();
        lines.sort();
        let path = "PATH=/usr/sbin:/usr/bin:/sbin:/bin";
        assert_eq!(lines, ["/", "LC_ALL=C", path]);
    }

    #[test]
    fn arguments_are_not_interpreted() {
        let args = ["%s|", "$HOME `id`", "a b"].map(OsString::from);
        let o = Host::new().run("printf", &args, LONG).unwrap();
        assert_eq!(o.stdout, b"$HOME `id`|a b|");
    }

    #[test]
    fn missing_programs_are_told_apart() {
        let host = Host::new();
        assert!(host.has_program("sh"));
        // A path would escape the fixed directories.
        for name in ["asif-no-such-program", "", "."] {
            assert!(!host.has_program(name), "{name}");
            let e = host.run(name, &[], LONG).unwrap_err();
            assert_eq!(e.kind(), ErrorKind::NotFound, "{name}");
        }
    }

    #[test]
    fn a_program_that_hangs_is_ended() {
        let begin = Instant::now();
        let e = sh("exec sleep 600", Duration::from_millis(200)).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::TimedOut);
        assert!(e.to_string().contains("did not finish within 200ms"), "{e}");
        assert!(begin.elapsed() < LONG);
    }

    #[test]
    fn a_program_ends_when_it_is_no_longer_wanted() {
        let begin = Instant::now();
        let stop = || begin.elapsed() > Duration::from_millis(100);
        let e = run_until(&["sleep", "600"], LONG, &stop).unwrap_err();
        assert_eq!(e.to_string(), "`sleep` failed: was stopped");
        assert!(begin.elapsed() < LONG);
        assert!(run_until(&["true"], LONG, &|| false).unwrap().success);
        let e = run_until(&["asif-no-such-program"], LONG, &|| false);
        assert!(e.unwrap_err().to_string().contains("is not installed"));
    }

    #[test]
    fn a_background_process_with_our_pipes_does_not_block() {
        let begin = Instant::now();
        let o = sh("sleep 10 & exit 0", LONG).unwrap();
        assert!(o.success);
        assert!(begin.elapsed() < Duration::from_secs(9));
    }

    #[test]
    fn large_output_does_not_block_the_program() {
        let o = sh(
            "head -c 1000000 /dev/zero; head -c 1000000 /dev/zero >&2",
            LONG,
        )
        .unwrap();
        assert_eq!((o.stdout.len(), o.stderr.len()), (1_000_000, 1_000_000));
    }

    #[test]
    fn only_block_devices_have_a_block_device_number() {
        let host = Host::new();
        for path in ["/dev/null", "/", "/does/not/exist"] {
            assert_eq!(host.block_device(Path::new(path)), None, "{path}");
        }
        for name in host.list(Path::new("/sys/block")).unwrap() {
            let node = Path::new("/dev").join(&name);
            if node.exists() {
                let sys = Path::new("/sys/block").join(&name).join("dev");
                let sys = String::from_utf8(host.read(&sys).unwrap()).unwrap();
                assert_eq!(host.block_device(&node).unwrap(), sys.trim_end());
            }
        }
    }

    #[test]
    fn an_outdated_table_entry_is_not_unmounted() {
        let host = Host::new();
        let gone = mounts::parse(b"1 1 0:1 / /proc rw - proc proc rw\n").remove(0);
        let e = host.unmount(&gone).unwrap_err();
        assert!(e.contains("no longer visible"), "{e}");
        let e = host.sync(&gone).unwrap_err().to_string();
        assert!(e.contains("no longer visible"), "{e}");
        assert!(Path::new("/proc/self").exists());
    }
}
