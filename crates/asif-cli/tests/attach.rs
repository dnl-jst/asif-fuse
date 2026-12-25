//! End-to-end tests of `asif attach` and `asif unmount` with real FUSE mounts.
//!
//! They run as a normal user. Without FUSE they report a skip; `ASIF_REQUIRE_FUSE=1` turns that
//! into a failure. Every test has its own state directory and removes its mounts even if it
//! fails.

#[path = "../../asif/tests/common/mod.rs"]
mod common;

use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{
    DirBuilderExt, FileExt, MetadataExt, OpenOptionsExt, PermissionsExt, symlink,
};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::{Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use asif::Storage;
use rustix::fs::FallocateFlags;
use rustix::process::{Pid, Signal};

use common::{Fault, ImageBuilder, Op, SimStorage, pseudo_random, sample};

const CS: usize = 32768;
const EPERM: i32 = 1;
const EIO: i32 = 5;
const EACCES: i32 = 13;
const ENOSPC: i32 = 28;
const EROFS: i32 = 30;
const EOPNOTSUPP: i32 = 95;
/// Upper limit for anything that is expected to happen soon.
const PATIENCE: Duration = Duration::from_secs(30);

// ---------------------------------------------------------------- fixture

struct Run {
    code: i32,
    out: String,
    err: String,
}

/// One mount table line: device number, mount point, options, type and source.
#[derive(Debug, Clone, PartialEq)]
struct Mount {
    point: PathBuf,
    options: String,
    fstype: String,
    source: String,
    super_options: String,
}

fn unescape(field: &str) -> OsString {
    let b = field.as_bytes();
    let (mut out, mut i) = (vec![], 0);
    while i < b.len() {
        if b[i] == b'\\' {
            out.push(u8::from_str_radix(&field[i + 1..i + 4], 8).unwrap());
            i += 4;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    OsString::from_vec(out)
}

/// All mounts at or below `root`.
fn mounts_below(root: &Path) -> Vec<Mount> {
    let table = fs::read("/proc/self/mountinfo").unwrap();
    String::from_utf8_lossy(&table)
        .lines()
        .filter_map(|line| {
            let f: Vec<&str> = line.split(' ').collect();
            let dash = f.iter().position(|x| *x == "-").unwrap();
            // Lines of other mounts may hold bytes that the lossy conversion replaced.
            let point = PathBuf::from(unescape(f[4]));
            point.starts_with(root).then(|| Mount {
                point,
                options: f[5].into(),
                fstype: f[dash + 1].into(),
                source: f[dash + 2].into(),
                super_options: f[dash + 3].into(),
            })
        })
        .collect()
}

/// Pids of background servers whose command line mentions `root`.
fn servers_below(root: &Path) -> Vec<u32> {
    let needle = root.as_os_str().as_bytes();
    fs::read_dir("/proc")
        .unwrap()
        .filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok())
        .filter(|pid| {
            let cmd = fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
            let mut args = cmd.split(|&b| b == 0);
            args.nth(1) == Some(b"__serve") && cmd.windows(needle.len()).any(|w| w == needle)
        })
        .collect()
}

/// Wait until process `pid` has ended with all its threads, as `asif` itself sees it: its command
/// line is empty as soon as its first thread has ended, while others may still hold the mount.
fn wait_ended(pid: u32) {
    let pid = rustix::process::Pid::from_raw(pid.cast_signed()).unwrap();
    let pidfd = match rustix::process::pidfd_open(pid, rustix::process::PidfdFlags::empty()) {
        Ok(fd) => fd,
        Err(rustix::io::Errno::SRCH) => return,
        Err(e) => panic!("cannot watch process {pid:?}: {e}"),
    };
    let timeout = rustix::event::Timespec::try_from(PATIENCE).unwrap();
    let mut fds = [rustix::event::PollFd::new(
        &pidfd,
        rustix::event::PollFlags::IN,
    )];
    loop {
        match rustix::event::poll(&mut fds, Some(&timeout)) {
            Ok(0) => panic!("timed out: process {pid:?} did not end"),
            Ok(_) => return,
            Err(rustix::io::Errno::INTR) => {}
            Err(e) => panic!("cannot wait for process {pid:?}: {e}"),
        }
    }
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + PATIENCE;
    while !done() {
        assert!(Instant::now() < deadline, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Held while a program is started. A new process has copies of all our open files until its
/// `exec`, so without this a file that a test has just closed could still be in use, because
/// another test starts something. This way nothing is left of it once a program has started.
static STARTING: Mutex<()> = Mutex::new(());

fn starting() -> MutexGuard<'static, ()> {
    STARTING.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What to use instead of the methods of [`Command`].
trait Start {
    fn start(&mut self) -> std::io::Result<Child>;
    fn run_status(&mut self) -> std::io::Result<ExitStatus>;
    fn run_output(&mut self) -> std::io::Result<Output>;
}

impl Start for Command {
    fn start(&mut self) -> std::io::Result<Child> {
        let _guard = starting();
        self.spawn()
    }

    fn run_status(&mut self) -> std::io::Result<ExitStatus> {
        self.start()?.wait()
    }

    fn run_output(&mut self) -> std::io::Result<Output> {
        self.stdin(Stdio::null());
        self.stdout(Stdio::piped()).stderr(Stdio::piped());
        self.start()?.wait_with_output()
    }
}

fn signal(pid: u32, name: &str) {
    let s = Command::new("kill")
        .arg(format!("-{name}"))
        .arg(pid.to_string())
        .run_status()
        .unwrap();
    assert!(s.success());
}

/// [`common::namespaces_usable`], which starts a program, while no other program starts.
fn namespaces_usable(options: &[&str]) -> bool {
    let _guard = starting();
    common::namespaces_usable(options)
}

/// A file system served by this process. Unprivileged, fuser unmounts it by starting
/// `fusermount3`, which has to wait its turn like any other program.
struct Served {
    unmounter: fuser::SessionUnmounter,
    session: Option<fuser::BackgroundSession>,
}

impl Served {
    fn new<FS: fuser::Filesystem>(fs: FS, dir: &Path, config: &fuser::Config) -> Self {
        let _guard = starting();
        let mut session = fuser::Session::new(fs, dir, config).unwrap();
        Served {
            unmounter: session.unmount_callable(),
            session: Some(session.spawn().unwrap()),
        }
    }
}

impl Drop for Served {
    fn drop(&mut self) {
        {
            let _guard = starting();
            if let Err(e) = self.unmounter.unmount() {
                eprintln!("could not unmount a test file system: {e}");
            }
        }
        // Waits a little for the session to end; nothing starts here any more.
        drop(self.session.take());
    }
}

/// A new mount namespace copies the mounts of all tests and keeps them in use, so the test that
/// creates one must run alone. It takes this lock for writing, all others for reading.
static NAMESPACES: RwLock<()> = RwLock::new(());

/// Released after the fixture has cleaned up.
enum Turn {
    Shared(#[allow(dead_code)] RwLockReadGuard<'static, ()>),
    Alone(#[allow(dead_code)] RwLockWriteGuard<'static, ()>),
}

/// A private playground: `mnt` to attach to, `run` as runtime directory.
struct Fixture {
    _turn: Turn,
    root: PathBuf,
    mnt: PathBuf,
    dir: Option<tempfile::TempDir>,
    watchdog: Watchdog,
}

/// Longest time a test may take. Direct access to a mount cannot be given a timeout, so if a
/// server stops answering, only ending it lets the test go on.
const TEST_LIMIT: Duration = Duration::from_secs(90);

/// All asif processes that work with the fixture at `root`, stopped and foreground ones too.
/// Those that hold keys cannot be dumped, which hides their program and environment; their
/// command line names the program and the paths, which are absolute in these tests.
fn asif_processes_below(root: &Path) -> Vec<u32> {
    let needle = root.as_os_str().as_bytes();
    let asif = Path::new(env!("CARGO_BIN_EXE_asif"));
    let mentions = |p: String| {
        let text = fs::read(p).unwrap_or_default();
        text.windows(needle.len()).any(|w| w == needle)
    };
    let is_asif = |pid: u32| match fs::read_link(format!("/proc/{pid}/exe")) {
        Ok(exe) => exe == asif,
        Err(e) if e.kind() == ErrorKind::PermissionDenied => {
            let cmd = fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
            cmd.split(|&b| b == 0).next() == Some(asif.as_os_str().as_bytes())
        }
        Err(_) => false,
    };
    fs::read_dir("/proc")
        .unwrap()
        .filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok())
        .filter(|&pid: &u32| {
            is_asif(pid)
                && (mentions(format!("/proc/{pid}/cmdline"))
                    || mentions(format!("/proc/{pid}/environ")))
        })
        .collect()
}

fn detach_mounts_below(root: &Path) {
    for m in mounts_below(root).iter().rev() {
        let _ = Command::new("fusermount3")
            .args(["-u", "-z", "--"])
            .arg(&m.point)
            .stderr(Stdio::null())
            .run_status();
    }
}

fn all_threads_stopped(pid: u32) -> bool {
    let threads = fs::read_dir(format!("/proc/{pid}/task")).unwrap();
    threads.into_iter().all(|thread| {
        let stat = fs::read_to_string(thread.unwrap().path().join("stat")).unwrap();
        // The state follows the name, which is in parentheses.
        stat.rsplit_once(") ").unwrap().1.starts_with('T')
    })
}

/// Does not start a program for that: before its `exec`, a child process closes its copies of
/// our open files, and for a file on a mount that waits for the server we want to end.
fn kill_processes_below(root: &Path) {
    for pid in asif_processes_below(root) {
        if let Some(pid) = Pid::from_raw(pid.cast_signed()) {
            let _ = rustix::process::kill_process(pid, Signal::KILL);
        }
    }
}

/// Ends all processes and mounts of a fixture if it outlives its limit. Must not wait for a
/// server in any way before all of them are dead.
struct Watchdog {
    /// Dropping it ends the thread.
    alive: Option<mpsc::Sender<()>>,
    /// Returns whether the limit was reached.
    thread: Option<JoinHandle<bool>>,
}

impl Watchdog {
    fn new(root: PathBuf, limit: Duration) -> Self {
        let (alive, ended) = mpsc::channel::<()>();
        let thread = std::thread::spawn(move || {
            let mut wait = limit;
            // The test may start further processes before it notices, so go on until it ends.
            while ended.recv_timeout(wait) == Err(mpsc::RecvTimeoutError::Timeout) {
                kill_processes_below(&root);
                detach_mounts_below(&root);
                wait = Duration::from_millis(100);
            }
            wait != limit
        });
        Watchdog {
            alive: Some(alive),
            thread: Some(thread),
        }
    }

    fn has_bitten(&mut self) -> bool {
        drop(self.alive.take());
        self.thread.take().is_some_and(|t| t.join().unwrap())
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        detach_mounts_below(&self.root);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !asif_processes_below(&self.root).is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        kill_processes_below(&self.root);
        if mounts_below(&self.root).is_empty() {
            drop(self.dir.take());
        } else if let Some(d) = self.dir.take() {
            // Never delete through a mount.
            let _ = d.keep();
        }
        if self.watchdog.has_bitten() && !std::thread::panicking() {
            panic!("the watchdog had to end this test");
        }
    }
}

impl Fixture {
    /// `None` after reporting a skip if FUSE cannot be used here.
    fn new() -> Option<Self> {
        let guard = NAMESPACES.read().unwrap_or_else(PoisonError::into_inner);
        Self::with(Turn::Shared(guard), TEST_LIMIT)
    }

    /// Like [`new`](Self::new), but no other test runs at the same time.
    fn alone() -> Option<Self> {
        let guard = NAMESPACES.write().unwrap_or_else(PoisonError::into_inner);
        Self::with(Turn::Alone(guard), TEST_LIMIT)
    }

    fn with(turn: Turn, limit: Duration) -> Option<Self> {
        let device = OpenOptions::new().read(true).write(true).open("/dev/fuse");
        let helper = Command::new("fusermount3").arg("-V").run_output();
        let reason = match (device, helper) {
            (Err(e), _) => format!("/dev/fuse is not usable: {e}"),
            (_, Err(e)) => format!("fusermount3 is not usable: {e}"),
            _ => {
                let dir = tempfile::tempdir().unwrap();
                let root = dir.path().canonicalize().unwrap();
                let mnt = root.join("mnt");
                fs::create_dir(&mnt).unwrap();
                fs::DirBuilder::new()
                    .mode(0o700)
                    .create(root.join("run"))
                    .unwrap();
                return Some(Fixture {
                    _turn: turn,
                    watchdog: Watchdog::new(root.clone(), limit),
                    root,
                    mnt,
                    dir: Some(dir),
                });
            }
        };
        assert!(
            std::env::var_os("ASIF_REQUIRE_FUSE").is_none_or(|v| v != "1"),
            "ASIF_REQUIRE_FUSE=1, but {reason}"
        );
        common::skip(&reason);
        None
    }

    fn state_dir(&self) -> PathBuf {
        self.root.join("run/asif-fuse")
    }

    fn state_files(&self) -> Vec<PathBuf> {
        match fs::read_dir(self.state_dir()) {
            Ok(d) => d.map(|e| e.unwrap().path()).collect(),
            Err(e) if e.kind() == ErrorKind::NotFound => vec![],
            Err(e) => panic!("{e}"),
        }
    }

    /// Where asif keeps the lock that `attach` and `unmount` take for `mnt`.
    fn lock_file(&self) -> PathBuf {
        let hash = self.mnt.as_os_str().as_bytes().iter();
        let hash = hash.fold(0xcbf2_9ce4_8422_2325_u64, |h, &b| {
            (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
        });
        self.state_dir().join(format!("{hash:016x}.lock"))
    }

    /// Attached and recorded, and the attach command has finished with the state.
    fn is_ready(&self) -> bool {
        let files = self.state_files();
        let has = |suffix| {
            files
                .iter()
                .any(|f| f.extension() == Some(OsStr::new(suffix)))
        };
        has("json") && !has("lock") && mounts_below(&self.root).len() == 1
    }

    fn image(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let p = self.root.join(name);
        fs::write(&p, bytes).unwrap();
        p
    }

    /// Point a command at this fixture's private state.
    fn isolate(&self, c: &mut Command) {
        c.env("XDG_RUNTIME_DIR", self.root.join("run"))
            .env("ASIF_STATE_DIR", self.state_dir());
    }

    fn command<S: AsRef<OsStr>>(&self, args: &[S]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_asif"));
        c.args(args).stdin(Stdio::null());
        self.isolate(&mut c);
        c
    }

    fn asif<S: AsRef<OsStr>>(&self, args: &[S]) -> Run {
        finish(&mut self.command(args))
    }

    fn attach(&self, image: &Path) -> Run {
        self.asif(&["attach".as_ref(), image, &self.mnt])
    }

    fn attach_ok(&self, image: &Path) -> u32 {
        let r = self.attach(image);
        assert_eq!((r.code, r.err.as_str()), (0, ""));
        self.server()
    }

    fn unmount(&self) -> Run {
        self.asif(&["unmount".as_ref(), self.mnt.as_path()])
    }

    /// The one background server of this fixture.
    fn server(&self) -> u32 {
        let v = servers_below(&self.root);
        assert_eq!(v.len(), 1, "{v:?}");
        v[0]
    }

    fn assert_attached(&self) {
        assert!(fs::read(self.mnt.join("disk.raw")).unwrap() == small_raw());
    }

    fn assert_nothing_left(&self) {
        assert_eq!(mounts_below(&self.root), vec![]);
        assert_eq!(servers_below(&self.root), Vec::<u32>::new());
        assert_eq!(self.state_files(), Vec::<PathBuf>::new());
    }

    /// Like [`assert_nothing_left`](Self::assert_nothing_left) for a server that is still ending.
    fn wait_nothing_left(&self) {
        wait_until("the server ends", || servers_below(&self.root).is_empty());
        self.assert_nothing_left();
    }
}

/// Run to the end with captured output. Output only ends once every process that holds the
/// pipes is gone, so a server that keeps them shows up as a timeout.
fn finish(c: &mut Command) -> Run {
    let child = c.stdout(Stdio::piped()).stderr(Stdio::piped()).start();
    let child = child.unwrap();
    let pid = child.id();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || tx.send(child.wait_with_output()));
    let o = rx.recv_timeout(PATIENCE);
    let o = o.unwrap_or_else(|_| panic!("{c:?} (pid {pid}) hangs"));
    let o = o.unwrap();
    let r = Run {
        code: o.status.code().unwrap(),
        out: String::from_utf8_lossy(&o.stdout).into_owned(),
        err: String::from_utf8_lossy(&o.stderr).into_owned(),
    };
    // Only shown if the test fails, whatever its assertion mentions.
    eprintln!("{c:?}\nexit code {}\n{}{}", r.code, r.out, r.err);
    r
}

macro_rules! fixture {
    () => {
        match Fixture::new() {
            Some(f) => f,
            None => return,
        }
    };
}

/// 8 chunks: 0 and 3 full, 5 unmapped, 6 partial (sector 0 only).
fn small_image() -> Vec<u8> {
    ImageBuilder::new()
        .full(0, &pseudo_random(1, CS))
        .full(3, &pseudo_random(2, CS))
        .unmapped(5)
        .partial(6, &pseudo_random(3, CS), &[1])
        .build()
}

fn small_raw() -> Vec<u8> {
    let mut raw = vec![0u8; 8 * CS];
    raw[..CS].copy_from_slice(&pseudo_random(1, CS));
    raw[3 * CS..4 * CS].copy_from_slice(&pseudo_random(2, CS));
    raw[6 * CS..6 * CS + 512].copy_from_slice(&pseudo_random(3, CS)[..512]);
    raw
}

// ---------------------------------------------------------------- content

#[test]
fn attach_shows_exactly_disk_raw() {
    let f = fixture!();
    let img = f.image("a.asif", &small_image());
    let r = f.attach(&img);
    assert_eq!((r.code, r.err.as_str()), (0, ""));
    assert_eq!(r.out, format!("{}\n", f.mnt.join("disk.raw").display()));

    // `ls -a` shows the raw entries, unlike `read_dir`.
    let ls = Command::new("ls")
        .arg("-a")
        .arg(&f.mnt)
        .run_output()
        .unwrap();
    let listed = String::from_utf8(ls.stdout).unwrap();
    let mut listed: Vec<&str> = listed.lines().collect();
    listed.sort();
    assert_eq!(listed, [".", "..", "disk.raw"]);

    let m = fs::symlink_metadata(f.mnt.join("disk.raw")).unwrap();
    assert!(m.is_file());
    assert_eq!(m.len(), 8 * CS as u64);
    assert_eq!(m.mode() & 0o7777, 0o400);
    let me = fs::metadata(&f.root).unwrap();
    assert_eq!((m.uid(), m.gid()), (me.uid(), me.gid()));
    let d = fs::metadata(&f.mnt).unwrap();
    assert!(d.is_dir());
    assert_eq!((d.uid(), d.gid()), (me.uid(), me.gid()));
    let e = fs::metadata(f.mnt.join("other")).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::NotFound);
}

#[test]
fn content_equals_the_image() {
    let f = fixture!();
    // The last sector of the last chunk is missing, so the size is not a multiple of 4096.
    let sectors = (8 * CS / 512 - 1) as u64;
    let last = pseudo_random(9, CS);
    let img = ImageBuilder::new()
        .size_sectors(sectors)
        .full(0, &pseudo_random(1, CS))
        .full(7, &last)
        .build();
    f.attach_ok(&f.image("a.asif", &img));
    let size = sectors as usize * 512;
    let mut want = vec![0u8; 8 * CS];
    want[..CS].copy_from_slice(&pseudo_random(1, CS));
    want[7 * CS..].copy_from_slice(&last);
    want.truncate(size);

    let disk = File::open(f.mnt.join("disk.raw")).unwrap();
    // Unaligned, across chunks, up to the end and past it.
    for (off, len) in [(0, 1), (511, 1026), (CS - 7, 20), (size - 5, 5)] {
        let mut b = vec![0xEE; len];
        disk.read_exact_at(&mut b, off as u64).unwrap();
        assert!(b == want[off..off + len], "{off}+{len}");
    }
    let mut b = [0u8; 100];
    assert_eq!(disk.read_at(&mut b, size as u64 - 10).unwrap(), 10);
    assert_eq!(disk.read_at(&mut b, size as u64).unwrap(), 0);
    assert_eq!(disk.read_at(&mut b, size as u64 + 4096).unwrap(), 0);

    std::thread::scope(|s| {
        for _ in 0..8 {
            s.spawn(|| assert!(fs::read(f.mnt.join("disk.raw")).unwrap() == want));
        }
    });
}

#[test]
fn everything_that_writes_is_refused_with_erofs() {
    let f = fixture!();
    f.attach_ok(&f.image("a.asif", &small_image()));
    let disk = f.mnt.join("disk.raw");
    let errno = |r: std::io::Result<()>| r.unwrap_err().raw_os_error();
    let open = |o: &mut OpenOptions, p: &Path| errno(o.open(p).map(drop));
    assert_eq!(open(OpenOptions::new().write(true), &disk), Some(EROFS));
    assert_eq!(
        open(OpenOptions::new().read(true).write(true), &disk),
        Some(EROFS)
    );
    assert_eq!(
        errno(File::create(f.mnt.join("new")).map(drop)),
        Some(EROFS)
    );
    assert_eq!(errno(fs::remove_file(&disk)), Some(EROFS));
    assert_eq!(
        errno(fs::set_permissions(
            &disk,
            fs::Permissions::from_mode(0o600)
        )),
        Some(EROFS)
    );
    f.assert_attached();
}

#[test]
fn defective_chunk_gives_eio_and_the_rest_stays_readable() {
    let f = fixture!();
    let img = ImageBuilder::new()
        .full(0, &pseudo_random(1, CS))
        .full(4, &pseudo_random(2, CS))
        .truncate_last_chunk(1000)
        .build();
    f.attach_ok(&f.image("a.asif", &img));
    let disk = File::open(f.mnt.join("disk.raw")).unwrap();
    let mut b = vec![0u8; 4096];
    let e = disk.read_at(&mut b, 4 * CS as u64 + 4096).unwrap_err();
    assert_eq!(e.raw_os_error(), Some(EIO));
    disk.read_exact_at(&mut b, 0).unwrap();
    assert!(b == pseudo_random(1, CS)[..4096]);
    drop(disk);
    assert_eq!(f.unmount().code, 0);
}

#[test]
fn mount_is_restricted_and_recognisable() {
    let f = fixture!();
    f.attach_ok(&f.image("a.asif", &small_image()));
    let m = mounts_below(&f.root);
    assert_eq!(m.len(), 1);
    assert_eq!(m[0].point, f.mnt);
    assert_eq!(
        (m[0].fstype.as_str(), m[0].source.as_str()),
        ("fuse.asif", "asif")
    );
    let options: Vec<&str> = m[0].options.split(',').collect();
    for o in ["ro", "nosuid", "nodev", "noexec"] {
        assert!(options.contains(&o), "{o}: {options:?}");
    }
    assert!(!m[0].super_options.contains("allow_other"), "{m:?}");
}

// ---------------------------------------------------------------- paths

#[test]
fn unusual_paths_work() {
    let f = fixture!();
    let names: [&[u8]; 3] = [
        "naïve café".as_bytes(),
        b"with space, comma\\",
        b"bytes \xff\n",
    ];
    for name in names {
        let dir = f.root.join(OsStr::from_bytes(name));
        fs::create_dir(&dir).unwrap();
        let img = dir.join("image é.asif");
        fs::write(&img, small_image()).unwrap();
        let mnt = dir.join("mount é");
        fs::create_dir(&mnt).unwrap();
        let r = f.asif(&["attach".as_ref(), img.as_path(), &mnt]);
        assert_eq!((r.code, r.err.as_str()), (0, ""), "{dir:?}");
        assert!(
            fs::read(mnt.join("disk.raw")).unwrap() == small_raw(),
            "{dir:?}"
        );
        let r = f.asif(&["unmount".as_ref(), mnt.as_path()]);
        assert_eq!((r.code, r.err.as_str()), (0, ""), "{dir:?}");
        f.assert_nothing_left();
    }
}

#[test]
fn image_without_write_permission_works() {
    let f = fixture!();
    let img = f.image("a.asif", &small_image());
    fs::set_permissions(&img, fs::Permissions::from_mode(0o400)).unwrap();
    f.attach_ok(&img);
    f.assert_attached();
}

#[test]
fn relative_paths_and_links_name_the_same_target() {
    let f = fixture!();
    f.image("a.asif", &small_image());
    symlink(&f.mnt, f.root.join("link")).unwrap();
    let r = finish(
        f.command(&["attach", "a.asif", "link"])
            .current_dir(&f.root),
    );
    assert_eq!((r.code, r.err.as_str()), (0, ""));
    f.assert_attached();
    let r = finish(f.command(&["unmount", "./mnt/"]).current_dir(&f.root));
    assert_eq!((r.code, r.err.as_str()), (0, ""));
    f.assert_nothing_left();
}

// ---------------------------------------------------------------- refusals

#[test]
fn defective_images_are_refused_and_nothing_stays() {
    let f = fixture!();
    let corrupt = ImageBuilder::new()
        .dir_versions(1, 1)
        .raw_dir_entry(0, 0, 99);
    let cases = [
        (
            f.image("text.asif", &[b'x'; 4096]),
            "text.asif: not an ASIF image",
        ),
        (
            f.image("bad.asif", &corrupt.build()),
            "bad.asif: corrupt ASIF image",
        ),
        (f.root.join("missing.asif"), "missing.asif: No such file"),
    ];
    for (img, message) in cases {
        for foreground in [false, true] {
            let mut args = vec!["attach".as_ref(), img.as_path(), &f.mnt];
            if foreground {
                args.push("--foreground".as_ref());
            }
            let r = f.asif(&args);
            assert_eq!(r.code, 1, "{message}: {}", r.err);
            assert!(r.err.starts_with("asif: /"), "{message}: {}", r.err);
            assert!(r.err.contains(message), "{message}: {}", r.err);
            assert_eq!(r.err.lines().count(), 1, "{message}: {}", r.err);
            assert_eq!(r.out, "");
            f.assert_nothing_left();
        }
    }
}

#[test]
fn unsuitable_targets_are_refused() {
    let f = fixture!();
    let img = f.image("a.asif", &small_image());
    let full = f.root.join("full");
    fs::create_dir(&full).unwrap();
    fs::write(full.join("x"), "x").unwrap();
    for (dir, message) in [
        (f.root.join("missing"), "missing: No such file"),
        (img.clone(), "a.asif: is not a directory"),
        (full, "full: is not empty"),
        (PathBuf::from("/proc"), "/proc: is already a mount point"),
    ] {
        let r = f.asif(&["attach".as_ref(), img.as_path(), &dir]);
        assert_eq!(r.code, 1, "{message}: {}", r.err);
        assert!(r.err.contains(message), "{message}: {}", r.err);
        f.assert_nothing_left();
    }
}

#[test]
fn second_attach_on_the_same_target_is_refused() {
    let f = fixture!();
    let img = f.image("a.asif", &small_image());
    let pid = f.attach_ok(&img);
    let r = f.attach(&img);
    assert_eq!(r.code, 1);
    assert!(
        r.err.contains("an image is already attached here"),
        "{}",
        r.err
    );
    assert_eq!(f.server(), pid);
    f.assert_attached();
    assert_eq!(f.unmount().code, 0);
    f.assert_nothing_left();
}

#[test]
fn simultaneous_attaches_on_one_target_leave_one_mount() {
    let f = fixture!();
    let img = f.image("a.asif", &small_image());
    let codes: Vec<i32> = std::thread::scope(|s| {
        let runs: Vec<_> = (0..6).map(|_| s.spawn(|| f.attach(&img).code)).collect();
        runs.into_iter().map(|r| r.join().unwrap()).collect()
    });
    assert_eq!(codes.iter().filter(|c| **c == 0).count(), 1, "{codes:?}");
    assert_eq!(mounts_below(&f.root).len(), 1);
    f.assert_attached();
    assert_eq!(f.unmount().code, 0);
    f.assert_nothing_left();
}

#[test]
fn target_claimed_by_another_attach_is_refused() {
    let f = fixture!();
    let img = f.image("a.asif", &small_image());
    // A dead mount must not be touched either: the other command may be about to replace it.
    let killed = f.attach_ok(&img);
    signal(killed, "KILL");
    wait_ended(killed);
    let dead = mounts_below(&f.root);
    assert_eq!(dead.len(), 1);
    let claim = File::create(f.lock_file()).unwrap();
    claim.lock().unwrap();
    let r = f.attach(&img);
    assert_eq!(r.code, 1);
    assert!(r.err.contains("in use by another"), "{}", r.err);
    assert_eq!(mounts_below(&f.root), dead);
    // The file is a leftover once nobody holds the lock.
    drop(claim);
    let r = f.attach(&img);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(f.state_files().len(), 1);
    f.assert_attached();
}

#[test]
fn a_pipe_as_target_is_refused_without_waiting_for_it() {
    let f = fixture!();
    let img = f.image("a.asif", &small_image());
    let pipe = f.root.join("pipe");
    let made = Command::new("mkfifo").arg(&pipe).run_status().unwrap();
    assert!(made.success());
    let r = f.asif(&["attach".as_ref(), img.as_path(), &pipe]);
    assert_eq!(r.code, 1);
    assert!(r.err.contains("pipe: is not a directory"), "{}", r.err);
    f.assert_nothing_left();
}

#[test]
fn attach_reports_and_removes_what_a_dead_server_left() {
    let f = fixture!();
    let img = f.image("a.asif", &small_image());
    let leave_failure = |detach: bool| {
        let pid = f.attach_ok(&img);
        let state = fs::read_to_string(f.state_files().remove(0)).unwrap();
        let start = state.split_once("\"start_time\":").unwrap().1;
        let start = start.split(',').next().unwrap();
        signal(pid, "KILL");
        wait_ended(pid);
        if detach {
            fusermount(&["-u"], &f.mnt);
        }
        let status = f.state_dir().join(format!("{pid}-{start}.status"));
        fs::write(status, "{\"Failed\":\"final words\"}").unwrap();
        pid
    };
    for detach in [false, true] {
        let old = leave_failure(detach);
        let r = f.attach(&img);
        assert_eq!(r.code, 0, "{}", r.err);
        assert!(r.err.contains(&format!("process {old} ")), "{}", r.err);
        assert!(r.err.contains("mnt: final words"), "{}", r.err);
        assert_eq!(f.state_files().len(), 1, "the old status is gone");
        f.assert_attached();
        assert_eq!(f.unmount().code, 0);
        f.assert_nothing_left();
    }
}

// ---------------------------------------------------------------- unmount

#[test]
fn unmount_removes_mount_process_and_state() {
    let f = fixture!();
    f.attach_ok(&f.image("a.asif", &small_image()));
    assert_eq!(f.state_files().len(), 1);
    let r = f.unmount();
    assert_eq!((r.code, r.out.as_str(), r.err.as_str()), (0, "", ""));
    f.assert_nothing_left();
}

#[test]
fn unmount_of_a_file_system_in_use_fails_and_can_be_retried() {
    let f = fixture!();
    let pid = f.attach_ok(&f.image("a.asif", &small_image()));
    let open = File::open(f.mnt.join("disk.raw")).unwrap();
    for _ in 0..2 {
        let started = Instant::now();
        let r = f.unmount();
        assert!(started.elapsed() < Duration::from_secs(9), "not bounded");
        assert_eq!(r.code, 1);
        assert!(r.err.contains("mnt: still in use"), "{}", r.err);
        assert_eq!(f.server(), pid);
        assert_eq!(mounts_below(&f.root).len(), 1);
        f.assert_attached();
    }
    let mut b = [0u8; 512];
    open.read_exact_at(&mut b, 0).unwrap();
    assert!(b == small_raw()[..512]);
    drop(open);
    let r = f.unmount();
    assert_eq!((r.code, r.err.as_str()), (0, ""));
    f.assert_nothing_left();
}

#[test]
fn unmount_waits_a_moment_for_the_last_user() {
    let f = fixture!();
    let pid = f.attach_ok(&f.image("a.asif", &small_image()));
    let open = File::open(f.mnt.join("disk.raw")).unwrap();
    signal(pid, "TERM");
    std::thread::sleep(Duration::from_millis(150));
    drop(open);
    // No second request is needed.
    f.wait_nothing_left();
}

#[test]
fn unmount_where_nothing_is_attached_is_an_error() {
    let f = fixture!();
    for (dir, message) in [
        (f.mnt.clone(), "mnt: nothing is attached here"),
        (f.root.join("missing"), "missing: nothing is attached here"),
        (PathBuf::from("/proc"), "/proc: nothing is attached here"),
    ] {
        let r = f.asif(&["unmount".as_ref(), dir.as_path()]);
        assert_eq!(r.code, 1, "{message}");
        assert!(r.err.contains(message), "{message}: {}", r.err);
    }
    assert!(Path::new("/proc/self").exists());
}

// ---------------------------------------------------------------- background process

#[test]
fn server_is_fully_detached() {
    let f = fixture!();
    let img = f.image("a.asif", &small_image());
    let secret = f.image("inherited", b"x");
    // `finish` captures stdout and stderr like `$(...)` and would report a hang. bash, because
    // dash (`sh` on Debian and Ubuntu) only redirects descriptors 0 to 9, and 23 is above them.
    let mut c = Command::new("bash");
    c.arg("-c")
        .arg("exec 7<\"$1\" 23<\"$1\"; exec \"$0\" attach \"$2\" \"$3\"")
        .arg(env!("CARGO_BIN_EXE_asif"))
        .args([&secret, &img, &f.mnt])
        .current_dir(&f.root);
    f.isolate(&mut c);
    let r = finish(&mut c);
    assert_eq!((r.code, r.err.as_str()), (0, ""));

    let pid = f.server();
    let proc = PathBuf::from(format!("/proc/{pid}"));
    assert_eq!(fs::read_link(proc.join("cwd")).unwrap(), Path::new("/"));
    let stat = fs::read_to_string(proc.join("stat")).unwrap();
    let fields: Vec<&str> = stat.rsplit_once(") ").unwrap().1.split(' ').collect();
    assert_eq!(fields[3], pid.to_string(), "leads its own session");
    assert_eq!(fields[4], "0", "has no controlling terminal");
    for fd in 0..3 {
        let to = fs::read_link(proc.join(format!("fd/{fd}"))).unwrap();
        assert_eq!(to, Path::new("/dev/null"), "descriptor {fd}");
    }
    for fd in fs::read_dir(proc.join("fd")).unwrap() {
        let to = fs::read_link(fd.unwrap().path()).unwrap();
        assert_ne!(to, secret, "inherited descriptor");
        assert!(!to.to_string_lossy().starts_with("pipe:"), "{to:?}");
    }
    let threads: Vec<String> = fs::read_dir(proc.join("task"))
        .unwrap()
        .map(|t| fs::read_to_string(t.unwrap().path().join("comm")).unwrap())
        .filter(|n| n.trim() != "fuser-bg" && n.starts_with("fuser-"))
        .collect();
    assert_eq!(threads.len(), 4, "{threads:?}");
}

#[test]
fn sigterm_ends_the_server_cleanly_unless_the_file_system_is_in_use() {
    let f = fixture!();
    let img = f.image("a.asif", &small_image());
    for name in ["TERM", "INT", "HUP"] {
        let pid = f.attach_ok(&img);
        let open = File::open(f.mnt.join("disk.raw")).unwrap();
        signal(pid, name);
        // The refused request is recorded next to the session.
        wait_until("the request is answered", || f.state_files().len() == 2);
        f.assert_attached();
        assert_eq!(f.server(), pid);
        drop(open);
        signal(pid, name);
        f.wait_nothing_left();
    }
}

#[test]
fn killed_server_is_cleaned_up_by_unmount() {
    let f = fixture!();
    let img = f.image("a.asif", &small_image());
    let pid = f.attach_ok(&img);
    // Keeps the dead mount busy, so only a lazy unmount can remove it.
    let open = File::open(f.mnt.join("disk.raw")).unwrap();
    signal(pid, "KILL");
    wait_ended(pid);
    assert_eq!(mounts_below(&f.root).len(), 1);
    let r = f.unmount();
    assert_eq!((r.code, r.err.as_str()), (0, ""));
    assert!(r.out.contains("was no longer running"), "{}", r.out);
    assert!(r.out.contains("detached the dead mount"), "{}", r.out);
    f.assert_nothing_left();
    drop(open);
    f.attach_ok(&img);
    f.assert_attached();
}

#[test]
fn killed_server_does_not_block_a_new_attach() {
    let f = fixture!();
    let img = f.image("a.asif", &small_image());
    let killed = f.attach_ok(&img);
    signal(killed, "KILL");
    wait_ended(killed);
    let r = f.attach(&img);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(r.err.contains("no longer running; unmounted"), "{}", r.err);
    assert_eq!(mounts_below(&f.root).len(), 1);
    f.assert_attached();
    assert_eq!(f.unmount().code, 0);
    f.assert_nothing_left();
}

/// Unmounts with `fusermount3` behind the back of `asif`. In CI an unmount right after a file was
/// closed has twice failed as busy although no process of ours had anything open there (see
/// [`holders`]), so a busy mount is tried again for a while, and each try is reported.
fn fusermount(args: &[&str], dir: &Path) {
    let deadline = Instant::now() + PATIENCE;
    loop {
        let o = Command::new("fusermount3")
            .env("LC_ALL", "C")
            .args(args)
            .arg(dir)
            .run_output()
            .unwrap();
        if o.status.success() {
            return;
        }
        let err = String::from_utf8_lossy(&o.stderr);
        let busy = err.contains("Device or resource busy");
        assert!(busy && Instant::now() < deadline, "{err}");
        let found = holders(dir);
        let _ = writeln!(
            std::io::stderr(),
            "note: {} was busy, trying again; open there: {found:?}",
            dir.display()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The processes that we can see with a file, working directory or root below `dir`.
fn holders(dir: &Path) -> Vec<String> {
    let mut found = Vec::new();
    let Ok(procs) = fs::read_dir("/proc") else {
        return found;
    };
    for p in procs.flatten() {
        let pid = p.path();
        if !p.file_name().as_bytes().iter().all(u8::is_ascii_digit) {
            continue;
        }
        let comm = fs::read_to_string(pid.join("comm")).unwrap_or_default();
        let fds = fs::read_dir(pid.join("fd")).into_iter().flatten().flatten();
        let links = fds
            .map(|e| e.path())
            .chain([pid.join("cwd"), pid.join("root")]);
        for link in links {
            if let Ok(target) = fs::read_link(&link)
                && target.starts_with(dir)
            {
                found.push(format!(
                    "{} ({}): {}",
                    link.display(),
                    comm.trim(),
                    target.display()
                ));
            }
        }
    }
    found
}

#[test]
fn server_ends_when_the_mount_is_removed_from_outside() {
    let f = fixture!();
    let img = f.image("a.asif", &small_image());
    f.attach_ok(&img);
    fusermount(&["-u"], &f.mnt);
    f.wait_nothing_left();
    f.attach_ok(&img);
    assert_eq!(f.unmount().code, 0);
    f.assert_nothing_left();
}

/// Whether the kernel knows STATX_MNT_ID_UNIQUE (6.8 and newer).
fn has_unique_mount_ids() -> bool {
    let wanted = rustix::fs::StatxFlags::from_bits_retain(0x4000);
    let flags = rustix::fs::AtFlags::empty();
    rustix::fs::statx(rustix::fs::CWD, "/", flags, wanted)
        .is_ok_and(|s| s.stx_mask & wanted.bits() != 0)
}

#[test]
fn server_ends_and_cleans_up_when_the_connection_is_aborted() {
    let f = fixture!();
    f.attach_ok(&f.image("a.asif", &small_image()));
    let device = fs::metadata(&f.mnt).unwrap().dev();
    // FUSE uses anonymous devices: major 0, the minor number names the connection.
    let minor = (device & 0xff) | ((device >> 12) & 0xf_ff00);
    let abort = format!("/sys/fs/fuse/connections/{minor}/abort");
    if let Err(e) = fs::write(&abort, "1") {
        common::skip(&format!("cannot abort a connection through {abort}: {e}"));
        return;
    }
    if !has_unique_mount_ids() {
        // The server cannot be sure that the dead mount is its own, so it leaves it to us.
        wait_until("the server ends", || servers_below(&f.root).is_empty());
        assert_eq!(f.unmount().code, 0);
    }
    f.wait_nothing_left();
}

#[test]
fn state_without_server_and_mount_is_cleaned_up() {
    let f = fixture!();
    let img = f.image("a.asif", &small_image());
    let leave_stale_state = || {
        let killed = f.attach_ok(&img);
        signal(killed, "KILL");
        wait_ended(killed);
        fusermount(&["-u"], &f.mnt);
        assert_eq!(f.state_files().len(), 1);
    };
    leave_stale_state();
    let r = f.unmount();
    assert_eq!((r.code, r.err.as_str()), (0, ""));
    assert!(r.out.contains("was no longer running"), "{}", r.out);
    assert!(r.out.contains("the mount was already gone"), "{}", r.out);
    f.assert_nothing_left();

    leave_stale_state();
    let r = f.attach(&img);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(r.err.contains("the mount was already gone"), "{}", r.err);
    assert_eq!(f.state_files().len(), 1);
    f.assert_attached();

    // Even the directory itself may be gone.
    let killed = f.server();
    signal(killed, "KILL");
    wait_ended(killed);
    fusermount(&["-u"], &f.mnt);
    fs::remove_dir(&f.mnt).unwrap();
    let r = f.unmount();
    assert_eq!((r.code, r.err.as_str()), (0, ""));
    f.assert_nothing_left();
}

#[test]
fn lazily_detached_server_is_reported_until_its_last_user_is_gone() {
    let f = fixture!();
    let img = f.image("a.asif", &small_image());
    let old = f.attach_ok(&img);
    let open = File::open(f.mnt.join("disk.raw")).unwrap();
    fusermount(&["-u", "-z"], &f.mnt);
    let r = f.unmount();
    assert_eq!(r.code, 1);
    assert!(r.err.contains("still in use"), "{}", r.err);
    assert!(r.err.contains("already detached"), "{}", r.err);

    // The target is free again; the old server must not touch the new one's state.
    let r = f.attach(&img);
    assert_eq!((r.code, r.err.as_str()), (0, ""));
    assert_eq!(servers_below(&f.root).len(), 2);
    drop(open);
    wait_until("the old server ends", || {
        !servers_below(&f.root).contains(&old)
    });
    f.assert_attached();
    let r = f.unmount();
    assert_eq!((r.code, r.err.as_str()), (0, ""));
    f.wait_nothing_left();
}

#[test]
fn use_in_another_mount_namespace_is_reported() {
    let Some(f) = Fixture::alone() else { return };
    let pid = f.attach_ok(&f.image("a.asif", &small_image()));
    // The new namespace gets copies of all mounts, which ours does not reach.
    let mut holder = Command::new("unshare");
    holder.args(["--user", "--mount", "sh", "-c", "echo; exec sleep 600"]);
    let holder = holder.stdout(Stdio::piped()).stderr(Stdio::null()).start();
    let Ok(holder) = holder else {
        common::skip_without_namespaces("unshare is not installed");
        return;
    };
    let mut holder = KillOnDrop(holder);
    let mut line = [0u8; 1];
    let stdout = holder.0.stdout.as_mut().unwrap();
    if stdout.read(&mut line).unwrap() == 0 {
        common::skip_without_namespaces("user namespaces are not available");
        return;
    }
    let r = f.unmount();
    assert_eq!(r.code, 1);
    assert!(r.err.contains("still in use elsewhere"), "{}", r.err);
    assert_eq!(mounts_below(&f.root), vec![]);
    assert_eq!(f.server(), pid);
    drop(holder);
    f.wait_nothing_left();
}

/// Replace the mount of a stopped server, so that the new mount gets the old device number, and
/// let the old server continue. `meanwhile` runs while the old server is stopped.
fn replace_the_mount_of_a_stopped_server(meanwhile: impl Fn(&Fixture, u32)) {
    // Alone, because every other mount could take the device number.
    let Some(f) = Fixture::alone() else { return };
    let img = f.image("a.asif", &small_image());
    for _ in 0..5 {
        let old = f.attach_ok(&img);
        let device = fs::metadata(&f.mnt).unwrap().dev();
        signal(old, "STOP");
        meanwhile(&f, old);
        fusermount(&["-u"], &f.mnt);
        let r = f.attach(&img);
        assert_eq!((r.code, r.err.as_str()), (0, ""));
        let same = fs::metadata(&f.mnt).unwrap().dev() == device;
        signal(old, "CONT");
        wait_until("the old server ends", || {
            !servers_below(&f.root).contains(&old)
        });
        assert_eq!(mounts_below(&f.root).len(), 1, "the new mount vanished");
        f.assert_attached();
        let r = f.unmount();
        assert_eq!((r.code, r.err.as_str()), (0, ""));
        f.assert_nothing_left();
        if same {
            return;
        }
    }
    common::skip("the kernel never reused the device number of the mount");
}

#[test]
fn an_ending_server_leaves_a_newer_mount_alone() {
    replace_the_mount_of_a_stopped_server(|_, _| {});
}

#[test]
fn a_pending_signal_does_not_hit_a_newer_mount() {
    replace_the_mount_of_a_stopped_server(|_, old| signal(old, "TERM"));
}

#[test]
fn an_unmount_that_timed_out_does_not_hit_a_newer_mount() {
    replace_the_mount_of_a_stopped_server(|f, _| {
        let r = f.unmount();
        assert_eq!(r.code, 1);
        assert!(r.err.contains("did not react"), "{}", r.err);
    });
}

#[test]
fn server_refuses_a_directory_that_does_not_show_its_mount() {
    let f = fixture!();
    let img = f.image("a.asif", &small_image());
    let link = f.root.join("link");
    symlink(&f.mnt, &link).unwrap();
    let r = f.asif(&["__serve".as_ref(), img.as_path(), &link]);
    assert_eq!(r.code, 1);
    assert!(!r.out.contains("ready"), "{}", r.out);
    assert!(
        r.err.contains("link: the mount did not appear"),
        "{}",
        r.err
    );
    f.assert_nothing_left();
}

#[test]
fn attach_does_not_wait_for_a_stopped_server() {
    let f = fixture!();
    let img = f.image("a.asif", &small_image());
    let pid = f.attach_ok(&img);
    fs::remove_file(f.state_files().remove(0)).unwrap();
    signal(pid, "STOP");
    let r = f.attach(&img);
    assert_eq!(r.code, 1);
    assert!(r.err.contains("already attached here"), "{}", r.err);
    signal(pid, "CONT");
    f.assert_attached();
}

/// A mount like ours whose server takes requests for `statfs` but answers none of them until it
/// is dropped.
struct DeafMount {
    release: Option<mpsc::Sender<()>>,
    session: Option<Served>,
}

struct Deaf(Mutex<mpsc::Receiver<()>>);

impl fuser::Filesystem for Deaf {
    fn statfs(&self, _: &fuser::Request, _: fuser::INodeNo, reply: fuser::ReplyStatfs) {
        let _ = self.0.lock().unwrap().recv();
        reply.statfs(0, 0, 0, 0, 0, 512, 255, 0);
    }
}

impl DeafMount {
    fn new(dir: &Path) -> Self {
        let (release, released) = mpsc::channel();
        let mut config = fuser::Config::default();
        config.mount_options = vec![
            fuser::MountOption::Subtype("asif".into()),
            fuser::MountOption::RO,
        ];
        config.n_threads = Some(4);
        let deaf = Deaf(Mutex::new(released));
        DeafMount {
            release: Some(release),
            session: Some(Served::new(deaf, dir, &config)),
        }
    }
}

impl Drop for DeafMount {
    fn drop(&mut self) {
        // Nobody who waits for an answer can end before this.
        drop(self.release.take());
        drop(self.session.take());
    }
}

#[test]
fn a_request_without_an_answer_does_not_keep_a_command_from_ending() {
    let f = fixture!();
    let img = f.image("a.asif", &small_image());
    let deaf = DeafMount::new(&f.mnt);
    let begin = Instant::now();
    let r = f.attach(&img);
    assert_eq!(r.code, 1);
    assert!(r.err.contains("already attached here"), "{}", r.err);

    let user = File::open(&f.mnt).unwrap();
    let r = f.unmount();
    assert_eq!(r.code, 1);
    assert!(r.err.contains("still in use"), "{}", r.err);
    assert!(begin.elapsed() < Duration::from_secs(15));
    drop(user);
    drop(deaf);
}

#[test]
fn unmount_waits_for_another_command_on_the_same_directory() {
    let f = fixture!();
    let pid = f.attach_ok(&f.image("a.asif", &small_image()));
    let claim = File::create(f.lock_file()).unwrap();
    claim.lock().unwrap();
    std::thread::scope(|s| {
        let unmount = s.spawn(|| f.unmount());
        std::thread::sleep(Duration::from_millis(500));
        let early = unmount.is_finished() || servers_below(&f.root) != [pid];
        drop(claim);
        let r = unmount.join().unwrap();
        assert!(!early, "it did not wait");
        assert_eq!((r.code, r.err.as_str()), (0, ""));
    });
    f.assert_nothing_left();
}

#[test]
fn unmount_works_without_record_while_the_server_is_stopped() {
    let f = fixture!();
    let pid = f.attach_ok(&f.image("a.asif", &small_image()));
    fs::remove_file(f.state_files().remove(0)).unwrap();
    signal(pid, "STOP");
    let r = f.unmount();
    assert_eq!((r.code, r.err.as_str()), (0, ""));
    assert_eq!(mounts_below(&f.root), vec![]);
    signal(pid, "CONT");
    f.wait_nothing_left();
}

#[test]
fn watchdog_ends_a_test_whose_server_does_not_answer() {
    let guard = NAMESPACES.read().unwrap_or_else(PoisonError::into_inner);
    let limit = Duration::from_secs(2);
    let Some(f) = Fixture::with(Turn::Shared(guard), limit) else {
        return;
    };
    let root = f.root.clone();
    let pid = f.attach_ok(&f.image("a.asif", &small_image()));
    // An open file makes it harder: every child process has to close its copy.
    let disk = File::open(f.mnt.join("disk.raw")).unwrap();
    // Not through `signal`: closing the copy in its child would already settle that question.
    let server = Pid::from_raw(pid.cast_signed()).unwrap();
    rustix::process::kill_process(server, Signal::STOP).unwrap();
    // Until then a thread may still answer.
    wait_until("all threads are stopped", || all_threads_stopped(pid));
    let begin = Instant::now();
    // Blocks until the watchdog ends the server.
    disk.read_at(&mut [0u8; 512], 0).unwrap_err();
    drop(disk);
    assert!(begin.elapsed() < Duration::from_secs(20));
    let end = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(f))).unwrap_err();
    let text = end.downcast_ref::<&str>().unwrap();
    assert!(text.contains("watchdog had to end"), "{text}");
    assert_eq!(mounts_below(&root), vec![]);
    assert_eq!(asif_processes_below(&root), Vec::<u32>::new());
    assert!(!root.exists());
}

// ---------------------------------------------------------------- state

struct KillOnDrop(Child);
impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn a_reused_pid_is_never_signalled() {
    let f = fixture!();
    let server = f.attach_ok(&f.image("a.asif", &small_image()));
    // Start times count in ticks of 10 ms. A real reuse of a pid takes far longer than one tick.
    std::thread::sleep(Duration::from_millis(50));
    let mut other = KillOnDrop(Command::new("sleep").arg("600").start().unwrap());
    let state = f.state_files().remove(0);
    let text = fs::read_to_string(&state).unwrap();
    let forged = text.replace(
        &format!("\"pid\":{server},"),
        &format!("\"pid\":{},", other.0.id()),
    );
    assert_ne!(forged, text);
    fs::write(&state, forged).unwrap();

    let r = f.unmount();
    assert_eq!((r.code, r.err.as_str()), (0, ""));
    assert!(r.out.contains("was no longer running"), "{}", r.out);
    assert!(
        other.0.try_wait().unwrap().is_none(),
        "innocent process killed"
    );
    f.wait_nothing_left();
}

#[test]
fn mount_without_usable_state_can_still_be_unmounted() {
    let f = fixture!();
    let img = f.image("a.asif", &small_image());
    for damaged in [false, true] {
        f.attach_ok(&img);
        let state = f.state_files().remove(0);
        if damaged {
            fs::write(&state, "{ nonsense").unwrap();
        } else {
            fs::remove_file(&state).unwrap();
        }
        let open = File::open(f.mnt.join("disk.raw")).unwrap();
        let r = f.unmount();
        assert_eq!(r.code, 1);
        assert!(r.err.contains("still in use"), "{}", r.err);
        f.assert_attached();
        drop(open);
        let r = f.unmount();
        assert_eq!(r.code, 0, "{}", r.err);
        assert!(r.out.contains("no session was recorded"), "{}", r.out);
        f.wait_nothing_left();
    }
}

#[test]
fn a_mount_that_cannot_be_recorded_is_removed_again() {
    let f = fixture!();
    let img = f.image("a.asif", &small_image());
    f.attach_ok(&img);
    let state = f.state_files().remove(0);
    assert_eq!(f.unmount().code, 0);
    fs::create_dir(&state).unwrap(); // cannot be replaced by a file
    for extra in [None, Some("--foreground")] {
        let mut args = vec!["attach".as_ref(), img.as_path(), &f.mnt];
        args.extend(extra.map(Path::new));
        let r = f.asif(&args);
        assert_eq!(r.code, 1);
        assert!(r.err.contains(".json: "), "{}", r.err);
        assert_eq!(r.out, "");
        assert_eq!(mounts_below(&f.root), vec![]);
        assert_eq!(servers_below(&f.root), Vec::<u32>::new());
        assert_eq!(f.state_files(), std::slice::from_ref(&state));
    }
}

#[test]
fn server_gives_up_if_nobody_waits_for_it() {
    let f = fixture!();
    let img = f.image("a.asif", &small_image());
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let mut c = f.command(&["__serve".as_ref(), img.as_path(), &f.mnt]);
    let status = c.stdout(writer).stderr(Stdio::null()).run_status().unwrap();
    assert_eq!(status.code(), Some(1));
    f.assert_nothing_left();
}

#[test]
fn a_failure_reported_by_an_ended_server_is_passed_on_once() {
    let f = fixture!();
    let pid = f.attach_ok(&f.image("a.asif", &small_image()));
    let state = fs::read_to_string(f.state_files().remove(0)).unwrap();
    let start = state.split_once("\"start_time\":").unwrap().1;
    let start = start.split(',').next().unwrap();
    signal(pid, "KILL");
    wait_ended(pid);
    let status = f.state_dir().join(format!("{pid}-{start}.status"));
    fs::write(status, "{\"Failed\":\"final words\"}").unwrap();
    let r = f.unmount();
    assert_eq!(r.code, 1);
    assert!(r.err.contains("mnt: final words"), "{}", r.err);
    assert!(r.out.contains("no longer running; unmounted"), "{}", r.out);
    f.assert_nothing_left();
}

#[test]
fn state_directory_is_private() {
    let f = fixture!();
    f.attach_ok(&f.image("a.asif", &small_image()));
    let mode = |p: &Path| fs::metadata(p).unwrap().mode() & 0o7777;
    assert_eq!(mode(&f.state_dir()), 0o700);
    assert_eq!(mode(&f.state_files()[0]), 0o600);
}

#[test]
fn unsafe_state_directories_are_refused() {
    let f = fixture!();
    let img = f.image("a.asif", &small_image());
    let state = f.state_dir();
    let refused = |message: &str| {
        for args in [
            &["attach".as_ref(), img.as_path(), &f.mnt][..],
            &["unmount".as_ref(), &f.mnt],
        ] {
            let r = f.asif(args);
            assert_eq!(r.code, 1, "{message}");
            assert!(r.err.contains("run/asif-fuse: "), "{}", r.err);
            assert!(r.err.contains(message), "{message}: {}", r.err);
        }
        assert_eq!(mounts_below(&f.root), vec![]);
        assert_eq!(servers_below(&f.root), Vec::<u32>::new());
    };
    let elsewhere = f.root.join("elsewhere");
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&elsewhere)
        .unwrap();
    symlink(&elsewhere, &state).unwrap();
    refused("symbolic link");
    fs::remove_file(&state).unwrap();

    fs::write(&state, "").unwrap();
    refused("not a directory");
    fs::remove_file(&state).unwrap();

    fs::create_dir(&state).unwrap();
    for mode in [0o750, 0o707, 0o701] {
        fs::set_permissions(&state, fs::Permissions::from_mode(mode)).unwrap();
        refused("accessible to other users");
    }
}

#[test]
fn runtime_directory_decides_the_place_and_must_be_set() {
    let f = fixture!();
    if fs::metadata("/proc/self").unwrap().uid() == 0 {
        common::skip("root always uses /run/asif-fuse");
        return;
    }
    let img = f.image("a.asif", &small_image());
    let args = ["attach".as_ref(), img.as_path(), &f.mnt];
    let r = finish(f.command(&args).env_remove("ASIF_STATE_DIR"));
    assert_eq!((r.code, r.err.as_str()), (0, ""));
    assert_eq!(f.state_files().len(), 1);
    assert_eq!(f.unmount().code, 0);

    for unset in [true, false] {
        let mut c = f.command(&args);
        c.env_remove("ASIF_STATE_DIR");
        if unset {
            c.env_remove("XDG_RUNTIME_DIR");
        } else {
            c.env("XDG_RUNTIME_DIR", "relative/dir")
                .current_dir(&f.root);
        }
        let r = finish(&mut c);
        assert_eq!(r.code, 1);
        assert!(r.err.contains("XDG_RUNTIME_DIR"), "{}", r.err);
        f.assert_nothing_left();
    }
}

// ---------------------------------------------------------------- writing

/// Like [`small_image`], but with directory versions that allow writing.
fn writable_image() -> Vec<u8> {
    ImageBuilder::new()
        .dir_versions(1, 2)
        .full(0, &pseudo_random(1, CS))
        .full(3, &pseudo_random(2, CS))
        .unmapped(5)
        .partial(6, &pseudo_random(3, CS), &[1])
        .build()
}

/// 24 chunks of 1 MiB and an odd rest, all empty.
fn large_image() -> (Vec<u8>, usize) {
    const MIB: u64 = 1 << 20;
    let size = 24 * MIB + 77 * 512;
    let image = ImageBuilder::with_chunk_size(MIB)
        .dir_versions(1, 2)
        .size_sectors(size / 512)
        .build();
    (image, size as usize)
}

impl Fixture {
    fn disk(&self) -> PathBuf {
        self.mnt.join("disk.raw")
    }

    /// Attach for writing at `dir`.
    fn attach_writable_at(&self, image: &Path, dir: &Path) -> Run {
        let args = ["attach".as_ref(), "--experimental-write".as_ref()];
        self.asif(&[args[0], args[1], image.as_os_str(), dir.as_os_str()])
    }

    /// Attach for writing and return the server and an open file.
    fn attach_writable(&self, image: &Path) -> (u32, File) {
        let r = self.attach_writable_at(image, &self.mnt);
        assert_eq!(r.code, 0, "{}", r.err);
        (self.server(), open_rw(&self.disk()))
    }

    fn unmount_ok(&self) {
        let r = self.unmount();
        assert_eq!((r.code, r.out.as_str(), r.err.as_str()), (0, "", ""));
        self.assert_nothing_left();
    }

    /// Another directory to attach to.
    fn other(&self) -> PathBuf {
        let dir = self.root.join("other");
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// The image has no problems and exactly this content.
    fn assert_content(&self, image: &Path, want: &[u8]) {
        let r = self.asif(&["check".as_ref(), image]);
        assert_eq!(r.code, 0, "{}{}", r.out, r.err);
        assert!(r.out.contains("No problems found"), "{}", r.out);
        let raw = self.root.join("check.raw");
        let r = self.asif(&["to-raw".as_ref(), "--force".as_ref(), image, &raw]);
        assert_eq!(r.code, 0, "{}", r.err);
        assert_equal(&fs::read(&raw).unwrap(), want);
    }
}

fn open_rw(path: &Path) -> File {
    let file = OpenOptions::new().read(true).write(true).open(path);
    file.unwrap()
}

fn assert_equal(got: &[u8], want: &[u8]) {
    assert_eq!(got.len(), want.len(), "length");
    let differs = got.iter().zip(want).position(|(a, b)| a != b);
    assert_eq!(differs, None, "position of the first difference");
}

fn errno_of<T>(r: std::io::Result<T>) -> Option<i32> {
    match r {
        Ok(_) => None,
        Err(e) => Some(e.raw_os_error().unwrap()),
    }
}

/// A FUSE file system with the single file `a.asif`, whose storage can be made to fail.
struct FaultyFs(SimStorage);

impl FaultyFs {
    fn attr(&self, ino: fuser::INodeNo) -> fuser::FileAttr {
        let root = ino == fuser::INodeNo::ROOT;
        let time = std::time::UNIX_EPOCH;
        fuser::FileAttr {
            ino,
            size: self.0.len().unwrap(),
            blocks: 0,
            atime: time,
            mtime: time,
            ctime: time,
            crtime: time,
            kind: if root {
                fuser::FileType::Directory
            } else {
                fuser::FileType::RegularFile
            },
            perm: 0o700,
            nlink: 1,
            uid: rustix::process::getuid().as_raw(),
            gid: rustix::process::getgid().as_raw(),
            rdev: 0,
            blksize: 4096,
            flags: 0,
        }
    }

    fn answer(reply: fuser::ReplyEmpty, result: std::io::Result<()>) {
        match result {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(e.into()),
        }
    }
}

impl fuser::Filesystem for FaultyFs {
    fn lookup(
        &self,
        _: &fuser::Request,
        _: fuser::INodeNo,
        name: &OsStr,
        reply: fuser::ReplyEntry,
    ) {
        if name == "a.asif" {
            let attr = self.attr(fuser::INodeNo(2));
            reply.entry(&Duration::ZERO, &attr, fuser::Generation(0));
        } else {
            reply.error(fuser::Errno::ENOENT);
        }
    }
    fn getattr(
        &self,
        _: &fuser::Request,
        ino: fuser::INodeNo,
        _: Option<fuser::FileHandle>,
        reply: fuser::ReplyAttr,
    ) {
        reply.attr(&Duration::ZERO, &self.attr(ino));
    }
    fn setattr(
        &self,
        _: &fuser::Request,
        ino: fuser::INodeNo,
        changes: fuser::SetAttr,
        _: Option<fuser::FileHandle>,
        _: bool,
        reply: fuser::ReplyAttr,
    ) {
        match changes.size.map_or(Ok(()), |size| self.0.set_len(size)) {
            Ok(()) => reply.attr(&Duration::ZERO, &self.attr(ino)),
            Err(e) => reply.error(e.into()),
        }
    }
    fn open(
        &self,
        _: &fuser::Request,
        _: fuser::INodeNo,
        _: fuser::OpenFlags,
        _: bool,
        reply: fuser::ReplyOpen,
    ) {
        reply.opened(fuser::FileHandle(0), fuser::FopenFlags::FOPEN_DIRECT_IO);
    }
    fn read(
        &self,
        _: &fuser::Request,
        _: fuser::INodeNo,
        _: fuser::FileHandle,
        offset: u64,
        size: u32,
        _: fuser::OpenFlags,
        _: Option<fuser::LockOwner>,
        reply: fuser::ReplyData,
    ) {
        let left = self.0.len().unwrap().saturating_sub(offset);
        let mut data = vec![0; left.min(size.into()) as usize];
        self.0.read_exact_at(&mut data, offset).unwrap();
        reply.data(&data);
    }
    fn write(
        &self,
        _: &fuser::Request,
        _: fuser::INodeNo,
        _: fuser::FileHandle,
        offset: u64,
        data: &[u8],
        _: fuser::WriteFlags,
        _: fuser::OpenFlags,
        _: Option<fuser::LockOwner>,
        reply: fuser::ReplyWrite,
    ) {
        match self.0.write_all_at(data, offset) {
            Ok(()) => reply.written(data.len() as u32),
            Err(e) => reply.error(e.into()),
        }
    }
    fn fsync(
        &self,
        _: &fuser::Request,
        _: fuser::INodeNo,
        _: fuser::FileHandle,
        _: bool,
        reply: fuser::ReplyEmpty,
    ) {
        Self::answer(reply, self.0.sync_data());
    }
    fn fallocate(
        &self,
        _: &fuser::Request,
        _: fuser::INodeNo,
        _: fuser::FileHandle,
        offset: u64,
        length: u64,
        _: fuser::FallocateFlags,
        reply: fuser::ReplyEmpty,
    ) {
        Self::answer(reply, self.0.punch_hole(offset, length));
    }
}

/// An image on a disk that can be made to fail.
struct FaultyDisk {
    storage: SimStorage,
    image: PathBuf,
    // In this order: unmounted before the directory is removed.
    _session: Served,
    _dir: tempfile::TempDir,
}

impl FaultyDisk {
    fn new(bytes: Vec<u8>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().canonicalize().unwrap();
        let storage = SimStorage::new(bytes);
        let mut config = fuser::Config::default();
        config.mount_options = vec![fuser::MountOption::FSName("faulty".into())];
        let fs = FaultyFs(storage.clone());
        FaultyDisk {
            storage,
            image: path.join("a.asif"),
            _session: Served::new(fs, &path, &config),
            _dir: dir,
        }
    }

    /// No room for metadata, which is written in single sectors. Larger writes still work.
    fn fill_up(&self) {
        self.storage.fail_if(|op| {
            let metadata = matches!(op, Op::Write { data, .. } if data.len() == 512);
            metadata.then_some(Fault {
                errno: ENOSPC,
                written: 0,
            })
        });
    }

    fn fail_syncs(&self) {
        self.storage.fail_if(|op| {
            (*op == Op::Sync).then_some(Fault {
                errno: EIO,
                written: 0,
            })
        });
    }

    /// Copy the current content of the image file to `path`.
    fn copy_to(&self, path: &Path) {
        fs::write(path, self.storage.bytes()).unwrap();
    }
}

#[test]
fn writing_needs_the_flag_and_warns() {
    let f = fixture!();
    let img = f.image("a.asif", &writable_image());
    let before = fs::read(&img).unwrap();
    f.attach_ok(&img);
    let mode = |p: &Path| fs::metadata(p).unwrap().mode() & 0o7777;
    assert_eq!(mode(&f.disk()), 0o400);
    let open = OpenOptions::new().write(true).open(f.disk());
    assert_eq!(errno_of(open), Some(EROFS));
    f.unmount_ok();
    assert!(fs::read(&img).unwrap() == before, "the image was changed");

    let r = f.attach_writable_at(&img, &f.mnt);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(r.out, format!("{}\n", f.disk().display()));
    for part in ["asif: ", "warning", "experimental", "backup copy", "a.asif"] {
        assert!(r.err.contains(part), "{part}: {}", r.err);
    }
    assert_eq!(mode(&f.disk()), 0o600);
    let m = mounts_below(&f.root);
    let options: Vec<&str> = m[0].options.split(',').collect();
    for o in ["rw", "nosuid", "nodev", "noexec"] {
        assert!(options.contains(&o), "{o}: {options:?}");
    }
    f.assert_attached();
    f.unmount_ok();
}

#[test]
fn written_data_survives_unmount_and_every_signal() {
    let f = fixture!();
    let img = f.image("a.asif", &writable_image());
    let mut want = small_raw();
    // An existing, an unmapped, a partial and a never used chunk, across the borders.
    let places = [100, 5 * CS - 700, 6 * CS + 513, 2 * CS - 1];
    for (i, end) in ["unmount", "TERM", "INT", "HUP"].into_iter().enumerate() {
        let (pid, disk) = f.attach_writable(&img);
        let data = pseudo_random(50 + i as u64, 1500);
        disk.write_all_at(&data, places[i] as u64).unwrap();
        want[places[i]..places[i] + data.len()].copy_from_slice(&data);
        assert_equal(&fs::read(f.disk()).unwrap(), &want);
        drop(disk);
        if end == "unmount" {
            f.unmount_ok();
        } else {
            signal(pid, end);
            f.wait_nothing_left();
        }
        f.assert_content(&img, &want);
        f.attach_ok(&img);
        assert_equal(&fs::read(f.disk()).unwrap(), &want);
        f.unmount_ok();
    }
}

#[test]
fn a_mapping_that_outlives_its_file_is_saved() {
    let f = fixture!();
    let img = f.image("a.asif", &writable_image());
    f.attach_writable(&img);
    let script = "import mmap, os, sys
fd = os.open(sys.argv[1], os.O_RDWR)
try:
    m = mmap.mmap(fd, 0, trackfd=False)
except TypeError:
    # Before Python 3.13 it keeps a copy of fd, which is closed last.
    m = mmap.mmap(fd, 0)
os.close(fd)
m[40000:40005] = b'hello'
";
    let run = Command::new("python3")
        .args(["-c", script])
        .arg(f.disk())
        .run_status();
    match run {
        Err(_) => return common::skip("python3 is not installed"),
        Ok(status) => assert!(status.success()),
    }
    f.unmount_ok();
    let mut want = small_raw();
    want[40000..40005].copy_from_slice(b"hello");
    f.assert_content(&img, &want);
}

#[test]
fn changes_are_saved_after_a_few_seconds_without_fsync() {
    // Starting a program closes a copy of the open file, which would save the changes.
    let Some(f) = Fixture::alone() else { return };
    let img = f.image("a.asif", &writable_image());
    let (_, disk) = f.attach_writable(&img);
    disk.write_all_at(&[7; 3000], CS as u64 + 10).unwrap();
    std::thread::sleep(Duration::from_secs(6));
    let copy = f.root.join("copy.asif");
    fs::write(&copy, fs::read(&img).unwrap()).unwrap();
    let mut want = small_raw();
    want[CS + 10..CS + 3010].fill(7);
    f.assert_content(&copy, &want);
    drop(disk);
    f.unmount_ok();
}

#[test]
fn closing_a_file_saves_its_changes() {
    let f = fixture!();
    let img = f.image("a.asif", &writable_image());
    let (pid, disk) = f.attach_writable(&img);
    disk.write_all_at(&[7; 3000], CS as u64 + 10).unwrap();
    drop(disk);
    signal(pid, "KILL");
    wait_ended(pid);
    let mut want = small_raw();
    want[CS + 10..CS + 3010].fill(7);
    f.assert_content(&img, &want);
}

#[test]
fn synchronous_writes_are_durable_when_they_return() {
    let f = fixture!();
    let img = f.image("a.asif", &writable_image());
    let (pid, _) = f.attach_writable(&img);
    // O_DSYNC, with the file still open.
    let mut options = OpenOptions::new();
    let disk = options.write(true).custom_flags(0o10000).open(f.disk());
    let disk = disk.unwrap();
    disk.write_all_at(&[7; 3000], CS as u64 + 10).unwrap();
    signal(pid, "KILL");
    wait_ended(pid);
    drop(disk);
    let mut want = small_raw();
    want[CS + 10..CS + 3010].fill(7);
    f.assert_content(&img, &want);
}

#[test]
fn holes_and_zero_ranges_take_effect() {
    let f = fixture!();
    let img = f.image("a.asif", &writable_image());
    let blocks = || fs::metadata(&img).unwrap().blocks();
    let before = blocks();
    let (_, disk) = f.attach_writable(&img);
    let mut want = small_raw();
    let size = want.len();
    // In the page cache, which must not show the old content afterwards.
    assert_equal(&fs::read(f.disk()).unwrap(), &want);
    let hole = FallocateFlags::PUNCH_HOLE | FallocateFlags::KEEP_SIZE;
    let zero = FallocateFlags::ZERO_RANGE;
    let zero_keep = zero | FallocateFlags::KEEP_SIZE;
    for (flags, off, len) in [
        (hole, 1, 1),
        (hole, 700, 5000),
        (zero, 9000, 777),
        (zero_keep, 4 * CS - 3, 6),
        // Up to the end and beyond it, which changes nothing there.
        (hole, 6 * CS + 100, 100 * CS),
        (zero_keep, size - 1, 1000),
        (hole, size + 5, 1000),
        (zero, size - 10, 10),
        (hole, 3 * CS, CS),
    ] {
        rustix::fs::fallocate(&disk, flags, off as u64, len as u64)
            .unwrap_or_else(|e| panic!("{flags:?} {off} {len}: {e}"));
        want[off.min(size)..(off + len).min(size)].fill(0);
        assert_equal(&fs::read(f.disk()).unwrap(), &want);
    }
    for (flags, off, len) in [
        (FallocateFlags::empty(), 0, 100),
        (FallocateFlags::KEEP_SIZE, 0, 100),
        (zero, size - 10, 11),
        (FallocateFlags::COLLAPSE_RANGE, 0, 4096),
    ] {
        let e = rustix::fs::fallocate(&disk, flags, off as u64, len as u64).unwrap_err();
        assert_eq!(e.raw_os_error(), EOPNOTSUPP, "{flags:?}");
    }
    let tool = Command::new("fallocate")
        .args(["--punch-hole", "-o", "513", "-l", "100"])
        .arg(f.disk())
        .run_status();
    match tool {
        Ok(status) => {
            assert!(status.success());
            want[513..613].fill(0);
        }
        Err(_) => common::skip("fallocate is not installed"),
    }
    disk.sync_all().unwrap();
    assert!(blocks() < before, "the space of chunk 3 was not released");
    drop(disk);
    f.unmount_ok();
    f.assert_content(&img, &want);
}

#[test]
fn the_size_is_fixed_and_other_attributes_are_harmless() {
    let f = fixture!();
    let img = f.image("a.asif", &writable_image());
    let (_, disk) = f.attach_writable(&img);
    let size = small_raw().len() as u64;
    for wrong in [0, 1, size - 1, size + 1, u64::MAX >> 2] {
        assert_eq!(errno_of(disk.set_len(wrong)), Some(EPERM), "{wrong}");
    }
    disk.set_len(size).unwrap();
    // Like on a device, truncating while opening does nothing.
    let mut truncating = OpenOptions::new();
    let truncating = truncating.write(true).truncate(true).open(f.disk());
    drop(truncating.unwrap());
    let created = File::create(f.disk()).unwrap();
    created.set_modified(std::time::UNIX_EPOCH).unwrap();
    fs::set_permissions(f.disk(), fs::Permissions::from_mode(0o777)).unwrap();
    let m = fs::metadata(f.disk()).unwrap();
    assert_eq!((m.len(), m.mode() & 0o7777), (size, 0o600));
    f.assert_attached();
    assert_eq!(
        errno_of(disk.write_all_at(&[1], size)),
        Some(ENOSPC),
        "writing behind the end"
    );

    if !rustix::process::geteuid().is_root() {
        let new = f.mnt.join("new");
        assert_eq!(errno_of(File::create(&new)), Some(EACCES));
        assert_eq!(errno_of(fs::create_dir(&new)), Some(EACCES));
        assert_eq!(errno_of(fs::remove_file(f.disk())), Some(EACCES));
        assert_eq!(errno_of(fs::rename(f.disk(), &new)), Some(EACCES));
    }
    drop((disk, created));
    f.unmount_ok();
    f.assert_content(&img, &small_raw());
}

#[test]
fn dd_and_shell_redirection_work_like_on_a_device() {
    let f = fixture!();
    let img = f.image("a.asif", &writable_image());
    f.attach_writable(&img);
    let mut want = small_raw();
    let part = f.image("part", &pseudo_random(8, 70_000));
    want[..70_000].copy_from_slice(&pseudo_random(8, 70_000));
    // Both truncate the target first.
    let dd = Command::new("dd")
        .arg(format!("if={}", part.display()))
        .arg(format!("of={}", f.disk().display()))
        .args(["bs=7001", "status=none"])
        .run_status();
    assert!(dd.unwrap().success());
    assert_equal(&fs::read(f.disk()).unwrap(), &want);
    let mut cat = Command::new("sh");
    cat.args(["-c", "printf hello > \"$0\""]).arg(f.disk());
    assert!(cat.run_status().unwrap().success());
    want[..5].copy_from_slice(b"hello");
    f.unmount_ok();
    f.assert_content(&img, &want);
}

#[test]
fn odd_offsets_and_sizes_above_one_request() {
    let f = fixture!();
    let (bytes, size) = large_image();
    let img = f.image("a.asif", &bytes);
    let (_, disk) = f.attach_writable(&img);
    let mut want = vec![0; size];
    // The kernel sends at most 1 MiB per request.
    for (i, (off, len)) in [
        (12_345, 5_000_001),
        (4_999_999, 3),
        ((20 << 20) - 1, 2 << 20),
        (size - 1_500_000, 1_500_000),
    ]
    .into_iter()
    .enumerate()
    {
        let data = pseudo_random(i as u64, len);
        disk.write_all_at(&data, off as u64).unwrap();
        want[off..off + len].copy_from_slice(&data);
    }
    // Past the page cache: aligned, larger than one request.
    let mut direct = OpenOptions::new();
    let direct = direct.write(true).custom_flags(0o40000).open(f.disk());
    let data = pseudo_random(9, 3 << 20);
    let direct = direct.unwrap();
    let aligned = {
        // Direct access needs an aligned buffer.
        let mut buf = vec![0; data.len() + 4096];
        let start = buf.as_ptr().align_offset(4096);
        buf[start..start + data.len()].copy_from_slice(&data);
        (buf, start)
    };
    let part = &aligned.0[aligned.1..aligned.1 + data.len()];
    direct.write_all_at(part, 9 << 20).unwrap();
    want[9 << 20..(9 << 20) + data.len()].copy_from_slice(&data);
    drop(direct);

    assert_equal(&fs::read(f.disk()).unwrap(), &want);
    for (off, len) in [(1, 4_000_000), (4_999_998, 7), (size - 3, 3)] {
        let mut got = vec![0xEE; len];
        disk.read_exact_at(&mut got, off as u64).unwrap();
        assert_equal(&got, &want[off..off + len]);
    }
    drop(disk);
    f.unmount_ok();
    f.assert_content(&img, &want);
}

/// Deterministic random number below `n`.
fn random(seed: &mut u64, n: usize) -> usize {
    *seed += 1;
    let bytes = pseudo_random(*seed, 8);
    (u64::from_le_bytes(bytes.try_into().unwrap()) % n as u64) as usize
}

#[test]
fn several_processes_write_at_random() {
    let f = fixture!();
    let img = f.image("a.asif", &writable_image());
    f.attach_writable(&img);
    let mut want = small_raw();
    // Each worker has its own part, but they share chunks, sectors and pages.
    let share = want.len() / 4 + 1;
    let disk = f.disk();
    let root = &f.root;
    std::thread::scope(|scope| {
        for (worker, part) in want.chunks_mut(share).enumerate() {
            let disk = &disk;
            scope.spawn(move || {
                let mut seed = worker as u64 * 1_000_000;
                let input = root.join(format!("input-{worker}"));
                for _ in 0..40 {
                    let off = random(&mut seed, part.len());
                    let len = 1 + random(&mut seed, 6000).min(part.len() - off - 1);
                    let at = worker * share + off;
                    let mut c;
                    if random(&mut seed, 4) == 0 {
                        c = Command::new("fallocate");
                        c.args(["-p", "-o", &at.to_string(), "-l", &len.to_string()]);
                        c.arg(disk);
                        part[off..off + len].fill(0);
                    } else {
                        let data = pseudo_random(seed, len);
                        fs::write(&input, &data).unwrap();
                        c = Command::new("dd");
                        c.arg(format!("if={}", input.display()));
                        c.arg(format!("of={}", disk.display()));
                        c.arg(format!("seek={at}"));
                        c.args(["oflag=seek_bytes", "conv=notrunc", "status=none"]);
                        c.arg(format!("bs={}", 1 + random(&mut seed, 5000)));
                        part[off..off + len].copy_from_slice(&data);
                    }
                    assert!(c.run_status().unwrap().success(), "{c:?}");
                }
            });
        }
    });
    assert_equal(&fs::read(&disk).unwrap(), &want);
    f.unmount_ok();
    f.assert_content(&img, &want);
}

/// Run a tool of e2fsprogs; `None` after reporting a skip if it is missing.
fn e2fs(program: &str, args: &[&OsStr]) -> Option<Run> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    // Distributions hide these programs from normal users.
    let path = [path.as_os_str(), OsStr::new(":/usr/sbin:/sbin")];
    let path = path.join(OsStr::new(""));
    // Asks for the version only: running the program itself twice would do its work twice.
    let probe = Command::new(program)
        .arg("-V")
        .env("PATH", &path)
        .run_output();
    let mut c = Command::new(program);
    c.args(args).env("PATH", path);
    match probe {
        Ok(_) => Some(finish(&mut c)),
        Err(_) => {
            common::skip(&format!("{program} is not installed"));
            None
        }
    }
}

#[test]
fn an_ext4_file_system_lives_in_the_disk() {
    let f = fixture!();
    let (bytes, _) = large_image();
    ext4_round_trip(&f, &f.image("a.asif", &bytes));
}

#[test]
fn an_image_made_by_create_can_be_attached_and_used() {
    let f = fixture!();
    let img = f.root.join("new.asif");
    // Ends inside a chunk.
    let r = f.asif(&["create", "--size=20971008", img.to_str().unwrap()]);
    assert_eq!(r.code, 0, "{}", r.err);
    f.attach_ok(&img);
    assert_equal(&fs::read(f.disk()).unwrap(), &vec![0; 20_971_008]);
    // Not even --force replaces it now, and the message says where it is.
    let r = f.asif(&["create", "--size=1m", "--force", img.to_str().unwrap()]);
    assert_eq!(r.code, 1);
    let place = format!("is attached at {}", f.mnt.display());
    assert!(r.err.contains(&place), "{}", r.err);
    f.unmount_ok();
    ext4_round_trip(&f, &img);

    // What was written comes back as another new image with the same content.
    let raw = f.root.join("raw");
    let again = f.root.join("again.asif");
    for args in [
        ["to-raw".as_ref(), &*img, &*raw],
        ["from-raw".as_ref(), &*raw, &*again],
    ] {
        assert_eq!(f.asif(&args).code, 0);
    }
    f.assert_content(&again, &fs::read(&raw).unwrap());
}

/// Create an ext4 file system with a file in the empty `img` and look at it after attaching the
/// image again.
fn ext4_round_trip(f: &Fixture, img: &Path) {
    f.attach_writable(img);
    let files = f.root.join("files");
    fs::create_dir(&files).unwrap();
    let content = pseudo_random(4, 3_000_017);
    fs::write(files.join("data"), &content).unwrap();
    let (disk, out) = (f.disk(), f.root.join("out"));
    let mkfs = ["-q", "-F", "-d"].map(OsStr::new);
    let mkfs = [&mkfs[..], &[files.as_os_str(), disk.as_os_str()]].concat();
    let Some(r) = e2fs("mkfs.ext4", &mkfs) else {
        return;
    };
    assert_eq!(r.code, 0, "{}", r.err);
    f.unmount_ok();
    let r = f.asif(&["check".as_ref(), img]);
    assert_eq!(r.code, 0, "{}", r.out);

    f.attach_ok(img);
    let fsck = ["-f", "-n"].map(OsStr::new);
    let r = e2fs("fsck.ext4", &[&fsck[..], &[disk.as_os_str()]].concat()).unwrap();
    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    let dump = format!("dump /data \"{}\"", out.display());
    let args = ["-R".as_ref(), dump.as_ref(), disk.as_os_str()];
    if e2fs("debugfs", &args).is_some() {
        assert_equal(&fs::read(&out).unwrap(), &content);
    }
    f.unmount_ok();
}

/// Our layer under a file system that is not APFS, and without root: an empty image of two
/// tables gets an ext4 file system, and `debugfs` places files in it with many small writes.
/// After attaching again, `e2fsck` finds nothing and every file is still the same.
#[test]
fn files_that_debugfs_places_in_ext4_survive_attaching_again() {
    let f = fixture!();
    // 100 MiB of 32 KiB chunks; the second table begins at 64 MiB.
    let empty = ImageBuilder::new()
        .dir_versions(1, 2)
        .size_sectors(100 << 11)
        .build();
    let img = f.image("ext4.asif", &empty);
    let (_, disk) = f.attach_writable(&img);
    drop(disk);
    let raw = f.disk();
    let Some(r) = e2fs(
        "mkfs.ext4",
        &["-q".as_ref(), "-F".as_ref(), raw.as_os_str()],
    ) else {
        return;
    };
    assert_eq!(r.code, 0, "{}", r.err);

    let host = f.root.join("host");
    fs::create_dir(&host).unwrap();
    let sizes = [0, 1, 4095, 4096, 4097, 32_768, 1_000_003, 5 << 20, 20 << 20];
    let mut files = vec![];
    let mut commands = String::from("mkdir dir\nmkdir dir/deep\nmkdir dir/deep/er\n");
    for (n, &size) in sizes.iter().enumerate() {
        let name = match n % 3 {
            0 => format!("f{n}"),
            1 => format!("dir/f{n}"),
            _ => format!("dir/deep/er/f{n}"),
        };
        let content = pseudo_random(100 + n as u64, size);
        fs::write(host.join(n.to_string()), &content).unwrap();
        commands += &format!("write {}/{n} {name}\n", host.display());
        files.push((name, content));
    }
    // Names with spaces and non-ASCII letters, and a file that is gone again.
    let named = pseudo_random(7, 12_345);
    fs::write(host.join("named"), &named).unwrap();
    commands += &format!("write {}/named \"naïve café\"\n", host.display());
    files.push(("naïve café".into(), named));
    commands += &format!("write {}/0 gone\nrm gone\n", host.display());
    let script = f.root.join("commands");
    fs::write(&script, commands).unwrap();
    let args = ["-w", "-f"].map(OsStr::new);
    let r = e2fs(
        "debugfs",
        &[&args[..], &[script.as_os_str(), raw.as_os_str()]].concat(),
    );
    let r = r.unwrap();
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(!r.err.contains("rror"), "{}", r.err);
    f.unmount_ok();
    let r = f.asif(&["check".as_ref(), img.as_os_str()]);
    assert!(
        r.code == 0 && r.out.contains("No problems found"),
        "{}",
        r.out
    );

    f.attach_ok(&img);
    let fsck = ["-f", "-n"].map(OsStr::new);
    let r = e2fs("e2fsck", &[&fsck[..], &[raw.as_os_str()]].concat()).unwrap();
    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    let out = f.root.join("out");
    fs::create_dir(&out).unwrap();
    let mut dumps = String::new();
    for (n, (name, _)) in files.iter().enumerate() {
        dumps += &format!("dump \"{name}\" {}/{n}\n", out.display());
    }
    dumps += &format!("dump gone {}/gone\n", out.display());
    fs::write(&script, dumps).unwrap();
    let args = [OsStr::new("-f"), script.as_os_str(), raw.as_os_str()];
    e2fs("debugfs", &args).unwrap();
    for (n, (name, content)) in files.iter().enumerate() {
        let found = fs::read(out.join(n.to_string()));
        assert!(found.is_ok(), "{name}: {found:?}");
        assert_equal(&found.unwrap(), content);
    }
    assert!(!out.join("gone").exists());
    f.unmount_ok();
}

#[test]
fn a_killed_server_loses_nothing_that_was_synced() {
    const BLOCK: usize = 1000;
    let f = fixture!();
    let img = f.image("a.asif", &writable_image());
    for round in 0..4u64 {
        let (pid, disk) = f.attach_writable(&img);
        let before = fs::read(f.disk()).unwrap();
        // Three writers, each in its own part. Every pass overwrites all blocks of the part.
        let parts: Vec<_> = std::thread::scope(|scope| {
            let workers: Vec<_> = (0..3)
                .map(|w| {
                    let disk = &disk;
                    scope.spawn(move || {
                        let start = w * 80 * BLOCK;
                        // Per block: the version written last and the one synced last.
                        // They only grow, however far a fast machine gets.
                        let mut versions = [(0u64, 0u64); 80];
                        for i in 0.. {
                            let (block, version) = (i * 7 % 80, (i / 80 + 1) as u64);
                            versions[block].0 = version;
                            let data = version.to_le_bytes().repeat(BLOCK / 8);
                            let off = (start + block * BLOCK) as u64;
                            if disk.write_all_at(&data, off).is_err() {
                                break;
                            }
                            if i % 5 == 4 {
                                if disk.sync_data().is_err() {
                                    break;
                                }
                                versions.iter_mut().for_each(|v| v.1 = v.0);
                            }
                        }
                        versions
                    })
                })
                .collect();
            std::thread::sleep(Duration::from_millis(150 + 130 * round));
            signal(pid, "KILL");
            workers.into_iter().map(|w| w.join().unwrap()).collect()
        });
        drop(disk);
        wait_ended(pid);

        let r = f.asif(&["check".as_ref(), img.as_path()]);
        assert_eq!(r.code, 0, "{}", r.out);
        let raw = f.root.join("raw");
        let r = f.asif(&["to-raw".as_ref(), "--force".as_ref(), img.as_path(), &raw]);
        assert_eq!(r.code, 0, "{}", r.err);
        let raw = fs::read(&raw).unwrap();
        let mut synced = 0;
        for (w, versions) in parts.iter().enumerate() {
            for (block, &(written, saved)) in versions.iter().enumerate() {
                let start = (w * 80 + block) * BLOCK;
                for i in (start..start + BLOCK).step_by(8) {
                    let word = u64::from_le_bytes(raw[i..i + 8].try_into().unwrap());
                    let old = saved == 0 && raw[i..i + 8] == before[i..i + 8];
                    let new = written != 0 && (saved.max(1)..=written).contains(&word);
                    assert!(
                        old || new,
                        "round {round}, byte {i}: {word}, synced {saved}, written {written}"
                    );
                }
                synced += usize::from(saved > 0);
            }
        }
        assert!(synced > 0, "nothing was synced in time");
        // What came after the last sync may be lost, so this is not a success.
        let r = f.unmount();
        assert_eq!(r.code, 1, "{}{}", r.out, r.err);
        assert!(r.err.contains("a.asif"), "{}", r.err);
        assert!(r.err.contains("may be lost"), "{}", r.err);
        f.assert_nothing_left();
    }
}

/// The APFS driver of Linux never asks a disk to save anything, not even for `fsync`.
#[test]
fn an_apfs_commit_survives_a_killed_server_without_any_sync() {
    let f = fixture!();
    let img = f.image("a.asif", &writable_image());
    let (pid, disk) = f.attach_writable(&img);
    let mut want = fs::read(f.disk()).unwrap();
    let mut superblock = pseudo_random(7, 4096);
    superblock[32..36].copy_from_slice(b"NXSB");
    for (at, data) in [
        (CS, pseudo_random(8, 4096)),
        (4 * CS, pseudo_random(9, CS)),
        (4096, superblock),
    ] {
        disk.write_all_at(&data, at as u64).unwrap();
        want[at..at + data.len()].copy_from_slice(&data);
    }
    // Long before the server saves on its own. Not with a program: when a new process closes its
    // copy of `disk`, everything is saved.
    let server = rustix::process::Pid::from_raw(pid as i32).unwrap();
    rustix::process::kill_process(server, rustix::process::Signal::KILL).unwrap();
    wait_ended(pid);
    drop(disk);
    assert_eq!(f.unmount().code, 1);
    f.assert_content(&img, &want);
    f.assert_nothing_left();
}

#[test]
fn a_full_disk_is_reported_and_nothing_is_lost() {
    let Some(f) = Fixture::alone() else { return };
    fs::create_dir(f.root.join("small")).unwrap();
    // The second table does not exist yet, so its first use needs room for metadata.
    let image = ImageBuilder::new()
        .dir_versions(1, 2)
        .size_sectors(2050 * CS as u64 / 512)
        .full(0, &pseudo_random(1, CS));
    f.image("a.asif", &image.build());
    let new = pseudo_random(2, 4096);
    f.image("new", &new);
    // In a namespace of its own a normal user can mount a small disk. One page is left: enough
    // for the new data, but not for the metadata that is written when the file is closed.
    let script = r#"
        mount -t tmpfs -o size=1m none small || exit 77
        cat a.asif > small/a.asif
        cat /dev/zero > small/filler 2>/dev/null
        truncate -s -4096 small/filler
        "$ASIF" attach --experimental-write small/a.asif mnt >&2 || exit 78
        dd if=new of=mnt/disk.raw bs=4096 seek=$((2048 * 8)) conv=notrunc status=none
        echo "write: $?"
        sync mnt/disk.raw
        echo "sync: $?"
        "$ASIF" unmount mnt
        echo "unmount: $?"
        dd if=mnt/disk.raw of=during bs=4096 skip=$((2048 * 8)) count=1 status=none
        rm small/filler
        sync mnt/disk.raw
        echo "sync: $?"
        "$ASIF" unmount mnt
        echo "unmount: $?"
        cat small/a.asif > after.asif
    "#;
    let options = ["--user", "--map-root-user", "--mount"];
    if !namespaces_usable(&options) {
        return;
    }
    let mut c = Command::new("unshare");
    c.args(options)
        .args(["sh", "-c", script])
        .current_dir(&f.root)
        .env("ASIF", env!("CARGO_BIN_EXE_asif"));
    f.isolate(&mut c);
    let r = finish(&mut c);
    if r.code == 77 {
        return common::skip_without_namespaces(&format!("no private tmpfs: {}", r.err.trim()));
    }
    let results: Vec<&str> = r.out.lines().collect();
    let want = ["write: 1", "sync: 1", "unmount: 1", "sync: 0", "unmount: 0"];
    assert_eq!(results, want, "{}", r.err);
    // From dd, sync and asif.
    assert_eq!(r.err.matches("No space left").count(), 3, "{}", r.err);
    assert!(r.err.contains("small/a.asif cannot be saved"), "{}", r.err);
    assert!(r.err.contains("nothing is lost yet"), "{}", r.err);
    assert_equal(&fs::read(f.root.join("during")).unwrap(), &new);
    let mut want = vec![0; 2050 * CS];
    want[..CS].copy_from_slice(&pseudo_random(1, CS));
    want[2048 * CS..2048 * CS + 4096].copy_from_slice(&new);
    f.assert_content(&f.root.join("after.asif"), &want);
}

#[test]
fn unmount_is_refused_while_there_is_no_room() {
    let f = fixture!();
    let faulty = FaultyDisk::new(writable_image());
    let (pid, disk) = f.attach_writable(&faulty.image);
    faulty.fill_up();
    let mut want = small_raw();
    disk.write_all_at(&[7; 5000], CS as u64).unwrap();
    want[CS..CS + 5000].fill(7);
    assert_eq!(errno_of(disk.sync_all()), Some(ENOSPC));
    // `File` ignores errors on closing, this does not.
    assert_eq!(
        errno_of(nix::unistd::close(disk).map_err(Into::into)),
        Some(ENOSPC)
    );
    for _ in 0..2 {
        let r = f.unmount();
        assert_eq!(r.code, 1);
        for part in [
            "a.asif cannot be saved",
            "No space left",
            "nothing is lost yet",
        ] {
            assert!(r.err.contains(part), "{part}: {}", r.err);
        }
        assert_eq!(f.server(), pid);
        assert_equal(&fs::read(f.disk()).unwrap(), &want);
    }
    faulty.storage.heal();
    f.unmount_ok();
    let saved = f.root.join("saved.asif");
    faulty.copy_to(&saved);
    f.assert_content(&saved, &want);
}

#[test]
fn a_server_without_mount_waits_for_room_and_keeps_others_out() {
    let f = fixture!();
    let faulty = FaultyDisk::new(writable_image());
    let (pid, disk) = f.attach_writable(&faulty.image);
    faulty.fill_up();
    disk.write_all_at(&[7; 5000], CS as u64).unwrap();
    drop(disk);
    // Unmounted behind the back of `asif unmount`.
    fusermount(&["-u"], &f.mnt);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(f.server(), pid);
    let r = f.unmount();
    assert_eq!(r.code, 1);
    assert!(r.err.contains("nothing is lost yet"), "{}", r.err);
    assert_eq!(f.server(), pid);
    // Neither the image nor the directory is free.
    let r = f.attach_writable_at(&faulty.image, &f.other());
    assert_eq!(r.code, 1);
    assert!(
        r.err.contains("a.asif: is attached for writing at"),
        "{}",
        r.err
    );
    let healthy = f.image("b.asif", &writable_image());
    let r = f.attach(&healthy);
    assert_eq!(r.code, 1);
    assert!(r.err.contains("is still running"), "{}", r.err);
    assert!(r.err.contains("a.asif"), "{}", r.err);

    faulty.storage.heal();
    // It notices on its own.
    f.wait_nothing_left();
    let mut want = small_raw();
    want[CS..CS + 5000].fill(7);
    let saved = f.root.join("saved.asif");
    faulty.copy_to(&saved);
    f.assert_content(&saved, &want);
}

#[test]
fn a_failed_final_save_is_reported_by_unmount() {
    let f = fixture!();
    let faulty = FaultyDisk::new(writable_image());
    let (_, disk) = f.attach_writable(&faulty.image);
    faulty.fail_syncs();
    disk.write_all_at(&[7; 5000], CS as u64).unwrap();
    assert_eq!(errno_of(disk.sync_all()), Some(EIO));
    faulty.storage.heal();
    // Nobody knows what the disk holds, so a later success would be a lie.
    assert_eq!(errno_of(disk.sync_all()), Some(EIO));
    assert_eq!(errno_of(disk.write_all_at(&[8], 0)), Some(EIO));
    let mut b = [0; 5000];
    disk.read_exact_at(&mut b, CS as u64).unwrap();
    assert_eq!(b, [7; 5000]);
    drop(disk);
    let r = f.unmount();
    assert_eq!(r.code, 1);
    for part in ["mnt: ", "a.asif could not be saved", "(os error 5)"] {
        assert!(r.err.contains(part), "{part}: {}", r.err);
    }
    f.assert_nothing_left();
    let saved = f.root.join("saved.asif");
    faulty.copy_to(&saved);
    f.assert_content(&saved, &small_raw());
}

#[test]
fn a_failed_periodic_save_is_kept_and_reported() {
    let f = fixture!();
    let faulty = FaultyDisk::new(writable_image());
    let (_, disk) = f.attach_writable(&faulty.image);
    faulty.fail_syncs();
    disk.write_all_at(&[7; 5000], CS as u64).unwrap();
    let recorded = || {
        let files = f.state_files();
        let status = files
            .iter()
            .find(|p| p.extension() == Some("status".as_ref()));
        status.map(|p| fs::read_to_string(p).unwrap())
    };
    wait_until("the timer has noted the failure", || recorded().is_some());
    faulty.storage.heal();
    let status = recorded().unwrap();
    assert!(status.contains("(os error 5)"), "{status}");
    assert_eq!(errno_of(disk.sync_all()), Some(EIO));
    drop(disk);
    let r = f.unmount();
    assert_eq!(r.code, 1);
    assert!(r.err.contains("(os error 5)"), "{}", r.err);
    f.assert_nothing_left();
}

#[test]
fn a_killed_server_that_could_not_save_is_reported() {
    let f = fixture!();
    let faulty = FaultyDisk::new(writable_image());
    let (pid, disk) = f.attach_writable(&faulty.image);
    faulty.fill_up();
    disk.write_all_at(&[7; 5000], CS as u64).unwrap();
    drop(disk);
    assert_eq!(f.unmount().code, 1);
    signal(pid, "KILL");
    wait_ended(pid);
    let r = f.unmount();
    assert_eq!(r.code, 1);
    for part in ["ended before", "a.asif cannot be saved", "No space left"] {
        assert!(r.err.contains(part), "{part}: {}", r.err);
    }
    f.assert_nothing_left();
}

#[test]
fn the_failure_of_an_unrecorded_server_is_reported_by_the_next_attach() {
    let f = fixture!();
    let faulty = FaultyDisk::new(writable_image());
    let (_, disk) = f.attach_writable(&faulty.image);
    fs::remove_file(f.state_files().remove(0)).unwrap();
    fusermount(&["-u", "-z"], &f.mnt);

    // The lock protects the image although no record tells who has it.
    let image = &faulty.image;
    for r in [f.attach(image), f.attach_writable_at(image, &f.mnt)] {
        assert_eq!(r.code, 1);
        assert!(r.err.contains("locked by another process"), "{}", r.err);
    }
    faulty.fail_syncs();
    // Not earlier: starting a program closes a copy of the file, which saves the changes.
    disk.write_all_at(&[7; 5000], CS as u64).unwrap();
    drop(disk);
    wait_until("the server ends", || servers_below(&f.root).is_empty());
    faulty.storage.heal();
    let healthy = f.image("b.asif", &writable_image());
    let r = f.attach(&healthy);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(r.err.contains("a.asif could not be saved"), "{}", r.err);
    assert_eq!(f.unmount().code, 0);
    f.assert_nothing_left();
    let r = f.attach(&healthy);
    assert_eq!((r.code, r.err.as_str()), (0, ""), "reported twice");
}

#[test]
fn a_failure_recorded_for_another_directory_is_shown_when_the_image_is_attached_again() {
    let f = fixture!();
    let faulty = FaultyDisk::new(writable_image());
    let (_, disk) = f.attach_writable(&faulty.image);
    // Not later: another test starting a program closes a copy of the file, and the periodic save
    // may come as well. Either saves the changes before syncs fail, and no failure is recorded.
    faulty.fail_syncs();
    disk.write_all_at(&[7; 5000], CS as u64).unwrap();
    drop(disk);
    fusermount(&["-u"], &f.mnt);
    wait_until("the server ends", || servers_below(&f.root).is_empty());
    faulty.storage.heal();
    let other = f.other();
    let r = f.attach_writable_at(&faulty.image, &other);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(r.err.contains("mnt: "), "{}", r.err);
    assert!(r.err.contains("a.asif could not be saved"), "{}", r.err);
    assert_eq!(f.asif(&["unmount".as_ref(), other.as_path()]).code, 0);
    let r = f.unmount();
    assert_eq!(r.code, 1);
    assert!(r.err.contains("a.asif could not be saved"), "{}", r.err);
    f.assert_nothing_left();
}

#[test]
fn a_lazily_detached_writer_keeps_the_image_and_the_directory() {
    let f = fixture!();
    let img = f.image("a.asif", &writable_image());
    let (old, disk) = f.attach_writable(&img);
    fusermount(&["-u", "-z"], &f.mnt);
    disk.write_all_at(&[7; 5000], CS as u64).unwrap();
    for r in [f.attach(&img), f.attach_writable_at(&img, &f.mnt)] {
        assert_eq!(r.code, 1);
        assert!(r.err.contains("is still running"), "{}", r.err);
    }
    let r = f.attach_writable_at(&img, &f.other());
    assert_eq!(r.code, 1);
    assert!(r.err.contains("is attached for writing at"), "{}", r.err);
    assert_eq!(f.server(), old);
    drop(disk);
    f.wait_nothing_left();
    let mut want = small_raw();
    want[CS..CS + 5000].fill(7);
    f.assert_content(&img, &want);
}

#[test]
fn unmount_waits_for_a_slow_save_and_says_so() {
    // Whatever starts while the file is being closed has to wait for the save, too.
    let Some(f) = Fixture::alone() else { return };
    let faulty = FaultyDisk::new(writable_image());
    let (_, disk) = f.attach_writable(&faulty.image);
    // Longer than a server may take to react. This is the periodic save, so the server itself is
    // busy when the request to stop arrives. Set up before the change: a save in between would
    // leave nothing for it. The server saves only what has changed.
    let (saving, at_save) = mpsc::channel();
    let mut slept = false;
    faulty.storage.fail_if(move |op| {
        if *op == Op::Sync && !std::mem::replace(&mut slept, true) {
            saving.send(()).unwrap();
            std::thread::sleep(Duration::from_secs(13));
        }
        None
    });
    disk.write_all_at(&[7; 5000], CS as u64).unwrap();
    at_save.recv_timeout(PATIENCE).unwrap();
    // Closing has to wait for the save as well.
    let closing = std::thread::spawn(move || drop(disk));
    std::thread::sleep(Duration::from_millis(200));
    let begin = Instant::now();
    let r = f.unmount();
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(begin.elapsed() > Duration::from_secs(11), "it did not wait");
    assert!(r.err.contains("a.asif: still saving"), "{}", r.err);
    assert_eq!(r.err.lines().count(), 1, "{}", r.err);
    closing.join().unwrap();
    f.assert_nothing_left();
    let saved = f.root.join("saved.asif");
    faulty.copy_to(&saved);
    let mut want = small_raw();
    want[CS..CS + 5000].fill(7);
    f.assert_content(&saved, &want);
}

#[test]
fn unmount_without_record_saves_first() {
    let f = fixture!();
    let faulty = FaultyDisk::new(writable_image());
    let (_, disk) = f.attach_writable(&faulty.image);
    fs::remove_file(f.state_files().remove(0)).unwrap();
    faulty.fill_up();
    disk.write_all_at(&[7; 5000], CS as u64).unwrap();
    drop(disk);
    let r = f.unmount();
    assert_eq!(r.code, 1);
    assert!(r.err.contains("No space left"), "{}", r.err);
    assert!(r.err.contains("still attached"), "{}", r.err);
    assert_eq!(mounts_below(&f.root).len(), 1);

    faulty.storage.heal();
    let r = f.unmount();
    assert_eq!((r.code, r.err.as_str()), (0, ""));
    f.wait_nothing_left();
    let mut want = small_raw();
    want[CS..CS + 5000].fill(7);
    let saved = f.root.join("saved.asif");
    faulty.copy_to(&saved);
    f.assert_content(&saved, &want);
}

#[test]
fn unmount_without_record_reports_changes_that_are_lost() {
    let f = fixture!();
    let faulty = FaultyDisk::new(writable_image());
    let (_, disk) = f.attach_writable(&faulty.image);
    fs::remove_file(f.state_files().remove(0)).unwrap();
    faulty.fail_syncs();
    disk.write_all_at(&[7; 5000], CS as u64).unwrap();
    drop(disk);
    let r = f.unmount();
    assert_eq!(r.code, 1);
    assert!(r.err.contains("could not be saved"), "{}", r.err);
    // Keeping it attached would not help anybody.
    assert_eq!(mounts_below(&f.root), vec![]);
    wait_until("the server ends", || servers_below(&f.root).is_empty());
}

#[test]
fn a_dead_writer_without_record_is_a_failure() {
    let f = fixture!();
    let img = f.image("a.asif", &writable_image());
    let died = "mnt: the server of an unknown image ended unexpectedly; changes since the last \
                save may be lost";
    for attach in [false, true] {
        let (pid, disk) = f.attach_writable(&img);
        drop(disk);
        fs::remove_file(f.state_files().remove(0)).unwrap();
        signal(pid, "KILL");
        wait_ended(pid);
        let r = if attach { f.attach(&img) } else { f.unmount() };
        assert_eq!(r.code, i32::from(!attach), "{}", r.err);
        assert!(r.err.contains(died), "{}", r.err);
        if attach {
            assert_eq!(f.unmount().code, 0);
        }
        f.assert_nothing_left();
    }
}

#[test]
fn unmount_without_record_gives_up_if_the_server_does_not_answer() {
    let f = fixture!();
    let img = f.image("a.asif", &writable_image());
    let (pid, disk) = f.attach_writable(&img);
    drop(disk);
    fs::remove_file(f.state_files().remove(0)).unwrap();
    signal(pid, "STOP");
    let r = f.unmount();
    assert_eq!(r.code, 1);
    let lines: Vec<&str> = r.err.lines().collect();
    assert_eq!(lines.len(), 2, "{}", r.err);
    assert!(lines[0].contains("waiting for the server"), "{}", r.err);
    for part in [
        "a.asif",
        "did not answer",
        "may still be saving",
        "still attached",
    ] {
        assert!(lines[1].contains(part), "{part}: {}", r.err);
    }
    assert_eq!(mounts_below(&f.root).len(), 1);
    signal(pid, "CONT");
    // What the command had asked may still hold the mount for a moment.
    wait_until("the server answers again", || f.unmount().code == 0);
    f.wait_nothing_left();
}

#[test]
fn unmount_without_record_waits_for_a_slow_save() {
    // Whatever starts while the file is being closed has to wait for the save, too.
    let Some(f) = Fixture::alone() else { return };
    let faulty = FaultyDisk::new(writable_image());
    let (_, disk) = f.attach_writable(&faulty.image);
    fs::remove_file(f.state_files().remove(0)).unwrap();
    // Before the change: a save in between would leave nothing for it.
    let (saving, at_save) = mpsc::channel();
    let mut slept = false;
    faulty.storage.fail_if(move |op| {
        if *op == Op::Sync && !std::mem::replace(&mut slept, true) {
            saving.send(()).unwrap();
            std::thread::sleep(Duration::from_secs(16));
        }
        None
    });
    disk.write_all_at(&[7; 5000], CS as u64).unwrap();
    let closing = std::thread::spawn(move || drop(disk));
    at_save.recv_timeout(PATIENCE).unwrap();
    std::thread::sleep(Duration::from_millis(200));
    let begin = Instant::now();
    let r = f.unmount();
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(begin.elapsed() > Duration::from_secs(13), "it did not wait");
    let (saving, others): (Vec<_>, Vec<_>) = r
        .err
        .lines()
        .partition(|l| l.contains("a.asif: still saving"));
    assert_eq!(saving.len(), 1, "{}", r.err);
    // On a busy machine one of its questions can go unanswered for a moment.
    let waiting = |l: &&str| l.contains("waiting for the server");
    assert!(others.len() <= 1 && others.iter().all(waiting), "{}", r.err);
    closing.join().unwrap();
    f.assert_nothing_left();
    let saved = f.root.join("saved.asif");
    faulty.copy_to(&saved);
    let mut want = small_raw();
    want[CS..CS + 5000].fill(7);
    f.assert_content(&saved, &want);
}

/// A mount like ours whose file cannot be opened, or is a link.
struct Closed {
    link: bool,
}

impl fuser::Filesystem for Closed {
    fn lookup(&self, _: &fuser::Request, _: fuser::INodeNo, _: &OsStr, reply: fuser::ReplyEntry) {
        let mut attr = FaultyFs(SimStorage::default()).attr(fuser::INodeNo(2));
        if self.link {
            attr.kind = fuser::FileType::Symlink;
        }
        reply.entry(&Duration::ZERO, &attr, fuser::Generation(0));
    }
    fn readlink(&self, _: &fuser::Request, _: fuser::INodeNo, reply: fuser::ReplyData) {
        reply.data(b"../bait");
    }
    fn open(
        &self,
        _: &fuser::Request,
        _: fuser::INodeNo,
        _: fuser::OpenFlags,
        _: bool,
        reply: fuser::ReplyOpen,
    ) {
        reply.error(fuser::Errno::EACCES);
    }
}

#[test]
fn unmount_without_record_keeps_a_mount_that_it_cannot_ask() {
    let f = fixture!();
    f.image("bait", b"");
    for (link, reason) in [(false, "Permission denied"), (true, "(os error 40)")] {
        let mut config = fuser::Config::default();
        config.mount_options = vec![fuser::MountOption::Subtype("asif".into())];
        let session = Served::new(Closed { link }, &f.mnt, &config);
        let r = f.unmount();
        assert_eq!(r.code, 1);
        for part in ["unknown image", "cannot be asked", reason, "still attached"] {
            assert!(r.err.contains(part), "{part}: {}", r.err);
        }
        assert_eq!(mounts_below(&f.root).len(), 1);
        drop(session);
        wait_until("the mount is gone", || mounts_below(&f.root).is_empty());
    }
}

#[test]
fn unmount_without_record_refuses_the_mount_of_another_user() {
    let options = ["--user", "--map-root-user"];
    if !namespaces_usable(&options) {
        return;
    }
    let f = fixture!();
    let img = f.image("a.asif", &writable_image());
    for writable in [false, true] {
        if writable {
            drop(f.attach_writable(&img));
        } else {
            f.attach_ok(&img);
        }
        fs::remove_file(f.state_files().remove(0)).unwrap();
        // Root of a user namespace is somebody else than the user who has mounted.
        let mut c = Command::new("unshare");
        c.args(options).arg(env!("CARGO_BIN_EXE_asif"));
        c.arg("unmount").arg(&f.mnt);
        f.isolate(&mut c);
        let r = finish(&mut c);
        assert_eq!(r.code, 1);
        let user = rustix::process::getuid().as_raw();
        let hint = format!("attached by the user with ID {user}; run `asif unmount` as that user");
        assert!(r.err.contains(&hint), "{}", r.err);
        assert_eq!(mounts_below(&f.root).len(), 1);
        assert_eq!(f.unmount().code, 0);
        f.wait_nothing_left();
    }
}

#[test]
fn unmount_without_record_sees_a_failing_final_save() {
    let f = fixture!();
    let faulty = FaultyDisk::new(writable_image());
    let (_, disk) = f.attach_writable(&faulty.image);
    fs::remove_file(f.state_files().remove(0)).unwrap();
    faulty.fail_syncs();
    // The command first has the server save everything, which works, as nothing has changed.
    // Then it tries to unmount for half a second, because the file is open. In the middle of that
    // comes one more change.
    let writing = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(250));
        disk.write_all_at(&[8; 5000], CS as u64).unwrap();
    });
    let r = f.unmount();
    writing.join().unwrap();
    assert_eq!(r.code, 1, "{}{}", r.out, r.err);
    assert!(r.err.contains("a.asif could not be saved"), "{}", r.err);
    assert!(r.out.contains("no session was recorded"), "{}", r.out);
    f.assert_nothing_left();
}

#[test]
fn a_writer_that_died_elsewhere_is_mentioned() {
    let f = fixture!();
    let img = f.image("a.asif", &writable_image());
    let (pid, disk) = f.attach_writable(&img);
    drop(disk);
    signal(pid, "KILL");
    wait_ended(pid);
    let other = f.other();
    let r = f.attach_writable_at(&img, &other);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(r.err.contains("mnt: the server process"), "{}", r.err);
    assert!(r.err.contains("a.asif ended unexpectedly"), "{}", r.err);
    assert_eq!(f.asif(&["unmount".as_ref(), other.as_path()]).code, 0);
    let r = f.unmount();
    assert_eq!(r.code, 1, "it is not forgotten");
    f.assert_nothing_left();
}

#[test]
fn attach_passes_on_the_last_words_of_a_server_that_ends_at_once() {
    let f = fixture!();
    let img = f.image("a.asif", &small_image());
    // Until the test is fast enough to interfere before the server is recorded.
    for _ in 0..50 {
        let attaching = f.command(&["attach".as_ref(), img.as_path(), &f.mnt]);
        let attaching = std::thread::spawn({
            let mut c = attaching;
            move || finish(&mut c)
        });
        while servers_below(&f.root).is_empty() && !attaching.is_finished() {
            std::thread::yield_now();
        }
        // Whoever holds this lock keeps others from changing any state.
        let state = File::open(f.state_dir()).unwrap();
        rustix::fs::flock(&state, rustix::fs::FlockOperation::LockExclusive).unwrap();
        let recorded = |f: &Fixture| {
            let files = f.state_files();
            files
                .iter()
                .any(|p| p.extension() == Some(OsStr::new("json")))
        };
        let Some(&pid) = servers_below(&f.root).first().filter(|_| !recorded(&f)) else {
            drop(state);
            attaching.join().unwrap();
            f.unmount();
            f.wait_nothing_left();
            continue;
        };
        wait_until("the server is ready", || mounts_below(&f.root).len() == 1);
        std::thread::sleep(Duration::from_millis(200));
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
        let start = stat
            .rsplit_once(") ")
            .unwrap()
            .1
            .split(' ')
            .nth(19)
            .unwrap();
        let status = f.state_dir().join(format!("{pid}-{start}.status"));
        fs::write(status, "{\"Failed\":\"final words\"}").unwrap();
        signal(pid, "KILL");
        // Not reaped yet, but gone with all its threads.
        wait_until("the server dies", || {
            let stat = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
            let threads = fs::read_dir(format!("/proc/{pid}/task")).unwrap().count();
            stat.rsplit_once(") ").unwrap().1.starts_with('Z') && threads == 1
        });
        drop(state);
        let r = attaching.join().unwrap();
        assert_eq!(r.code, 1);
        assert!(r.err.contains("mnt: final words"), "{}", r.err);
        assert!(r.err.contains("ended unexpectedly"), "{}", r.err);
        f.unmount();
        return;
    }
    panic!("the server was always recorded before the test could interfere");
}

#[test]
fn readers_and_writers_of_one_image_exclude_each_other() {
    let f = fixture!();
    let img = f.image("a.asif", &writable_image());
    let other = f.other();
    f.attach_ok(&img);
    let r = f.attach_writable_at(&img, &other);
    assert_eq!(r.code, 1);
    let place = format!("a.asif: is attached at {};", f.mnt.display());
    assert!(r.err.contains(&place), "{}", r.err);
    assert!(!r.err.contains("warning"), "{}", r.err);
    f.unmount_ok();

    f.attach_writable(&img);
    let out = f.root.join("out.raw");
    let place = format!("a.asif: is attached for writing at {};", f.mnt.display());
    for args in [
        &["attach".as_ref(), img.as_path(), &other][..],
        &["info".as_ref(), &img],
        &["check".as_ref(), &img],
        &["to-raw".as_ref(), &img, &out],
    ] {
        let r = f.asif(args);
        assert_eq!((r.code, r.out.as_str()), (1, ""), "{args:?}: {}", r.err);
        assert!(r.err.contains(&place), "{args:?}: {}", r.err);
        assert!(r.err.contains("asif unmount"), "{args:?}: {}", r.err);
        assert_eq!(r.err.lines().count(), 1, "{args:?}: {}", r.err);
    }
    f.unmount_ok();
}

#[test]
fn images_with_problems_are_refused_for_writing() {
    let f = fixture!();
    // Two chunks share their data.
    let twice = ImageBuilder::new().dir_versions(1, 2).full(0, &[1; CS]);
    let data = twice.chunk_count() - 1;
    let twice = twice.raw_entry(1, common::STATUS_FULL | data);
    let img = f.image("a.asif", &twice.build());
    let first = f.asif(&["check".as_ref(), img.as_path()]);
    let first = first
        .out
        .lines()
        .find_map(|l| l.strip_prefix("  - ").map(String::from));
    for foreground in [false, true] {
        let mut args = vec!["attach".as_ref(), "--experimental-write".as_ref()];
        args.extend(foreground.then_some(Path::new("--foreground")));
        args.extend([img.as_path(), &f.mnt]);
        let r = f.asif(&args);
        assert_eq!(r.code, 1);
        assert!(r.err.contains(first.as_ref().unwrap()), "{}", r.err);
        assert!(r.err.contains("run `asif check`"), "{}", r.err);
        f.assert_nothing_left();
    }
    // Without the flag it is still readable.
    f.attach_ok(&img);
    f.unmount_ok();

    let img = f.image("b.asif", &small_image());
    let r = f.attach_writable_at(&img, &f.mnt);
    assert_eq!(r.code, 1);
    assert!(r.err.contains("equal versions"), "{}", r.err);
    assert!(!r.err.contains("asif check"), "it finds nothing: {}", r.err);
}

#[test]
fn an_image_without_write_permission_is_refused_for_writing() {
    let f = fixture!();
    if rustix::process::geteuid().is_root() {
        return common::skip("root may write to everything");
    }
    let img = f.image("a.asif", &writable_image());
    fs::set_permissions(&img, fs::Permissions::from_mode(0o400)).unwrap();
    let r = f.attach_writable_at(&img, &f.mnt);
    assert_eq!(r.code, 1);
    assert!(r.err.contains("a.asif: "), "{}", r.err);
    assert!(r.err.contains("Permission denied"), "{}", r.err);
    f.assert_nothing_left();
}

#[test]
fn unmount_of_a_writable_file_system_in_use_fails_and_can_be_retried() {
    let f = fixture!();
    let img = f.image("a.asif", &writable_image());
    let (pid, disk) = f.attach_writable(&img);
    disk.write_all_at(&[7; 5000], CS as u64).unwrap();
    for _ in 0..2 {
        let r = f.unmount();
        assert_eq!(r.code, 1);
        assert!(r.err.contains("mnt: still in use"), "{}", r.err);
        assert_eq!(f.server(), pid);
    }
    disk.write_all_at(&[8; 5000], 4 * CS as u64).unwrap();
    drop(disk);
    f.unmount_ok();
    let mut want = small_raw();
    want[CS..CS + 5000].fill(7);
    want[4 * CS..4 * CS + 5000].fill(8);
    f.assert_content(&img, &want);
}

#[test]
fn a_writable_copy_of_klein_stays_healthy() {
    let f = fixture!();
    let (Some(asif), Some(gz)) = (sample("klein.asif"), sample("klein.raw.gz")) else {
        return;
    };
    let mut want = vec![];
    let gz = flate2::read::GzDecoder::new(File::open(gz).unwrap());
    let mut gz = gz;
    gz.read_to_end(&mut want).unwrap();
    let img = f.image("copy.asif", &fs::read(&asif).unwrap());
    let (_, disk) = f.attach_writable(&img);
    let mut seed = 77;
    for _ in 0..60 {
        let off = random(&mut seed, want.len());
        let len = 1 + random(&mut seed, 300_000).min(want.len() - off - 1);
        if random(&mut seed, 3) == 0 {
            let hole = FallocateFlags::PUNCH_HOLE | FallocateFlags::KEEP_SIZE;
            rustix::fs::fallocate(&disk, hole, off as u64, len as u64).unwrap();
            want[off..off + len].fill(0);
        } else {
            let data = pseudo_random(seed, len);
            disk.write_all_at(&data, off as u64).unwrap();
            want[off..off + len].copy_from_slice(&data);
        }
    }
    drop(disk);
    f.unmount_ok();
    f.assert_content(&img, &want);
}

// ---------------------------------------------------------------- foreground

fn foreground(f: &Fixture, img: &Path) -> KillOnDrop {
    let args = ["attach".as_ref(), "--foreground".as_ref(), img, &f.mnt];
    let mut c = f.command(&args);
    c.stdout(Stdio::piped()).stderr(Stdio::piped());
    let child = KillOnDrop(c.start().unwrap());
    wait_until("the foreground attach is ready", || f.is_ready());
    child
}

#[test]
fn foreground_serves_until_interrupted() {
    let f = fixture!();
    let img = f.image("a.asif", &small_image());
    let mut child = foreground(&f, &img);
    f.assert_attached();
    assert_eq!(servers_below(&f.root), Vec::<u32>::new());

    let open = File::open(f.mnt.join("disk.raw")).unwrap();
    signal(child.0.id(), "INT");
    wait_until("the request is answered", || f.state_files().len() == 2);
    f.assert_attached();
    assert!(child.0.try_wait().unwrap().is_none());
    drop(open);
    signal(child.0.id(), "INT");
    assert_eq!(child.0.wait().unwrap().code(), Some(0));
    f.assert_nothing_left();

    let (mut out, mut err) = (String::new(), String::new());
    child
        .0
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut out)
        .unwrap();
    child
        .0
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut err)
        .unwrap();
    assert_eq!(out, format!("{}\n", f.mnt.join("disk.raw").display()));
    assert!(err.contains("still in use"), "{err}");
}

