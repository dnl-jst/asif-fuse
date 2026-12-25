//! Tests of `asif mount` with real loop devices and the real APFS driver. They need root and are
//! ignored by default. Run them with `scripts/root-tests.sh`, which limits their time and
//! removes whatever a failed test leaves behind.
//!
//! Only the tests of the test helpers run without root.
//!
//! Every test works in its own directory and only touches loop devices with a file in there.

#[path = "../../asif/tests/common/mod.rs"]
mod common;
mod space;

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, FileExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use common::{ImageBuilder, pseudo_random, sample};

const ASIF: &str = env!("CARGO_BIN_EXE_asif");
/// The user that sudo reports in these tests; exists nowhere.
const UID: u32 = 1234;
const GID: u32 = 5678;
/// The owner that is stored in the sample images.
const STORED: (u32, u32) = (99, 99);
/// Number of files in the checksum lists.
const FILES: usize = 506;
const CS: usize = 32768;
/// Passphrase of the encrypted images that the tests create.
const PASSPHRASE: &[u8] = b"s3cret-pass";

#[derive(Debug)]
struct Run {
    code: Option<i32>,
    out: String,
    err: String,
}

#[derive(Debug, Clone)]
struct Mount {
    point: PathBuf,
    options: String,
    fstype: String,
    /// Options of the file system itself.
    super_options: String,
}

fn run(c: &mut Command) -> Run {
    let o = c.stdin(Stdio::null()).output().unwrap();
    run_of(o)
}

fn run_of(o: std::process::Output) -> Run {
    Run {
        code: o.status.code(),
        out: String::from_utf8_lossy(&o.stdout).into_owned(),
        err: String::from_utf8_lossy(&o.stderr).into_owned(),
    }
}

/// Like [`run`], with `input` on standard input, such as a passphrase.
fn run_input(c: &mut Command, input: &[u8]) -> Run {
    c.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = c.spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    // A command that does not read its input may already have ended.
    let _ = stdin.write_all(input);
    drop(stdin);
    run_of(child.wait_with_output().unwrap())
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(Instant::now() < deadline, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The backing file of every loop device in use.
fn all_loops() -> BTreeMap<String, PathBuf> {
    let names = fs::read_dir("/sys/block").unwrap();
    names
        .filter_map(|e| {
            let e = e.unwrap();
            let file = fs::read(e.path().join("loop/backing_file")).ok()?;
            let file = Path::new(std::ffi::OsStr::from_bytes(file.strip_suffix(b"\n")?));
            Some((e.file_name().into_string().ok()?, file.into()))
        })
        .collect()
}

struct Fixture {
    root: PathBuf,
    mnt: PathBuf,
    dir: Option<tempfile::TempDir>,
    /// The passphrase of the images of an encrypted test. The helpers that open an image give it
    /// with `--stdin-passphrase` then.
    passphrase: Option<Vec<u8>>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        // Nothing of this is left unless the test has failed. The path of a loop device only
        // proves something until the processes are gone, as a mount namespace may go with them.
        // An open device cannot get another file, so what is ours now is still ours below.
        let mut held = vec![];
        for name in self.loops().into_keys() {
            let node = format!("/dev/{name}");
            match File::open(&node) {
                Ok(open) if self.loops().contains_key(&name) => held.push((node, open)),
                Ok(_) => {}
                Err(e) => eprintln!("{node} is left over, but cannot be opened: {e}"),
            }
        }
        // Without its server a file system answers with errors instead of blocking us.
        for pid in self.servers() {
            let _ = Command::new("kill").args(["-KILL", &pid]).status();
        }
        let unmount = |fuse: bool| {
            for m in self.mounts().iter().rev() {
                if (m.fstype == "fuse.asif") == fuse {
                    let _ = Command::new("umount").arg("-l").arg(&m.point).status();
                }
            }
        };
        unmount(false);
        for (node, open) in held {
            let _ = Command::new("losetup").args(["-d", &node]).status();
            drop(open);
        }
        unmount(true);
        if !self.mounts().is_empty() {
            // Never delete through a mount.
            let _ = self.dir.take().map(tempfile::TempDir::keep);
        }
    }
}

impl Fixture {
    fn new() -> Self {
        assert!(
            rustix::process::geteuid().is_root(),
            "these tests need root; run scripts/root-tests.sh with sudo"
        );
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        // The simulated user must be able to reach the mount.
        fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
        let mnt = root.join("mnt");
        fs::create_dir(&mnt).unwrap();
        fs::DirBuilder::new()
            .mode(0o700)
            .create(root.join("state"))
            .unwrap();
        Fixture {
            root,
            mnt,
            dir: Some(dir),
            passphrase: None,
        }
    }

    /// `None` after reporting a skip if there is no APFS driver.
    fn with_apfs() -> Option<Self> {
        let f = Self::new();
        let _ = Command::new("modprobe").args(["-q", "apfs"]).status();
        let known = fs::read_to_string("/proc/filesystems").unwrap();
        let fuse = ["/usr/sbin", "/usr/bin", "/sbin", "/bin"];
        let fuse = fuse.iter().any(|d| Path::new(d).join("apfs-fuse").exists());
        if known.lines().any(|l| l.trim() == "apfs") || fuse {
            return Some(f);
        }
        common::skip("neither the apfs kernel module nor apfs-fuse is installed");
        None
    }

    fn isolate<'c>(&self, c: &'c mut Command) -> &'c mut Command {
        c.env("ASIF_STATE_DIR", self.root.join("state"))
            .env("SUDO_UID", UID.to_string())
            .env("SUDO_GID", GID.to_string())
            .env("asif", ASIF)
            .env("root", &self.root)
            .current_dir(&self.root)
    }

    fn command(&self, args: &[&Path]) -> Command {
        let mut c = Command::new("timeout");
        c.args(["-k", "5", "100", ASIF]).args(args);
        self.isolate(&mut c);
        c
    }

    /// Run `asif ARGS` on an image, with [`Fixture::passphrase`] if there is one.
    fn unlocked(&self, args: &[&Path]) -> Run {
        let Some(passphrase) = &self.passphrase else {
            return run(&mut self.command(args));
        };
        let mut all = vec![args[0], Path::new("--stdin-passphrase")];
        all.extend(&args[1..]);
        run_input(&mut self.command(&all), passphrase)
    }

    fn mount(&self, options: &[&str], image: &Path) -> Run {
        let mut args = vec![Path::new("mount")];
        args.extend(options.iter().map(Path::new));
        args.extend([image, &self.mnt]);
        self.unlocked(&args)
    }

    fn mount_ok(&self, options: &[&str], image: &Path) {
        let r = self.mount(options, image);
        assert_eq!((r.code, r.err.as_str()), (Some(0), ""));
    }

    fn unmount(&self) -> Run {
        run(&mut self.command(&[Path::new("unmount"), &self.mnt]))
    }

    fn unmount_ok(&self) -> String {
        let r = self.unmount();
        assert_eq!((r.code, unexpected(&r.err)), (Some(0), vec![]));
        self.assert_nothing_left();
        r.out
    }

    fn mounts(&self) -> Vec<Mount> {
        let table = fs::read_to_string("/proc/self/mountinfo").unwrap();
        let lines = table.lines().map(|line| {
            let f: Vec<&str> = line.split(' ').collect();
            let dash = f.iter().position(|x| *x == "-").unwrap();
            Mount {
                point: f[4].into(),
                options: f[5].into(),
                fstype: f[dash + 1].into(),
                super_options: f[dash + 3].into(),
            }
        });
        lines.filter(|m| m.point.starts_with(&self.root)).collect()
    }

    /// Loop devices on a file of this fixture.
    fn loops(&self) -> BTreeMap<String, PathBuf> {
        let mut all = all_loops();
        all.retain(|_, file| file.starts_with(&self.root));
        all
    }

    fn servers(&self) -> Vec<String> {
        let root = self.root.to_str().unwrap();
        fs::read_dir("/proc")
            .unwrap()
            .filter_map(|e| e.ok()?.file_name().into_string().ok())
            .filter(|pid| {
                let line = fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
                let line = String::from_utf8_lossy(&line).into_owned();
                line.contains("\0__serve\0") && line.contains(root)
            })
            .collect()
    }

    fn assert_nothing_left(&self) {
        let mounts = self.mounts();
        assert!(mounts.is_empty(), "{mounts:?}");
        assert_eq!(self.loops(), BTreeMap::new());
        wait_until("the server ends", || self.servers().is_empty());
        let state = fs::read_dir(self.root.join("state")).unwrap();
        let state: Vec<_> = state.map(|e| e.unwrap().file_name()).collect();
        assert!(state.is_empty(), "{state:?}");
    }

    /// The directory with the files: apfs-fuse shows them below `root`.
    fn content(&self) -> PathBuf {
        let below = self.mnt.join("root");
        if self
            .mounts()
            .iter()
            .any(|m| m.fstype.starts_with("fuse") && m.point == self.mnt)
        {
            below
        } else {
            self.mnt.clone()
        }
    }

    /// A container that starts like APFS, but holds nothing usable.
    fn broken_image(&self) -> PathBuf {
        let mut content = pseudo_random(5, CS);
        content[32..36].copy_from_slice(b"NXSB");
        let path = self.root.join("broken.asif");
        fs::write(&path, ImageBuilder::new().full(0, &content).build()).unwrap();
        path
    }

    /// Run a script in a mount namespace of its own, where programs can be replaced.
    fn script(&self, text: &str) -> Run {
        let mut c = Command::new("timeout");
        c.args(["-k", "5", "100", "unshare", "--mount", "sh", "-c", text]);
        run(self.isolate(&mut c))
    }
}

