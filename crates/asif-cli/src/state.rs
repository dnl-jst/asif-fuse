//! Runtime state: which images are attached where, and by which server process.
//!
//! One JSON file per attached image lives in a directory that only its owner may enter. A
//! server leaves its last status next to it, for whoever asked it to stop.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rustix::fs::{AtFlags, Dir, FlockOperation, Mode, OFlags};
use rustix::io::Errno;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::mount::Backend;
use crate::util::{Failure, Result};

/// An attached image.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Session {
    /// The server process; 0 until `mount` has started it.
    pub pid: u32,
    /// Its start time as in `/proc/PID/stat`. Pids are reused, the pair is not.
    pub start_time: u64,
    #[serde(with = "path_bytes")]
    pub image: PathBuf,
    /// The directory that the user named, as canonical path; identifies the session.
    #[serde(with = "path_bytes")]
    pub target: PathBuf,
    /// Where the FUSE file system is mounted.
    #[serde(with = "path_bytes")]
    pub fuse_dir: PathBuf,
    pub loop_device: Option<PathBuf>,
    pub writable: bool,
    /// Only for `asif mount`. Records of older versions do not have it.
    #[serde(default)]
    pub mount: Option<MountRecord>,
}

/// What `asif mount` records in addition. Its record is written before anything else happens and
/// updated after every step, so that `asif unmount` can clean up after a crash at any point.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MountRecord {
    /// Device number (`major:minor`) of the FUSE file system, once it is mounted.
    pub fuse_device: Option<String>,
    /// What mounts the APFS file system.
    pub backend: Option<Backend>,
    /// Device number of the APFS file system if apfs-fuse has mounted it. The kernel module uses
    /// the number of the loop device or partition instead.
    pub file_system: Option<String>,
    /// Whether the APFS file system was seen to be writable. If it is not any more, the driver
    /// has given up.
    #[serde(default)]
    pub was_writable: bool,
}

/// Identity of a process that stays unique when its pid is reused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Process {
    pub pid: u32,
    pub start_time: u64,
}

/// What a server has to say to whoever wants it to stop.
///
/// A server that ends in order leaves nothing, `Ended` or `Failed`. After any other status it has died.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Status {
    /// It has received a request to stop and saves the changes to the image first. That takes as
    /// long as it takes.
    Saving {
        request: u64,
        /// The image, for messages.
        image: String,
    },
    /// It keeps running, because it could not follow a request to stop.
    Busy {
        /// Number of the request, counted from 1.
        request: u64,
        reason: String,
    },
    /// It keeps running, but there are changes that it cannot save. Also the answer to the
    /// request with this number, if there was one.
    Unsaved { request: u64, reason: String },
    /// It ended, but not everything went well.
    Failed(String),
    /// It ended and everything is saved. Only from the server of an `asif mount` for writing,
    /// whose record stays.
    Ended,
}

impl Status {
    /// The last request that the server knows about, and its answer to that.
    pub fn answer(&self) -> (u64, Option<&str>) {
        match self {
            Status::Saving { request, .. } => (*request, None),
            Status::Busy { request, reason } | Status::Unsaved { request, reason } => {
                (*request, Some(reason))
            }
            Status::Failed(_) | Status::Ended => (0, None),
        }
    }

    /// What went wrong, if this is the last status of a server that has ended.
    pub fn last_words(&self) -> Option<String> {
        match self {
            Status::Busy { .. } | Status::Ended => None,
            Status::Failed(reason) => Some(reason.clone()),
            Status::Unsaved { reason, .. } => Some(format!(
                "the server ended before it had saved everything, so changes may be lost: {reason}"
            )),
            Status::Saving { image, .. } => Some(format!(
                "the server ended while it was saving {image}; the last changes may be lost"
            )),
        }
    }
}

impl Session {
    /// Describe the running server `pid` that serves `image` directly at `target`.
    pub fn new(pid: u32, image: &Path, target: &Path, writable: bool) -> io::Result<Self> {
        Ok(Session {
            pid,
            start_time: start_time(pid)?,
            image: image.into(),
            target: target.into(),
            fuse_dir: target.into(),
            loop_device: None,
            writable,
            mount: None,
        })
    }

    /// Describe an `asif mount` of `image` on `target` that has not done anything yet. The FUSE
    /// file system will be at `fuse_dir`, which no other session ever uses.
    pub fn for_mount(
        image: &Path,
        target: &Path,
        fuse_dir: &Path,
        backend: Backend,
        writable: bool,
    ) -> Self {
        Session {
            pid: 0,
            start_time: 0,
            image: image.into(),
            target: target.into(),
            fuse_dir: fuse_dir.into(),
            loop_device: None,
            writable,
            mount: Some(MountRecord {
                backend: Some(backend),
                ..MountRecord::default()
            }),
        }
    }

    /// Whether both describe the same session, although one may know more about it.
    fn is_same(&self, other: &Session) -> bool {
        match (&self.mount, &other.mount) {
            (Some(_), Some(_)) => self.fuse_dir == other.fuse_dir,
            (None, None) => self.process() == other.process(),
            _ => false,
        }
    }

    pub fn process(&self) -> Process {
        Process {
            pid: self.pid,
            start_time: self.start_time,
        }
    }
}

/// What has happened to changes whose server is gone without a word.
pub const DIED: &str = "ended unexpectedly; changes since the last save may be lost";

impl Session {
    /// Whether changes may be lost if this record still exists, but its server is gone and has
    /// left `status`. Nothing was written before the server of an `asif mount` was recorded.
    pub fn is_loss(&self, status: Option<&Status>) -> bool {
        let started = self.mount.is_none() || self.pid != 0;
        self.writable && started && status != Some(&Status::Ended)
    }