#[test]
fn foreground_writes_and_reports_failures_on_stderr() {
    let f = fixture!();
    let faulty = FaultyDisk::new(writable_image());
    let args = ["attach", "--foreground", "--experimental-write"].map(OsStr::new);
    let args = [&args[..], &[faulty.image.as_os_str(), f.mnt.as_os_str()]].concat();
    let mut c = f.command(&args);
    c.stdout(Stdio::null()).stderr(Stdio::piped());
    let mut child = KillOnDrop(c.start().unwrap());
    wait_until("the foreground attach is ready", || f.is_ready());
    let disk = open_rw(&f.disk());
    faulty.fill_up();
    disk.write_all_at(&[7; 5000], CS as u64).unwrap();
    // Two rounds of the timer; the failure is reported once.
    std::thread::sleep(Duration::from_secs(11));
    drop(disk);
    faulty.storage.heal();
    signal(child.0.id(), "INT");
    assert_eq!(child.0.wait().unwrap().code(), Some(0));
    let mut err = String::new();
    let mut stderr = child.0.stderr.take().unwrap();
    stderr.read_to_string(&mut err).unwrap();
    let lines: Vec<&str> = err.lines().collect();
    assert_eq!(lines.len(), 2, "{err}");
    assert!(lines[0].contains("backup copy"), "{err}");
    assert!(lines[1].contains("a.asif cannot be saved"), "{err}");
    f.assert_nothing_left();
    let saved = f.root.join("saved.asif");
    faulty.copy_to(&saved);
    let mut want = small_raw();
    want[CS..CS + 5000].fill(7);
    f.assert_content(&saved, &want);
}

