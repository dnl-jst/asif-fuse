//! `asif attach` and `asif unmount`: show an image as `DIR/disk.raw` and take it away again.

use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use crate::fs::DISK_NAME;
use crate::mounts::{MountEntry, MountIdentity};
use crate::state::{self, Session};
use crate::system::Host;
use crate::util::{Failure, Result, emit, print_error};
use crate::{mount, mounts, serve};

/// How long `unmount` waits for another command on the same directory. Longer than one that
/// stops a server can take.
const CLAIM_TIMEOUT: Duration = Duration::from_secs(15);

pub fn attach(image: &Path, dir: &Path, foreground: bool) -> Result<ExitCode> {
    let image = canonical_image(image)?;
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

/// The server has another working directory, so it needs an absolute path.
pub fn canonical_image(image: &Path) -> Result<PathBuf> {
    let absolute = std::path::absolute(image).map_err(|e| Failure::at(image, e))?;
    absolute
        .canonicalize()
        .map_err(|e| Failure::at(&absolute, e))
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

/// Make sure that `target` is a free, empty directory. Cleans up what a dead server or an
/// `asif mount` that did not finish left there.
pub fn prepare_target(target: &Path) -> Result<()> {
    let note = |what: &str| print_error(&format!("{}: {what}", target.display()));
    let attached = || {
        let reason = "an image is already attached here; run `asif unmount` first";
        Err(Failure::at(target, reason))
    };
    match state::load(target) {
        Ok(s) if s.mount.is_some() => {
            let host = Host::new();
            if mount::is_intact(&host, &s)? {
                return attached();
            }
            if let Err(last_words) = mount::take_down(&host, &s, &note)? {
                print_error(&last_words.to_string());
            }
        }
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
            let last_words = end_server(&s, &note)?;
            state::remove(&s)?;
            if let Err(last_words) = last_words {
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
            let Some(what) = what else {
                if !rustix::process::geteuid().is_root() && mount_at(&target)?.is_some() {
                    let reason = "nothing is attached here by this user; run `asif unmount` \
                                  with sudo if `asif mount` was";
                    return Err(Failure::at(&target, reason));
                }
                return Err(e);
            };
            note(&format!("no session was recorded; {what}"));
            return Ok(ExitCode::SUCCESS);
        }
        Err(e) => return Err(e),
    };
    let last_words = if session.mount.is_some() {
        mount::take_down(&Host::new(), &session, &note)?
    } else {
        let last_words = end_server(&session, &note)?;
        state::remove(&session)?;
        last_words
    };
    last_words.map(|()| ExitCode::SUCCESS)
}

/// End the server of `s` and make sure that its FUSE mount is gone. If the server no longer
/// runs, remove what it left behind and tell `note` about it. The record stays.
///
/// On failure the file system is still served. The inner result is the failure that the server
/// reported at its end.
pub fn end_server(s: &Session, note: &dyn Fn(&str)) -> Result<Result<()>> {
    if serve::is_running(s)? {
        let stopped = serve::stop(s);
        if stopped.is_err() && serve::is_running(s)? {
            return stopped.map(Ok);
        }
        // Only left if the server died instead of ending in order.
        if let Some(mount) = our_mount(&s.fuse_dir)?.filter(MountIdentity::is_dead) {
            release_mount(&mount, &s.fuse_dir)?;
        }
        return Ok(stopped);
    }
    let last_words = serve::stop(s);
    let what = match our_mount(&s.fuse_dir)? {
        Some(mount) => release_mount(&mount, &s.fuse_dir)?,
        None => "the mount was already gone",
    };
    note(&match s.pid {
        0 => format!("no server was recorded; {what}"),
        pid => format!("the server process {pid} was no longer running; {what}"),
    });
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
pub fn canonical_target(dir: &Path) -> Result<PathBuf> {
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
