//! The mount table, and removing FUSE mounts from it.

use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec};
use rustix::fs::{AtFlags, CWD, OFlags, StatxFlags};
use rustix::io::Errno;
use rustix::mount::UnmountFlags;

use crate::util::emit;

/// File system type of our mounts in the mount table: `fuse.` plus the subtype.
const FSTYPE: &[u8] = b"fuse.asif";

/// How long [`unmount`] keeps trying.
const BUSY_GRACE: Duration = Duration::from_millis(500);

/// How long [`is_dead`] waits for an answer.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(2);

/// The hidden command that runs [`probe`].
pub const PROBE_COMMAND: &str = "__probe";

/// Exit code of a [`probe`] that could not ask for a save; the reason is on its standard output.
/// Error numbers are smaller: Linux has none above 133.
const NOT_ASKED: u8 = 255;

/// What became of the request to save the changes to a file.
#[derive(Debug, PartialEq, Eq)]
pub enum SaveAnswer {
    Saved,
    /// The error number of the save itself.
    Failed(i32),
    /// The server did not get the request, so this says nothing about the changes.
    NotAsked(String),
    /// The caller did not want to wait any longer.
    NoAnswer,
}

/// One line of the mount table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountEntry {
    /// Mount ID; the kernel reuses it after the mount is gone.
    id: String,
    /// `major:minor`; unique among the existing mounts of different file systems.
    pub device: String,
    /// The directory that the file system is mounted on.
    pub point: PathBuf,
    fstype: Vec<u8>,
    /// What is mounted, as the file system or whoever mounted it calls it.
    pub source: PathBuf,
    /// Options of the file system, as opposed to those of the mount.
    options: Vec<u8>,
}

impl MountEntry {
    /// Whether an `asif` server made this mount.
    pub fn is_ours(&self) -> bool {
        self.fstype == FSTYPE
    }

    /// Whether `other` is the same mount, although its options may have changed.
    pub fn is_same(&self, other: &MountEntry) -> bool {
        (&self.id, &self.device, &self.point) == (&other.id, &other.device, &other.point)
    }

    /// Whether the file system can be written now. A driver can end that on its own.
    pub fn is_writable(&self) -> bool {
        self.options.split(|&b| b == b',').next() == Some(b"rw")
    }

    /// The ID of the user who has mounted it, if it is a FUSE file system.
    pub fn user_id(&self) -> Option<u32> {
        let mut options = self.options.split(|&b| b == b',');
        let id = options.find_map(|o| o.strip_prefix(b"user_id="))?;
        str::from_utf8(id).ok()?.parse().ok()
    }

    /// For simulated drivers.
    #[cfg(test)]
    pub fn set_options(&mut self, options: &str) {
        self.options = options.into();
    }

    /// Whether it is a FUSE file system. Those have no device number of their own origin; only
    /// `source` tells where the content comes from.
    pub fn is_fuse(&self) -> bool {
        self.fstype == b"fuse" || self.fstype.starts_with(b"fuse.")
    }

    /// Whether it is a FUSE file system that root has mounted. Every user can mount one and call
    /// its source whatever they like, but the kernel tells who it was.
    pub fn is_fuse_of_root(&self) -> bool {
        self.is_fuse() && self.user_id() == Some(0)
    }
}

/// Parse the format of `/proc/self/mountinfo` (see proc_pid_mountinfo(5)). Lines that do not
/// follow it are skipped.
pub fn parse(table: &[u8]) -> Vec<MountEntry> {
    table
        .split(|&b| b == b'\n')
        .filter_map(parse_line)
        .collect()
}

fn parse_line(line: &[u8]) -> Option<MountEntry> {
    let mut fields = line.split(|&b| b == b' ');
    let id = fields.next()?;
    let device = fields.nth(1)?;
    let point = fields.nth(1)?;
    // Mount options and any number of optional fields end with a single dash.
    fields.find(|f| *f == b"-")?;
    Some(MountEntry {
        id: String::from_utf8(id.to_vec()).ok()?,
        device: String::from_utf8(device.to_vec()).ok()?,
        point: OsString::from_vec(unescape(point)).into(),
        fstype: fields.next()?.to_vec(),
        source: OsString::from_vec(unescape(fields.next()?)).into(),
        options: fields.next().unwrap_or_default().to_vec(),
    })
}