#[test]
fn foreground_attach_can_be_unmounted_from_elsewhere() {
    let f = fixture!();
    let img = f.image("a.asif", &small_image());
    let mut child = foreground(&f, &img);
    let r = f.unmount();
    assert_eq!((r.code, r.err.as_str()), (0, ""));
    assert_eq!(child.0.wait().unwrap().code(), Some(0));
    f.assert_nothing_left();
}

// ---------------------------------------------------------------- encrypted images

const PASSPHRASE: &[u8] = b"s3cret-pass";

impl Fixture {
    /// Write `plain`, a complete ASIF file, as an image encrypted with [`PASSPHRASE`]. Few
    /// iterations, so the tests stay fast.
    fn encrypted_image(&self, name: &str, plain: &[u8]) -> PathBuf {
        let p = self.root.join(name);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&p)
            .unwrap();
        let storage =
            asif::create_encrypted(asif::FileStorage::new(file), PASSPHRASE, 1000).unwrap();
        storage.write_all_at(plain, 0).unwrap();
        storage.sync_data().unwrap();
        p
    }

    /// Start `asif` with `input` on its standard input.
    fn start_with_input<S: AsRef<OsStr>>(&self, args: &[S], input: &[u8]) -> Child {
        let mut c = self.command(args);
        c.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = c.start().unwrap();
        let mut stdin = child.stdin.take().unwrap();
        // A command that fails early may not read it.
        let _ = stdin.write_all(input);
        drop(stdin);
        child
    }

    /// Run `asif` to the end with `input` on its standard input.
    fn asif_input<S: AsRef<OsStr>>(&self, args: &[S], input: &[u8]) -> Run {
        let child = self.start_with_input(args, input);
        let pid = child.id();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || tx.send(child.wait_with_output()));
        let o = rx.recv_timeout(PATIENCE);
        let o = o
            .unwrap_or_else(|_| panic!("asif (pid {pid}) hangs"))
            .unwrap();
        let r = Run {
            code: o.status.code().unwrap(),
            out: String::from_utf8_lossy(&o.stdout).into_owned(),
            err: String::from_utf8_lossy(&o.stderr).into_owned(),
        };
        eprintln!("exit code {}\n{}{}", r.code, r.out, r.err);
        r
    }

    /// Attach the encrypted `image` with the passphrase on standard input, `extra` options first.
    fn attach_encrypted(&self, extra: &[&str], image: &Path, passphrase: &[u8]) -> Run {
        let mut args: Vec<&OsStr> = vec!["attach".as_ref(), "--stdin-passphrase".as_ref()];
        args.extend(extra.iter().map(OsStr::new));
        args.extend([image.as_os_str(), self.mnt.as_os_str()]);
        self.asif_input(&args, passphrase)
    }
}