/// The messages of `asif unmount` without the one that only says that the disk is slow.
fn unexpected(messages: &str) -> Vec<&str> {
    let slow = "still saving the last changes, which can take a while on a slow disk";
    messages.lines().filter(|l| !l.contains(slow)).collect()
}

#[test]
fn only_the_message_about_a_slow_disk_is_expected() {
    let slow = "asif: a.asif: still saving the last changes, which can take a while on a slow disk";
    let bad = "asif: a.asif: the last changes may be lost";
    assert_eq!(unexpected(""), Vec::<&str>::new());
    assert_eq!(unexpected(&format!("{slow}\n")), Vec::<&str>::new());
    assert_eq!(unexpected(&format!("{slow}\n{bad}\n")), [bad]);
}

/// Sample image and its checksum list.
fn sample_with_sums(name: &str) -> Option<(PathBuf, PathBuf)> {
    let image = sample(&format!("{name}.asif"))?.canonicalize().unwrap();
    let sums = sample(&format!("{name}.sha256"))?.canonicalize().unwrap();
    Some((image, sums))
}

/// The files of a checksum list.
fn listed(sums: &Path) -> Vec<String> {
    let text = fs::read_to_string(sums).unwrap();
    let names = text.lines().map(|l| l[66..].trim_start_matches('*').into());
    let names: Vec<String> = names.collect();
    assert_eq!(names.len(), FILES);
    names
}

fn verify_checksums(dir: &Path, sums: &Path) {
    verify_some_checksums(dir, sums, FILES);
}

/// Like [`verify_checksums`] with a list of `count` files.
fn verify_some_checksums(dir: &Path, sums: &Path, count: usize) {
    let mut c = Command::new("sha256sum");
    let r = run(c
        .arg("--check")
        .arg(sums)
        .current_dir(dir)
        .env("LC_ALL", "C"));
    let good = r.out.lines().filter(|l| l.ends_with(": OK")).count();
    let bad: Vec<&str> = r.out.lines().filter(|l| !l.ends_with(": OK")).collect();
    assert_eq!((r.code, good), (Some(0), count), "{bad:?} {}", r.err);
}

fn verify_owners(dir: &Path, sums: &Path, owner: (u32, u32)) {
    for name in listed(sums) {
        let path = dir.join(name);
        let m = fs::symlink_metadata(&path).unwrap();
        assert_eq!((m.uid(), m.gid()), owner, "{path:?}");
    }
}

fn complete_mount(name: &str) {
    let Some(f) = Fixture::with_apfs() else {
        return;
    };
    let Some((image, sums)) = sample_with_sums(name) else {
        return;
    };
    f.mount_ok(&[], &image);
    let mounts = f.mounts();
    assert_eq!(mounts.len(), 2, "{mounts:?}");
    let ours = mounts.iter().find(|m| m.point == f.mnt).unwrap();
    for option in ["ro", "nosuid", "nodev"] {
        assert!(ours.options.split(',').any(|o| o == option), "{ours:?}");
    }
    let loops = f.loops();
    assert_eq!(loops.len(), 1, "{loops:?}");
    let device = loops.keys().next().unwrap();
    let read_only = fs::read_to_string(format!("/sys/block/{device}/ro")).unwrap();
    assert_eq!(read_only.trim(), "1");

    let dir = f.content();
    verify_checksums(&dir, &sums);
    verify_owners(&dir, &sums, (UID, GID));
    let top = fs::metadata(&dir).unwrap();
    assert_eq!((top.uid(), top.gid()), (UID, GID));
    // The user can really work with the files.
    let mut c = Command::new("setpriv");
    c.args(["--clear-groups", "--reuid", &UID.to_string()]);
    c.args(["--regid", &GID.to_string(), "cat", "--"]);
    let r = run(c.arg(dir.join(&listed(&sums)[0])));
    assert_eq!(r.code, Some(0), "{}", r.err);

    let again = f.mount(&[], &image);
    assert_eq!(again.code, Some(1));
    assert!(again.err.contains("already attached here"), "{}", again.err);
    assert_eq!(f.unmount_ok(), "");
}

#[test]
#[ignore = "needs root"]
fn klein_is_mounted_completely() {
    complete_mount("klein");
}

#[test]
#[ignore = "needs root"]
fn gross_is_mounted_completely() {
    complete_mount("gross");
}

#[test]
#[ignore = "needs root"]
fn stored_owners_are_kept_on_request_and_without_sudo() {
    let Some(f) = Fixture::with_apfs() else {
        return;
    };
    let Some((image, sums)) = sample_with_sums("klein") else {
        return;
    };
    f.mount_ok(&["--keep-owner"], &image);
    verify_owners(&f.content(), &sums, STORED);
    f.unmount_ok();

    let mut c = f.command(&[Path::new("mount"), &image, &f.mnt]);
    let r = run(c.env_remove("SUDO_UID").env_remove("SUDO_GID"));
    assert_eq!((r.code, r.err.as_str()), (Some(0), ""));
    verify_owners(&f.content(), &sums, STORED);
    f.unmount_ok();
}

#[test]
#[ignore = "needs root"]
fn unmount_of_a_busy_file_system_changes_nothing_and_can_be_retried() {
    let Some(f) = Fixture::with_apfs() else {
        return;
    };
    let Some((image, sums)) = sample_with_sums("klein") else {
        return;
    };
    f.mount_ok(&[], &image);
    let before = (f.mounts().len(), f.loops(), f.servers());
    let open = File::open(f.content().join(&listed(&sums)[0])).unwrap();
    for _ in 0..2 {
        let r = f.unmount();
        assert_eq!(r.code, Some(1));
        assert!(r.err.contains("mnt: still in use"), "{}", r.err);
        assert_eq!((f.mounts().len(), f.loops(), f.servers()), before);
    }
    verify_checksums(&f.content(), &sums);
    drop(open);
    f.unmount_ok();
}

#[test]
#[ignore = "needs root"]
fn a_failed_mount_leaves_no_loop_device_and_no_fuse_mount() {
    let Some(f) = Fixture::with_apfs() else {
        return;
    };
    let r = f.mount(&[], &f.broken_image());
    assert_eq!(r.code, Some(1));
    assert!(
        r.err.contains("cannot mount the APFS file system"),
        "{}",
        r.err
    );
    assert!(!r.err.contains("undoing"), "{}", r.err);
    f.assert_nothing_left();

    let Some((image, _)) = sample_with_sums("klein") else {
        return;
    };
    let r = f.mount(&["--volume", "57"], &image);
    assert_eq!(r.code, Some(1));
    assert!(
        r.err.contains("cannot mount the APFS file system"),
        "{}",
        r.err
    );
    f.assert_nothing_left();
    f.mount_ok(&[], &image);
    f.unmount_ok();
}

#[test]
#[ignore = "needs root"]
fn unmount_cleans_up_after_a_killed_server() {
    let Some(f) = Fixture::with_apfs() else {
        return;
    };
    let Some((image, _)) = sample_with_sums("klein") else {
        return;
    };
    for by_mount in [false, true] {
        f.mount_ok(&[], &image);
        let servers = f.servers();
        assert_eq!(servers.len(), 1);
        let killed = Command::new("kill").args(["-KILL", &servers[0]]).status();
        assert!(killed.unwrap().success());
        wait_until("the server dies", || f.servers().is_empty());
        if by_mount {
            // The next mount on the directory cleans up as well.
            let r = f.mount(&[], &image);
            assert_eq!(r.code, Some(0), "{}", r.err);
            assert!(r.err.contains("was no longer running"), "{}", r.err);
            assert_eq!((f.mounts().len(), f.loops().len()), (2, 1));
            f.unmount_ok();
        } else {
            let out = f.unmount_ok();
            assert!(out.contains("was no longer running"), "{out}");
        }
    }
}

