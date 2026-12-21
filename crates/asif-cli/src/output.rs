//! Files that the commands create: written completely before they appear under their name.

use std::fs::{self, File, Metadata, Permissions, TryLockError};
use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
use tempfile::{Builder, NamedTempFile};

use crate::attach::open_failure;
use crate::util::{Failure, Result, print_error};

/// A new file that is still a temporary one next to its target. Dropping it removes it.
pub struct NewFile<'a> {
    target: &'a Path,
    force: bool,
    tmp: NamedTempFile,
    /// The file that will be replaced, locked so that nobody starts to use it meanwhile.
    replaced: Option<File>,
    /// Number of the termination signal that arrived, or 0.
    signal: Arc<AtomicUsize>,
}

impl<'a> NewFile<'a> {
    /// Prepare to create `target`. Refused are targets that exist, unless `force` is given, and
    /// in any case the `source` of the data, anything but a regular file, and images in use.
    ///
    /// From now on termination signals only show up in [`is_interrupted`](Self::is_interrupted).
    pub fn new(target: &'a Path, source: Option<&Metadata>, force: bool) -> Result<Self> {
        check_target(target, source, force)?;
        let replaced = if force { reserve(target)? } else { None };

        // Registered before the temporary file exists, so a signal can never leave it behind.
        let signal = Arc::new(AtomicUsize::new(0));
        for s in [SIGINT, SIGTERM, SIGHUP] {
            // After `nohup` the end of the terminal must not end us.
            if s == SIGHUP && is_ignored(s) {
                continue;
            }
            signal_hook::flag::register_usize(s, Arc::clone(&signal), s as usize)
                .map_err(|e| Failure::Message(format!("cannot install a signal handler: {e}")))?;
        }
        let dir = directory(target);
        // Created with 0o666 minus the umask, so the result needs no permission fix-up.
        let tmp = Builder::new()
            .prefix(".asif-new-")
            .permissions(Permissions::from_mode(0o666))
            .tempfile_in(dir)
            .map_err(|e| Failure::at(dir, format!("cannot create a temporary file: {e}")))?;
        Ok(NewFile {
            target,
            force,
            tmp,
            replaced,
            signal,
        })
    }

    /// The file to write to.
    pub fn file(&self) -> &File {
        self.tmp.as_file()
    }

    /// Another temporary file on the same file system, only for this user.
    pub fn scratch(&self) -> Result<NamedTempFile> {
        let dir = directory(self.target);
        // Absolute, for programs that run in another directory.
        dir.canonicalize()
            .and_then(|dir| Builder::new().prefix(".asif-new-").tempfile_in(dir))
            .map_err(|e| Failure::at(dir, format!("cannot create a temporary file: {e}")))
    }

    /// Whether the user wants to stop.
    pub fn is_interrupted(&self) -> bool {
        self.signal.load(Ordering::Relaxed) != 0
    }

    /// Remove the unfinished file and end like a shell reports a signal: 128 plus its number.
    pub fn interrupted(self) -> ExitCode {
        drop(self.tmp);
        print_error(&format!(
            "{}: interrupted, not written",
            self.target.display()
        ));
        let number = self.signal.load(Ordering::Relaxed);
        ExitCode::from(u8::try_from(128 + number).unwrap_or(1))
    }

    /// Save the complete file and give it its name. Not successful if a signal came before.
    pub fn finish(self) -> Result<ExitCode> {
        let target = self.target;
        self.file()
            .sync_all()
            .map_err(|e| Failure::at(target, format!("cannot sync: {e}")))?;
        if self.is_interrupted() {
            return Ok(self.interrupted());
        }
        // Somebody may have put another file there meanwhile, and be using it.
        let _also_replaced = if self.force && !is_at(self.replaced.as_ref(), target) {
            check_target(target, None, true)?;
            reserve(target)?
        } else {
            None
        };
        commit(self.tmp, target, self.force).map_err(|e| match e.kind() {
            io::ErrorKind::AlreadyExists => already_exists(target),
            _ => Failure::at(target, format!("cannot move the result into place: {e}")),
        })?;
        // Make the new directory entry durable as well.
        let dir = File::open(directory(target));
        dir.and_then(|d| d.sync_all()).map_err(|e| {
            Failure::at(
                target,
                format!("was written completely, but syncing the directory failed: {e}"),
            )
        })?;
        Ok(ExitCode::SUCCESS)
    }
}