/// The 52 key bytes of the encrypted `image`, through the library.
fn keys_of(image: &Path) -> Vec<u8> {
    let storage = asif::FileStorage::new(File::open(image).unwrap());
    let header = asif::encrypted::EncryptionHeader::read(&storage).unwrap();
    let keys = asif::encrypted::unlock(&header, PASSPHRASE).unwrap();
    keys.to_bytes().to_vec()
}

/// The content of the encrypted `image`, through the library.
fn decrypted_content(image: &Path) -> Vec<u8> {
    let img = asif::open_image(image, false, &mut |h| {
        asif::encrypted::unlock(h, PASSPHRASE)
    })
    .unwrap();
    assert!(img.is_encrypted());
    let mut content = vec![0; img.size() as usize];
    let mut done = 0;
    while done < content.len() {
        let n = img.read_at(&mut content[done..], done as u64).unwrap();
        assert!(n > 0);
        done += n;
    }
    content
}

/// Whether process `pid` holds a core file size limit of 0, soft and hard, and cannot be dumped.
fn has_no_core_dumps(pid: u32) -> bool {
    let limits = fs::read_to_string(format!("/proc/{pid}/limits")).unwrap();
    let line = limits
        .lines()
        .find(|l| l.starts_with("Max core file size"))
        .unwrap();
    let fields: Vec<&str> = line.split_whitespace().collect();
    // Max core file size <soft> <hard> bytes
    fields[4..6] == ["0", "0"] && is_not_dumpable(pid)
}