/// Undo the kernel's `\ooo` escapes for space, tab, newline and backslash.
fn unescape(field: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(field.len());
    let mut rest = field;
    while let Some((&first, tail)) = rest.split_first() {
        let code = match (first, tail.first_chunk::<3>()) {
            (b'\\', Some([a @ b'0'..=b'3', b @ b'0'..=b'7', c @ b'0'..=b'7'])) => {
                Some((a - b'0') * 64 + (b - b'0') * 8 + (c - b'0'))
            }
            _ => None,
        };
        out.push(code.unwrap_or(first));
        rest = if code.is_some() { &tail[3..] } else { tail };
    }
    out
}

/// The mount table, oldest mounts first.
pub fn all() -> io::Result<Vec<MountEntry>> {
    Ok(parse(&std::fs::read("/proc/self/mountinfo")?))
}

/// All mounts on exactly `target` (a canonical path), the visible one last.
pub fn at(target: &Path) -> io::Result<Vec<MountEntry>> {
    Ok(mounts_on(all()?, target))
}

fn mounts_on(table: Vec<MountEntry>, target: &Path) -> Vec<MountEntry> {
    table.into_iter().filter(|m| m.point == target).collect()
}

/// The visible mount on exactly `target`, if it is a mount point.
pub fn topmost(target: &Path) -> io::Result<Option<MountEntry>> {
    Ok(at(target)?.pop())
}

/// Whether the FUSE mount at `path` has lost its server. Asks the file system itself, because
/// cached attributes outlive the server. One that does not answer in time is not dead.
pub fn is_dead(path: &Path) -> bool {
    let answer = ask(None, path, |waited| waited < ANSWER_TIMEOUT);
    answer.is_some_and(|(code, _)| code == Errno::NOTCONN.raw_os_error())
}

/// Have the server of the file `path`, which must be on `device`, save all changes to it. Asks
/// `go_on` again and again, with the time that has passed, whether to keep waiting.
pub fn save(path: &Path, device: &str, go_on: impl FnMut(Duration) -> bool) -> SaveAnswer {
    match ask(Some(device), path, go_on) {
        None => SaveAnswer::NoAnswer,
        Some((0, _)) => SaveAnswer::Saved,
        Some((code, reason)) if code == i32::from(NOT_ASKED) => SaveAnswer::NotAsked(reason),
        Some((code, _)) => SaveAnswer::Failed(code),
    }
}

/// Have a process of its own [`probe`] the file `path` and return its exit code and output.
/// `None` if `go_on` did not want to wait any longer.
///
/// Once a server has taken a request and does not answer it, nothing ends the thread that waits
/// for it, not even SIGKILL, and a process only ends together with all its threads. That can
/// happen to a server that is merely being stopped, so no command must ask such a question itself.
fn ask(
    save: Option<&str>,
    path: &Path,
    mut go_on: impl FnMut(Duration) -> bool,
) -> Option<(i32, String)> {
    let failed = |e: io::Error| Some((i32::from(NOT_ASKED), format!("cannot run a process: {e}")));
    let command = std::env::current_exe().and_then(|asif| {
        Command::new(asif)
            .arg(PROBE_COMMAND)
            .args(save.map(|device| format!("--save={device}")))
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
    });
    let mut probe = match command {
        Ok(probe) => probe,
        Err(e) => return failed(e),
    };
    let begin = Instant::now();
    while go_on(begin.elapsed()) {
        match probe.try_wait() {
            Ok(None) => std::thread::sleep(Duration::from_millis(5)),
            Ok(Some(status)) => {
                let mut text = String::new();
                let _ = probe.stdout.take()?.read_to_string(&mut text);
                let Some(code) = status.code() else {
                    return failed(io::Error::other(status.to_string()));
                };
                return Some((code, text));
            }
            Err(e) => return failed(e),
        }
    }
    // Takes effect at the latest when the server answers or ends. Do not wait for that.
    let _ = probe.kill();
    None
}