/// Shell function: replace the program $1 by the script in $2, which finds the original as
/// `$root/original`.
const REPLACE: &str = "
replace() {
    path=$(PATH=/usr/sbin:/usr/bin:/sbin:/bin command -v \"$1\")
    cp \"$path\" \"$root/original\"
    printf '%s\\n' '#!/bin/sh' \"$2\" > \"$root/$1\"
    chmod 755 \"$root/$1\"
    mount --bind \"$root/$1\" \"$path\"
}
";

#[test]
#[ignore = "needs root"]
fn unmount_cleans_up_after_a_killed_mount_command() {
    let Some(f) = Fixture::with_apfs() else {
        return;
    };
    f.broken_image();
    let original = f.root.join("original");
    let original = original.display();
    for (program, script) in [
        // Before the number of the loop device is recorded, and after that.
        (
            "losetup",
            format!("{original} \"$@\"; [ \"$1\" != --find ] || kill -KILL $PPID"),
        ),
        ("mount", "kill -KILL $PPID".into()),
    ] {
        let r = f.script(&format!(
            "{REPLACE}
            replace {program} '{script}'
            \"$asif\" mount broken.asif mnt; echo \"mount $?\"
            grep -l \"^$root/\" /sys/block/loop*/loop/backing_file | wc -l
            \"$asif\" unmount mnt; echo \"unmount $?\""
        ));
        assert_eq!(r.out, "mount 137\n1\nunmount 0\n", "{program}: {}", r.err);
        f.assert_nothing_left();
    }
}

#[test]
#[ignore = "needs root"]
fn unmount_leaves_a_replaced_loop_device_alone() {
    let Some(f) = Fixture::with_apfs() else {
        return;
    };
    let Some((image, _)) = sample_with_sums("klein") else {
        return;
    };
    f.mount_ok(&[], &image);
    let name = f.loops().into_keys().next().unwrap();
    let node = format!("/dev/{name}");
    // Somebody removes the upper layers by hand and uses the device for something else.
    let other = f.root.join("other.img");
    fs::write(&other, vec![0; 1 << 20]).unwrap();
    assert!(
        Command::new("umount")
            .arg(&f.mnt)
            .status()
            .unwrap()
            .success()
    );
    let losetup = |args: &[&Path]| Command::new("losetup").args(args).status().unwrap();
    assert!(losetup(&[Path::new("-d"), Path::new(&node)]).success());
    wait_until("the device is released", || f.loops().is_empty());
    if !losetup(&[Path::new(&node), &other]).success() {
        common::skip(&format!("{node} was taken by another program"));
        return;
    }
    let r = f.unmount();
    assert_eq!((r.code, unexpected(&r.err)), (Some(0), vec![]));
    assert!(
        r.out.contains("no longer belongs to this image"),
        "{}",
        r.out
    );
    assert_eq!(f.loops(), BTreeMap::from([(name, other)]));
    assert!(losetup(&[Path::new("-d"), Path::new(&node)]).success());
    wait_until("the device is released", || f.loops().is_empty());
    f.assert_nothing_left();
}

#[test]
#[ignore = "needs root"]
fn attach_works_as_root() {
    let f = Fixture::new();
    let data = pseudo_random(1, CS);
    let image = f.root.join("a.asif");
    fs::write(&image, ImageBuilder::new().full(1, &data).build()).unwrap();
    let r = run(&mut f.command(&[Path::new("attach"), &image, &f.mnt]));
    assert_eq!((r.code, r.err.as_str()), (Some(0), ""));
    let disk = f.mnt.join("disk.raw");
    assert_eq!(r.out, format!("{}\n", disk.display()));
    let content = fs::read(&disk).unwrap();
    assert_eq!(content.len(), 8 * CS);
    assert!(content[CS..2 * CS] == data && content[..CS].iter().all(|&b| b == 0));

    let open = File::open(&disk).unwrap();
    let r = f.unmount();
    assert_eq!(r.code, Some(1));
    assert!(r.err.contains("mnt: still in use"), "{}", r.err);
    drop(open);
    assert_eq!(f.unmount_ok(), "");
}

// ---------------------------------------------------------------- writing
//
// All of this happens to copies. The tests print what they find out about the kernel and the
// driver, so that one run tells as much as possible.

const MIB: usize = 1 << 20;

/// Show `text` even if the test passes.
fn report(text: &str) {
    let mut err = std::io::stderr();
    for line in text.trim_end().lines() {
        let _ = writeln!(err, "    | {line}");
    }
}

/// Messages of the kernel that the tests are interested in.
struct KernelLog(usize);

impl KernelLog {
    fn read() -> Vec<String> {
        let r = run(&mut Command::new("dmesg"));
        r.out.lines().map(String::from).collect()
    }

    fn start() -> Self {
        KernelLog(Self::read().len())
    }

    /// Print what is new. A bug of the kernel is a failure of the test.
    fn finish(self) {
        let all = Self::read();
        let new = &all[self.0.min(all.len())..];
        let of_interest = |l: &&String| {
            let l = l.to_lowercase();
            ["apfs", "loop", "i/o error", "fuse"]
                .iter()
                .any(|w| l.contains(w))
        };
        let lines: Vec<_> = new.iter().filter(of_interest).collect();
        report(&format!(
            "kernel log: {} lines, the last ones:",
            lines.len()
        ));
        for line in lines.iter().rev().take(8).rev() {
            report(&format!("  {line}"));
        }
        let bug = |l: &&String| {
            ["BUG:", "Oops", "general protection"]
                .iter()
                .any(|w| l.contains(w))
        };
        assert_eq!(new.iter().find(bug), None);
    }
}

/// Files that a test has written, by their path below the mounted directory.
#[derive(Default)]
struct Written(BTreeMap<String, Vec<u8>>);

impl Written {
    /// Write a file and its directories.
    fn put(&mut self, dir: &Path, name: &str, data: Vec<u8>) {
        let path = dir.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, &data).unwrap_or_else(|e| panic!("{path:?}: {e}"));
        self.0.insert(name.into(), data);
    }

    fn verify(&self, dir: &Path) {
        for (name, want) in &self.0 {
            let path = dir.join(name);
            let found = fs::read(&path).unwrap_or_else(|e| panic!("{path:?}: {e}"));
            let differs = found.iter().zip(want).position(|(a, b)| a != b);
            assert_eq!((found.len(), differs), (want.len(), None), "{path:?}");
        }
    }

    /// There are no other files below `top`, whose names must be exactly as they were written.
    fn verify_names(&self, dir: &Path, top: &str) {
        let mut found = vec![];
        let mut open = vec![dir.join(top)];
        while let Some(path) = open.pop() {
            for entry in fs::read_dir(&path).unwrap() {
                let entry = entry.unwrap();
                if entry.file_type().unwrap().is_dir() {
                    open.push(entry.path());
                } else {
                    let path = entry.path();
                    found.push(path.strip_prefix(dir).unwrap().to_str().unwrap().to_owned());
                }
            }
        }
        found.sort();
        let prefix = format!("{top}/");
        let want = self.0.keys().filter(|n| n.starts_with(&prefix));
        assert_eq!(found, want.cloned().collect::<Vec<_>>());
    }
}

/// What `apfsck` says about an image: exit code and lines.
type Verdict = (Option<i32>, Vec<String>);

impl Fixture {
    /// `None` after reporting a skip if the kernel does not know APFS.
    fn for_writing() -> Option<Self> {
        let f = Self::with_apfs()?;
        let known = fs::read_to_string("/proc/filesystems").unwrap();
        if known.lines().any(|l| l.trim() == "apfs") {
            return Some(f);
        }
        common::skip("writing needs the apfs kernel module");
        None
    }

    /// A copy of a sample image that a test may change. The original is only read.
    fn copy(&self, image: &Path) -> PathBuf {
        let copy = self.root.join(image.file_name().unwrap());
        let mut c = Command::new("cp");
        c.args(["--sparse=always", "--reflink=auto", "--"]);
        let r = run(c.arg(image).arg(&copy));
        assert_eq!(r.code, Some(0), "{}", r.err);
        fs::set_permissions(&copy, fs::Permissions::from_mode(0o600)).unwrap();
        copy
    }

    fn mount_writable(&self, options: &[&str], image: &Path) {
        let mut all = vec!["--experimental-write"];
        all.extend(options);
        let r = self.mount(&all, image);
        assert_eq!(r.code, Some(0), "{}", r.err);
        assert_eq!(r.err.lines().count(), 1, "{}", r.err);
        for part in ["warning: ", "backup copy", "APFS driver"] {
            assert!(r.err.contains(part), "{}", r.err);
        }
        let m = self.apfs_mount().unwrap();
        assert!(m.super_options.starts_with("rw"), "{m:?}");
        for option in ["rw", "nosuid", "nodev"] {
            assert!(m.options.split(',').any(|o| o == option), "{m:?}");
        }
    }

    fn apfs_mount(&self) -> Option<Mount> {
        self.mounts().into_iter().rfind(|m| m.point == self.mnt)
    }

    /// End the server at once, without a new process: that would take time.
    fn kill_server(&self) {
        let servers = self.servers();
        assert_eq!(servers.len(), 1);
        let pid = rustix::process::Pid::from_raw(servers[0].parse().unwrap()).unwrap();
        rustix::process::kill_process(pid, rustix::process::Signal::KILL).unwrap();
        wait_until("the server dies", || self.servers().is_empty());
    }

    fn asif(&self, args: &[&str], image: &Path) -> Run {
        let mut all: Vec<&Path> = args.iter().map(Path::new).collect();
        all.push(image);
        self.unlocked(&all)
    }

