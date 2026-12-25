//! Files that the commands create: written completely before they appear under their name.

use std::fs::{self, File, Metadata, Permissions, TryLockError};
use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use rustix::fs::{CWD, RenameFlags, renameat_with};
use rustix::io::Errno;
use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
use tempfile::{Builder, NamedTempFile, PersistError};

use crate::attach::open_failure;
use crate::util::{Failure, Result, print_error};

/// A new file that is still a temporary one next to its target. Dropping it removes it.
pub struct NewFile<'a> {
    target: &'a Path,
    force: bool,
    tmp: NamedTempFile,
    /// The file with the data, which must never be replaced.
    source: Option<FileId>,
    /// Files that may be replaced, locked so that nobody starts to use them meanwhile.
    held: Vec<File>,
    /// Number of the termination signal that arrived, or 0.
    signal: Arc<AtomicUsize>,
}

impl<'a> NewFile<'a> {
    /// Prepare to create `target`. Refused are targets that exist, unless `force` is given, and
    /// in any case the `source` of the data, anything but a regular file, and images in use.
    ///
    /// From now on termination signals only show up in [`is_interrupted`](Self::is_interrupted).
    pub fn new(target: &'a Path, source: Option<&Metadata>, force: bool) -> Result<Self> {
        // 0o666 minus the umask, so the result needs no permission fix-up.
        Self::with_mode(target, source, force, 0o666)
    }

    /// Like [`new`](Self::new), for plaintext of an encrypted image: only this user may read
    /// the file, from the start, whatever the umask.
    pub fn new_private(target: &'a Path, source: Option<&Metadata>, force: bool) -> Result<Self> {
        Self::with_mode(target, source, force, 0o600)
    }

    fn with_mode(
        target: &'a Path,
        source: Option<&Metadata>,
        force: bool,
        mode: u32,
    ) -> Result<Self> {
        let source = source.map(id);
        check_target(target, target, source, force)?;
        let held = if force {
            reserve(target, target)?
        } else {
            None
        };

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
        // Created with `mode` minus the umask.
        let tmp = Builder::new()
            .prefix(".asif-new-")
            .permissions(Permissions::from_mode(mode))
            .tempfile_in(dir)
            .map_err(|e| Failure::at(dir, format!("cannot create a temporary file: {e}")))?;
        Ok(NewFile {
            target,
            force,
            tmp,
            source,
            held: held.into_iter().collect(),
            signal,
        })
    }

    /// Check what [`new`](Self::new) checks first, without changing anything: for a question to
    /// the user that should not be asked in vain.
    pub fn precheck(target: &Path, source: Option<&Metadata>, force: bool) -> Result<()> {
        check_target(target, target, source.map(id), force)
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
        self.finish_with(exchange, noclobber)
    }

