//! End-to-end tests of `asif attach` and `asif unmount` with real FUSE mounts.
//!
//! They run as a normal user. Without FUSE they report a skip; `ASIF_REQUIRE_FUSE=1` turns that
//! into a failure. Every test has its own state directory and removes its mounts even if it
//! fails.

#[path = "../../asif/tests/common/mod.rs"]
mod common;

use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirBuilderExt, FileExt, MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{Duration, Instant};

use common::{ImageBuilder, pseudo_random};

const CS: usize = 32768;
const EIO: i32 = 5;
const EROFS: i32 = 30;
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

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + PATIENCE;
    while !done() {
        assert!(Instant::now() < deadline, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn signal(pid: u32, name: &str) {
    let s = Command::new("kill")
        .arg(format!("-{name}"))
        .arg(pid.to_string())
        .status()
        .unwrap();
    assert!(s.success());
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
}

impl Drop for Fixture {
    fn drop(&mut self) {
        for m in mounts_below(&self.root).iter().rev() {
            let _ = Command::new("fusermount3")
                .args(["-u", "-z", "--"])
                .arg(&m.point)
                .status();
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while !servers_below(&self.root).is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        for pid in servers_below(&self.root) {
            let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
        }
        if mounts_below(&self.root).is_empty() {
            drop(self.dir.take());
        } else if let Some(d) = self.dir.take() {
            // Never delete through a mount.
            let _ = d.keep();
        }
    }
}

impl Fixture {
    /// `None` after reporting a skip if FUSE cannot be used here.
    fn new() -> Option<Self> {
        let guard = NAMESPACES.read().unwrap_or_else(PoisonError::into_inner);
        Self::with(Turn::Shared(guard))
    }

    /// Like [`new`](Self::new), but no other test runs at the same time.
    fn alone() -> Option<Self> {
        let guard = NAMESPACES.write().unwrap_or_else(PoisonError::into_inner);
        Self::with(Turn::Alone(guard))
    }

    fn with(turn: Turn) -> Option<Self> {
        let device = OpenOptions::new().read(true).write(true).open("/dev/fuse");
        let helper = Command::new("fusermount3").arg("-V").output();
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
    let child = c.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn();
    let child = child.unwrap();
    let pid = child.id();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || tx.send(child.wait_with_output()));
    let o = rx.recv_timeout(PATIENCE);
    let o = o.unwrap_or_else(|_| panic!("{c:?} (pid {pid}) hangs"));
    let o = o.unwrap();
    Run {
        code: o.status.code().unwrap(),
        out: String::from_utf8_lossy(&o.stdout).into_owned(),
        err: String::from_utf8_lossy(&o.stderr).into_owned(),
    }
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
    let ls = Command::new("ls").arg("-a").arg(&f.mnt).output().unwrap();
    let listed = String::from_utf8(ls.stdout).unwrap();
    let mut listed: Vec<&str> = listed.lines().collect();
    listed.sort();
    assert_eq!(listed, [".", "..", "disk.raw"]);

    let m = fs::symlink_metadata(f.mnt.join("disk.raw")).unwrap();
    assert!(m.is_file());
    assert_eq!(m.len(), 8 * CS as u64);
    assert_eq!(m.mode() & 0o7777, 0o444);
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
    let claim = File::open(&f.mnt).unwrap();
    claim.lock().unwrap();
    let r = f.attach(&img);
    assert_eq!(r.code, 1);
    assert!(r.err.contains("in use by another"), "{}", r.err);
    f.assert_nothing_left();
    drop(claim);
    f.attach_ok(&img);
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
    // `finish` captures stdout and stderr like `$(...)` and would report a hang.
    let mut c = Command::new("sh");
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
    wait_until("the server dies", || servers_below(&f.root).is_empty());
    assert_eq!(mounts_below(&f.root).len(), 1);
    let r = f.unmount();
    assert_eq!((r.code, r.err.as_str()), (0, ""));
    assert!(r.out.contains("was no longer running"), "{}", r.out);
    assert!(r.out.contains("removed the dead mount"), "{}", r.out);
    f.assert_nothing_left();
    drop(open);
    f.attach_ok(&img);
    f.assert_attached();
}

#[test]
fn killed_server_does_not_block_a_new_attach() {
    let f = fixture!();
    let img = f.image("a.asif", &small_image());
    signal(f.attach_ok(&img), "KILL");
    wait_until("the server dies", || servers_below(&f.root).is_empty());
    let r = f.attach(&img);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(r.err.contains("removed a dead mount"), "{}", r.err);
    assert_eq!(mounts_below(&f.root).len(), 1);
    f.assert_attached();
    assert_eq!(f.unmount().code, 0);
    f.assert_nothing_left();
}

fn fusermount(args: &[&str], dir: &Path) {
    let s = Command::new("fusermount3").args(args).arg(dir).status();
    assert!(s.unwrap().success());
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
    f.wait_nothing_left();
}

#[test]
fn state_without_server_and_mount_is_cleaned_up() {
    let f = fixture!();
    let img = f.image("a.asif", &small_image());
    let leave_stale_state = || {
        signal(f.attach_ok(&img), "KILL");
        wait_until("the server dies", || servers_below(&f.root).is_empty());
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
    f.attach_ok(&img);
    assert_eq!(f.state_files().len(), 1);
    f.assert_attached();

    // Even the directory itself may be gone.
    signal(f.server(), "KILL");
    wait_until("the server dies", || servers_below(&f.root).is_empty());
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
    let holder = holder.stdout(Stdio::piped()).stderr(Stdio::null()).spawn();
    let Ok(holder) = holder else {
        common::skip("unshare is not installed");
        return;
    };
    let mut holder = KillOnDrop(holder);
    let mut line = [0u8; 1];
    let stdout = holder.0.stdout.as_mut().unwrap();
    if stdout.read(&mut line).unwrap() == 0 {
        common::skip("user namespaces are not available");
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
    let mut other = KillOnDrop(Command::new("sleep").arg("600").spawn().unwrap());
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
    let status = c.stdout(writer).stderr(Stdio::null()).status().unwrap();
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
    wait_until("the server dies", || servers_below(&f.root).is_empty());
    let status = f.state_dir().join(format!("{pid}-{start}.status"));
    fs::write(status, "{\"Failed\":\"final words\"}").unwrap();
    let r = f.unmount();
    assert_eq!(r.code, 1);
    assert!(r.err.contains("mnt: final words"), "{}", r.err);
    assert!(r.out.contains("removed the dead mount"), "{}", r.out);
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

// ---------------------------------------------------------------- foreground

fn foreground(f: &Fixture, img: &Path) -> KillOnDrop {
    let args = ["attach".as_ref(), "--foreground".as_ref(), img, &f.mnt];
    let mut c = f.command(&args);
    c.stdout(Stdio::piped()).stderr(Stdio::piped());
    let child = KillOnDrop(c.spawn().unwrap());
    wait_until("the foreground attach is ready", || {
        f.state_files().len() == 1 && mounts_below(&f.root).len() == 1
    });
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
fn foreground_attach_can_be_unmounted_from_elsewhere() {
    let f = fixture!();
    let img = f.image("a.asif", &small_image());
    let mut child = foreground(&f, &img);
    let r = f.unmount();
    assert_eq!((r.code, r.err.as_str()), (0, ""));
    assert_eq!(child.0.wait().unwrap().code(), Some(0));
    f.assert_nothing_left();
}
