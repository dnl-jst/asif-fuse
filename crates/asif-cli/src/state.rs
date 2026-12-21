//! Runtime state: which images are attached where, and by which server process.
//!
//! One JSON file per attached image lives in a directory that only its owner may enter. A
//! server leaves its last status next to it, for whoever asked it to stop.

use std::ffi::OsString;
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

use crate::util::{Failure, Result};

/// An attached image.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Session {
    /// The server process.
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
}

/// Identity of a process that stays unique when its pid is reused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Process {
    pub pid: u32,
    pub start_time: u64,
}

/// What a server has to say to whoever wants it to stop.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Status {
    /// It keeps running, because it could not follow a request to stop.
    Busy {
        /// Number of the request, counted from 1.
        request: u64,
        reason: String,
    },
    /// It ended, but not everything went well.
    Failed(String),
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
        })
    }

    pub fn process(&self) -> Process {
        Process {
            pid: self.pid,
            start_time: self.start_time,
        }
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
            && found.process() == s.process()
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

    /// Forget everything about the server `p`, whatever its target is.
    pub fn remove_of_process(&self, p: Process) -> Result<()> {
        let _lock = self.lock()?;
        let failed = |e: Errno| Failure::at(&self.path, io::Error::from(e));
        for entry in Dir::read_from(&self.dir).map_err(failed)? {
            let name = entry.map_err(failed)?.file_name().to_owned();
            let Some(name) = name.to_str().ok().filter(|n| n.ends_with(".json")) else {
                continue;
            };
            // Records of others must not get in the way, whatever is wrong with them.
            if let Ok(Some(found)) = self.read::<Session>(name)
                && found.process() == p
            {
                self.delete(name)?;
            }
        }
        self.delete(&p.status_name())
    }

    /// The last status of server `p`, if it left one.
    pub fn status(&self, p: Process) -> Result<Option<Status>> {
        self.read(&p.status_name())
    }

    pub fn save_status(&self, p: Process, status: &Status) -> Result<()> {
        let _lock = self.lock()?;
        self.write(&p.status_name(), status)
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
    use std::ffi::OsStr;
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
        }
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