    fn finish_with(
        mut self,
        exchange: impl Fn(&Path, &Path) -> rustix::io::Result<()>,
        noclobber: impl Fn(NamedTempFile, &Path) -> std::result::Result<(), PersistError>,
    ) -> Result<ExitCode> {
        let (target, force) = (self.target, self.force);
        self.file()
            .sync_all()
            .map_err(|e| Failure::at(target, format!("cannot sync: {e}")))?;
        if self.is_interrupted() {
            return Ok(self.interrupted());
        }
        if force {
            // Somebody may have put another file there meanwhile, and be using it.
            self.check_replaced(target)?;
            self.replace(exchange, noclobber)?;
        } else {
            create(self.tmp, target)?;
        }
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

    /// Check that the file at `path`, which is the target or was it until now, may be replaced.
    fn check_replaced(&mut self, path: &Path) -> Result<()> {
        check_target(path, self.target, self.source, true)?;
        let now = fs::metadata(path).ok().as_ref().map(id);
        let mut held = self.held.iter().filter_map(|f| f.metadata().ok());
        if now.is_none() || held.any(|m| Some(id(&m)) == now) {
            return Ok(());
        }
        self.held.extend(reserve(path, self.target)?);
        Ok(())
    }

    /// Put the new file in the place of the target, if there is one, and remove that.
    ///
    /// The two are exchanged first, so that what was really there can be checked before it is
    /// gone. If it must not be replaced, it goes back. A crash in between can leave it under the
    /// temporary name.
    fn replace(
        mut self,
        exchange: impl Fn(&Path, &Path) -> rustix::io::Result<()>,
        noclobber: impl Fn(NamedTempFile, &Path) -> std::result::Result<(), PersistError>,
    ) -> Result<()> {
        let target = self.target;
        let failed = |e| Failure::at(target, format!("cannot move the result into place: {e}"));
        match exchange(self.tmp.path(), target) {
            Ok(()) => {}
            Err(Errno::NOENT) => {
                self.tmp = match noclobber(self.tmp, target) {
                    Ok(()) => return Ok(()),
                    Err(e) if cannot_link(&e.error) => e.file,
                    Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => {
                        return Err(give_up(e.file, already_exists(target)));
                    }
                    Err(e) => return Err(give_up(e.file, failed(e.error))),
                };
                // Neither exchanging nor linking works here. Then, as below, the last check is
                // all there is.
                self.check_replaced(target)?;
                return self.rename(target);
            }
            // The file system cannot do it. What gets to the target between the check in `finish`
            // and here is lost.
            Err(Errno::INVAL | Errno::NOSYS | Errno::OPNOTSUPP) => return self.rename(target),
            Err(e) => return Err(give_up(self.tmp, failed(e.into()))),
        }
        let old = self.tmp.path().to_owned();
        let Err(refused) = self.check_replaced(&old) else {
            // Now the temporary name is that of the old file, which goes with it.
            return self.tmp.close().map_err(|e| {
                let reason = "was written completely, but the file that it replaces is still at";
                Failure::at(target, format!("{reason} {}: {e}", old.display()))
            });
        };
        let own = self.file().metadata().as_ref().map(id).ok();
        let back = exchange(&old, target);
        let there = fs::symlink_metadata(&old).as_ref().map(id).ok();
        if back.is_ok() && own.is_some() && there == own {
            return Err(refused);
        }
        // By no means may dropping the temporary file delete what is not ours.
        let _ = self.tmp.keep();
        let old = old.display();
        Err(Failure::Message(match back {
            Err(e) => format!("{refused}. Moving it back failed ({e}); look for it at {old}"),
            // Another file got to the target before the exchange back, which put it here.
            Ok(()) => format!(
                "{refused}; it is back in place, but the file now at {old} is not the one that \
                 was written: it probably got to {} meanwhile",
                target.display()
            ),
        }))
    }

    /// Rename the new file to `target`, replacing whatever is there.
    fn rename(self, target: &Path) -> Result<()> {
        self.tmp.persist(target).map(drop).map_err(|e| {
            let reason = format!("cannot move the result into place: {}", e.error);
            give_up(e.file, Failure::at(target, reason))
        })
    }
}

/// Whether persisting without replacing failed because the file system can neither do that nor
/// make hard links.
fn cannot_link(e: &io::Error) -> bool {
    let errno = Errno::from_io_error(e);
    matches!(
        errno,
        Some(Errno::PERM | Errno::OPNOTSUPP | Errno::NOSYS | Errno::INVAL)
    )
}

/// Remove the temporary file after `failure`. If another file has taken its name meanwhile, that
/// one is kept, and the message names it.
fn give_up(tmp: NamedTempFile, failure: Failure) -> Failure {
    let own = tmp.as_file().metadata().as_ref().map(id).ok();
    let there = fs::symlink_metadata(tmp.path()).as_ref().map(id).ok();
    if own.is_some() && there == own {
        drop(tmp);
        return failure;
    }
    let path = tmp.path().to_owned();
    let _ = tmp.keep();
    if there.is_none() {
        return failure;
    }
    Failure::Message(format!(
        "{failure}; another file has taken the name of the temporary file and was kept: {}",
        path.display()
    ))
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

/// Give `tmp` the name `target`, which must not exist.
fn noclobber(tmp: NamedTempFile, target: &Path) -> std::result::Result<(), PersistError> {
    tmp.persist_noclobber(target).map(drop)
}

fn exchange(a: &Path, b: &Path) -> rustix::io::Result<()> {
    renameat_with(CWD, a, CWD, b, RenameFlags::EXCHANGE)
}

/// Move the finished temporary file to `target`, which must not exist, not even if it has
/// appeared since the caller last looked.
fn create(tmp: NamedTempFile, target: &Path) -> Result<()> {
    create_with(tmp, target, noclobber)
}

fn create_with(
    tmp: NamedTempFile,
    target: &Path,
    noclobber: impl Fn(NamedTempFile, &Path) -> std::result::Result<(), PersistError>,
) -> Result<()> {
    // On failure the error owns the temporary file and removes it when dropped.
    let result = noclobber(tmp, target);
    result.map_err(|e| match e.error.kind() {
        io::ErrorKind::AlreadyExists => already_exists(target),
        _ => Failure::at(
            target,
            format!("cannot move the result into place: {}", e.error),
        ),
    })
}

/// Device and inode: the same for all names of a file.
type FileId = (u64, u64);

fn id(m: &Metadata) -> FileId {
    (m.dev(), m.ino())
}

fn already_exists(target: &Path) -> Failure {
    Failure::at(target, "already exists (use --force to replace it)")
}

/// Refuse to write to `path` if something there must not be replaced. Messages say `name`.
fn check_target(path: &Path, name: &Path, source: Option<FileId>, force: bool) -> Result<()> {
    // Follows symlinks: a link to the source or to a device counts as that file.
    match fs::metadata(path) {
        Ok(m) => {
            if source == Some(id(&m)) {
                return Err(Failure::at(name, "is the same file as the source"));
            }
            if !m.is_file() {
                return Err(Failure::at(name, "exists and is not a regular file"));
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(Failure::at(name, e)),
    }
    match fs::symlink_metadata(path) {
        Ok(_) if !force => Err(already_exists(name)),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(Failure::at(name, e)),
    }
}

/// Lock the existing file at `path` before it is replaced. Fails if it is an attached image: its
/// server would go on with a file that nobody can reach any more. Messages say `name`.
fn reserve(path: &Path, name: &Path) -> Result<Option<File>> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            let reason = format!("cannot find out whether it is in use: {e}");
            return Err(Failure::at(name, reason));
        }
    };
    match file.try_lock() {
        Err(TryLockError::WouldBlock) => Err(open_failure(name, asif::Error::Locked)),
        // Where files cannot be locked, nobody has done so.
        Ok(()) | Err(TryLockError::Error(_)) => Ok(Some(file)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::path::PathBuf;

    /// A new file with content for `target`; returns after all checks but the last.
    fn written<'a>(target: &'a Path, source: Option<&Metadata>, force: bool) -> NewFile<'a> {
        let new = NewFile::new(target, source, force).unwrap();
        new.file().write_all(b"new").unwrap();
        new
    }

    #[test]
    fn private_files_and_scratch_files_are_only_for_this_user() {
        let mode = |f: &File| f.metadata().unwrap().permissions().mode() & 0o777;
        let d = tempfile::tempdir().unwrap();
        let target = d.path().join("t");
        let new = NewFile::new_private(&target, None, false).unwrap();
        assert_eq!(mode(new.file()), 0o600);
        assert_eq!(mode(new.scratch().unwrap().as_file()), 0o600);
        assert_eq!(new.finish().unwrap(), ExitCode::SUCCESS);
        assert_eq!(mode(&File::open(&target).unwrap()), 0o600);
    }

    #[test]
    fn create_never_replaces_an_existing_target() {
        let d = tempfile::tempdir().unwrap();
        let target = d.path().join("t");
        let new = written(&target, None, false);
        fs::write(&target, b"old").unwrap();
        let e = create(new.tmp, &target).unwrap_err().to_string();
        assert!(e.contains("already exists"), "{e}");
        assert_eq!(fs::read(&target).unwrap(), b"old");
        assert_eq!(fs::read_dir(d.path()).unwrap().count(), 1);
        fs::remove_file(&target).unwrap();
        create(written(&target, None, false).tmp, &target).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"new");
        assert_eq!(fs::read_dir(d.path()).unwrap().count(), 1);
    }

