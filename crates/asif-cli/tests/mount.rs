//! End-to-end tests of `asif mount` as far as they work without root. The steps behind the loop
//! device need real root, see `mount_root.rs`.
//!
//! In a user namespace the test is root for FUSE, but not for loop devices. It has a mount
//! namespace of its own as well, so programs can be replaced and all mounts vanish with it.

#[path = "../../asif/tests/common/mod.rs"]
mod common;

use std::fs;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use common::ImageBuilder;

const ASIF: &str = env!("CARGO_BIN_EXE_asif");

struct Fixture {
    root: PathBuf,
    _dir: tempfile::TempDir,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        // Only left after a failure.
        for pid in self.servers() {
            let _ = Command::new("kill").args(["-KILL", &pid]).status();
        }
    }
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::create_dir(root.join("mnt")).unwrap();
        fs::DirBuilder::new()
            .mode(0o700)
            .create(root.join("state"))
            .unwrap();
        let mut container = vec![0; 4096];
        container[32..36].copy_from_slice(b"NXSB");
        let image = ImageBuilder::new().full(0, &container).build();
        fs::write(root.join("a.asif"), image).unwrap();
        Fixture { root, _dir: dir }
    }

    /// Run a shell script in the directory of the fixture, bounded in time.
    fn sh(&self, wrapper: &[&str], script: &str) -> Output {
        Command::new("timeout")
            .args(["-k", "5", "60"])
            .args(wrapper)
            .args(["sh", "-c", script])
            .env("asif", ASIF)
            .env("root", &self.root)
            .env("ASIF_STATE_DIR", self.root.join("state"))
            .env("SUDO_UID", "0")
            .env("SUDO_GID", "0")
            .current_dir(&self.root)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }

    /// Like [`sh`](Self::sh) in new namespaces; `None` after reporting a skip.
    fn sh_as_root(&self, script: &str) -> Option<(String, String)> {
        let wrapper = ["unshare", "--user", "--map-root-user", "--mount"];
        let probe = self.sh(&wrapper, "mount -t tmpfs none mnt && [ -w /dev/fuse ]");
        if !probe.status.success() {
            common::skip(&format!(
                "no user namespace with mounts: {}",
                String::from_utf8_lossy(&probe.stderr).trim()
            ));
            return None;
        }
        let o = self.sh(&wrapper, script);
        let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
        assert!(o.status.success(), "{}", text(&o.stderr));
        Some((text(&o.stdout), text(&o.stderr)))
    }

    /// Background servers that work with this fixture.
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
        assert_eq!(self.servers(), Vec::<String>::new());
        let state = fs::read_dir(self.root.join("state")).unwrap();
        let state: Vec<_> = state.map(|e| e.unwrap().file_name()).collect();
        assert!(state.is_empty(), "{state:?}");
    }
}

fn knows_apfs() -> bool {
    let table = fs::read_to_string("/proc/filesystems").unwrap();
    let known = table.lines().any(|l| l.trim() == "apfs");
    if !known {
        common::skip("the apfs kernel module is not loaded");
    }
    known
}

fn is_root() -> bool {
    let root = rustix::process::geteuid().is_root();
    if root {
        common::skip("this test needs a normal user");
    }
    root
}

/// Shell function: replace the program $1 by the script in $2.
const REPLACE: &str = "
replace() {
    printf '%s\\n' '#!/bin/sh' \"$2\" > \"$root/$1\"
    chmod 755 \"$root/$1\"
    mount --bind \"$root/$1\" \"$(PATH=/usr/sbin:/usr/bin:/sbin:/bin command -v \"$1\")\"
}
";

#[test]
fn a_normal_user_is_told_about_sudo_and_attach() {
    if is_root() {
        return;
    }
    let f = Fixture::new();
    let o = f.sh(&[], "\"$asif\" mount a.asif mnt");
    assert_eq!(o.status.code(), Some(1));
    let err = String::from_utf8(o.stderr).unwrap();
    assert!(err.starts_with("asif: `asif mount` needs root"), "{err}");
    assert!(
        err.contains("sudo") && err.contains("`asif attach`"),
        "{err}"
    );
    f.assert_nothing_left();
}

#[test]
fn a_failure_at_the_loop_device_removes_the_server_and_its_mount() {
    if is_root() || !knows_apfs() {
        return;
    }
    let f = Fixture::new();
    let script =
        "\"$asif\" mount a.asif mnt; echo \"code $?\"; grep \"$root\" /proc/self/mountinfo; :";
    let Some((out, err)) = f.sh_as_root(script) else {
        return;
    };
    assert_eq!(out, "code 1\n", "{err}");
    assert!(err.contains("`losetup` failed (exit status: 1)"), "{err}");
    assert!(!err.contains("undoing"), "{err}");
    f.assert_nothing_left();
}