/// Whether process `pid`, which runs as this user, cannot be dumped (`PR_SET_DUMPABLE` 0): the
/// kernel then gives the files below `/proc/PID` to root. Root cannot see that difference, so
/// for root this only checks that the process runs as root.
fn is_not_dumpable(pid: u32) -> bool {
    let status = format!("/proc/{pid}/status");
    let Ok(owner) = fs::metadata(&status).map(|m| m.uid()) else {
        return false;
    };
    let me = rustix::process::geteuid().as_raw();
    let text = fs::read_to_string(&status).unwrap_or_default();
    let euid = text
        .lines()
        .find_map(|l| l.strip_prefix("Uid:"))
        .and_then(|l| l.split_whitespace().nth(1)?.parse::<u32>().ok());
    euid == Some(me) && (me == 0 || owner != me)
}

#[test]
fn encrypted_image_attaches_and_reads() {
    let f = fixture!();
    let img = f.encrypted_image("e.asif", &small_image());
    let r = f.attach_encrypted(&[], &img, PASSPHRASE);
    assert_eq!((r.code, r.err.as_str()), (0, ""));
    assert_eq!(r.out, format!("{}\n", f.disk().display()));
    f.server();
    f.assert_attached();
    f.unmount_ok();
}

#[test]
fn encrypted_image_takes_writes() {
    let f = fixture!();
    let img = f.encrypted_image("e.asif", &writable_image());
    let r = f.attach_encrypted(&["--experimental-write"], &img, PASSPHRASE);
    assert_eq!(r.code, 0, "{}", r.err);
    let disk = open_rw(&f.disk());
    disk.write_all_at(&[7; 5000], CS as u64).unwrap();
    drop(disk);
    f.unmount_ok();

    let mut want = small_raw();
    want[CS..CS + 5000].fill(7);
    assert_equal(&decrypted_content(&img), &want);
    let r = f.asif_input(
        &[
            "check".as_ref(),
            "--stdin-passphrase".as_ref(),
            img.as_os_str(),
        ],
        PASSPHRASE,
    );
    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    assert!(r.out.contains("No problems found"), "{}", r.out);
}