    #[test]
    fn replace_puts_the_new_file_in_place_of_any_other() {
        let d = tempfile::tempdir().unwrap();
        let (target, other) = (d.path().join("t"), d.path().join("o"));
        fs::write(&other, b"other").unwrap();
        for old in ["nothing", "file", "symlink", "dangling"] {
            match old {
                "nothing" => {}
                "file" => fs::write(&target, b"old").unwrap(),
                "symlink" => std::os::unix::fs::symlink(&other, &target).unwrap(),
                _ => std::os::unix::fs::symlink("nowhere", &target).unwrap(),
            }
            written(&target, None, true)
                .replace(exchange, noclobber)
                .unwrap();
            assert!(fs::symlink_metadata(&target).unwrap().is_file(), "{old}");
            assert_eq!(fs::read(&target).unwrap(), b"new", "{old}");
            assert_eq!(fs::read(&other).unwrap(), b"other", "{old}");
            assert_eq!(fs::read_dir(d.path()).unwrap().count(), 2, "{old}");
            fs::remove_file(&target).unwrap();
        }
    }

    #[test]
    fn replace_works_where_files_cannot_be_exchanged() {
        for error in [Errno::INVAL, Errno::NOSYS, Errno::OPNOTSUPP] {
            let d = tempfile::tempdir().unwrap();
            let target = d.path().join("t");
            fs::write(&target, b"old").unwrap();
            let new = written(&target, None, true);
            new.replace(|_, _| Err(error), noclobber).unwrap();
            assert_eq!(fs::read(&target).unwrap(), b"new");
            assert_eq!(fs::read_dir(d.path()).unwrap().count(), 1);
        }
    }