/// The process behind [`ask`]: access the file system at `path`, or with `save` the changes to
/// the file at `path` on that device, and exit with the error number.
pub fn probe(path: &Path, save: Option<&str>) -> ExitCode {
    let result = match save {
        None => rustix::fs::statfs(path).map(drop).map_err(Into::into),
        Some(device) => match open_on(path, device) {
            Ok(file) => file.sync_all(),
            Err(reason) => {
                let _ = emit(reason);
                return ExitCode::from(NOT_ASKED);
            }
        },
    };
    let code = |e: io::Error| e.raw_os_error().and_then(|n| u8::try_from(n).ok());
    let failure = Errno::IO.raw_os_error() as u8;
    ExitCode::from(result.map_or_else(|e| code(e).unwrap_or(failure), |()| 0))
}

/// Open the file `path` for writing, but only if it is on `device`. The directory may have
/// changed hands since the caller has looked at it.
fn open_on(path: &Path, device: &str) -> Result<File, String> {
    let flags = OFlags::NOFOLLOW | OFlags::NONBLOCK;
    let file = File::options()
        .write(true)
        .custom_flags(flags.bits().cast_signed())
        .open(path)
        .map_err(|e| e.to_string())?;
    let found = file.metadata().map_err(|e| e.to_string())?.dev();
    let (major, minor) = (rustix::fs::major(found), rustix::fs::minor(found));
    if format!("{major}:{minor}") != device {
        return Err("something else is mounted there now".into());
    }
    Ok(file)
}

/// One particular mount. The only way to unmount anything here, because paths, device numbers and
/// mount IDs can belong to somebody else's mount a moment later.
#[derive(Debug, Clone)]
pub struct MountIdentity {
    entry: MountEntry,
    /// Never used twice, but unknown to kernels before 6.8.
    unique_id: Option<u64>,
    /// The FUSE device of the server that asks about its own mount.
    connection: Option<Arc<OwnedFd>>,
}

impl MountIdentity {
    /// Identify the visible mount on exactly `target`, if it is a mount point.
    pub fn at(target: &Path) -> io::Result<Option<Self>> {
        identify(|| unique_id(target), || topmost(target))
    }

    pub fn entry(&self) -> &MountEntry {
        &self.entry
    }

    /// For the server of the mount: also remember its connection to the kernel.
    pub fn with_connection(self, device: OwnedFd) -> Self {
        MountIdentity {
            connection: Some(Arc::new(device)),
            ..self
        }
    }

    /// False once the kernel has given up the file system of this server.
    pub fn is_connected(&self) -> bool {
        let Some(device) = &self.connection else {
            return false;
        };
        // Errors are always reported, whatever events are asked for.
        let mut fds = [PollFd::new(device, PollFlags::empty())];
        let now = Timespec::default();
        rustix::event::poll(&mut fds, Some(&now)).is_ok()
            && !fds[0].revents().contains(PollFlags::ERR)
    }

    /// Whether the directory shows exactly this mount. In doubt it does not.
    pub fn is_visible(&self) -> bool {
        if let Some(id) = self.unique_id {
            return unique_id(&self.entry.point) == Some(id);
        }
        // Other mounts can only get the numbers in the entry once the file system is gone. A
        // server learns that from its connection; it must ask after comparing the numbers, as
        // they prove nothing if the file system ended before that. Commands have no connection.
        // They hold the claim on the directory, which keeps out other `asif` commands of the
        // same user only: root and a user have separate state and do not exclude each other.
        self.is_top() && (self.connection.is_none() || self.is_connected())
    }

    /// Write back all changes that the file system still holds in memory.
    pub fn sync(&self) -> io::Result<()> {
        let flags = OFlags::DIRECTORY | OFlags::NOFOLLOW;
        let root = File::options()
            .read(true)
            .custom_flags(flags.bits().cast_signed())
            .open(&self.entry.point)?;
        // Compared after opening: if it is visible now, it is what was opened.
        if !self.is_visible() {
            return Err(io::Error::other("the mount is no longer visible here"));
        }
        Ok(rustix::fs::syncfs(&root)?)
    }