/// The server of an encrypted image cannot be dumped, so the kernel gives the files of its `/proc`
/// directory to root; `unmount` must find it without a record all the same, and let it save.
#[test]
fn unmount_without_record_finds_the_server_of_an_encrypted_image() {
    let f = fixture!();
    let img = f.encrypted_image("e.asif", &writable_image());
    let r = f.attach_encrypted(&["--experimental-write"], &img, PASSPHRASE);
    assert_eq!(r.code, 0, "{}", r.err);
    f.server();
    fs::remove_file(f.state_files().remove(0)).unwrap();
    let disk = open_rw(&f.disk());
    disk.write_all_at(&[7; 5000], CS as u64).unwrap();
    drop(disk);
    let r = f.unmount();
    assert_eq!((r.code, r.err.as_str()), (0, ""));
    f.wait_nothing_left();
    let mut want = small_raw();
    want[CS..CS + 5000].fill(7);
    assert_equal(&decrypted_content(&img), &want);
}

#[test]
fn wrong_passphrase_starts_nothing() {
    let f = fixture!();
    let img = f.encrypted_image("e.asif", &writable_image());
    let before = fs::read(&img).unwrap();
    for extra in [&[][..], &["--experimental-write"], &["--foreground"]] {
        let r = f.attach_encrypted(extra, &img, b"wrong\n");
        assert_eq!(r.code, 1, "{extra:?}");
        assert_eq!(r.out, "", "{extra:?}");
        assert_eq!(
            r.err,
            format!("asif: {}: wrong passphrase\n", img.display()),
            "{extra:?}"
        );
        f.assert_nothing_left();
        assert!(!f.state_dir().exists(), "{extra:?}");
    }
    assert!(fs::read(&img).unwrap() == before);
}