    fn assert_no_problems(&self, image: &Path) {
        let r = self.asif(&["check"], image);
        assert_eq!(r.code, Some(0), "{}{}", r.out, r.err);
        assert!(r.out.contains("No problems found"), "{}", r.out);
    }

    /// Run `apfsck` on an image, which is attached read-only. `None` if it is not installed.
    fn apfsck(&self, options: &[&str], image: &Path) -> Option<Verdict> {
        if run(Command::new("sh").args(["-c", "command -v apfsck"])).code != Some(0) {
            return None;
        }
        let dir = self.root.join("apfsck");
        fs::create_dir_all(&dir).unwrap();
        let r = self.unlocked(&[Path::new("attach"), image, &dir]);
        assert_eq!(r.code, Some(0), "{}", r.err);
        let mut c = Command::new("losetup");
        c.args(["--find", "--show", "--partscan", "--read-only"]);
        let r = run(c.arg(dir.join("disk.raw")));
        assert_eq!(r.code, Some(0), "{}", r.err);
        let node = r.out.trim();
        let partition = format!("{node}p1");
        wait_until("the partition appears", || Path::new(&partition).exists());
        let mut c = Command::new("timeout");
        let r = run(c.args(["100", "apfsck"]).args(options).arg(&partition));
        assert!(run(Command::new("losetup").args(["-d", node])).code == Some(0));
        wait_until("the device is released", || self.loops().is_empty());
        let end = run(&mut self.command(&[Path::new("unmount"), &dir]));
        assert_eq!(end.code, Some(0), "{}", end.err);
        let text = (r.out + &r.err).replace(node, "LOOP");
        Some((r.code, text.lines().map(String::from).collect()))
    }

    /// `apfsck` finds nothing in the changed `copy` that it does not find in the `original`.
    fn compare_with_apfsck(&self, original: &Path, copy: &Path) {
        // One option at a time, as it stops at its first error. What the options add need not be
        // an error, for example signs of a past crash, so it is only shown.
        for (options, counts) in [(&[][..], true), (&["-c"][..], false), (&["-w"][..], false)] {
            let Some(before) = self.apfsck(options, original) else {
                common::skip("apfsck is not installed");
                return;
            };
            if before.0 != Some(0) && !counts {
                report(&format!(
                    "apfsck {options:?}: fails for the original, not compared"
                ));
                continue;
            }
            let after = self.apfsck(options, copy).unwrap();
            let new: Vec<_> = after.1.iter().filter(|l| !before.1.contains(l)).collect();
            report(&format!(
                "apfsck {options:?}: original {:?} {:?}, changed copy {:?}, new lines {new:?}",
                before.0, before.1, after.0
            ));
            if before.0 != Some(0) {
                report(
                    "INCOMPLETE: apfsck stops at its first error, which the original has as well. \
                     This covers the trees of files, extents and object maps, but neither the \
                     queues of freed blocks nor the allocation bitmaps. The counts of free blocks \
                     are compared separately.",
                );
            }
            if counts {
                assert_eq!((after.0, new.len()), (before.0, 0), "{new:?}");
            }
        }
    }

    /// Everything that can be said about a changed copy without the files in it.
    fn verify_image(&self, original: &Path, copy: &Path) {
        self.assert_no_problems(copy);
        let passphrase = self.passphrase.as_deref();
        let [before, after] = [original, copy].map(|image| free_space(image, passphrase).unwrap());
        assert!(
            after.transaction >= before.transaction,
            "{before:?} {after:?}"
        );
        report(&format!(
            "free blocks: {} before, {} after; {} bitmaps agree with the counts",
            before.free_blocks,
            after.free_blocks,
            after.bitmaps.len()
        ));
        self.compare_with_apfsck(original, copy);
    }
}

/// The free space data of the APFS container in `image`, which is unlocked with `passphrase` if
/// it is encrypted.
fn free_space(image: &Path, passphrase: Option<&[u8]>) -> Result<space::Space, String> {
    let image = asif::open_image(image, false, &mut |header| match passphrase {
        Some(p) => asif::encrypted::unlock(header, p),
        None => Err(asif::Error::Encrypted),
    })
    .map_err(|e| e.to_string())?;
    space::check(&space::Container::new(image))
}

/// The check behind `verify_image` works for both samples and sees what `apfsck` misses.
#[test]
fn damaged_free_space_data_is_noticed() {
    struct Damaged<'a, B: space::Blocks>(&'a B, u64);
    impl<B: space::Blocks> space::Blocks for Damaged<'_, B> {
        fn read(&self, block: u64, count: usize) -> Vec<u8> {
            let mut data = self.0.read(block, count);
            if (block..block + count as u64).contains(&self.1) {
                data[(self.1 - block) as usize * 4096 + 2000] ^= 1;
            }
            data
        }
    }
    for name in ["klein", "gross"] {
        let Some(path) = sample(&format!("{name}.asif")) else {
            return;
        };
        let good = space::Container::new(asif::Image::open(&path).unwrap());
        let found = space::check(&good).unwrap();
        assert!(
            !found.bitmaps.is_empty() && found.free_blocks > 0,
            "{name}: {found:?}"
        );
        for &bitmap in &found.bitmaps {
            let e = space::check(&Damaged(&good, bitmap)).unwrap_err();
            assert!(
                e.contains(&format!("its bitmap {bitmap:#x}")),
                "{name}: {e}"
            );
        }
    }
}

/// Copy, name of the original and checksum list of a sample image.
fn writable_sample(f: &Fixture, name: &str) -> Option<(PathBuf, PathBuf, PathBuf)> {
    let (original, sums) = sample_with_sums(name)?;
    Some((f.copy(&original), original, sums))
}

/// Something of everything that a file manager would do with new files.
fn write_many_files(dir: &Path, large: usize) -> Written {
    let mut w = Written::default();
    for n in 0..200u64 {
        let len = [0, 1, 100, 4095, 4096, 4097, 20_000][n as usize % 7];
        w.put(
            dir,
            &format!("new/many/f{n}.bin"),
            pseudo_random(n + 1, len),
        );
    }
    w.put(dir, "new/20MB.bin", pseudo_random(1001, 20 * MIB));
    if large > 0 {
        let begin = Instant::now();
        w.put(dir, "new/large.bin", pseudo_random(1002, large));
        report(&format!("{large} bytes written in {:?}", begin.elapsed()));
    }

    // Renamed files, one of them over another and one into another directory.
    for (from, to) in [("f1", "f2"), ("f3", "renamed"), ("f4", "../moved")] {
        let (from, to) = (format!("new/many/{from}.bin"), format!("new/many/{to}.bin"));
        fs::rename(dir.join(&from), dir.join(&to)).unwrap();
        let data = w.0.remove(&from).unwrap();
        w.0.insert(to.replace("many/../", ""), data);
    }
    for n in 100..150 {
        let name = format!("new/many/f{n}.bin");
        fs::remove_file(dir.join(&name)).unwrap();
        w.0.remove(&name).unwrap();
    }

    // 1 MiB of data in 8 MiB.
    let sparse = dir.join("new/sparse.bin");
    let file = File::create(&sparse).unwrap();
    file.set_len(8 * MIB as u64).unwrap();
    let data = pseudo_random(1003, MIB);
    file.write_all_at(&data, 3 * MIB as u64 + 5000).unwrap();
    drop(file);
    let mut content = vec![0; 8 * MIB];
    content[3 * MIB + 5000..][..MIB].copy_from_slice(&data);
    w.0.insert("new/sparse.bin".into(), content);
    let blocks = fs::metadata(&sparse).unwrap().blocks();
    report(&format!(
        "sparse file: {} of {} bytes allocated",
        blocks * 512,
        8 * MIB
    ));

    for (n, name) in [
        // One name in composed and one in decomposed form.
        "caf\u{e9} na\u{ef}ve.txt",
        "re\u{301}sume\u{301}.txt",
        "\u{65e5}\u{672c}\u{8a9e} \u{1f600}.txt",
        " blank at both ends ",
        "-dash",
        "two\nlines",
        "quote\" 'and' back\\slash",
        "UPPER and lower",
        &"long".repeat(50),
        "a/b/c/d/e/f/g/h/i/j/k/l/deep.txt",
        "cafe\u{301}/in a decomposed directory.txt",
    ]
    .iter()
    .enumerate()
    {
        let data = pseudo_random(2000 + n as u64, 3000 * n);
        w.put(dir, &format!("new/names/{name}"), data);
    }
    let names = dir.join("new/names");
    report(&format!(
        "found by the other normal form: {} {}, by other case: {}",
        names.join("cafe\u{301} nai\u{308}ve.txt").exists(),
        names.join("r\u{e9}sum\u{e9}.txt").exists(),
        names.join("upper AND LOWER").exists(),
    ));
    w
}