    /// The message about a server for writing that did not end in order.
    pub fn died(&self) -> String {
        let image = self.image.display();
        format!("the server process {} of {image} {DIED}", self.pid)
    }
}

impl Process {
    /// The calling process.
    pub fn current() -> io::Result<Self> {
        let pid = std::process::id();
        Ok(Process {
            pid,
            start_time: start_time(pid)?,
        })
    }

    fn status_name(self) -> String {
        format!("{}-{}.status", self.pid, self.start_time)
    }

    fn from_status_name(name: &str) -> Option<Self> {
        let (pid, start_time) = name.strip_suffix(".status")?.split_once('-')?;
        Some(Process {
            pid: pid.parse().ok()?,
            start_time: start_time.parse().ok()?,
        })
    }

    /// Whether it is still there.
    fn exists(self) -> bool {
        start_time(self.pid).is_ok_and(|t| t == self.start_time)
    }
}

/// Start time of process `pid` in clock ticks since boot.
pub fn start_time(pid: u32) -> io::Result<u64> {
    let mut line = vec![];
    File::open(format!("/proc/{pid}/stat"))?.read_to_end(&mut line)?;
    parse_start_time(&String::from_utf8_lossy(&line))
        .ok_or_else(|| io::Error::other(format!("cannot read the start time of process {pid}")))
}

/// Field 22 of a `/proc/PID/stat` line. The process name in field 2 may contain anything, so
/// counting starts behind its closing parenthesis.
fn parse_start_time(line: &str) -> Option<u64> {
    let (_, rest) = line.rsplit_once(") ")?;
    rest.split(' ').nth(19)?.parse().ok()
}

/// Find the session of the canonical path `target`; [`Failure::NoSession`] if there is none.
pub fn load(target: &Path) -> Result<Session> {
    StateDir::open_default()?.load(target)
}

/// Record `s`, replacing an older session with the same target.
pub fn save(s: &Session) -> Result<()> {
    StateDir::open_default()?.save(s)
}

/// Forget `s` and the status of its server. Newer sessions with the same target stay.
pub fn remove(s: &Session) -> Result<()> {
    StateDir::open_default()?.remove(s)
}

/// The session that serves `image` (a canonical path) now, if it is recorded.
pub fn serving(image: &Path) -> Result<Option<Session>> {
    StateDir::open_default()?.serving(image)
}

/// See [`StateDir::unseen_failures`].
pub fn unseen_failures(image: &Path, target: &Path) -> Result<Vec<String>> {
    StateDir::open_default()?.unseen_failures(image, target)
}

/// Keep other `asif` commands away from `target` until the result is dropped. Waits up to
/// `timeout` for them to finish. Works whatever is mounted on `target`.
pub fn claim(target: &Path, timeout: Duration) -> Result<Claim> {
    let name = format!("{}.lock", record_stem(target));
    StateDir::open_default()?
        .claim(&name, timeout)?
        .ok_or_else(|| Failure::at(target, "is in use by another `asif` command"))
}

/// Delete the record of `target` if it cannot be understood.
pub fn remove_damaged(target: &Path) -> Result<()> {
    StateDir::open_default()?.remove_damaged(target)
}

/// The open state directory. Files are only accessed relative to it, so swapping the path
/// cannot redirect anything.
#[derive(Debug)]
pub struct StateDir {
    dir: OwnedFd,
    path: PathBuf,
}

/// An exclusive claim, based on a lock file. A file that a crash left behind is not locked and
/// gets reused.
#[derive(Debug)]
pub struct Claim {
    dir: OwnedFd,
    name: String,
    /// Holds the lock.
    _file: OwnedFd,
}

impl Drop for Claim {
    fn drop(&mut self) {
        // Still locked, so nobody else can have claimed this file.
        let _ = rustix::fs::unlinkat(&self.dir, &self.name, AtFlags::empty());
    }
}

impl StateDir {
    /// Open the state directory of the current user, creating it if needed.
    pub fn open_default() -> Result<Self> {
        Self::open(&location(
            std::env::var_os("ASIF_STATE_DIR"),
            rustix::process::geteuid().is_root(),
            std::env::var_os("XDG_RUNTIME_DIR"),
        )?)
    }

    /// Open the state directory `path`, creating it if needed, and refuse unsafe ones.
    pub fn open(path: &Path) -> Result<Self> {
        match rustix::fs::mkdir(path, Mode::RWXU) {
            Ok(()) | Err(Errno::EXIST) => {}
            Err(e) => {
                let e = io::Error::from(e);
                let reason = format!("cannot create the state directory: {e}");
                return Err(Failure::at(path, reason));
            }
        }
        if path.is_symlink() {
            return Err(refused(path, "it is a symbolic link"));
        }
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let dir = rustix::fs::open(path, flags, Mode::empty()).map_err(|e| match e {
            Errno::NOTDIR => refused(path, "it is not a directory"),
            Errno::LOOP => refused(path, "it is a symbolic link"),
            e => Failure::at(path, io::Error::from(e)),
        })?;
        let stat = rustix::fs::fstat(&dir).map_err(|e| Failure::at(path, io::Error::from(e)))?;
        let me = rustix::process::geteuid().as_raw();
        check_directory(stat.st_uid, stat.st_mode, me).map_err(|e| refused(path, &e))?;
        Ok(StateDir {
            dir,
            path: path.into(),
        })
    }

    pub fn load(&self, target: &Path) -> Result<Session> {
        // A record that cannot be understood must not block the target forever.
        match self.read::<Session>(&record_name(target))? {
            Some(s) if s.target == target => Ok(s),
            _ => Err(Failure::NoSession(target.into())),
        }
    }

