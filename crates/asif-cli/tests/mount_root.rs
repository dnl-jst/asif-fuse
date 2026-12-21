//! Tests of `asif mount` with real loop devices and the real APFS driver. They need root and are
//! ignored by default. Run them with `scripts/root-tests.sh`, which limits their time and
//! removes whatever a failed test leaves behind.
//!
//! Every test works in its own directory and only touches loop devices with a file in there.

#[path = "../../asif/tests/common/mod.rs"]
mod common;

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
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
}

fn run(c: &mut Command) -> Run {
    let o = c.stdin(Stdio::null()).output().unwrap();
    Run {
        code: o.status.code(),
        out: String::from_utf8_lossy(&o.stdout).into_owned(),
        err: String::from_utf8_lossy(&o.stderr).into_owned(),
    }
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

    fn mount(&self, options: &[&str], image: &Path) -> Run {
        let mut args = vec![Path::new("mount")];
        args.extend(options.iter().map(Path::new));
        args.extend([image, &self.mnt]);
        run(&mut self.command(&args))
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
        assert_eq!((r.code, r.err.as_str()), (Some(0), ""));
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
    let mut c = Command::new("sha256sum");
    let r = run(c
        .arg("--check")
        .arg(sums)
        .current_dir(dir)
        .env("LC_ALL", "C"));
    let good = r.out.lines().filter(|l| l.ends_with(": OK")).count();
    let bad: Vec<&str> = r.out.lines().filter(|l| !l.ends_with(": OK")).collect();
    assert_eq!((r.code, good), (Some(0), FILES), "{bad:?} {}", r.err);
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
    assert_eq!((r.code, r.err.as_str()), (Some(0), ""));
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