/// Create files in a copy of a sample image and compare everything after another mount.
fn write_and_mount_again(name: &str, large: usize) {
    let Some(f) = Fixture::for_writing() else {
        return;
    };
    let Some((copy, original, sums)) = writable_sample(&f, name) else {
        return;
    };
    let log = KernelLog::start();
    f.mount_writable(&[], &copy);
    let loops = f.loops();
    let device = loops.keys().next().unwrap();
    let setting = |name: &str| {
        let path = format!("/sys/block/{device}/{name}");
        fs::read_to_string(path).unwrap().trim().to_owned()
    };
    assert_eq!(setting("ro"), "0");
    report(&format!(
        "{:?}\nqueue: write_cache {:?}, fua {}, discard_max_bytes {}, max_sectors_kb {}",
        f.apfs_mount().unwrap(),
        setting("queue/write_cache"),
        setting("queue/fua"),
        setting("queue/discard_max_bytes"),
        setting("queue/max_sectors_kb"),
    ));
    // The image is locked for everybody else.
    let other = f.root.join("other");
    fs::create_dir(&other).unwrap();
    let r = run(&mut f.command(&[Path::new("attach"), &copy, &other]));
    assert_eq!(r.code, Some(1));
    assert!(r.err.contains("is attached for writing at"), "{}", r.err);
    fs::remove_dir(&other).unwrap();

    let dir = f.mnt.clone();
    let written = write_many_files(&dir, large);
    written.verify(&dir);
    let r = run(Command::new("fstrim").arg("-v").arg(&dir));
    report(&format!("fstrim: {:?} {}{}", r.code, r.out, r.err));
    let begin = Instant::now();
    assert_eq!(f.unmount_ok(), "");
    report(&format!("unmounted in {:?}", begin.elapsed()));
    log.finish();

    f.verify_image(&original, &copy);
    f.mount_ok(&[], &copy);
    verify_checksums(&dir, &sums);
    written.verify(&dir);
    written.verify_names(&dir, "new");
    f.unmount_ok();
}

#[test]
#[ignore = "needs root"]
fn new_files_on_klein_survive_another_mount() {
    write_and_mount_again("klein", 110_000_000);
}

#[test]
#[ignore = "needs root"]
fn new_files_on_gross_survive_another_mount() {
    write_and_mount_again("gross", 0);
}

#[test]
#[ignore = "needs root"]
fn changed_existing_files_survive_another_mount() {
    let Some(f) = Fixture::for_writing() else {
        return;
    };
    let Some((copy, original, sums)) = writable_sample(&f, "klein") else {
        return;
    };
    let log = KernelLog::start();
    f.mount_writable(&[], &copy);
    let dir = f.mnt.clone();
    let mut changed = Written::default();
    let mut gone = vec![];

    let name = "muster-8MB.txt";
    let mut data = fs::read(dir.join(name)).unwrap();
    let file = File::options().write(true).open(dir.join(name)).unwrap();
    let new = pseudo_random(1, 100_000);
    file.write_all_at(&new, 1_234_567).unwrap();
    data[1_234_567..][..new.len()].copy_from_slice(&new);
    file.set_len(5_000_001).unwrap();
    data.truncate(5_000_001);
    drop(file);
    changed.0.insert(name.into(), data);

    let name = "hallo.txt";
    let mut data = fs::read(dir.join(name)).unwrap();
    let mut file = File::options().append(true).open(dir.join(name)).unwrap();
    file.write_all(&pseudo_random(2, 9000)).unwrap();
    data.extend(pseudo_random(2, 9000));
    drop(file);
    changed.0.insert(name.into(), data);

    changed.put(&dir, "viele/f1.txt", pseudo_random(3, 7000));
    changed.put(&dir, "viele/f2.txt", vec![]);
    let data = fs::read(dir.join("viele/f3.txt")).unwrap();
    fs::rename(dir.join("viele/f3.txt"), dir.join("docs/renamed.txt")).unwrap();
    gone.push("viele/f3.txt".to_owned());
    changed.0.insert("docs/renamed.txt".into(), data);
    for n in 10..60 {
        gone.push(format!("viele/f{n}.txt"));
        fs::remove_file(dir.join(gone.last().unwrap())).unwrap();
    }
    fs::rename(dir.join("docs/tief"), dir.join("moved directory")).unwrap();
    let name = "verschachtelt/ende.txt";
    let data = fs::read(dir.join("moved directory").join(name)).unwrap();
    changed.0.insert(format!("moved directory/{name}"), data);
    gone.push(format!("docs/tief/{name}"));
    changed.verify(&dir);
    assert_eq!(f.unmount_ok(), "");
    log.finish();

    f.verify_image(&original, &copy);
    f.mount_ok(&[], &copy);
    changed.verify(&dir);
    for name in &gone {
        assert!(!dir.join(name).exists(), "{name}");
    }
    let text = fs::read_to_string(&sums).unwrap();
    let is_same = |l: &&str| {
        let name = l[66..]
            .trim_start_matches('*')
            .trim_start_matches("./")
            .to_owned();
        !changed.0.contains_key(&name) && !gone.contains(&name)
    };
    let rest: Vec<&str> = text.lines().filter(is_same).collect();
    // Four changed ones; the others have new names.
    assert_eq!(rest.len(), FILES - 4 - gone.len());
    let list = f.root.join("rest.sha256");
    fs::write(&list, rest.join("\n") + "\n").unwrap();
    verify_some_checksums(&dir, &list, rest.len());
    f.unmount_ok();
}

/// Run a program as the simulated user.
fn as_user(script: &str, dir: &Path) {
    let mut c = Command::new("setpriv");
    c.args(["--clear-groups", "--reuid", &UID.to_string()]);
    c.args(["--regid", &GID.to_string(), "sh", "-c", script]);
    let r = run(c.current_dir(dir));
    assert_eq!(r.code, Some(0), "{script}: {}", r.err);
}

/// See "Owners" in docs/testing.md.
#[test]
#[ignore = "needs root"]
fn owners_that_end_up_in_the_image() {
    let Some(f) = Fixture::for_writing() else {
        return;
    };
    let mut results = vec![];
    for keep in [false, true] {
        let Some((copy, _, _)) = writable_sample(&f, "klein") else {
            return;
        };
        let options: &[&str] = if keep { &["--keep-owner"] } else { &[] };
        f.mount_writable(options, &copy);
        let dir = f.mnt.clone();
        fs::create_dir(dir.join("open")).unwrap();
        fs::set_permissions(dir.join("open"), fs::Permissions::from_mode(0o777)).unwrap();
        fs::write(dir.join("open/of root"), "x").unwrap();
        as_user(
            "umask 077; echo x > 'of user'; mkdir 'dir of user'",
            &dir.join("open"),
        );
        fs::write(dir.join("viele/f1.txt"), "changed").unwrap();
        fs::set_permissions(dir.join("viele/f2.txt"), fs::Permissions::from_mode(0o640)).unwrap();
        let chown = |name: &str| {
            std::os::unix::fs::chown(dir.join(name), Some(4321), Some(8765)).unwrap();
        };
        chown("viele/f3.txt");
        fs::write(dir.join("open/new, given away"), "x").unwrap();
        chown("open/new, given away");
        let chowned = if keep { (4321, 8765) } else { STORED };
        let new_chowned = if keep { (4321, 8765) } else { (0, 0) };
        let list = [
            ("open", (0, 0), 0o777),
            ("open/of root", (0, 0), 0o644),
            ("open/of user", (UID, GID), 0o600),
            ("open/dir of user", (UID, GID), 0o700),
            ("open/new, given away", new_chowned, 0o644),
            ("viele/f1.txt", STORED, 0o644),
            ("viele/f2.txt", STORED, 0o640),
            ("viele/f3.txt", chowned, 0o644),
            ("viele/f4.txt", STORED, 0o644),
        ];
        let look = |name: &str| {
            let m = fs::metadata(dir.join(name)).unwrap();
            ((m.uid(), m.gid()), m.mode() & 0o7777)
        };
        let before = list.map(|(name, ..)| look(name));
        f.unmount_ok();
        f.mount_ok(&["--keep-owner"], &copy);
        for ((name, owner, mode), before) in list.into_iter().zip(before) {
            let (stored, stored_mode) = look(name);
            report(&format!(
                "keep-owner {keep}: {name:?} shown as {before:?}, stored as {stored:?} \
                 {stored_mode:o}, expected {owner:?}"
            ));
            results.push((keep, name, stored, owner));
            // Whatever the sample files have is right, unless the test has changed it.
            if !name.starts_with("viele") || name == "viele/f2.txt" {
                results.push((keep, name, (stored_mode, 0), (mode, 0)));
            }
        }
        f.unmount_ok();
    }
    for (keep, name, found, want) in results {
        assert_eq!(found, want, "keep-owner {keep}: {name}");
    }
}