#[test]
fn keys_are_not_visible_in_proc() {
    let f = fixture!();
    let img = f.encrypted_image("e.asif", &small_image());
    let r = f.attach_encrypted(&[], &img, PASSPHRASE);
    assert_eq!(r.code, 0, "{}", r.err);
    let server = f.server();
    let keys = keys_of(&img);
    for what in ["cmdline", "environ"] {
        let text = match fs::read(format!("/proc/{server}/{what}")) {
            Ok(text) => text,
            // The server cannot be dumped: only root may read its environment, as its memory.
            Err(e) if what == "environ" && !rustix::process::geteuid().is_root() => {
                assert_eq!(e.kind(), ErrorKind::PermissionDenied, "{e}");
                continue;
            }
            Err(e) => panic!("{what}: {e}"),
        };
        assert!(!text.is_empty(), "{what}");
        assert!(
            !text.windows(PASSPHRASE.len()).any(|w| w == PASSPHRASE),
            "the passphrase is in {what}"
        );
        for key in keys.windows(8) {
            assert!(
                !text.windows(8).any(|w| w == key),
                "key bytes are in {what}"
            );
        }
    }
    assert!(has_no_core_dumps(server));
    f.unmount_ok();
}

/// The files below `dir`, without those below `skip`.
fn files_below(dir: &Path, skip: Option<&Path>) -> Vec<PathBuf> {
    let mut found = vec![];
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if Some(path.as_path()) == skip {
            continue;
        }
        let m = fs::symlink_metadata(&path).unwrap();
        if m.is_dir() {
            found.extend(files_below(&path, skip));
        } else if m.is_file() {
            found.push(path);
        }
    }
    found
}

