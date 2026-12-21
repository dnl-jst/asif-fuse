//! The mount table, and removing FUSE mounts from it.

use std::ffi::OsString;
use std::io;
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use rustix::io::Errno;
use rustix::mount::UnmountFlags;

/// File system type of our mounts in the mount table: `fuse.` plus the subtype.
const FSTYPE: &[u8] = b"fuse.asif";

/// How long [`unmount`] keeps trying.
const BUSY_GRACE: Duration = Duration::from_millis(500);

/// One line of the mount table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountEntry {
    /// `major:minor`; unique among the existing mounts of different file systems.
    pub device: String,
    /// The directory that the file system is mounted on.
    pub point: PathBuf,
    fstype: Vec<u8>,
}

impl MountEntry {
    /// Whether an `asif` server made this mount.
    pub fn is_ours(&self) -> bool {
        self.fstype == FSTYPE
    }
}

/// Parse the format of `/proc/self/mountinfo` (see proc_pid_mountinfo(5)). Lines that do not
/// follow it are skipped.
fn parse(table: &[u8]) -> Vec<MountEntry> {
    table
        .split(|&b| b == b'\n')
        .filter_map(parse_line)
        .collect()
}

fn parse_line(line: &[u8]) -> Option<MountEntry> {
    let mut fields = line.split(|&b| b == b' ');
    let device = fields.nth(2)?;
    let point = fields.nth(1)?;
    // Mount options and any number of optional fields end with a single dash.
    fields.find(|f| *f == b"-")?;
    Some(MountEntry {
        device: String::from_utf8(device.to_vec()).ok()?,
        point: OsString::from_vec(unescape(point)).into(),
        fstype: fields.next()?.to_vec(),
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

/// All mounts on exactly `target` (a canonical path), the visible one last.
pub fn at(target: &Path) -> io::Result<Vec<MountEntry>> {
    Ok(mounts_on(
        parse(&std::fs::read("/proc/self/mountinfo")?),
        target,
    ))
}

fn mounts_on(table: Vec<MountEntry>, target: &Path) -> Vec<MountEntry> {
    table.into_iter().filter(|m| m.point == target).collect()
}

/// The visible mount on exactly `target`, if it is a mount point.
pub fn topmost(target: &Path) -> io::Result<Option<MountEntry>> {
    Ok(at(target)?.pop())
}

/// Whether the FUSE mount at `path` has lost its server. Asks the file system itself, because
/// cached attributes outlive the server.
pub fn is_dead(path: &Path) -> bool {
    matches!(rustix::fs::statfs(path), Err(Errno::NOTCONN))
}

/// Unmount `path`, but only if nothing uses it. The error is a reason for the user.
///
/// Tries for a moment: requests like read-ahead keep the mount busy a little longer than the
/// program that caused them.
pub fn unmount(path: &Path) -> Result<(), String> {
    let deadline = Instant::now() + BUSY_GRACE;
    loop {
        let result = remove(path, UnmountFlags::NOFOLLOW, &["-u", "--"]);
        if result.is_ok() || Instant::now() >= deadline {
            return result;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Take `path` out of the directory tree at once, even if it is in use.
pub fn detach(path: &Path) -> Result<(), String> {
    remove(
        path,
        UnmountFlags::NOFOLLOW | UnmountFlags::DETACH,
        &["-u", "-z", "--"],
    )
}

fn remove(path: &Path, flags: UnmountFlags, helper_args: &[&str]) -> Result<(), String> {
    match rustix::mount::unmount(path, flags) {
        Ok(()) => Ok(()),
        // Only root may unmount directly; everybody else needs the setuid helper.
        Err(Errno::PERM) => remove_with_helper(path, helper_args),
        Err(e) => Err(reason(e == Errno::BUSY, &io::Error::from(e).to_string())),
    }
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
    use std::os::unix::ffi::OsStrExt;

    const TABLE: &[u8] = b"\
22 1 0:21 / /proc rw,nosuid shared:5 - proc proc rw
90 1 0:80 / /mnt/a\\040b\\134c\\012 ro,nosuid shared:9 master:3 - fuse.asif asif ro
91 1 0:81 / /mnt/x rw - tmpfs none rw
92 91 0:82 / /mnt/x ro - fuse.asif asif ro
93 1 0:83 / /mnt/\xff ro - fuse.sshfs asif ro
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
    fn the_last_mount_on_a_directory_counts() {
        let top = mounts_on(parse(TABLE), Path::new("/mnt/x")).pop().unwrap();
        assert_eq!(top.device, "0:82");
        assert_eq!(mounts_on(parse(TABLE), Path::new("/mnt")), []);
    }

    #[test]
    fn the_live_table_is_readable() {
        assert!(topmost(Path::new("/proc")).unwrap().is_some());
    }

    #[test]
    fn ordinary_directories_are_not_dead() {
        assert!(!is_dead(Path::new("/")));
        assert!(!is_dead(Path::new("/does/not/exist")));
    }

    #[test]
    fn unmounting_something_that_is_not_mounted_reports_the_reason() {
        let d = tempfile::tempdir().unwrap();
        for f in [unmount, detach] {
            let e = f(d.path()).unwrap_err();
            assert!(!e.is_empty() && !e.ends_with('\n'), "{e:?}");
        }
    }
}
