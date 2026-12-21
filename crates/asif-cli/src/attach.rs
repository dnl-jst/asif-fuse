//! `asif attach` and `asif unmount`: show an image as `DIR/disk.raw` and take it away again.

use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use crate::fs::DISK_NAME;
use crate::mounts::{MountEntry, MountIdentity};
use crate::state::{self, Session};
use crate::util::{Failure, Result, emit, print_error};
use crate::{mounts, serve};

/// How long `unmount` waits for another command on the same directory. Longer than one that
/// stops a server can take.
const CLAIM_TIMEOUT: Duration = Duration::from_secs(15);

pub fn attach(image: &Path, dir: &Path, foreground: bool) -> Result<ExitCode> {
    // The server has another working directory, so it needs absolute paths.
    let absolute = std::path::absolute(image).map_err(|e| Failure::at(image, e))?;
    let image = absolute.canonicalize();
    let image = image.map_err(|e| Failure::at(&absolute, e))?;
    let target = canonical_target(dir)?;
    let claim = state::claim(&target, Duration::ZERO)?;
    prepare_target(&target)?;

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

/// Make sure that `target` is a free, empty directory. Cleans up what a dead server left there.
fn prepare_target(target: &Path) -> Result<()> {
    let note = |what: &str| print_error(&format!("{}: {what}", target.display()));
    let attached = || {
        let reason = "an image is already attached here; run `asif unmount` first";
        Err(Failure::at(target, reason))
    };
    match state::load(target) {
        Ok(s) if serve::is_running(&s)? => {
            if our_mount(target)?.is_some() {
                return attached();
            }
            // Detached from the directory, but still in use: it ends on its own.
        }
        Ok(s) => {
            if our_mount(&s.fuse_dir)?.is_some_and(|m| !m.is_dead()) {
                return attached();
            }
            if let Err(last_words) = clean_up(&s, note)? {
                print_error(&last_words.to_string());
            }
        }
        // No usable record; saving the new one replaces it.
        Err(_) => {
            if let Some(mount) = our_mount(target)? {
                if !mount.is_dead() {
                    return attached();
                }
                let what = release_mount(&mount, target)?;
                note(&format!("no session was recorded; {what}"));
            }
        }
    }
    if mount_at(target)?.is_some() {
        return Err(Failure::at(target, "is already a mount point"));
    }
    let meta = fs::metadata(target).map_err(|e| Failure::at(target, e))?;
    if !meta.is_dir() {
        return Err(Failure::at(target, "is not a directory"));
    }
    let mut entries = fs::read_dir(target).map_err(|e| Failure::at(target, e))?;
    if entries.next().is_some() {
        return Err(Failure::at(target, "is not empty"));
    }
    Ok(())
}

pub fn unmount(dir: &Path) -> Result<ExitCode> {
    let target = canonical_target(dir)?;
    let _claim = state::claim(&target, CLAIM_TIMEOUT)?;
    let note = |what: &str| {
        let _ = emit(format!("{}: {what}\n", target.display()));
    };
    let session = match state::load(&target) {
        Ok(s) => s,
        Err(e @ Failure::NoSession(_)) => {
            // The record may be lost although the image is attached.
            let what = match our_mount(&target)? {
                Some(mount) => Some(release_mount(&mount, &target)?),
                None => None,
            };
            state::remove_damaged(&target)?;
            let what = what.ok_or(e)?;
            note(&format!("no session was recorded; {what}"));
            return Ok(ExitCode::SUCCESS);
        }
        Err(e) => return Err(e),
    };
    if !serve::is_running(&session)? {
        return clean_up(&session, note)?.map(|()| ExitCode::SUCCESS);
    }
    let stopped = serve::stop(&session);
    if stopped.is_err() && serve::is_running(&session)? {
        return stopped.map(|()| ExitCode::SUCCESS);
    }
    // Only left if the server died instead of ending in order.
    if let Some(mount) = our_mount(&session.fuse_dir)?.filter(MountIdentity::is_dead) {
        release_mount(&mount, &session.fuse_dir)?;
    }
    state::remove(&session)?;
    stopped.map(|()| ExitCode::SUCCESS)
}

/// Remove what the server of `s`, which no longer runs, left behind, and tell `note` about it.
/// The inner result is the failure that the server reported at its end.
fn clean_up(s: &Session, note: impl Fn(&str)) -> Result<Result<()>> {
    let last_words = serve::stop(s);
    let what = match our_mount(&s.fuse_dir)? {
        Some(mount) => release_mount(&mount, &s.fuse_dir)?,
        None => "the mount was already gone",
    };
    note(&format!(
        "the server process {} was no longer running; {what}",
        s.pid
    ));
    state::remove(s)?;
    Ok(last_words)
}

/// Remove an asif mount without the help of its server and say what was done.
fn release_mount(mount: &MountIdentity, dir: &Path) -> Result<&'static str> {
    // Asking whether it is dead comes second, as a question without an answer would itself keep
    // the mount in use.
    match mount.unmount() {
        Ok(()) => Ok("unmounted"),
        Err(_) if mount.is_dead() => {
            mount.detach().map_err(|e| Failure::at(dir, e))?;
            Ok("detached the dead mount, which was still in use")
        }
        Err(e) => Err(Failure::at(dir, e)),
    }
}

fn mount_at(dir: &Path) -> Result<Option<MountEntry>> {
    mounts::topmost(dir).map_err(|e| Failure::Message(format!("cannot read the mount table: {e}")))
}

/// The visible mount on `dir`, if an `asif` server made it.
fn our_mount(dir: &Path) -> Result<Option<MountIdentity>> {
    let mount = MountIdentity::at(dir)
        .map_err(|e| Failure::Message(format!("cannot read the mount table: {e}")))?;
    Ok(mount.filter(|m| m.entry().is_ours()))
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