/// The driver never sends a flush, so this only works because the server recognises its commits.
#[test]
#[ignore = "needs root"]
fn files_after_fsync_survive_a_killed_server() {
    let Some(f) = Fixture::for_writing() else {
        return;
    };
    let Some((copy, original, sums)) = writable_sample(&f, "klein") else {
        return;
    };
    let mut written = Written::default();
    for (round, len) in [(1, 5000), (2, 30 * MIB), (3, 5000)] {
        let log = KernelLog::start();
        f.mount_writable(&[], &copy);
        // Something that is not finished.
        fs::write(
            f.mnt.join(format!("unfinished {round}")),
            pseudo_random(9, 300_000),
        )
        .unwrap();
        let name = format!("synced {round}");
        let data = pseudo_random(round, len);
        let mut file = File::create(f.mnt.join(&name)).unwrap();
        file.write_all(&data).unwrap();
        let begin = Instant::now();
        file.sync_all().unwrap();
        f.kill_server();
        report(&format!(
            "round {round}: fsync and kill took {:?}",
            begin.elapsed()
        ));
        drop(file);
        written.0.insert(name, data);

        let r = f.unmount();
        report(&format!("unmount: {:?}\n{}{}", r.code, r.out, r.err));
        assert_eq!(r.code, Some(1));
        assert!(r.err.contains("klein.asif ended unexpectedly"), "{}", r.err);
        assert!(r.err.contains("may be lost"), "{}", r.err);
        f.assert_nothing_left();
        log.finish();
        f.verify_image(&original, &copy);
        f.mount_ok(&[], &copy);
        written.verify(&f.mnt);
        verify_checksums(&f.mnt, &sums);
        f.unmount_ok();
    }
}

#[test]
#[ignore = "needs root"]
fn a_server_killed_in_the_middle_of_writing_leaves_a_sound_file_system() {
    let Some(f) = Fixture::for_writing() else {
        return;
    };
    let Some((copy, original, sums)) = writable_sample(&f, "klein") else {
        return;
    };
    f.mount_writable(&[], &copy);
    let (dir, acknowledged) = (f.mnt.clone(), std::sync::Mutex::new(Written::default()));
    // Also ends the writer if this thread panics, as the scope would wait for it.
    let deadline = Instant::now() + Duration::from_secs(20);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            for n in (0u64..).take_while(|_| Instant::now() < deadline) {
                let (name, data) = (format!("busy {n}"), pseudo_random(n + 1, 50_000));
                let done = File::create(dir.join(&name))
                    .and_then(|mut f| f.write_all(&data).map(|()| f))
                    .and_then(|f| {
                        if n % 3 == 0 {
                            f.sync_all().map(|()| true)
                        } else {
                            Ok(false)
                        }
                    });
                match done {
                    Ok(true) => drop(acknowledged.lock().unwrap().0.insert(name, data)),
                    Ok(false) => {}
                    Err(_) => break,
                }
                // Room for the whole time that the test takes.
                if n >= 20 {
                    let _ = fs::remove_file(dir.join(format!("busy {}", n - 20)));
                    acknowledged
                        .lock()
                        .unwrap()
                        .0
                        .remove(&format!("busy {}", n - 20));
                }
            }
        });
        std::thread::sleep(Duration::from_millis(1500));
        f.kill_server();
    });
    assert!(
        Instant::now() < deadline,
        "the writer did not notice the end of the server"
    );
    let acknowledged = acknowledged.into_inner().unwrap();
    report(&format!("{} files to compare", acknowledged.0.len()));
    let r = f.unmount();
    assert_eq!(r.code, Some(1), "{}", r.err);
    assert!(r.err.contains("may be lost"), "{}", r.err);
    f.assert_nothing_left();
    f.verify_image(&original, &copy);
    f.mount_ok(&[], &copy);
    verify_checksums(&f.mnt, &sums);
    assert!(!acknowledged.0.is_empty());
    acknowledged.verify(&f.mnt);
    f.unmount_ok();
}

#[test]
#[ignore = "needs root"]
fn a_full_disk_below_the_image_loses_nothing_silently() {
    let Some(f) = Fixture::for_writing() else {
        return;
    };
    let Some((copy, original, sums)) = writable_sample(&f, "klein") else {
        return;
    };
    // A file system of its own with room for a few more megabytes.
    let small = f.root.join("small");
    fs::create_dir(&small).unwrap();
    let mount = |options: String| {
        let mut c = Command::new("mount");
        let r = run(c
            .args(["-t", "tmpfs", "-o", &options, "asif-test"])
            .arg(&small));
        assert_eq!(r.code, Some(0), "{}", r.err);
    };
    let size = fs::metadata(&copy).unwrap().len() as usize;
    mount(format!("size={}", size + 8 * MIB));
    let image = small.join("klein.asif");
    fs::copy(&copy, &image).unwrap();
    let log = KernelLog::start();
    f.mount_writable(&[], &image);
    let mut acknowledged = Written::default();
    let mut error = None;
    for n in 0..40 {
        let (name, data) = (format!("full {n}"), pseudo_random(n + 1, MIB));
        let result = File::create(f.mnt.join(&name))
            .and_then(|mut f| f.write_all(&data).map(|()| f))
            .and_then(|f| f.sync_all());
        match result {
            Ok(()) => drop(acknowledged.0.insert(name, data)),
            Err(e) => {
                error = Some(e);
                break;
            }
        }
    }
    report(&format!(
        "{} files were synced, then: {error:?}",
        acknowledged.0.len()
    ));
    report(&format!("{:?}", f.apfs_mount().unwrap()));
    assert!(error.is_some(), "no program learned that the disk is full");

    let r = f.unmount();
    report(&format!("unmount: {:?}\n{}{}", r.code, r.out, r.err));
    assert_eq!(r.code, Some(1));
    assert!(r.err.contains("klein.asif"), "{}", r.err);
    mount(format!("remount,size={}", size + 100 * MIB));
    if !f.servers().is_empty() {
        // It has kept the changes that it could not save. What the driver has lost stays lost.
        let r = f.unmount();
        report(&format!("with more room: {:?}\n{}{}", r.code, r.out, r.err));
        assert_eq!(r.code, Some(1));
        assert!(r.err.contains("klein.asif"), "{}", r.err);
    }
    let r = f.unmount();
    assert!(r.err.contains("nothing is attached here"), "{}", r.err);
    log.finish();
    fs::copy(&image, &copy).unwrap();
    assert_eq!(run(Command::new("umount").arg(&small)).code, Some(0));
    f.assert_nothing_left();

    f.verify_image(&original, &copy);
    f.mount_ok(&[], &copy);
    verify_checksums(&f.mnt, &sums);
    acknowledged.verify(&f.mnt);
    f.unmount_ok();
}

#[test]
#[ignore = "needs root"]
fn the_loop_device_passes_flushes_and_discards_on() {
    let f = Fixture::new();
    let image = f.root.join("a.asif");
    let content = |seed| pseudo_random(seed, MIB);
    let bytes = ImageBuilder::with_chunk_size(MIB as u64).dir_versions(1, 2);
    fs::write(
        &image,
        bytes.full(0, &content(1)).full(1, &content(2)).build(),
    )
    .unwrap();
    let attach = || {
        let args = ["attach", "--experimental-write"].map(Path::new);
        let r = run(&mut f.command(&[args[0], args[1], &image, &f.mnt]));
        assert_eq!(r.code, Some(0), "{}", r.err);
        let r = run(Command::new("losetup")
            .args(["--find", "--show"])
            .arg(f.mnt.join("disk.raw")));
        assert_eq!(r.code, Some(0), "{}", r.err);
        r.out.trim().to_owned()
    };
    let detach = |node: &str| {
        assert_eq!(
            run(Command::new("losetup").args(["-d", node])).code,
            Some(0)
        );
        wait_until("the device is released", || f.loops().is_empty());
    };
    let raw = || {
        let raw = f.root.join("raw");
        let args = ["to-raw", "--force"].map(Path::new);
        let r = run(&mut f.command(&[args[0], args[1], &image, &raw]));
        assert_eq!(r.code, Some(0), "{}", r.err);
        fs::read(raw).unwrap()
    };

    let node = attach();
    let queue = |name: &str| {
        let path = format!(
            "/sys/block/{}/queue/{name}",
            node.trim_start_matches("/dev/")
        );
        fs::read_to_string(path)
            .unwrap_or_default()
            .trim()
            .to_owned()
    };
    let cache = queue("write_cache");
    let discard = queue("discard_max_bytes");
    report(&format!(
        "write_cache {cache:?}, fua {}, discard_max_bytes {discard}, discard_granularity {}, \
         write_zeroes_max_bytes {}, logical_block_size {}, dma_alignment {}",
        queue("fua"),
        queue("discard_granularity"),
        queue("write_zeroes_max_bytes"),
        queue("logical_block_size"),
        queue("dma_alignment"),
    ));
    let device = File::options().read(true).write(true).open(&node).unwrap();
    device.write_all_at(&content(3), 5 * MIB as u64).unwrap();
    device.sync_all().unwrap();
    f.kill_server();
    drop(device);
    detach(&node);
    let r = f.unmount();
    assert_eq!(r.code, Some(1), "{}", r.err);
    let after = raw();
    assert!(after[..MIB] == content(1) && after[MIB..2 * MIB] == content(2));
    assert!(
        after[5 * MIB..6 * MIB] == content(3),
        "fsync was no save: {cache:?}"
    );

    let node = attach();
    let mut c = Command::new("blkdiscard");
    let r = run(c.args(["--offset", "0", "--length", &MIB.to_string(), &node]));
    report(&format!("blkdiscard: {:?} {}{}", r.code, r.out, r.err));
    let works = r.code == Some(0);
    assert_eq!(works, discard != "0", "{}", r.err);
    detach(&node);
    f.unmount_ok();
    let after = raw();
    assert!(after[MIB..2 * MIB] == content(2) && after[5 * MIB..6 * MIB] == content(3));
    if works {
        assert!(after[..MIB].iter().all(|&b| b == 0));
        let info = f.asif(&["info"], &image).out;
        assert!(info.contains("full 2, unmapped 1"), "{info}");
    }
    f.assert_no_problems(&image);
}