    pub fn save(&self, s: &Session) -> Result<()> {
        let _lock = self.lock()?;
        self.write(&record_name(&s.target), s)
    }

    pub fn remove(&self, s: &Session) -> Result<()> {
        let _lock = self.lock()?;
        let name = record_name(&s.target);
        if let Some(found) = self.read::<Session>(&name)?
            && found.is_same(s)
        {
            self.delete(&name)?;
        }
        self.delete(&s.process().status_name())
    }

    pub fn remove_damaged(&self, target: &Path) -> Result<()> {
        let _lock = self.lock()?;
        let name = record_name(target);
        match self.read::<Session>(&name)? {
            Some(_) => Ok(()),
            None => self.delete(&name),
        }
    }

    /// Forget everything about the server `p`, whatever its target is. For the server itself: it
    /// must not remove the record of an `asif mount`, as that is still needed to clean up.
    pub fn remove_of_process(&self, p: Process) -> Result<()> {
        let _lock = self.lock()?;
        for name in self.names(".json")? {
            // Records of others must not get in the way, whatever is wrong with them.
            if let Ok(Some(found)) = self.read::<Session>(&name)
                && found.process() == p
                && found.mount.is_none()
            {
                self.delete(&name)?;
            }
        }
        self.delete(&p.status_name())
    }

    /// The names of all files that end with `suffix` and are valid text, like all of ours.
    fn names(&self, suffix: &str) -> Result<Vec<String>> {
        let failed = |e: Errno| Failure::at(&self.path, io::Error::from(e));
        let mut names = vec![];
        for entry in Dir::read_from(&self.dir).map_err(failed)? {
            let entry = entry.map_err(failed)?;
            names.extend(entry.file_name().to_str().map(String::from));
        }
        names.retain(|n| n.ends_with(suffix));
        Ok(names)
    }

    /// See [`serving`].
    pub fn serving(&self, image: &Path) -> Result<Option<Session>> {
        let mut sessions = self.sessions()?;
        sessions.retain(|s| s.image == image && s.process().exists());
        Ok(sessions.pop())
    }

    /// All readable records.
    fn sessions(&self) -> Result<Vec<Session>> {
        let names = self.names(".json")?;
        Ok(names
            .iter()
            .filter_map(|name| self.read(name).ok()?)
            .collect())
    }

    /// Failures of servers that have ended, as far as `asif unmount` on `target` does not report
    /// them anyway: those that no record leads to, which are forgotten with this, and those of
    /// sessions that served `image` elsewhere, including servers for writing that just died.
    pub fn unseen_failures(&self, image: &Path, target: &Path) -> Result<Vec<String>> {
        let _lock = self.lock()?;
        let sessions = self.sessions()?;
        let mut failures = vec![];
        for name in self.names(".status")? {
            let Some(process) = Process::from_status_name(&name).filter(|p| !p.exists()) else {
                continue;
            };
            if sessions.iter().any(|s| s.process() == process) {
                continue;
            }
            match self.read::<Status>(&name) {
                Ok(status) => failures.extend(status.and_then(|s| s.last_words())),
                Err(e) => failures.push(e.to_string()),
            }
            // Whatever goes wrong here, what was found so far must be passed on.
            failures.extend(self.delete(&name).err().map(|e| e.to_string()));
        }
        for s in &sessions {
            if s.image != image || s.target == target || s.process().exists() {
                continue;
            }
            let status = self.status(s.process()).unwrap_or_else(|e| {
                failures.push(e.to_string());
                None
            });
            let last_words = status.as_ref().and_then(Status::last_words);
            let died = s.is_loss(status.as_ref()).then(|| s.died());
            let words = last_words.or(died);
            failures.extend(words.map(|words| format!("{}: {words}", s.target.display())));
        }
        Ok(failures)
    }

    /// Path of the private directory for the FUSE file system of an `asif mount` on `target`.
    /// Contains the calling process, so it is never used twice. Does not create it.
    pub fn private_dir(&self, target: &Path, caller: Process) -> Result<PathBuf> {
        // The mount table and the kernel's loop devices show canonical paths.
        let path = self.path.canonicalize();
        let path = path.map_err(|e| Failure::at(&self.path, e))?;
        let (stem, pid, time) = (record_stem(target), caller.pid, caller.start_time);
        Ok(path.join(format!("{stem}-{pid}-{time}.mnt")))
    }

    /// Create a directory that [`private_dir`](Self::private_dir) has named.
    pub fn create_private_dir(&self, path: &Path) -> Result<()> {
        rustix::fs::mkdirat(&self.dir, last_component(path)?, Mode::RWXU)
            .map_err(|e| Failure::at(path, format!("cannot create: {}", io::Error::from(e))))
    }

    /// Remove such a directory, which must be empty and no mount point. It may be gone already.
    pub fn remove_private_dir(&self, path: &Path) -> Result<()> {
        match rustix::fs::unlinkat(&self.dir, last_component(path)?, AtFlags::REMOVEDIR) {
            Ok(()) | Err(Errno::NOENT) => Ok(()),
            Err(e) => {
                let e = io::Error::from(e);
                Err(Failure::at(path, format!("cannot remove: {e}")))
            }
        }
    }

    /// The last status of server `p`, if it left one.
    pub fn status(&self, p: Process) -> Result<Option<Status>> {
        self.read(&p.status_name())
    }

    pub fn save_status(&self, p: Process, status: &Status) -> Result<()> {
        let _lock = self.lock()?;
        self.write(&p.status_name(), status)
    }

    pub fn remove_status(&self, p: Process) -> Result<()> {
        let _lock = self.lock()?;
        self.delete(&p.status_name())
    }