/// Files below `dir` (without `skip`) that hold any 64-byte piece of `secret`.
fn files_with_plaintext(dir: &Path, skip: Option<&Path>, secret: &[u8]) -> Vec<PathBuf> {
    let pieces: std::collections::HashSet<&[u8]> = secret.windows(64).collect();
    files_below(dir, skip)
        .into_iter()
        .filter(|p| {
            let bytes = fs::read(p).unwrap();
            bytes.windows(64).any(|w| pieces.contains(w))
        })
        .collect()
}

#[test]
fn no_plaintext_file_in_the_state_dir() {
    let f = fixture!();
    let img = f.encrypted_image("e.asif", &writable_image());
    let r = f.attach_encrypted(&["--experimental-write"], &img, PASSPHRASE);
    assert_eq!(r.code, 0, "{}", r.err);
    let secret = pseudo_random(77, 5000);
    let disk = open_rw(&f.disk());
    disk.write_all_at(&secret, 2 * CS as u64 + 100).unwrap();
    disk.sync_all().unwrap();
    // The data is there, decrypted, only in disk.raw.
    let mut back = vec![0; secret.len()];
    disk.read_exact_at(&mut back, 2 * CS as u64 + 100).unwrap();
    assert!(back == secret);
    drop(disk);
    assert_eq!(
        files_with_plaintext(&f.root, Some(&f.mnt), &secret),
        Vec::<PathBuf>::new()
    );
    f.unmount_ok();
    assert_eq!(
        files_with_plaintext(&f.root, None, &secret),
        Vec::<PathBuf>::new()
    );
    // It was saved, encrypted.
    let content = decrypted_content(&img);
    assert!(content[2 * CS + 100..2 * CS + 100 + secret.len()] == secret[..]);
}

#[test]
fn foreground_attach_of_an_encrypted_image_keeps_the_keys_in_process() {
    let f = fixture!();
    let img = f.encrypted_image("e.asif", &small_image());
    let args = [
        "attach".as_ref(),
        "--foreground".as_ref(),
        "--stdin-passphrase".as_ref(),
        img.as_os_str(),
        f.mnt.as_os_str(),
    ];
    let mut child = KillOnDrop(f.start_with_input(&args, PASSPHRASE));
    wait_until("the foreground attach is ready", || f.is_ready());
    assert_eq!(servers_below(&f.root), Vec::<u32>::new());
    f.assert_attached();
    assert!(has_no_core_dumps(child.0.id()));
    let r = f.unmount();
    assert_eq!((r.code, r.err.as_str()), (0, ""));
    assert_eq!(child.0.wait().unwrap().code(), Some(0));
    f.assert_nothing_left();
}

#[test]
fn a_server_whose_keys_end_early_says_so() {
    let f = fixture!();
    let img = f.encrypted_image("e.asif", &small_image());
    for input in [&b""[..], &[1; 51]] {
        let args = [
            "__serve".as_ref(),
            "--keys-on-stdin".as_ref(),
            img.as_os_str(),
            f.mnt.as_os_str(),
        ];
        let r = f.asif_input(&args, input);
        assert_eq!(r.code, 1);
        assert_eq!(r.err, "asif: cannot receive the keys: they ended early\n");
        f.assert_nothing_left();
    }
}

#[test]
fn encrypted_image_without_terminal_or_flag_names_the_flag_and_starts_nothing() {
    let f = fixture!();
    let img = f.encrypted_image("e.asif", &small_image());
    let mut c = if File::options()
        .read(true)
        .write(true)
        .open("/dev/tty")
        .is_err()
    {
        f.command(&["attach".as_ref(), img.as_os_str(), f.mnt.as_os_str()])
    } else if Path::new("/usr/bin/setsid").exists() {
        // A new session has no controlling terminal.
        let mut c = Command::new("/usr/bin/setsid");
        c.args(["--wait", env!("CARGO_BIN_EXE_asif"), "attach"])
            .args([&img, &f.mnt])
            .stdin(Stdio::null());
        f.isolate(&mut c);
        c
    } else {
        assert!(
            std::env::var_os("ASIF_REQUIRE_TTY_TOOLS").is_none_or(|v| v != "1"),
            "ASIF_REQUIRE_TTY_TOOLS=1, but a terminal is open and setsid is missing"
        );
        common::skip("a terminal is open and setsid is missing");
        return;
    };
    let r = finish(&mut c);
    assert_eq!(r.code, 1);
    assert_eq!(r.out, "");
    assert_eq!(
        r.err,
        format!(
            "asif: {}: encrypted, but there is no terminal to ask for the passphrase on; give \
             it with --stdin-passphrase\n",
            img.display()
        )
    );
    f.assert_nothing_left();
    assert!(!f.state_dir().exists());
}

#[test]
fn the_attach_command_dumps_no_core_once_it_reads_a_passphrase() {
    let f = fixture!();
    let img = f.encrypted_image("e.asif", &small_image());
    let args = [
        "attach".as_ref(),
        "--stdin-passphrase".as_ref(),
        img.as_os_str(),
        f.mnt.as_os_str(),
    ];
    let mut c = f.command(&args);
    c.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = KillOnDrop(c.start().unwrap());
    // It waits for the end of the passphrase meanwhile.
    let pid = child.0.id();
    wait_until("core dumps are off in the command", || {
        has_no_core_dumps(pid)
    });
    let mut stdin = child.0.stdin.take().unwrap();
    stdin.write_all(PASSPHRASE).unwrap();
    drop(stdin);
    assert_eq!(child.0.wait().unwrap().code(), Some(0));
    f.server();
    f.assert_attached();
    f.unmount_ok();
}

#[test]
fn a_new_encrypted_image_with_apfs_attaches_with_a_gpt_and_an_apfs_partition() {
    let f = fixture!();
    let found = ["/usr/sbin", "/usr/bin", "/sbin", "/bin"]
        .iter()
        .any(|d| Path::new(d).join("mkfs.apfs").exists());
    if !found {
        common::skip("mkfs.apfs is not installed");
        return;
    }
    let img = f.root.join("e.asif");
    let args = [
        "create".as_ref(),
        "--encrypt".as_ref(),
        "--stdin-passphrase".as_ref(),
        "--size".as_ref(),
        "64m".as_ref(),
        "--apfs=Secret".as_ref(),
        img.as_os_str(),
    ];
    let r = f.asif_input(&args, PASSPHRASE);
    assert_eq!((r.code, r.err.as_str()), (0, ""));
    let r = f.attach_encrypted(&[], &img, PASSPHRASE);
    assert_eq!((r.code, r.err.as_str()), (0, ""));
    let disk = File::open(f.disk()).unwrap();
    assert_eq!(disk.metadata().unwrap().len(), 64 << 20);
    let mut gpt = [0; 1024];
    disk.read_exact_at(&mut gpt, 0).unwrap();
    // Protective MBR, GPT header, and the first partition entry at LBA 2.
    assert_eq!(&gpt[510..512], [0x55, 0xAA]);
    assert_eq!(&gpt[512..520], b"EFI PART");
    let mut entry = [0; 128];
    disk.read_exact_at(&mut entry, 1024).unwrap();
    // The type GUID of APFS, 7C3457EF-0000-11AA-AA11-00306543ECAC, as stored.
    let apfs = [
        0xEF, 0x57, 0x34, 0x7C, 0x00, 0x00, 0xAA, 0x11, 0xAA, 0x11, 0x00, 0x30, 0x65, 0x43, 0xEC,
        0xAC,
    ];
    assert_eq!(&entry[..16], apfs);
    let first = u64::from_le_bytes(entry[32..40].try_into().unwrap());
    assert_eq!(first, 40);
    let mut superblock = [0; 36];
    disk.read_exact_at(&mut superblock, first * 512).unwrap();
    assert_eq!(&superblock[32..36], b"NXSB");
    drop(disk);
    f.unmount_ok();
}