#[test]
#[ignore = "needs root"]
fn the_server_of_a_writable_mount_is_exempt_from_write_back() {
    let Some(f) = Fixture::for_writing() else {
        return;
    };
    let Some((copy, original, _)) = writable_sample(&f, "klein") else {
        return;
    };
    // PF_MEMALLOC_NOIO and PF_LOCAL_THROTTLE, set by PR_SET_IO_FLUSHER.
    const FLUSHER: u64 = 0x0008_0000 | 0x0010_0000;
    let flags = || {
        let tasks = fs::read_dir(format!("/proc/{}/task", f.servers()[0])).unwrap();
        let flags = tasks.map(|t| {
            let line = fs::read_to_string(t.unwrap().path().join("stat")).unwrap();
            let (_, rest) = line.rsplit_once(") ").unwrap();
            rest.split(' ').nth(6).unwrap().parse::<u64>().unwrap()
        });
        flags.collect::<Vec<_>>()
    };
    f.mount_writable(&[], &copy);
    let writable = flags();
    f.unmount_ok();
    f.mount_ok(&[], &original);
    let read_only = flags();
    f.unmount_ok();
    report(&format!(
        "flags for writing {writable:x?}, for reading {read_only:x?}"
    ));
    assert!(writable.len() > 4, "{writable:x?}");
    assert!(
        writable.iter().all(|f| f & FLUSHER == FLUSHER),
        "{writable:x?}"
    );
    assert!(read_only.iter().all(|f| f & FLUSHER == 0), "{read_only:x?}");
}

#[test]
#[ignore = "needs root"]
fn a_writable_mount_in_use_is_not_given_up() {
    let Some(f) = Fixture::for_writing() else {
        return;
    };
    let Some((copy, original, sums)) = writable_sample(&f, "klein") else {
        return;
    };
    f.mount_writable(&[], &copy);
    let mut written = Written::default();
    written.put(&f.mnt, "first", pseudo_random(1, 100_000));
    let mut open = File::create(f.mnt.join("open")).unwrap();
    open.write_all(b"one ").unwrap();
    let r = f.unmount();
    assert_eq!(r.code, Some(1));
    assert!(r.err.contains("mnt: still in use"), "{}", r.err);
    assert!(!r.err.contains("lost"), "{}", r.err);
    written.put(&f.mnt, "second", pseudo_random(2, 100_000));

    // Out of the tree, but alive.
    assert_eq!(
        run(Command::new("umount").arg("-l").arg(&f.mnt)).code,
        Some(0)
    );
    let r = f.unmount();
    assert_eq!(r.code, Some(1));
    assert!(
        r.err.contains("is still in use by another program"),
        "{}",
        r.err
    );
    assert_eq!(f.servers().len(), 1, "the server is still needed");
    open.write_all(b"two").unwrap();
    open.sync_all().unwrap();
    written.0.insert("open".into(), b"one two".to_vec());
    drop(open);
    // The last changes are written when the file system goes, which nobody waits for.
    wait_until("the file system ends", || f.loops().is_empty());
    let r = f.unmount();
    assert_eq!((r.code, unexpected(&r.err)), (Some(0), vec![]));
    f.assert_nothing_left();

    f.verify_image(&original, &copy);
    f.mount_ok(&[], &copy);
    written.verify(&f.mnt);
    verify_checksums(&f.mnt, &sums);
    f.unmount_ok();
}

#[test]
#[ignore = "needs root"]
fn unmount_saves_after_a_killed_writable_mount_command() {
    let Some(f) = Fixture::for_writing() else {
        return;
    };
    let Some((copy, original, sums)) = writable_sample(&f, "klein") else {
        return;
    };
    let r = f.script(&format!(
        "{REPLACE}
        replace mount '{root}/original \"$@\" && echo changed > {root}/mnt/x; kill -KILL $PPID'
        \"$asif\" mount --experimental-write klein.asif mnt; echo \"mount $?\"
        \"$asif\" unmount mnt; echo \"unmount $?\"",
        root = f.root.display()
    ));
    assert_eq!(r.out, "mount 137\nunmount 0\n", "{}", r.err);
    f.assert_nothing_left();
    f.verify_image(&original, &copy);
    f.mount_ok(&[], &copy);
    assert_eq!(fs::read(f.mnt.join("x")).unwrap(), b"changed\n");
    verify_checksums(&f.mnt, &sums);
    f.unmount_ok();
}

#[test]
#[ignore = "needs root"]
fn a_driver_that_falls_back_to_reading_is_refused() {
    let Some(f) = Fixture::for_writing() else {
        return;
    };
    let Some((copy, original, _)) = writable_sample(&f, "klein") else {
        return;
    };
    // What the driver does by itself with some kinds of volumes.
    let r = f.script(&format!(
        "{REPLACE}
        replace mount 'for last; do dev=$dir; dir=$last; done; {root}/original -t apfs -o ro $dev $dir'
        \"$asif\" mount --experimental-write klein.asif mnt; echo \"mount $?\"",
        root = f.root.display()
    ));
    assert_eq!(r.out, "mount 1\n", "{}", r.err);
    assert!(r.err.contains("mounted this volume read-only"), "{}", r.err);
    assert!(
        !r.err.contains("lost") && !r.err.contains("undoing"),
        "{}",
        r.err
    );
    f.assert_nothing_left();
    f.verify_image(&original, &copy);
}

// ---------------------------------------------------------------- new images

/// Create an image with an empty APFS volume, encrypted with `passphrase` if there is one.
/// `None` after reporting a skip without mkfs.apfs.
fn new_volume(dir: &Path, size: &str, passphrase: Option<&[u8]>) -> Option<PathBuf> {
    let dirs = ["/usr/sbin", "/usr/bin", "/sbin", "/bin"];
    if !dirs.iter().any(|d| Path::new(d).join("mkfs.apfs").exists()) {
        common::skip("mkfs.apfs is not installed");
        return None;
    }
    let image = dir.join("new.asif");
    let mut c = Command::new(ASIF);
    c.args(["create", "--size", size, "--apfs", "New Volume"]);
    c.arg(&image);
    let r = match passphrase {
        Some(p) => run_input(c.args(["--encrypt", "--stdin-passphrase"]), p),
        None => run(&mut c),
    };
    assert_eq!(r.code, Some(0), "{}", r.err);
    Some(image)
}

/// The check behind `verify_image` also works for volumes of mkfs.apfs, encrypted or not.
#[test]
fn free_space_of_a_new_volume_is_consistent() {
    for (size, passphrase) in [
        ("1m", None),
        ("300m", None),
        ("200g", None),
        ("300m", Some(PASSPHRASE)),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let Some(image) = new_volume(dir.path(), size, passphrase) else {
            return;
        };
        let found = free_space(&image, passphrase).unwrap();
        assert!(found.free_blocks > 100, "{size}: {found:?}");
        if passphrase.is_some() {
            let e = free_space(&image, None).unwrap_err();
            assert!(e.contains("encrypted"), "{e}");
            let e = free_space(&image, Some(b"wrong")).unwrap_err();
            assert!(e.contains("passphrase"), "{e}");
        }
    }
}