    /// Claim what `stop` asks of the server `p`; `None` if others still do after `timeout`.
    pub fn claim_process(&self, p: Process, timeout: Duration) -> Result<Option<Claim>> {
        self.claim(&format!("{}-{}.lock", p.pid, p.start_time), timeout)
    }

    fn claim(&self, name: &str, timeout: Duration) -> Result<Option<Claim>> {
        let failed = |e: Errno| self.file_failure(name, e.into());
        let deadline = Instant::now() + timeout;
        let flags = OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        loop {
            let file = rustix::fs::openat(&self.dir, name, flags, Mode::RUSR | Mode::WUSR)
                .map_err(failed)?;
            match rustix::fs::flock(&file, FlockOperation::NonBlockingLockExclusive) {
                Ok(()) => {
                    // The previous owner may have deleted the file after we opened it.
                    let mine = rustix::fs::fstat(&file).map_err(failed)?;
                    let named = rustix::fs::statat(&self.dir, name, AtFlags::SYMLINK_NOFOLLOW);
                    if named.is_ok_and(|n| n.st_ino == mine.st_ino) {
                        return Ok(Some(Claim {
                            dir: self
                                .dir
                                .try_clone()
                                .map_err(|e| self.file_failure(name, e))?,
                            name: name.into(),
                            _file: file,
                        }));
                    }
                    continue;
                }
                Err(Errno::WOULDBLOCK | Errno::INTR) => {}
                Err(e) => return Err(failed(e)),
            }
            if Instant::now() >= deadline {
                return Ok(None);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Serialise changes until the result is dropped. Everybody holds this only for a moment.
    /// Readers do not need it, as files are replaced atomically.
    fn lock(&self) -> Result<OwnedFd> {
        // A descriptor of its own, because locks belong to the open file description.
        let failed = |e: Errno| {
            Failure::at(
                &self.path,
                format!("cannot lock the state directory: {}", io::Error::from(e)),
            )
        };
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
        let fd = rustix::fs::openat(&self.dir, ".", flags, Mode::empty()).map_err(failed)?;
        rustix::io::retry_on_intr(|| rustix::fs::flock(&fd, FlockOperation::LockExclusive))
            .map_err(failed)?;
        Ok(fd)
    }

    /// Read a file; `None` if it does not exist or does not hold a valid `T`.
    fn read<T: DeserializeOwned>(&self, name: &str) -> Result<Option<T>> {
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let file = match rustix::fs::openat(&self.dir, name, flags, Mode::empty()) {
            Ok(fd) => File::from(fd),
            Err(Errno::NOENT) => return Ok(None),
            Err(e) => return Err(self.file_failure(name, e.into())),
        };
        let mut text = vec![];
        (&file)
            .read_to_end(&mut text)
            .map_err(|e| self.file_failure(name, e))?;
        Ok(serde_json::from_slice(&text).ok())
    }

    /// Replace a file atomically. The caller holds the lock, so one temporary name suffices and
    /// a leftover of a crash is simply reused.
    fn write(&self, name: &str, value: &impl Serialize) -> Result<()> {
        let tmp = format!("{name}.tmp");
        let result = (|| {
            let text = serde_json::to_vec(value)?;
            let flags = OFlags::WRONLY
                | OFlags::CREATE
                | OFlags::TRUNC
                | OFlags::NOFOLLOW
                | OFlags::CLOEXEC;
            let mode = Mode::RUSR | Mode::WUSR;
            let fd = rustix::fs::openat(&self.dir, &tmp, flags, mode)?;
            File::from(fd).write_all(&text)?;
            rustix::fs::renameat(&self.dir, &tmp, self.dir.as_fd(), name)?;
            Ok(())
        })();
        result.map_err(|e: io::Error| {
            let _ = self.delete(&tmp);
            self.file_failure(name, e)
        })
    }

    fn delete(&self, name: &str) -> Result<()> {
        match rustix::fs::unlinkat(&self.dir, name, AtFlags::empty()) {
            Ok(()) | Err(Errno::NOENT) => Ok(()),
            Err(e) => Err(self.file_failure(name, e.into())),
        }
    }

    fn file_failure(&self, name: &str, e: io::Error) -> Failure {
        Failure::at(&self.path.join(name), e)
    }
}

/// Where the state lives. `ASIF_STATE_DIR` overrides everything; it exists for tests.
fn location(
    explicit: Option<OsString>,
    root: bool,
    runtime_dir: Option<OsString>,
) -> Result<PathBuf> {
    if let Some(dir) = explicit.map(PathBuf::from) {
        if dir.is_absolute() {
            return Ok(dir);
        }
        return Err(Failure::Message(
            "ASIF_STATE_DIR must be an absolute path".into(),
        ));
    }
    if root {
        return Ok("/run/asif-fuse".into());
    }
    match runtime_dir.map(PathBuf::from) {
        Some(dir) if dir.is_absolute() => Ok(dir.join("asif-fuse")),
        _ => Err(Failure::Message(
            "XDG_RUNTIME_DIR is not set to an absolute path, so there is no private place to \
             record attached images; log in with a regular session or set it"
                .into(),
        )),
    }
}

fn last_component(path: &Path) -> Result<&OsStr> {
    path.file_name()
        .ok_or_else(|| Failure::at(path, "is no directory for a mount"))
}

fn refused(path: &Path, reason: &str) -> Failure {
    Failure::at(
        path,
        format!("refusing to use this state directory: {reason}"),
    )
}

/// Whoever can write to the directory decides which mounts and processes we act on.
fn check_directory(owner: u32, mode: u32, me: u32) -> std::result::Result<(), String> {
    if owner != me {
        return Err(format!("it belongs to another user (uid {owner})"));
    }
    if mode & 0o077 != 0 {
        let mode = mode & 0o7777;
        return Err(format!(
            "it is accessible to other users (mode {mode:04o}, expected 0700)"
        ));
    }
    Ok(())
}

/// File name for the session of `target`: paths can be too long for a file name, so use a hash
/// (64-bit FNV-1a, which is stable across versions). [`StateDir::load`] compares the path.
fn record_name(target: &Path) -> String {
    format!("{}.json", record_stem(target))
}

fn record_stem(target: &Path) -> String {
    let hash = target
        .as_os_str()
        .as_bytes()
        .iter()
        .fold(0xcbf2_9ce4_8422_2325_u64, |h, &b| {
            (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
        });
    format!("{hash:016x}")
}

/// Paths in JSON: text where possible, a list of bytes otherwise.
mod path_bytes {
    use super::*;
    use serde::{Deserializer, Serializer};

    #[derive(Serialize, Deserialize)]
    #[serde(untagged)]
    enum Form {
        Text(String),
        Bytes(Vec<u8>),
    }

    pub fn serialize<S: Serializer>(path: &Path, s: S) -> std::result::Result<S::Ok, S::Error> {
        match path.to_str() {
            Some(text) => Form::Text(text.into()),
            None => Form::Bytes(path.as_os_str().as_bytes().into()),
        }
        .serialize(s)
    }

    pub fn deserialize<'d, D: Deserializer<'d>>(d: D) -> std::result::Result<PathBuf, D::Error> {
        Ok(match Form::deserialize(d)? {
            Form::Text(text) => text.into(),
            Form::Bytes(bytes) => OsString::from_vec(bytes).into(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn session(target: &str) -> Session {
        Session {
            pid: 42,
            start_time: 1234,
            image: "/images/a.asif".into(),
            target: target.into(),
            fuse_dir: target.into(),
            loop_device: None,
            writable: false,
            mount: None,
        }
    }

    fn mount_session(target: &str) -> Session {
        let dir = Path::new("/run/state/x.mnt");
        let image = Path::new("/images/a.asif");
        Session::for_mount(image, Path::new(target), dir, Backend::Kernel, false)
    }

    fn dir() -> (tempfile::TempDir, StateDir) {
        let d = tempfile::tempdir().unwrap();
        let s = StateDir::open(&d.path().join("state")).unwrap();
        (d, s)
    }

    fn files(d: &tempfile::TempDir) -> usize {
        std::fs::read_dir(d.path().join("state")).unwrap().count()
    }

    #[test]
    fn location_follows_user_and_environment() {
        let at = |o: Option<&str>, root, xdg: Option<&str>| {
            location(o.map(Into::into), root, xdg.map(Into::into)).map_err(|e| e.to_string())
        };
        assert_eq!(
            at(None, true, Some("/x")).unwrap(),
            Path::new("/run/asif-fuse")
        );
        assert_eq!(
            at(None, false, Some("/x")).unwrap(),
            Path::new("/x/asif-fuse")
        );
        assert_eq!(at(Some("/o"), true, None).unwrap(), Path::new("/o"));
        assert_eq!(at(Some("/o"), false, Some("/x")).unwrap(), Path::new("/o"));
        for xdg in [None, Some(""), Some("relative")] {
            let e = at(None, false, xdg).unwrap_err();
            assert!(e.contains("XDG_RUNTIME_DIR"), "{e}");
        }
        let e = at(Some("relative"), false, Some("/x")).unwrap_err();
        assert!(e.contains("ASIF_STATE_DIR"), "{e}");
    }

    #[test]
    fn sessions_survive_a_round_trip() {
        let (d, s) = dir();
        let mut a = session("/mnt/a");
        a.loop_device = Some("/dev/loop7".into());
        a.writable = true;
        // Paths are bytes, not text.
        a.image = OsStr::from_bytes(b"/images/\xff\n.asif").into();
        a.fuse_dir = "/run/naïve café".into();
        a.mount = Some(MountRecord {
            fuse_device: Some("0:80".into()),
            backend: Some(Backend::ApfsFuse),
            file_system: Some("0:90".into()),
            was_writable: true,
        });
        s.save(&a).unwrap();
        s.save(&session("/mnt/b")).unwrap();
        assert_eq!(s.load(Path::new("/mnt/a")).unwrap(), a);
        assert_eq!(s.load(Path::new("/mnt/b")).unwrap(), session("/mnt/b"));
        assert_eq!(files(&d), 2, "no temporary files stay");
    }

    #[test]
    fn unknown_target_is_told_apart_from_other_failures() {
        let (_d, s) = dir();
        let e = s.load(Path::new("/mnt/a")).unwrap_err();
        assert!(
            matches!(&e, Failure::NoSession(p) if p == Path::new("/mnt/a")),
            "{e:?}"
        );
        assert!(e.to_string().contains("nothing is attached here"), "{e}");
    }

    #[test]
    fn damaged_or_foreign_records_count_as_no_session() {
        let (d, s) = dir();
        let a = session("/mnt/a");
        s.save(&a).unwrap();
        let file = d.path().join("state").join(record_name(&a.target));
        let other = serde_json::to_string(&session("/mnt/other")).unwrap();
        for text in ["", "{\"pid\":", "[]", &other] {
            std::fs::write(&file, text).unwrap();
            let e = s.load(&a.target).unwrap_err();
            assert!(matches!(e, Failure::NoSession(_)), "{text}: {e:?}");
        }
        s.save(&a).unwrap();
        assert_eq!(s.load(&a.target).unwrap(), a);
    }

    /// Servers and helpers that `asif` starts must not inherit the state directory or its locks.
    #[test]
    fn descriptors_of_the_state_directory_are_not_inherited() {
        let (_d, s) = dir();
        let cloexec = |fd: std::os::fd::BorrowedFd<'_>| {
            let flags = rustix::io::fcntl_getfd(fd).unwrap();
            flags.contains(rustix::io::FdFlags::CLOEXEC)
        };
        assert!(cloexec(s.dir.as_fd()), "directory");
        assert!(cloexec(s.lock().unwrap().as_fd()), "lock");
        let claim = s.claim("x.lock", Duration::ZERO).unwrap().unwrap();
        assert!(cloexec(claim._file.as_fd()), "claim");
    }

    /// A symbolic link in place of a lock file is not followed: whoever planted it does not
    /// get a file created elsewhere.
    #[test]
    fn a_claim_never_follows_a_symbolic_link() {
        let (d, s) = dir();
        let elsewhere = d.path().join("elsewhere");
        std::os::unix::fs::symlink(&elsewhere, d.path().join("state/y.lock")).unwrap();
        assert!(s.claim("y.lock", Duration::ZERO).is_err());
        assert!(!elsewhere.exists());
    }

    /// A temporary file left by a crash is reused: a longer one leaves nothing behind, and a
    /// symbolic link in its place is not followed.
    #[test]
    fn a_leftover_temporary_record_is_replaced() {
        let (d, s) = dir();
        let a = session("/mnt/a");
        let tmp = d
            .path()
            .join(format!("state/{}.tmp", record_name(&a.target)));
        std::fs::write(&tmp, vec![b'x'; 10_000]).unwrap();
        s.save(&a).unwrap();
        assert_eq!(s.load(&a.target).unwrap(), a);

        let elsewhere = d.path().join("elsewhere");
        std::os::unix::fs::symlink(&elsewhere, &tmp).unwrap();
        assert!(s.save(&a).is_err());
        assert!(!elsewhere.exists());
    }

    /// Only a session of the image whose server still runs counts.
    #[test]
    fn serving_finds_the_live_session_of_the_image() {
        let (_d, s) = dir();
        let me = Process::current().unwrap();
        let image = Path::new("/images/a.asif");
        let live = |target: &str, image: &str| Session {
            pid: me.pid,
            start_time: me.start_time,
            image: image.into(),
            ..session(target)
        };
        s.save(&live("/mnt/other", "/images/b.asif")).unwrap();
        s.save(&session("/mnt/dead")).unwrap(); // image a, but no such process
        assert_eq!(s.serving(image).unwrap(), None);
        let found = live("/mnt/a", "/images/a.asif");
        s.save(&found).unwrap();
        assert_eq!(s.serving(image).unwrap(), Some(found));
    }

    #[test]
    fn remove_damaged_keeps_valid_records() {
        let (d, s) = dir();
        let a = session("/mnt/a");
        s.save(&a).unwrap();
        s.remove_damaged(&a.target).unwrap();
        assert_eq!(s.load(&a.target).unwrap(), a);
        let file = d.path().join("state").join(record_name(&a.target));
        std::fs::write(&file, "{").unwrap();
        s.remove_damaged(&a.target).unwrap();
        s.remove_damaged(&a.target).unwrap();
        assert_eq!(files(&d), 0);
    }

    #[test]
    fn remove_deletes_only_the_same_session() {
        let (d, s) = dir();
        let old = session("/mnt/a");
        let mut new = old.clone();
        new.start_time += 1;
        s.save(&new).unwrap();
        s.remove(&old).unwrap();
        assert_eq!(s.load(&new.target).unwrap(), new);
        s.remove(&new).unwrap();
        s.remove(&new).unwrap(); // nothing left is fine
        assert_eq!(files(&d), 0);
    }

    #[test]
    fn records_of_older_versions_are_readable() {
        let (d, s) = dir();
        let a = session("/mnt/a");
        let text = r#"{"pid":42,"start_time":1234,"image":"/images/a.asif","target":"/mnt/a",
            "fuse_dir":"/mnt/a","loop_device":null,"writable":false}"#;
        std::fs::write(d.path().join("state").join(record_name(&a.target)), text).unwrap();
        assert_eq!(s.load(&a.target).unwrap(), a);
    }

    #[test]
    fn a_mount_is_recognised_although_its_record_is_older() {
        let (d, s) = dir();
        let early = mount_session("/mnt/a");
        s.save(&early).unwrap();
        let mut late = early.clone();
        (late.pid, late.start_time) = (42, 1234);
        s.remove(&late).unwrap();
        assert_eq!(files(&d), 0);

        // Neither another mount nor an attached image on the same directory.
        s.save(&early).unwrap();
        let mut other = early.clone();
        other.fuse_dir = "/run/state/y.mnt".into();
        s.remove(&other).unwrap();
        other = early.clone();
        other.mount = None;
        s.remove(&other).unwrap();
        assert_eq!(s.load(&early.target).unwrap(), early);
    }

    #[test]
    fn a_server_never_removes_the_record_of_a_mount() {
        let (_d, s) = dir();
        let mut a = mount_session("/mnt/a");
        (a.pid, a.start_time) = (42, 1234);
        s.save(&a).unwrap();
        s.save_status(a.process(), &Status::Failed("x".into()))
            .unwrap();
        s.remove_of_process(a.process()).unwrap();
        assert_eq!(s.load(&a.target).unwrap(), a);
        assert_eq!(s.status(a.process()).unwrap(), None);
    }

    #[test]
    fn private_directories_are_private_and_unique() {
        let (d, s) = dir();
        let caller = |pid| Process { pid, start_time: 5 };
        let path = s.private_dir(Path::new("/mnt/a"), caller(1)).unwrap();
        for (target, pid) in [("/mnt/a", 2), ("/mnt/b", 1)] {
            let other = s.private_dir(Path::new(target), caller(pid)).unwrap();
            assert_ne!(path, other);
        }
        let state = d.path().canonicalize().unwrap().join("state");
        assert_eq!(path.parent().unwrap(), state);
        s.create_private_dir(&path).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o7777, 0o700);
        let e = s.create_private_dir(&path).unwrap_err().to_string();
        assert!(e.contains(".mnt: cannot create: "), "{e}");

        std::fs::write(path.join("x"), "").unwrap();
        let e = s.remove_private_dir(&path).unwrap_err().to_string();
        assert!(e.contains(".mnt: cannot remove: "), "{e}");
        std::fs::remove_file(path.join("x")).unwrap();
        s.remove_private_dir(&path).unwrap();
        assert!(!path.exists());
        s.remove_private_dir(&path).unwrap();
        assert!(s.remove_private_dir(Path::new("/")).is_err());
    }

    #[test]
    fn remove_deletes_the_status_too() {
        let (d, s) = dir();
        let a = session("/mnt/a");
        s.save(&a).unwrap();
        s.save_status(a.process(), &Status::Failed("x".into()))
            .unwrap();
        assert_eq!(files(&d), 2);
        s.remove(&a).unwrap();
        assert_eq!(files(&d), 0);
    }

    #[test]
    fn a_process_removes_its_own_records_whatever_their_target() {
        let (d, s) = dir();
        let mut mine = session("/mnt/a");
        mine.fuse_dir = "/run/x".into();
        let mut other = session("/mnt/b");
        other.pid += 1;
        let mut reused = session("/mnt/c");
        reused.start_time += 1;
        for x in [&mine, &other, &reused] {
            s.save(x).unwrap();
        }
        s.save_status(
            mine.process(),
            &Status::Busy {
                request: 1,
                reason: "x".into(),
            },
        )
        .unwrap();
        s.remove_of_process(mine.process()).unwrap();
        assert!(s.load(&mine.target).is_err());
        assert!(s.load(&other.target).is_ok());
        assert!(s.load(&reused.target).is_ok());
        assert_eq!(files(&d), 2);
    }

    #[test]
    fn failures_that_nobody_would_see_are_found() {
        let (d, s) = dir();
        // Pids above the limit of the kernel never exist.
        let save = |pid: u32, target: Option<&str>, image: &str, status: &Status| {
            let mut x = session(target.unwrap_or("/"));
            (x.pid, x.image) = (4_194_305 + pid, image.into());
            x.writable = true;
            if target.is_some() {
                s.save(&x).unwrap();
            }
            s.save_status(x.process(), status).unwrap();
        };
        let failed = |text: &str| Status::Failed(text.into());
        let ours = "/images/a.asif";
        save(1, None, ours, &failed("one"));
        save(2, Some("/mnt/2"), ours, &failed("two"));
        save(3, Some("/mnt/3"), "/images/b.asif", &failed("three"));
        save(4, Some("/mnt/here"), ours, &failed("four"));
        let busy = Status::Busy {
            request: 1,
            reason: "five".into(),
        };
        save(5, None, ours, &busy);
        // These died without leaving a word about it.
        save(6, Some("/mnt/6"), ours, &busy);
        for (pid, image, writable) in [(7, ours, true), (8, ours, false), (9, "/b", true)] {
            let mut x = session(&format!("/mnt/{pid}"));
            (x.pid, x.image, x.writable) = (4_194_305 + pid, image.into(), writable);
            s.save(&x).unwrap();
        }
        // A server that is still there speaks for itself.
        let me = Process::current().unwrap();
        s.save_status(me, &failed("me")).unwrap();
        let mut x = session("/mnt/me");
        (x.pid, x.start_time, x.image, x.writable) = (me.pid, me.start_time, ours.into(), true);
        s.save(&x).unwrap();

        let find = || {
            let found = s.unseen_failures(Path::new(ours), Path::new("/mnt/here"));
            let mut found = found.unwrap();
            found.sort();
            found
        };
        let died = |n| {
            format!(
                "/mnt/{n}: the server process {} of {ours} ended unexpectedly; changes since the \
                 last save may be lost",
                4_194_305 + n
            )
        };
        let (six, seven) = (died(6), died(7));
        assert_eq!(find(), ["/mnt/2: two", &six, &seven, "one"]);
        // Without a record there is no second chance; the others are left to `asif unmount`.
        assert_eq!(find(), ["/mnt/2: two", &six, &seven]);
        assert_eq!(files(&d), 13);
        assert_eq!(s.status(me).unwrap(), Some(failed("me")));
    }

    #[test]
    fn an_unreadable_status_does_not_hide_the_failures_of_others() {
        let (d, s) = dir();
        let ours = Path::new("/images/a.asif");
        let mut unreadable = vec![];
        for n in 1..=4 {
            let mut x = session(&format!("/mnt/{n}"));
            (x.pid, x.writable) = (4_194_305 + n, true);
            // 1 and 2 have a record. 2 and 4 have a status that cannot be read.
            if n <= 2 {
                s.save(&x).unwrap();
            }
            if n % 2 == 0 {
                let name = x.process().status_name();
                std::fs::create_dir(d.path().join("state").join(&name)).unwrap();
                unreadable.push(name);
            } else {
                let status = Status::Failed(format!("words {n}"));
                s.save_status(x.process(), &status).unwrap();
            }
        }
        let found = s.unseen_failures(ours, Path::new("/mnt/here")).unwrap();
        for part in ["/mnt/1: words 1", "words 3", &unreadable[0], &unreadable[1]] {
            assert!(found.iter().any(|f| f.contains(part)), "{part}: {found:?}");
        }
        // That its server has died is known without the status.
        assert!(
            found.iter().any(|f| f.starts_with("/mnt/2: the server")),
            "{found:?}"
        );
    }

    #[test]
    fn a_dead_server_of_a_mount_elsewhere_is_reported() {
        let (_d, s) = dir();
        let ours = Path::new("/images/a.asif");
        for (n, status) in [
            (1, None),
            (2, Some(Status::Ended)),
            (3, Some(Status::Failed("words".into()))),
        ] {
            let mut x = session(&format!("/mnt/{n}"));
            (x.pid, x.writable) = (4_194_305 + n, true);
            x.mount = Some(MountRecord::default());
            s.save(&x).unwrap();
            if let Some(status) = status {
                s.save_status(x.process(), &status).unwrap();
            }
        }
        // Nothing was written through these.
        let mut x = session("/mnt/4");
        (x.pid, x.start_time, x.writable) = (0, 0, true);
        x.mount = Some(MountRecord::default());
        s.save(&x).unwrap();
        let mut x = session("/mnt/5");
        x.pid = 4_194_310;
        x.mount = Some(MountRecord::default());
        s.save(&x).unwrap();
        for _ in 0..2 {
            let mut found = s.unseen_failures(ours, Path::new("/mnt/here")).unwrap();
            found.sort();
            assert_eq!(found.len(), 2, "{found:?}");
            assert!(found[0].starts_with("/mnt/1: the server"), "{found:?}");
            assert!(found[0].ends_with(DIED), "{found:?}");
            assert_eq!(found[1], "/mnt/3: words");
        }
    }

    #[test]
    fn claims_exclude_each_other_and_leave_nothing() {
        let (d, s) = dir();
        let short = Duration::from_millis(100);
        let first = s.claim("a.lock", short).unwrap().unwrap();
        assert!(s.claim("a.lock", short).unwrap().is_none());
        assert!(s.claim("b.lock", short).unwrap().is_some());
        drop(first);
        assert_eq!(files(&d), 0);

        // Many at once: never two owners, although the file is deleted again and again.
        let owners = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    let s = StateDir::open(&d.path().join("state")).unwrap();
                    for _ in 0..20 {
                        let claim = s.claim("a.lock", Duration::from_secs(20)).unwrap();
                        use std::sync::atomic::Ordering::SeqCst;
                        assert_eq!(owners.fetch_add(1, SeqCst), 0);
                        std::thread::yield_now();
                        assert_eq!(owners.fetch_sub(1, SeqCst), 1);
                        drop(claim.unwrap());
                    }
                });
            }
        });
        assert_eq!(files(&d), 0);
    }