    /// Whether this mount exists under another one. Only meaningful while it exists at all.
    pub fn is_covered(&self) -> bool {
        at(&self.entry.point).is_ok_and(|all| is_covered_in(&all, &self.entry))
    }

    fn is_top(&self) -> bool {
        topmost(&self.entry.point).is_ok_and(|top| top.as_ref() == Some(&self.entry))
    }

    /// Whether the mount has lost its server, see [`is_dead`].
    pub fn is_dead(&self) -> bool {
        is_dead(&self.entry.point)
    }

    /// Whether the server answers questions, even if it is busy with something else.
    pub fn answers(&self) -> bool {
        let answer = ask(None, &self.entry.point, |waited| waited < ANSWER_TIMEOUT);
        answer.is_some_and(|(code, _)| code == 0)
    }

    /// Unmount it, but only if nothing uses it. The error is a reason for the user.
    ///
    /// Tries for a moment: requests like read-ahead keep the mount busy a little longer than the
    /// program that caused them.
    pub fn unmount(&self) -> Result<(), String> {
        let deadline = Instant::now() + BUSY_GRACE;
        loop {
            let result = self.remove(UnmountFlags::NOFOLLOW, &["-u", "--"]);
            if result.is_ok() || Instant::now() >= deadline {
                return result;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Take it out of the directory tree at once, even if it is in use.
    pub fn detach(&self) -> Result<(), String> {
        let flags = UnmountFlags::NOFOLLOW | UnmountFlags::DETACH;
        self.remove(flags, &["-u", "-z", "--"])
    }

    /// Looks again before every attempt, since the mount may have been replaced meanwhile. The
    /// kernel only unmounts by path, so a small window remains: between the look and the system
    /// call for root, and for everybody else until the helper has started and makes that call.
    fn remove(&self, flags: UnmountFlags, helper_args: &[&str]) -> Result<(), String> {
        if !self.is_visible() {
            return Err("cannot unmount: the mount is no longer visible here".into());
        }
        let path = &self.entry.point;
        match rustix::mount::unmount(path, flags) {
            Ok(()) => Ok(()),
            // Only root may unmount directly; everybody else needs the setuid helper.
            Err(Errno::PERM) => remove_with_helper(path, helper_args),
            Err(e) => Err(reason(e == Errno::BUSY, &io::Error::from(e).to_string())),
        }
    }
}

/// Combine the table entry and the unique ID of the visible mount on a directory. They are read
/// separately, so they only belong together if the ID is the same before and after the entry.
fn identify(
    mut id: impl FnMut() -> Option<u64>,
    mut entry: impl FnMut() -> io::Result<Option<MountEntry>>,
) -> io::Result<Option<MountIdentity>> {
    for _ in 0..10 {
        let unique_id = id();
        let entry = entry()?;
        if id() == unique_id {
            return Ok(entry.map(|entry| MountIdentity {
                entry,
                unique_id,
                connection: None,
            }));
        }
    }
    Err(io::Error::other("the mount on a directory keeps changing"))
}

/// Whether `entry` is among `mounts` of one directory, but not the visible one.
fn is_covered_in(mounts: &[MountEntry], entry: &MountEntry) -> bool {
    mounts.contains(entry) && mounts.last() != Some(entry)
}

/// The unique ID of the visible mount on `path`, from cached data: never asks its server.
fn unique_id(path: &Path) -> Option<u64> {
    // STATX_MNT_ID_UNIQUE, which rustix does not name.
    let wanted = StatxFlags::from_bits_retain(0x4000);
    let flags = AtFlags::SYMLINK_NOFOLLOW | AtFlags::STATX_DONT_SYNC;
    let found = rustix::fs::statx(CWD, path, flags, wanted).ok()?;
    (found.stx_mask & wanted.bits() != 0).then_some(found.stx_mnt_id)
}

fn remove_with_helper(path: &Path, args: &[&str]) -> Result<(), String> {
    for helper in ["fusermount3", "fusermount"] {
        // The C locale makes the message below recognisable.
        let run = Command::new(helper)
            .args(args)
            .arg(path)
            .env("LC_ALL", "C")
            .output();
        match run {
            Ok(o) if o.status.success() => return Ok(()),
            Ok(o) => {
                let text = String::from_utf8_lossy(&o.stderr);
                return Err(reason(text.contains("busy"), text.trim()));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("cannot run {helper}: {e}")),
        }
    }
    Err("cannot unmount: fusermount3 is not installed".into())
}

fn reason(busy: bool, detail: &str) -> String {
    if busy {
        format!("still in use ({detail}); close all files and shells in it and try again")
    } else {
        format!("cannot unmount: {detail}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::AsFd;
    use std::os::unix::ffi::OsStrExt;

    const TABLE: &[u8] = b"\
22 1 0:21 / /proc rw,nosuid shared:5 - proc proc rw
90 1 0:80 / /mnt/a\\040b\\134c\\012 ro,nosuid shared:9 master:3 - fuse.asif asif ro
91 1 0:81 / /mnt/x rw - tmpfs none rw
92 91 0:82 / /mnt/x ro - fuse.asif asif ro
93 1 0:83 / /mnt/\xff ro - fuse.sshfs a\\040sif ro
broken line
94 1 0:84 / /mnt/no-separator ro
";

    #[test]
    fn parse_decodes_escapes_and_skips_optional_fields() {
        let m = parse(TABLE);
        assert_eq!(m.len(), 5);
        assert_eq!(m[1].device, "0:80");
        assert_eq!(m[1].point, Path::new("/mnt/a b\\c\n"));
        assert!(m[1].is_ours());
        assert!(!m[0].is_ours());
        assert_eq!(m[4].point.as_os_str().as_bytes(), b"/mnt/\xff");
        assert!(!m[4].is_ours(), "the source name does not matter");
        assert_eq!(m[4].source, Path::new("a sif"));
        assert_eq!(m[1].source, Path::new("asif"));
    }

    #[test]
    fn writable_file_systems_are_recognised() {
        let is_writable = |line: &str| parse(line.as_bytes())[0].is_writable();
        // The options of the file system count, which come last.
        assert!(is_writable("1 1 0:1 / /m ro - fuse.asif asif rw,user_id=1"));
        assert!(!is_writable(
            "1 1 0:1 / /m rw - fuse.asif asif ro,user_id=1"
        ));
        assert!(!is_writable("1 1 0:1 / /m rw - fuse.asif asif"));
    }

    #[test]
    fn fuse_file_systems_are_recognised() {
        let is_fuse = |fstype: &str| {
            let line = format!("1 1 0:1 / /mnt ro - {fstype} x ro");
            parse(line.as_bytes())[0].is_fuse()
        };
        assert!(is_fuse("fuse") && is_fuse("fuse.apfs-fuse"));
        assert!(!is_fuse("apfs") && !is_fuse("fuseblk") && !is_fuse("fusectl"));
    }

    #[test]
    fn unescape_keeps_backslashes_that_are_no_escape() {
        assert_eq!(unescape(b"a\\"), b"a\\");
        assert_eq!(unescape(b"a\\04"), b"a\\04");
        assert_eq!(unescape(b"a\\999b"), b"a\\999b");
        assert_eq!(unescape(b"\\777"), b"\\777");
        assert_eq!(unescape(b"\\101\\040"), b"A ");
    }

    #[test]
    fn the_kernel_tells_who_mounted_a_fuse_file_system() {
        let by_root = |line: &str| parse(line.as_bytes())[0].is_fuse_of_root();
        assert!(by_root(
            "1 1 0:1 / /m ro - fuse /dev/loop5 rw,user_id=0,group_id=0"
        ));
        for line in [
            "1 1 0:1 / /m ro - fuse /dev/loop5 rw,user_id=1000,group_id=0",
            "1 1 0:1 / /m ro - fuse /dev/loop5 rw,user_id=01,group_id=0",
            "1 1 0:1 / /m ro,user_id=0 - fuse user_id=0 rw,group_id=0",
            "1 1 0:1 / /m ro - fuse /dev/loop5",
            "1 1 0:1 / /m ro - apfs /dev/loop5 rw,user_id=0",
        ] {
            assert!(!by_root(line), "{line}");
        }
    }

    #[test]
    fn a_user_cannot_pass_for_root_with_a_fuse_mount() {
        if !crate::testing::fuse_available() || rustix::process::geteuid().is_root() {
            return;
        }
        struct Empty;
        impl fuser::Filesystem for Empty {}
        let d = tempfile::tempdir().unwrap();
        let path = d.path().canonicalize().unwrap();
        let mut config = crate::fs::mount_config(false);
        let name = "/dev/loop5p1,user_id=0";
        let name = fuser::MountOption::FSName(name.into());
        config.mount_options = vec![fuser::MountOption::RO, name];
        let session = fuser::Session::new(Empty, &path, &config);
        let Ok(session) = session.and_then(|s| s.spawn()) else {
            crate::common::skip("this source name is refused");
            return;
        };
        let entry = topmost(&path).unwrap().unwrap();
        MountIdentity::at(&path).unwrap().unwrap().detach().unwrap();
        drop(session);
        assert!(entry.is_fuse() && !entry.is_fuse_of_root(), "{entry:?}");
    }

    #[test]
    fn the_last_mount_on_a_directory_counts() {
        let top = mounts_on(parse(TABLE), Path::new("/mnt/x")).pop().unwrap();
        assert_eq!(top.device, "0:82");
        assert_eq!(mounts_on(parse(TABLE), Path::new("/mnt")), []);
    }

    // Only root can mount over our read-only root directory, so this cannot be tried for real.
    #[test]
    fn only_a_mount_under_another_one_is_covered() {
        let all = parse(TABLE);
        let on_x = mounts_on(all.clone(), Path::new("/mnt/x"));
        assert!(is_covered_in(&on_x, &on_x[0]));
        assert!(!is_covered_in(&on_x, &on_x[1]));
        assert!(!is_covered_in(&on_x, &all[0]));
        assert!(!is_covered_in(&[], &on_x[0]));
    }

    #[test]
    fn the_live_table_is_readable() {
        assert!(topmost(Path::new("/proc")).unwrap().is_some());
    }

    #[test]
    fn ordinary_directories_are_not_dead() {
        assert_eq!(probe(Path::new("/"), None), ExitCode::SUCCESS);
        let missing = probe(Path::new("/does/not/exist"), None);
        assert_eq!(missing, ExitCode::from(2));
    }

    #[test]
    fn only_the_expected_file_is_saved() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("file");
        std::fs::write(&path, "x").unwrap();
        let dev = std::fs::metadata(&path).unwrap().dev();
        let device = format!("{}:{}", rustix::fs::major(dev), rustix::fs::minor(dev));
        open_on(&path, &device).unwrap();
        assert_eq!(probe(&path, Some(&device)), ExitCode::SUCCESS);
        let refused = |path: &Path, device: &str, reason: &str| {
            let e = open_on(path, device).unwrap_err();
            assert!(e.contains(reason), "{e}");
            assert_eq!(probe(path, Some(device)), ExitCode::from(NOT_ASKED));
        };
        refused(&path, "0:0", "something else is mounted");
        refused(&d.path().join("missing"), &device, "No such file");
        let link = d.path().join("link");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        refused(&link, &device, "symbolic links");
        // Opening it would wait for a reader.
        let pipe = d.path().join("pipe");
        let mode = rustix::fs::Mode::RWXU;
        rustix::fs::mknodat(CWD, &pipe, rustix::fs::FileType::Fifo, mode, 0).unwrap();
        refused(&pipe, &device, "No such device");
    }

    #[test]
    fn the_user_of_a_fuse_mount_is_found() {
        let user = |options: &str| {
            let line = format!("36 35 0:98 / /mnt rw - fuse.asif asif {options}");
            parse(line.as_bytes())[0].user_id()
        };
        assert_eq!(user("rw,user_id=1000,group_id=100"), Some(1000));
        assert_eq!(user("rw,user_id=0"), Some(0));
        assert_eq!(user("rw,group_id=100"), None);
    }

    #[test]
    fn a_mount_is_told_apart_from_one_that_took_its_numbers() {
        if !crate::testing::fuse_available() {
            return;
        }
        struct Empty;
        impl fuser::Filesystem for Empty {}
        let d = tempfile::tempdir().unwrap();
        let path = d.path().canonicalize().unwrap();
        let session = fuser::Session::new(Empty, &path, &crate::fs::mount_config(false)).unwrap();
        let device = session.as_fd().try_clone_to_owned().unwrap();
        let session = session.spawn().unwrap();
        let guard = crate::testing::AbortOnDrop::new(&path);
        let ours = MountIdentity::at(&path).unwrap().unwrap();
        let ours = ours.with_connection(device);
        let known = ours.unique_id.is_some();
        // As on a kernel without unique IDs.
        let old_kernel = MountIdentity {
            unique_id: None,
            ..ours.clone()
        };
        let other_id = MountIdentity {
            unique_id: Some(ours.unique_id.unwrap_or(0) + 1),
            ..ours.clone()
        };
        let mut other_entry = old_kernel.clone();
        other_entry.entry.device = "0:0".into();
        let check = || [&ours, &old_kernel, &other_id, &other_entry].map(|m| m.is_visible());

        assert!(ours.is_connected());
        assert_eq!(probe(&path, None), ExitCode::SUCCESS);
        assert_eq!(check(), [true, true, false, false]);
        for m in [&other_id, &other_entry] {
            for result in [m.unmount(), m.detach()] {
                assert!(result.unwrap_err().contains("no longer visible"));
            }
        }
        assert!(topmost(&path).unwrap().is_some(), "nothing was unmounted");

        guard.abort();
        assert_eq!(probe(&path, None), ExitCode::from(107));
        // The numbers prove nothing any more, so without unique IDs it counts as gone.
        assert!(!ours.is_connected());
        assert_eq!(check(), [known, false, false, false]);
        assert!(old_kernel.detach().is_err());
        assert!(topmost(&path).unwrap().is_some(), "nothing was unmounted");
        drop(guard);
        drop(session);
        if !known {
            crate::common::skip("this kernel has no unique mount IDs");
        }
    }

    #[test]
    fn an_entry_only_counts_with_the_same_unique_id_before_and_after() {
        let entry = &parse(TABLE)[1];
        let read = |ids: &[Option<u64>], entry: Option<&MountEntry>| {
            let mut ids = ids.iter().copied().cycle();
            identify(|| ids.next().unwrap(), || Ok(entry.cloned()))
        };
        let found = read(&[Some(7), Some(7)], Some(entry)).unwrap().unwrap();
        assert_eq!((&found.entry, found.unique_id), (entry, Some(7)));
        // Replaced during the first attempt.
        let found = read(&[Some(7), Some(8), Some(8), Some(8)], Some(entry));
        assert_eq!(found.unwrap().unwrap().unique_id, Some(8));
        let e = read(&[Some(7), Some(8)], Some(entry)).unwrap_err();
        assert!(e.to_string().contains("keeps changing"), "{e}");
        // Old kernels have no unique IDs.
        let found = read(&[None], Some(entry)).unwrap().unwrap();
        assert_eq!(found.unique_id, None);
        assert!(read(&[Some(7)], None).unwrap().is_none());
    }

    #[test]
    fn unmounting_something_that_is_not_mounted_reports_the_reason() {
        let d = tempfile::tempdir().unwrap();
        let e = remove_with_helper(d.path(), &["-u", "--"]).unwrap_err();
        assert!(e.starts_with("cannot unmount: "), "{e}");
        assert!(!e.ends_with('\n'), "{e:?}");
    }
}