    /// Without the exchange, everything depends on the check before it.
    #[test]
    fn the_source_is_not_replaced_where_files_cannot_be_exchanged() {
        for way in WAYS {
            let d = tempfile::tempdir().unwrap();
            let (target, source) = (d.path().join("t"), d.path().join("s"));
            fs::write(&source, b"source").unwrap();
            let meta = fs::metadata(&source).unwrap();
            let new = written(&target, Some(&meta), true);
            put_source_at(&target, &source, way);
            let e = new
                .finish_with(|_, _| Err(Errno::INVAL), noclobber)
                .unwrap_err();
            assert!(e.to_string().contains("same file as the source"), "{e}");
            assert_eq!(fs::read(&target).unwrap(), b"source", "{way}");
        }
    }

    /// Neither the source nor a third file that comes in between is ever deleted.
    #[test]
    fn replace_keeps_what_cannot_be_moved_back() {
        for third in [false, true] {
            let d = tempfile::tempdir().unwrap();
            let (target, source) = (d.path().join("t"), d.path().join("s"));
            fs::write(&source, b"source").unwrap();
            let meta = fs::metadata(&source).unwrap();
            let new = written(&target, Some(&meta), true);
            fs::rename(&source, &target).unwrap();
            let calls = std::cell::Cell::new(0);
            let tmp = std::cell::RefCell::new(PathBuf::new());
            let e = new.replace(
                |a, b| {
                    calls.set(calls.get() + 1);
                    *tmp.borrow_mut() = a.to_owned();
                    match (calls.get(), third) {
                        (1, _) => return exchange(a, b),
                        (_, false) => return Err(Errno::IO),
                        _ => {}
                    }
                    fs::write(d.path().join("x"), b"third").unwrap();
                    fs::rename(d.path().join("x"), b).unwrap();
                    exchange(a, b)
                },
                noclobber,
            );
            let e = e.unwrap_err().to_string();
            let tmp = tmp.borrow().display().to_string();
            assert!(e.contains("same file as the source"), "{e}");
            if third {
                // The source is back; the third file is where the source was.
                assert!(e.contains("it is back in place"), "{e}");
                assert!(e.contains(&format!("the file now at {tmp} is not")), "{e}");
                assert_eq!(fs::read(&target).unwrap(), b"source");
                assert_eq!(fs::read(&tmp).unwrap(), b"third");
            } else {
                assert!(e.contains(&format!("look for it at {tmp}")), "{e}");
                assert_eq!(fs::read(&tmp).unwrap(), b"source");
            }
            let files = fs::read_dir(d.path()).unwrap();
            let mut found: Vec<_> = files
                .map(|f| fs::read(f.unwrap().path()).unwrap())
                .collect();
            found.sort();
            let other: &[u8] = if third { b"third" } else { b"new" };
            let mut want = [&b"source"[..], other];
            want.sort();
            assert_eq!(found, want);
        }
    }