#[test]
fn a_foreign_device_name_from_losetup_is_refused() {
    if is_root() || !knows_apfs() {
        return;
    }
    let f = Fixture::new();
    let script = format!(
        "{REPLACE}
        replace losetup 'echo /dev/loop0'
        \"$asif\" mount a.asif mnt; echo \"code $?\"; ls -A state"
    );
    let Some((out, err)) = f.sh_as_root(&script) else {
        return;
    };
    assert_eq!(out, "code 1\n", "{err}");
    assert!(err.contains("losetup reported \"/dev/loop0\""), "{err}");
    f.assert_nothing_left();
}

#[test]
fn a_killed_mount_command_is_cleaned_up_by_unmount_or_the_next_mount() {
    if is_root() || !knows_apfs() {
        return;
    }
    let f = Fixture::new();
    let script = format!(
        "{REPLACE}
        replace losetup 'kill -KILL $PPID'
        \"$asif\" mount a.asif mnt; echo \"code $?\"
        ls state | wc -l; grep -c \"$root/state\" /proc/self/mountinfo
        \"$asif\" unmount mnt; echo \"unmount $?\"
        ls state | wc -l; grep -c \"$root/state\" /proc/self/mountinfo
        \"$asif\" mount a.asif mnt; echo \"code $?\"
        replace losetup 'echo deliberate >&2; exit 1'
        \"$asif\" mount a.asif mnt; echo \"code $?\"
        ls state | wc -l; grep -c \"$root/state\" /proc/self/mountinfo; :"
    );
    let Some((out, err)) = f.sh_as_root(&script) else {
        return;
    };
    // Record, lock file and private directory; one FUSE mount.
    let want = "code 137\n3\n1\nunmount 0\n0\n0\ncode 137\ncode 1\n0\n0\n";
    assert_eq!(out, want, "{err}");
    assert!(
        err.contains("`losetup` failed (exit status: 1): deliberate"),
        "{err}"
    );
    f.assert_nothing_left();
}

#[test]
fn problems_with_the_image_or_the_directory_show_before_anything_starts() {
    if is_root() {
        return;
    }
    let f = Fixture::new();
    fs::write(f.root.join("empty.asif"), ImageBuilder::new().build()).unwrap();
    fs::write(f.root.join("text.asif"), [b'x'; 4096]).unwrap();
    fs::create_dir(f.root.join("full")).unwrap();
    fs::write(f.root.join("full/x"), "").unwrap();
    let state = f.root.join("state");
    for (args, message) in [
        (
            "empty.asif mnt",
            "empty.asif: the image contains neither a GPT",
        ),
        ("text.asif mnt", "text.asif: not an ASIF image"),
        ("missing.asif mnt", "missing.asif: No such file"),
        (
            "--partition 2 a.asif mnt",
            "a.asif: there is no partition 2",
        ),
        ("a.asif full", "full: is not empty"),
        ("a.asif missing", "missing: No such file"),
        ("a.asif text.asif", "text.asif: is not a directory"),
        ("a.asif /proc", "/proc: is already a mount point"),
    ] {
        let script = format!("\"$asif\" mount {args}; echo \"code $?\"");
        let Some((out, err)) = f.sh_as_root(&script) else {
            return;
        };
        assert_eq!(out, "code 1\n", "{message}: {err}");
        assert!(err.contains(message), "{message}: {err}");
        f.assert_nothing_left();
    }
    fs::set_permissions(&state, fs::Permissions::from_mode(0o755)).unwrap();
    let Some((_, err)) = f.sh_as_root("\"$asif\" mount a.asif mnt; :") else {
        return;
    };
    assert!(
        err.contains("refusing to use this state directory"),
        "{err}"
    );
}

#[test]
fn unmounting_a_mount_of_root_without_sudo_gives_a_hint() {
    if is_root() {
        return;
    }
    let f = Fixture::new();
    let unmount = |dir: &Path| {
        let o = f.sh(&[], &format!("\"$asif\" unmount {}", dir.display()));
        assert_eq!(o.status.code(), Some(1));
        String::from_utf8(o.stderr).unwrap()
    };
    // Any mount point of root will do.
    let e = unmount(Path::new("/proc"));
    assert!(
        e.contains("nothing is attached here by this user") && e.contains("sudo"),
        "{e}"
    );
    let e = unmount(&f.root.join("mnt"));
    assert!(e.ends_with("mnt: nothing is attached here\n"), "{e}");
}