    #[test]
    fn status_round_trip() {
        let (_d, s) = dir();
        let p = session("/mnt/a").process();
        assert_eq!(s.status(p).unwrap(), None);
        for status in [
            Status::Busy {
                request: 3,
                reason: "naïve".into(),
            },
            Status::Failed("lost".into()),
        ] {
            s.save_status(p, &status).unwrap();
            assert_eq!(s.status(p).unwrap(), Some(status));
        }
    }

    #[test]
    fn a_linked_record_is_not_followed() {
        let (d, s) = dir();
        let a = session("/mnt/a");
        let victim = d.path().join("victim");
        std::fs::write(&victim, serde_json::to_string(&a).unwrap()).unwrap();
        let file = d.path().join("state").join(record_name(&a.target));
        std::os::unix::fs::symlink(&victim, &file).unwrap();
        assert!(s.load(&a.target).is_err());
        let before = std::fs::read(&victim).unwrap();
        s.save(&session("/mnt/a")).unwrap();
        assert_eq!(std::fs::read(&victim).unwrap(), before);
        assert!(!file.is_symlink());
    }

    #[test]
    fn directory_must_belong_to_the_user() {
        // `/` is a real directory of root with mode 0755; check the owner rule on its own.
        let e = check_directory(1000, 0o700, 1001).unwrap_err();
        assert!(e.contains("belongs to another user"), "{e}");
        let e = check_directory(1000, 0o710, 1000).unwrap_err();
        assert!(e.contains("accessible to other users"), "{e}");
        // The message shows the permissions without the type of the file.
        let e = check_directory(1000, 0o40755, 1000).unwrap_err();
        assert!(e.contains("(mode 0755, expected 0700)"), "{e}");
        check_directory(1000, 0o40700, 1000).unwrap();
    }

    #[test]
    fn existing_directory_is_never_repaired_silently() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("state");
        std::fs::create_dir(&p).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(StateDir::open(&p).is_err());
        assert_eq!(
            std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
            0o755
        );
    }

    #[test]
    fn missing_runtime_directory_is_reported() {
        let e = StateDir::open(Path::new("/does/not/exist")).unwrap_err();
        assert!(
            e.to_string().contains("cannot create the state directory"),
            "{e}"
        );
    }

    #[test]
    fn start_time_is_found_behind_awkward_process_names() {
        let line = "7 (a) b) R 1 7 7 0 -1 4194560 1 2 3 4 5 6 7 8 20 0 1 0 987654 1000 2";
        assert_eq!(parse_start_time(line), Some(987654));
        assert_eq!(parse_start_time("7 (x) R 1 2"), None);
        assert_eq!(parse_start_time(""), None);
        let me = start_time(std::process::id()).unwrap();
        assert!(me > 0);
        assert_eq!(start_time(std::process::id()).unwrap(), me);
        assert!(start_time(u32::MAX).is_err());
    }
}