    /// If the exchange fails and another file has taken the temporary name meanwhile, that file
    /// is not deleted along with ours.
    #[test]
    fn a_failed_exchange_never_deletes_another_file() {
        for other in [false, true] {
            let d = tempfile::tempdir().unwrap();
            let target = d.path().join("t");
            fs::write(&target, b"old").unwrap();
            let new = written(&target, None, true);
            let tmp = new.tmp.path().to_owned();
            let e = new.replace(
                |a, _| {
                    if other {
                        fs::write(d.path().join("x"), b"other").unwrap();
                        fs::rename(d.path().join("x"), a).unwrap();
                    }
                    Err(Errno::IO)
                },
                noclobber,
            );
            let e = e.unwrap_err().to_string();
            assert!(e.contains("cannot move the result into place"), "{e}");
            assert_eq!(fs::read(&target).unwrap(), b"old");
            if other {
                let kept = format!(
                    "another file has taken the name of the temporary file and was kept: {}",
                    tmp.display()
                );
                assert!(e.contains(&kept), "{e}");
                assert_eq!(fs::read(&tmp).unwrap(), b"other");
                assert_eq!(fs::read_dir(d.path()).unwrap().count(), 2);
            } else {
                assert!(!e.contains("kept"), "{e}");
                assert_eq!(fs::read_dir(d.path()).unwrap().count(), 1);
            }
        }
    }

    /// File systems that can neither exchange, nor rename without replacing, nor link. With
    /// `--force` a target that does not exist yet is then created by renaming, after the checks.
    #[test]
    fn force_creates_a_new_target_where_files_cannot_be_linked() {
        let no_link = |tmp: NamedTempFile, _: &Path| {
            Err(tempfile::PersistError {
                error: io::Error::from_raw_os_error(Errno::PERM.raw_os_error()),
                file: tmp,
            })
        };
        let d = tempfile::tempdir().unwrap();
        let target = d.path().join("t");
        written(&target, None, true)
            .replace(exchange, no_link)
            .unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"new");
        assert_eq!(fs::read_dir(d.path()).unwrap().count(), 1);