fn use_new_volume(size: &str) {
    let Some(f) = Fixture::for_writing() else {
        return;
    };
    let Some(image) = new_volume(&f.root, size, None) else {
        return;
    };
    let original = f.root.join("original.asif");
    fs::copy(&image, &original).unwrap();
    let log = KernelLog::start();
    f.mount_writable(&[], &image);
    let names = fs::read_dir(&f.mnt).unwrap();
    assert_eq!(names.count(), 0, "a new volume is empty");
    let owner = |path: &Path| {
        let m = fs::metadata(path).unwrap();
        (m.uid(), m.gid())
    };
    assert_eq!(owner(&f.mnt), (UID, GID));
    let written = write_many_files(&f.mnt, 0);
    written.verify(&f.mnt);
    assert_eq!(f.unmount_ok(), "");
    f.verify_image(&original, &image);

    // Once more, as the first mount is special for a volume that was never used.
    f.mount_writable(&[], &image);
    written.verify(&f.mnt);
    let mut later = Written::default();
    later.put(&f.mnt, "later/file.bin", pseudo_random(9, 3 * MIB + 17));
    f.unmount_ok();
    f.verify_image(&original, &image);

    // The checksums of another program, over everything.
    f.mount_ok(&[], &image);
    for path in [f.mnt.clone(), f.mnt.join("new"), f.mnt.join("new/20MB.bin")] {
        assert_eq!(owner(&path), (UID, GID), "{}", path.display());
    }
    written.verify(&f.mnt);
    written.verify_names(&f.mnt, "new");
    later.verify(&f.mnt);
    later.verify_names(&f.mnt, "later");
    let sum = |path: &Path| {
        let r = run(Command::new("sha256sum").arg(path));
        assert_eq!(r.code, Some(0), "{}", r.err);
        r.out[..64].to_owned()
    };
    let copy = f.root.join("20MB.bin");
    fs::write(&copy, pseudo_random(1001, 20 * MIB)).unwrap();
    assert_eq!(sum(&f.mnt.join("new/20MB.bin")), sum(&copy));
    f.unmount_ok();

    // The root folder belongs to nobody in particular, not to whoever has created the image.
    f.mount_ok(&["--keep-owner"], &image);
    assert_eq!(owner(&f.mnt), STORED);
    f.unmount_ok();
    log.finish();
}

#[test]
#[ignore = "needs root"]
fn a_new_apfs_volume_can_be_used() {
    use_new_volume("300m");
}

/// Uses more than one table of the image.
#[test]
#[ignore = "needs root"]
fn a_large_new_apfs_volume_can_be_used() {
    use_new_volume("200g");
}

#[test]
#[ignore = "needs root"]
fn block_devices_are_sources_but_never_targets() {
    let f = Fixture::new();
    let mut content = pseudo_random(1, 3 * MIB + 512);
    content[MIB..2 * MIB].fill(0);
    let source = f.root.join("source.raw");
    fs::write(&source, &content).unwrap();
    let mut c = Command::new("losetup");
    let r = run(c.args(["--find", "--show", "--read-only"]).arg(&source));
    assert_eq!(r.code, Some(0), "{}", r.err);
    let node = PathBuf::from(r.out.trim());

    let (image, raw) = (f.root.join("a.asif"), f.root.join("a.raw"));
    let r = run(&mut f.command(&[Path::new("from-raw"), &node, &image]));
    assert_eq!(r.code, Some(0), "{}", r.err);
    f.assert_no_problems(&image);
    let r = run(&mut f.command(&[Path::new("to-raw"), &image, &raw]));
    assert_eq!(r.code, Some(0), "{}", r.err);
    assert!(fs::read(&raw).unwrap() == content);

    for args in [
        [Path::new("create"), Path::new("--size=1m")],
        [Path::new("from-raw"), &raw],
    ] {
        let r = run(&mut f.command(&[args[0], Path::new("--force"), args[1], &node]));
        assert_eq!(r.code, Some(1));
        assert!(r.err.contains("not a regular file"), "{}", r.err);
    }
    assert!(fs::read(&source).unwrap() == content);
    let detach = |node: &Path| {
        let r = run(Command::new("losetup").arg("-d").arg(node));
        assert_eq!(r.code, Some(0), "{}", r.err);
        wait_until("the device is released", || f.loops().is_empty());
    };
    detach(&node);

    // Large sectors are copied as they are, with a warning.
    fs::write(&source, &content[..2 * MIB]).unwrap();
    let mut c = Command::new("losetup");
    c.args(["--find", "--show", "--read-only", "--sector-size=4096"]);
    let r = run(c.arg(&source));
    assert_eq!(r.code, Some(0), "{}", r.err);
    let node = PathBuf::from(r.out.trim());
    let r = run(&mut f.command(&[Path::new("from-raw"), Path::new("--force"), &node, &image]));
    assert_eq!(r.code, Some(0), "{}", r.err);
    assert!(r.err.contains("sectors of 4096 bytes"), "{}", r.err);
    let r = run(&mut f.command(&[Path::new("to-raw"), Path::new("--force"), &image, &raw]));
    assert_eq!(r.code, Some(0), "{}", r.err);
    assert!(fs::read(&raw).unwrap() == content[..2 * MIB]);
    detach(&node);
}

// ---------------------------------------------------------------- encrypted images

/// Whether `needle` occurs somewhere in `haystack`.
fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

#[test]
fn contains_finds_only_what_is_there() {
    assert!(contains(b"abcdef", b"cde"));
    assert!(!contains(b"abcdef", b"ced"));
    assert!(!contains(b"ab", b"abc"));
}

#[test]
#[ignore = "needs root"]
fn encrypted_apfs_mounts_reads_and_writes() {
    let Some(mut f) = Fixture::for_writing() else {
        return;
    };
    let Some(image) = new_volume(&f.root, "300m", Some(PASSPHRASE)) else {
        return;
    };
    let mut magic = [0; 8];
    File::open(&image).unwrap().read_exact(&mut magic).unwrap();
    assert_eq!(&magic, b"encrcdsa");
    // From here on every helper gives the passphrase on standard input.
    f.passphrase = Some(PASSPHRASE.to_vec());
    let original = f.root.join("original.asif");
    fs::copy(&image, &original).unwrap();

    let log = KernelLog::start();
    f.mount_writable(&[], &image);
    let names = fs::read_dir(&f.mnt).unwrap();
    assert_eq!(names.count(), 0, "a new volume is empty");
    let written = write_many_files(&f.mnt, 0);
    written.verify(&f.mnt);
    assert_eq!(f.unmount_ok(), "");
    log.finish();
    // `asif check`, the counts of free blocks, and `apfsck` with and without `-c` and `-w`, each
    // through the decrypting server.
    f.verify_image(&original, &image);
    // The helper only shows `-c` and `-w`; here they must be clean as well.
    for options in [&["-c"][..], &["-w"]] {
        let Some((code, lines)) = f.apfsck(options, &image) else {
            common::skip("apfsck is not installed");
            break;
        };
        assert_eq!(code, Some(0), "apfsck {options:?}: {lines:?}");
    }

    // What was written is in the image, but not in plain text.
    let data = pseudo_random(1001, 20 * MIB);
    assert!(!contains(
        &fs::read(&image).unwrap(),
        &data[8192..8192 + 64]
    ));

    // Mounted again, read-only: everything is there, with the right names.
    f.mount_ok(&[], &image);
    written.verify(&f.mnt);
    written.verify_names(&f.mnt, "new");
    assert_eq!(f.unmount_ok(), "");
}

/// The loop devices on `image` itself, by both ways of finding them.
fn loops_on(image: &Path) -> (Vec<String>, String) {
    let mut by_sysfs = all_loops();
    by_sysfs.retain(|_, file| file == image);
    let r = run(Command::new("losetup").arg("--associated").arg(image));
    assert_eq!(r.code, Some(0), "{}", r.err);
    (by_sysfs.into_keys().collect(), r.out)
}

#[test]
#[ignore = "needs root"]
fn encrypted_mount_with_wrong_passphrase_leaves_nothing() {
    let f = Fixture::new();
    let image = f.root.join("e.asif");
    let mut c = Command::new(ASIF);
    c.args(["create", "--encrypt", "--stdin-passphrase", "--size", "1m"]);
    let r = run_input(c.arg(&image), PASSPHRASE);
    assert_eq!(r.code, Some(0), "{}", r.err);
    let content = fs::read(&image).unwrap();
    let nothing = (vec![], String::new());
    assert_eq!(loops_on(&image), nothing);

    for options in [
        &["mount"][..],
        &["mount", "--experimental-write"],
        &["attach"],
        &["attach", "--experimental-write"],
    ] {
        let mut args: Vec<&Path> = options.iter().map(Path::new).collect();
        args.extend([Path::new("--stdin-passphrase"), &image, &f.mnt]);
        let r = run_input(&mut f.command(&args), b"wrong\n");
        assert_eq!(r.code, Some(1), "{options:?}: {}", r.err);
        assert_eq!(r.out, "", "{options:?}");
        assert_eq!(
            r.err,
            format!("asif: {}: wrong passphrase\n", image.display()),
            "{options:?}"
        );
        assert_eq!(loops_on(&image), nothing, "{options:?}");
        f.assert_nothing_left();
        let names = fs::read_dir(&f.mnt).unwrap();
        assert_eq!(names.count(), 0, "{options:?}");
    }
    assert!(
        fs::read(&image).unwrap() == content,
        "the image is unchanged"
    );

    // The right passphrase works, so it was the passphrase that was refused.
    let args = [
        Path::new("attach"),
        Path::new("--stdin-passphrase"),
        &image,
        &f.mnt,
    ];
    let r = run_input(&mut f.command(&args), PASSPHRASE);
    assert_eq!((r.code, r.err.as_str()), (Some(0), ""));
    assert_eq!(r.out, format!("{}\n", f.mnt.join("disk.raw").display()));
    assert_eq!(fs::metadata(f.mnt.join("disk.raw")).unwrap().len(), 1 << 20);
    assert_eq!(f.unmount_ok(), "");
    assert_eq!(loops_on(&image), nothing);
}