/// The directory that contains `target`.
fn directory(target: &Path) -> &Path {
    match target.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    }
}

/// Whether this process has inherited that `signal` is ignored.
fn is_ignored(signal: i32) -> bool {
    let status = fs::read_to_string("/proc/self/status").unwrap_or_default();
    let mask = status.lines().find_map(|l| l.strip_prefix("SigIgn:"));
    let mask = mask.and_then(|m| u64::from_str_radix(m.trim(), 16).ok());
    mask.is_some_and(|m| m >> (signal - 1) & 1 == 1)
}

/// Move the finished temporary file to `target`. Without `force` an existing target is never
/// replaced, even one that appeared after the caller last looked.
fn commit(tmp: NamedTempFile, target: &Path, force: bool) -> io::Result<()> {
    let result = if force {
        tmp.persist(target)
    } else {
        tmp.persist_noclobber(target)
    };
    // On failure the error owns the temporary file and removes it when dropped.
    result.map(drop).map_err(|e| e.error)
}

fn already_exists(target: &Path) -> Failure {
    Failure::at(target, "already exists (use --force to replace it)")
}

/// Refuse targets that must not be written; the final move re-checks atomically.
fn check_target(target: &Path, source: Option<&Metadata>, force: bool) -> Result<()> {
    // Follows symlinks: a link to the source or to a device counts as that file.
    match fs::metadata(target) {
        Ok(m) => {
            if source.is_some_and(|s| is_same(s, &m)) {
                return Err(Failure::at(target, "is the same file as the source"));
            }
            if !m.is_file() {
                return Err(Failure::at(target, "exists and is not a regular file"));
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(Failure::at(target, e)),
    }
    match fs::symlink_metadata(target) {
        Ok(_) if !force => Err(already_exists(target)),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(Failure::at(target, e)),
    }
}

fn is_same(a: &Metadata, b: &Metadata) -> bool {
    (a.dev(), a.ino()) == (b.dev(), b.ino())
}

/// Lock the existing file `target` before it is replaced. Fails if it is an attached image: its
/// server would go on with a file that nobody can reach any more.
fn reserve(target: &Path) -> Result<Option<File>> {
    let file = match File::open(target) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            let reason = format!("cannot find out whether it is in use: {e}");
            return Err(Failure::at(target, reason));
        }
    };
    match file.try_lock() {
        Err(TryLockError::WouldBlock) => Err(open_failure(target, asif::Error::Locked)),
        // Where files cannot be locked, nobody has done so.
        Ok(()) | Err(TryLockError::Error(_)) => Ok(Some(file)),
    }
}