        // The source that gets there at the last moment is still refused.
        for way in WAYS {
            let d = tempfile::tempdir().unwrap();
            let (target, source) = (d.path().join("t"), d.path().join("s"));
            fs::write(&source, b"source").unwrap();
            let meta = fs::metadata(&source).unwrap();
            let new = written(&target, Some(&meta), true);
            let e = new.replace(exchange, |tmp, target| {
                put_source_at(target, &source, way);
                no_link(tmp, target)
            });
            let e = e.unwrap_err().to_string();
            assert!(e.contains("same file as the source"), "{way}: {e}");
            assert_eq!(fs::read(&target).unwrap(), b"source", "{way}");
            let left = fs::read_dir(d.path()).unwrap().count();
            assert_eq!(left, if way == "move" { 1 } else { 2 }, "{way}");
        }
    }

    /// When the exchange found no target, a file that gets there before the new one is not
    /// replaced, and other failures are named as they are.
    #[test]
    fn force_to_a_new_name_reports_what_stops_it() {
        let d = tempfile::tempdir().unwrap();
        let target = d.path().join("t");
        let e = written(&target, None, true)
            .replace(exchange, |tmp, target| {
                fs::write(target, b"third").unwrap();
                noclobber(tmp, target)
            })
            .unwrap_err()
            .to_string();
        assert!(e.contains("already exists"), "{e}");
        assert_eq!(fs::read(&target).unwrap(), b"third");
        assert_eq!(fs::read_dir(d.path()).unwrap().count(), 1);

        let d = tempfile::tempdir().unwrap();
        let target = d.path().join("t");
        let e = written(&target, None, true)
            .replace(exchange, |tmp, _| {
                let error = io::Error::from_raw_os_error(Errno::IO.raw_os_error());
                Err(tempfile::PersistError { error, file: tmp })
            })
            .unwrap_err()
            .to_string();
        assert!(e.contains("cannot move the result into place"), "{e}");
        assert_eq!(fs::read_dir(d.path()).unwrap().count(), 0);
    }

    /// A target that cannot be looked at is refused, even with `--force`: a symbolic link to
    /// itself, a file that cannot be opened to see whether it is in use.
    #[test]
    fn a_target_that_cannot_be_looked_at_is_refused() {
        let d = tempfile::tempdir().unwrap();
        let target = d.path().join("t");
        std::os::unix::fs::symlink(&target, &target).unwrap();
        let e = check_target(&target, &target, None, true).unwrap_err();
        assert!(e.to_string().contains("(os error 40)"), "{e}");

        let target = d.path().join("u");
        fs::write(&target, b"old").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o000)).unwrap();
        if File::open(&target).is_ok() {
            return crate::common::skip("files without permissions can be opened (root?)");
        }
        let e = reserve(&target, &target).unwrap_err();
        assert!(
            e.to_string()
                .contains("cannot find out whether it is in use"),
            "{e}"
        );
    }

    /// What gets to the target after the last check goes back there.
    #[test]
    fn replace_gives_back_what_must_not_be_replaced() {
        for what in ["move", "hard link", "symlink", "in use", "directory"] {
            let d = tempfile::tempdir().unwrap();
            let (target, source) = (d.path().join("t"), d.path().join("s"));
            fs::write(&source, b"source").unwrap();
            let meta = fs::metadata(&source).unwrap();
            let new = written(&target, Some(&meta), true);
            let mut user = None;
            let reason = match what {
                "in use" => {
                    fs::write(&target, b"source").unwrap();
                    let file = File::open(&target).unwrap();
                    file.try_lock_shared().unwrap();
                    user = Some(file);
                    "locked by another process"
                }
                "directory" => {
                    fs::create_dir(&target).unwrap();
                    fs::write(target.join("x"), b"").unwrap();
                    "not a regular file"
                }
                way => {
                    put_source_at(&target, &source, way);
                    "is the same file as the source"
                }
            };
            let before = fs::symlink_metadata(&target).unwrap();
            if exchange(&target, &target) == Err(Errno::INVAL) {
                crate::common::skip("the temporary directory cannot exchange files");
                return;
            }
            let e = new.replace(exchange, noclobber).unwrap_err().to_string();
            assert!(e.contains(reason), "{what}: {e}");
            assert!(e.starts_with(target.to_str().unwrap()), "{what}: {e}");
            let after = fs::symlink_metadata(&target).unwrap();
            assert_eq!(id(&after), id(&before), "{what}");
            if what != "directory" {
                assert_eq!(fs::read(&target).unwrap(), b"source", "{what}");
            }
            let left = fs::read_dir(d.path()).unwrap().count();
            assert_eq!(left, if what == "move" { 1 } else { 2 }, "{what}");
            drop(user);
        }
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
        // Unlike closing it, this also ends copies of the lock.
        file.unlock().unwrap();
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

    /// How the source of the data can get to the target while it is copied.
    const WAYS: [&str; 3] = ["move", "hard link", "symlink"];

    fn put_source_at(target: &Path, source: &Path, way: &str) {
        match way {
            "move" => fs::rename(source, target),
            "hard link" => fs::hard_link(source, target),
            _ => std::os::unix::fs::symlink(source, target),
        }
        .unwrap();
    }

    #[test]
    fn the_source_is_not_replaced_even_if_it_gets_there_meanwhile() {
        for way in WAYS {
            let d = tempfile::tempdir().unwrap();
            let (target, source) = (d.path().join("t"), d.path().join("s"));
            fs::write(&source, b"source").unwrap();
            let meta = fs::metadata(&source).unwrap();
            let new = NewFile::new(&target, Some(&meta), true).unwrap();
            put_source_at(&target, &source, way);
            let e = finish_error(new);
            assert!(
                e.contains("t: is the same file as the source"),
                "{way}: {e}"
            );
            assert_eq!(fs::read(&target).unwrap(), b"source", "{way}");
            let left = fs::read_dir(d.path()).unwrap().count();
            assert_eq!(left, if way == "move" { 1 } else { 2 }, "{way}");
        }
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
