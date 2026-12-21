//! `asif attach` and `asif unmount`: show an image as `DIR/disk.raw` and take it away again.

use std::fs::{self, File};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use rustix::fs::FlockOperation;
use rustix::io::Errno;

use crate::fs::DISK_NAME;
use crate::state::{self, Session};
use crate::util::{Failure, Result, emit, print_error};
use crate::{mounts, serve};

pub fn attach(image: &Path, dir: &Path, foreground: bool) -> Result<ExitCode> {
    // The server has another working directory, so it needs absolute paths.
    let absolute = std::path::absolute(image).map_err(|e| Failure::at(image, e))?;
    let image = absolute.canonicalize();
    let image = image.map_err(|e| Failure::at(&absolute, e))?;
    let target = canonical_target(dir)?;
    let claim = claim_target(&target)?;

    if foreground {
        return serve::run_foreground(&image, &target, || {
            record(std::process::id(), &image, &target)?;
            drop(claim);
            announce(&target);
            Ok(())
        });
    }
    let pid = serve::start(&image, &target, false)?;
    let session = record(pid, &image, &target)?;
    if !serve::is_running(&session)? {
        // It may have ended before it was recorded.
        state::remove(&session)?;
        return Err(Failure::at(&target, "the server ended unexpectedly"));
    }
    announce(&target);
    Ok(ExitCode::SUCCESS)
}

/// Record the server `pid`; if that fails, stop it, as nobody could find it again.
fn record(pid: u32, image: &Path, target: &Path) -> Result<Session> {
    let session = Session::new(pid, image, target, false)
        .map_err(|e| Failure::Message(format!("cannot identify the server: {e}")))?;
    if let Err(e) = state::save(&session) {
        if pid != std::process::id() {
            let _ = serve::stop(&session);
        }
        return Err(e);
    }
    Ok(session)
}

/// Print where the content is. The image is attached even if nobody reads this.
fn announce(target: &Path) {
    let mut line = target.join(DISK_NAME).into_os_string();
    line.push("\n");
    let _ = emit(line.as_bytes());
}

/// Make sure that `target` is a free, empty directory, and keep other `asif attach` processes
/// away from it while the returned handle is open.
fn claim_target(target: &Path) -> Result<File> {
    if is_ours(target)? {
        let running = state::load(target).is_ok_and(|s| serve::is_running(&s).unwrap_or(false));
        if running || !mounts::is_dead(target) {
            let reason = "an image is already attached here; run `asif unmount` first";
            return Err(Failure::at(target, reason));
        }
        mounts::detach(target).map_err(|e| Failure::at(target, e))?;
        print_error(&format!(
            "{}: removed a dead mount whose server was no longer running",
            target.display()
        ));
    }
    let handle = File::open(target).map_err(|e| Failure::at(target, e))?;
    // Not every file system supports locks; without one the checks below still apply.
    let lock = rustix::fs::flock(&handle, FlockOperation::NonBlockingLockExclusive);
    if lock == Err(Errno::WOULDBLOCK) {
        let reason = "is in use by another `asif attach`";
        return Err(Failure::at(target, reason));
    }
    // Checked under the lock, so a mount made meanwhile is noticed.
    if mount_at(target)?.is_some() {
        return Err(Failure::at(target, "is already a mount point"));
    }
    if !fs::metadata(target).is_ok_and(|m| m.is_dir()) {
        return Err(Failure::at(target, "is not a directory"));
    }
    let mut entries = fs::read_dir(target).map_err(|e| Failure::at(target, e))?;
    if entries.next().is_some() {
        return Err(Failure::at(target, "is not empty"));
    }
    Ok(handle)
}

pub fn unmount(dir: &Path) -> Result<ExitCode> {
    let target = canonical_target(dir)?;
    let session = match state::load(&target) {
        Ok(s) => s,
        // The record may be lost although the image is attached.
        Err(Failure::NoSession(_)) if is_ours(&target)? => {
            let what = release_mount(&target)?;
            state::remove_damaged(&target)?;
            report(&target, &format!("no session was recorded; {what}"));
            return Ok(ExitCode::SUCCESS);
        }
        Err(e) => {
            state::remove_damaged(&target)?;
            return Err(e);
        }
    };
    if serve::is_running(&session)? {
        let stopped = serve::stop(&session);
        if stopped.is_err() && serve::is_running(&session)? {
            return stopped.map(|()| ExitCode::SUCCESS);
        }
        // Only left if the server died instead of ending in order.
        if is_ours(&session.fuse_dir)? && mounts::is_dead(&session.fuse_dir) {
            release_mount(&session.fuse_dir)?;
        }
        state::remove(&session)?;
        return stopped.map(|()| ExitCode::SUCCESS);
    }
    let last_words = serve::stop(&session);
    let what = if is_ours(&session.fuse_dir)? {
        release_mount(&session.fuse_dir)?
    } else {
        "the mount was already gone"
    };
    state::remove(&session)?;
    let pid = session.pid;
    report(
        &target,
        &format!("the server process {pid} was no longer running; {what}"),
    );
    last_words.map(|()| ExitCode::SUCCESS)
}

fn report(target: &Path, what: &str) {
    let _ = emit(format!("{}: {what}\n", target.display()));
}

/// Remove an asif mount without the help of its server and say what was done.
fn release_mount(dir: &Path) -> Result<&'static str> {
    if mounts::is_dead(dir) {
        mounts::detach(dir).map_err(|e| Failure::at(dir, e))?;
        Ok("removed the dead mount")
    } else {
        mounts::unmount(dir).map_err(|e| Failure::at(dir, e))?;
        Ok("unmounted")
    }
}

fn mount_at(dir: &Path) -> Result<Option<mounts::MountEntry>> {
    mounts::topmost(dir).map_err(|e| Failure::Message(format!("cannot read the mount table: {e}")))
}

fn is_ours(dir: &Path) -> Result<bool> {
    Ok(mount_at(dir)?.is_some_and(|m| m.is_ours()))
}

/// The path that identifies a session. Also works for a directory that was deleted or whose
/// server is dead: then only the parent is resolved.
fn canonical_target(dir: &Path) -> Result<PathBuf> {
    if let Ok(path) = dir.canonicalize() {
        return Ok(path);
    }
    let absolute = std::path::absolute(dir).map_err(|e| Failure::at(dir, e))?;
    if let (Some(parent), Some(name)) = (absolute.parent(), absolute.file_name())
        && let Ok(parent) = parent.canonicalize()
    {
        return Ok(parent.join(name));
    }
    Ok(absolute)
}