/// Whether `target` still is `file`, or still does not exist if that is `None`.
fn is_at(file: Option<&File>, target: &Path) -> bool {
    match (file, fs::metadata(target)) {
        (Some(file), Ok(now)) => file.metadata().is_ok_and(|m| is_same(&m, &now)),
        (None, Err(e)) => e.kind() == io::ErrorKind::NotFound,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn tmp_in(dir: &Path) -> NamedTempFile {
        let mut t = NamedTempFile::new_in(dir).unwrap();
        t.write_all(b"new").unwrap();
        t
    }

    #[test]
    fn commit_without_force_never_replaces_an_existing_target() {
        let d = tempfile::tempdir().unwrap();
        let target = d.path().join("t");
        fs::write(&target, b"old").unwrap();
        let e = commit(tmp_in(d.path()), &target, false).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&target).unwrap(), b"old");
        assert_eq!(
            fs::read_dir(d.path()).unwrap().count(),
            1,
            "temp file removed"
        );
    }

    #[test]
    fn commit_without_force_creates_a_missing_target() {
        let d = tempfile::tempdir().unwrap();
        let target = d.path().join("t");
        commit(tmp_in(d.path()), &target, false).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"new");
        assert_eq!(fs::read_dir(d.path()).unwrap().count(), 1);
    }

    #[test]
    fn commit_with_force_replaces_the_target() {
        let d = tempfile::tempdir().unwrap();
        let target = d.path().join("t");
        fs::write(&target, b"old").unwrap();
        commit(tmp_in(d.path()), &target, true).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"new");
        assert_eq!(fs::read_dir(d.path()).unwrap().count(), 1);
    }

    /// Before anything is copied, which can take long.
    #[test]
    fn an_existing_target_is_refused_at_once() {
        let d = tempfile::tempdir().unwrap();
        let target = d.path().join("t");
        fs::write(&target, b"old").unwrap();
        let e = NewFile::new(&target, None, false).err().unwrap();
        assert!(e.to_string().contains("already exists"), "{e}");
    }

    /// Tests that start programs at the same time copy our open files for a moment, and with
    /// them their locks.
    fn wait_until_free(file: &Path) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let file = File::open(file).unwrap();
        while file.try_lock().is_err() {
            assert!(std::time::Instant::now() < deadline, "still locked");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    fn finish_error(new: NewFile<'_>) -> String {
        new.finish().unwrap_err().to_string()
    }

    #[test]
    fn a_target_that_appears_meanwhile_is_not_replaced_without_force() {
        let d = tempfile::tempdir().unwrap();
        let target = d.path().join("t");
        let new = NewFile::new(&target, None, false).unwrap();
        fs::write(&target, b"other").unwrap();
        let e = finish_error(new);
        assert!(e.contains("already exists"), "{e}");
        assert_eq!(fs::read(&target).unwrap(), b"other");
        assert_eq!(fs::read_dir(d.path()).unwrap().count(), 1);
    }

    #[test]
    fn a_target_that_is_in_use_by_the_end_is_not_replaced() {
        let d = tempfile::tempdir().unwrap();
        let target = d.path().join("t");
        // Either there was nothing before or another file.
        for existed in [false, true] {
            if existed {
                fs::write(&target, b"first").unwrap();
            }
            let new = NewFile::new(&target, None, true).unwrap();
            fs::write(d.path().join("u"), b"used").unwrap();
            fs::rename(d.path().join("u"), &target).unwrap();
            let user = File::open(&target).unwrap();
            user.try_lock_shared().unwrap();
            let e = finish_error(new);
            assert!(e.contains("locked by another process"), "{e}");
            assert_eq!(fs::read(&target).unwrap(), b"used");
            // Not in use any more.
            drop(user);
            wait_until_free(&target);
            let new = NewFile::new(&target, None, true).unwrap();
            assert_eq!(new.finish().unwrap(), ExitCode::SUCCESS);
            assert_eq!(fs::read(&target).unwrap(), b"");
            fs::remove_file(&target).unwrap();
        }
        assert_eq!(fs::read_dir(d.path()).unwrap().count(), 0);
    }

    #[test]
    fn a_file_to_be_replaced_cannot_be_opened_as_an_image_meanwhile() {
        let d = tempfile::tempdir().unwrap();
        let target = d.path().join("t");
        fs::write(&target, b"old").unwrap();
        let new = NewFile::new(&target, None, true).unwrap();
        let user = File::open(&target).unwrap();
        assert!(user.try_lock_shared().is_err());
        drop(new);
        wait_until_free(&target);
        assert_eq!(fs::read(&target).unwrap(), b"old");
    }
}
