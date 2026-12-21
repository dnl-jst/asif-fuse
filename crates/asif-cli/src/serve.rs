//! The server process behind an attached image: starting, serving and stopping it.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use asif::Image;
use rustix::event::{PollFd, PollFlags, Timespec};
use rustix::io::Errno;
use rustix::process::{Pid, PidfdFlags, Signal};
use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
use signal_hook::iterator::Signals;

use crate::fs::{DiskFs, mount_config};
use crate::mounts::{self, MountEntry, MountIdentity};
use crate::state::{Process, Session, StateDir, Status, start_time};
use crate::util::{Failure, Result, print_error};

/// The hidden command that runs the background server.
pub const COMMAND: &str = "__serve";

/// What the background server writes once the image is accessible.
const READY: &str = "ready";

/// How long [`stop`] waits for the server to end or to refuse.
const STOP_TIMEOUT: Duration = Duration::from_secs(10);

/// How long the server waits for the kernel to let go after a successful unmount. Shorter than
/// [`STOP_TIMEOUT`], so that `stop` learns the reason.
const RELEASE_TIMEOUT: Duration = Duration::from_secs(3);

const POLL_INTERVAL: Duration = Duration::from_millis(20);

// ---------------------------------------------------------------- controlling a server

/// Start a background server that shows `image` at `fuse_dir` (both absolute) and return its
/// pid once the content is accessible. On failure nothing stays behind.
///
/// Until the caller ends or waits for it, the server is its child, so the pid cannot be reused
/// before the caller has built a [`Session`] from it.
pub fn start(image: &Path, fuse_dir: &Path, writable: bool) -> Result<u32> {
    if writable {
        return Err(Failure::at(image, "writing is not supported yet"));
    }
    let cannot = |e: io::Error| Failure::Message(format!("cannot start the server: {e}"));
    let (mut reader, writer) = io::pipe().map_err(cannot)?;
    let mut child = Command::new(std::env::current_exe().map_err(cannot)?)
        .arg(COMMAND)
        .arg(image)
        .arg(fuse_dir)
        .current_dir("/")
        .stdin(Stdio::null())
        // Both end up in the pipe, so the text of a panic is reported as well.
        .stdout(writer.try_clone().map_err(cannot)?)
        .stderr(writer)
        .spawn()
        .map_err(cannot)?;
    // Ends when the server lets go of the pipe: detached and ready, or dead.
    let mut output = vec![];
    reader.read_to_end(&mut output).map_err(cannot)?;
    match startup_error(&output) {
        None => Ok(child.id()),
        Some(e) => {
            let _ = child.wait();
            Err(Failure::Message(e))
        }
    }
}

/// `None` if the output of a starting server ends with the ready line, else its error text.
fn startup_error(output: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(output);
    if text.ends_with('\n') && text.lines().last() == Some(READY) {
        return None;
    }
    let text = text.trim_end();
    if text.is_empty() {
        return Some("the server ended without a message before it was ready".into());
    }
    Some(text.strip_prefix("asif: ").unwrap_or(text).into())
}

/// Whether the server of `s` still runs.
pub fn is_running(s: &Session) -> Result<bool> {
    match open_server(s)? {
        Some(pidfd) => Ok(!has_ended(&pidfd, Duration::ZERO)?),
        None => Ok(false),
    }
}

/// Ask the server of `s` to unmount and end, and wait for that. Fails if it cannot (it then
/// keeps running), if it does not react in time, or if it reported a problem at its end. A
/// server that is gone already is only checked for such a report.
pub fn stop(s: &Session) -> Result<()> {
    stop_within(&StateDir::open_default()?, s, STOP_TIMEOUT)
}

fn stop_within(state: &StateDir, s: &Session, timeout: Duration) -> Result<()> {
    // One request at a time, so the next answer is the answer to ours.
    let Some(_claim) = state.claim_process(s.process(), timeout)? else {
        let reason = "another request to stop the server is still waiting for its answer";
        return Err(Failure::at(&s.target, reason));
    };
    if let Some(pidfd) = open_server(s)? {
        let refusals = |status| match status {
            Some(Status::Busy { request, reason }) => (request, reason),
            _ => (0, String::new()),
        };
        let (known, _) = refusals(state.status(s.process())?);
        match rustix::process::pidfd_send_signal(&pidfd, Signal::TERM) {
            Ok(()) | Err(Errno::SRCH) => {}
            Err(e) => {
                let e = io::Error::from(e);
                let reason = format!("cannot signal the server process {}: {e}", s.pid);
                return Err(Failure::at(&s.target, reason));
            }
        }
        let deadline = Instant::now() + timeout;
        while !has_ended(&pidfd, POLL_INTERVAL)? {
            let (request, reason) = refusals(state.status(s.process())?);
            if request > known {
                return Err(Failure::at(&s.target, reason));
            }
            if Instant::now() >= deadline {
                let reason = format!(
                    "the server process {} did not react within {timeout:?}; it is still running",
                    s.pid
                );
                return Err(Failure::at(&s.target, reason));
            }
        }
    }
    match state.status(s.process())? {
        Some(Status::Failed(reason)) => Err(Failure::at(&s.target, reason)),
        _ => Ok(()),
    }
}

/// A handle on the server process of `s`, or `None` if it is gone. The handle keeps naming the
/// same process, whatever happens to the pid afterwards.
fn open_server(s: &Session) -> Result<Option<OwnedFd>> {
    let Some(pid) = i32::try_from(s.pid).ok().and_then(Pid::from_raw) else {
        return Ok(None);
    };
    let pidfd = match rustix::process::pidfd_open(pid, PidfdFlags::empty()) {
        Ok(fd) => fd,
        Err(Errno::SRCH) => return Ok(None),
        Err(e) => {
            let e = io::Error::from(e);
            let reason = format!("cannot access the server process {pid}: {e}");
            return Err(Failure::at(&s.target, reason));
        }
    };
    // Compare after opening: if the time matches now, the handle is the right process.
    Ok(start_time(s.pid)
        .is_ok_and(|t| t == s.start_time)
        .then_some(pidfd))
}

/// Wait up to `timeout` for the process to end; a zombie counts as ended.
fn has_ended(pidfd: &OwnedFd, timeout: Duration) -> Result<bool> {
    let timeout = Timespec::try_from(timeout).ok();
    match rustix::event::poll(&mut [PollFd::new(pidfd, PollFlags::IN)], timeout.as_ref()) {
        Ok(n) => Ok(n > 0),
        Err(Errno::INTR) => Ok(false),
        Err(e) => {
            let e = io::Error::from(e);
            Err(Failure::Message(format!("cannot wait for a process: {e}")))
        }
    }
}

// ---------------------------------------------------------------- being the server

/// Entry point of the background process: detach, serve, tell [`start`] about it.
pub fn run_background(image: &Path, dir: &Path) -> Result<ExitCode> {
    let cannot = |e: io::Error| Failure::Message(format!("cannot detach the server: {e}"));
    close_inherited_descriptors().map_err(cannot)?;
    rustix::process::setsid().map_err(|e| cannot(e.into()))?;
    // Opened early, as nothing may fail once the image is reported as ready.
    let null = OpenOptions::new().read(true).write(true).open("/dev/null");
    let null = null.map_err(cannot)?;

    let server = Server::launch(image, dir)?;
    let mut out = io::stdout().lock();
    // Fails if whoever started us is gone; then nobody knows about the mount.
    if let Err(e) = writeln!(out, "{READY}").and_then(|()| detach_stdio(&null)) {
        server.abandon();
        return Err(cannot(e));
    }
    drop((out, null));
    server.run(|_| {})
}

/// Serve in the calling process until interrupted or unmounted. `ready` runs once the content is
/// accessible; if it fails, the image is unmounted again.
pub fn run_foreground(
    image: &Path,
    dir: &Path,
    ready: impl FnOnce() -> Result<()>,
) -> Result<ExitCode> {
    let server = Server::launch(image, dir)?;
    if let Err(e) = ready() {
        server.abandon();
        return Err(e);
    }
    server.run(|refusal| print_error(&refusal.to_string()))
}

/// Close everything except the standard streams, for example what a shell had open. Must run
/// before the process opens anything itself.
fn close_inherited_descriptors() -> io::Result<()> {
    let open: Vec<i32> = std::fs::read_dir("/proc/self/fd")?
        .filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok())
        .filter(|&fd| fd > 2)
        .collect();
    for fd in open {
        // The directory listing itself is in the list and closed by now.
        let _ = nix::unistd::close(fd);
    }
    Ok(())
}

fn detach_stdio(null: &File) -> io::Result<()> {
    rustix::stdio::dup2_stdin(null)?;
    rustix::stdio::dup2_stdout(null)?;
    rustix::stdio::dup2_stderr(null)?;
    Ok(())
}

enum Event {
    /// Somebody wants the server to end.
    StopRequested,
    /// The kernel has released the file system.
    Released(io::Result<()>),
}

/// A mounted image and what is needed to end it in order.
struct Server {
    events: Receiver<Event>,
    dir: PathBuf,
    /// To never touch somebody else's mount.
    mount: MountIdentity,
    state: StateDir,
    process: Process,
}

impl Server {
    fn launch(image: &Path, dir: &Path) -> Result<Self> {
        let state = StateDir::open_default()?;
        let process = Process::current()
            .map_err(|e| Failure::Message(format!("cannot identify this process: {e}")))?;
        let content = Image::open(image).map_err(|e| Failure::at(image, e))?;
        // Before mounting: from then on a signal must never just kill the process.
        let mut signals = Signals::new([SIGTERM, SIGINT, SIGHUP])
            .map_err(|e| Failure::Message(format!("cannot install signal handlers: {e}")))?;
        let fs = DiskFs::new(
            Arc::new(content),
            false,
            rustix::process::getuid().as_raw(),
            rustix::process::getgid().as_raw(),
        );
        let (tx, events) = mpsc::channel();
        let on_signal = tx.clone();
        std::thread::spawn(move || {
            for _ in signals.forever() {
                if on_signal.send(Event::StopRequested).is_err() {
                    break;
                }
            }
        });
        Self::mount(fs, dir, state, process, (tx, events))
    }

    /// Mount `fs` and watch its session. When the session ends, for whatever reason, [`run`]
    /// returns and the process exits: a process that kept the connection open without serving it
    /// would block everybody who touches the directory.
    ///
    /// [`run`]: Self::run
    fn mount(
        fs: impl fuser::Filesystem,
        dir: &Path,
        state: StateDir,
        process: Process,
        (tx, events): (Sender<Event>, Receiver<Event>),
    ) -> Result<Self> {
        let topmost = || {
            mounts::topmost(dir)
                .map_err(|e| Failure::Message(format!("cannot read the mount table: {e}")))
        };
        let before = topmost()?;
        let session = fuser::Session::new(fs, dir, &mount_config())
            .and_then(fuser::Session::spawn)
            .map_err(|e| {
                let reason = format!("cannot mount through FUSE: {}", e.to_string().trim());
                Failure::at(dir, reason)
            })?;
        // Everything later relies on finding the mount under this path. If this fails, dropping
        // the session unmounts it where it really is.
        let Some(entry) = topmost()?.filter(|m| m.is_ours() && Some(m) != before.as_ref()) else {
            let reason = "the mount did not appear at this directory; is it a canonical path?";
            return Err(Failure::at(dir, reason));
        };
        let mount = MountIdentity::of(&entry);
        std::thread::spawn(move || tx.send(Event::Released(session.join())));
        Ok(Server {
            events,
            dir: dir.into(),
            mount,
            state,
            process,
        })
    }

    /// Serve until the file system is released, by request or from outside. Requests that cannot
    /// be followed are recorded for [`stop`] and passed to `refused`.
    fn run(self, refused: impl Fn(&Failure)) -> Result<ExitCode> {
        let mut request = 0;
        let result = loop {
            match self.events.recv() {
                Ok(Event::Released(result)) => break result,
                Ok(Event::StopRequested) => {}
                Err(e) => break Err(io::Error::other(e)),
            }
            request += 1;
            let reason = match self.unmount() {
                Err(reason) => reason,
                Ok(()) => match self.wait_released() {
                    Some(result) => break result,
                    None => "unmounted, but still in use elsewhere (another mount of it or \
                             another mount namespace); the server ends with its last user"
                        .into(),
                },
            };
            refused(&Failure::at(&self.dir, &reason));
            // Without the record, `stop` reports a timeout. Nothing better can be done here.
            let _ = self
                .state
                .save_status(self.process, &Status::Busy { request, reason });
        };
        // An aborted connection ends the session, but leaves a dead mount.
        if self.mount.is_left_over_at(&self.dir) {
            let _ = mounts::detach(&self.dir);
        }
        match result {
            Ok(()) => {
                self.state.remove_of_process(self.process)?;
                Ok(ExitCode::SUCCESS)
            }
            Err(e) => {
                let reason = format!("the server ended with an error: {e}");
                // Kept together with the session until `asif unmount` has reported it.
                self.state
                    .save_status(self.process, &Status::Failed(reason.clone()))?;
                Err(Failure::at(&self.dir, reason))
            }
        }
    }

    /// Unmount if nothing uses the file system. The error is a reason for the user.
    fn unmount(&self) -> std::result::Result<(), String> {
        let mounted = mounts::at(&self.dir).map_err(|e| format!("cannot unmount: {e}"))?;
        let ours = |m: &MountEntry| self.mount.matches_live(m);
        if mounted.last().is_some_and(ours) {
            mounts::unmount(&self.dir)
        } else if mounted.iter().any(ours) {
            Err("another file system is mounted on top; unmount that first".into())
        } else {
            Err(
                "still in use, although already detached from the directory; the server ends \
                 with its last user"
                    .into(),
            )
        }
    }

    fn wait_released(&self) -> Option<io::Result<()>> {
        let deadline = Instant::now() + RELEASE_TIMEOUT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.events.recv_timeout(left) {
                Ok(Event::Released(result)) => return Some(result),
                Ok(Event::StopRequested) => {}
                Err(_) => return None,
            }
        }
    }

    /// Give up right after mounting, when nobody has learned about the mount yet.
    fn abandon(self) {
        let ours = |m: MountEntry| self.mount.matches_live(&m);
        if mounts::topmost(&self.dir).is_ok_and(|top| top.is_some_and(ours)) {
            let _ = mounts::detach(&self.dir);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::THREADS;
    use crate::testing::{AbortOnDrop, fuse_available};
    use fuser::{INodeNo, ReplyEntry, Request};
    use std::ffi::OsStr;
    use std::process::Child;
    use std::time::Instant;

    struct Reap(Child);
    impl Drop for Reap {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// A process that prints a line once it is set up as `script` demands.
    fn process(script: &str) -> (Reap, Session) {
        let mut child = Reap(
            Command::new("sh")
                .args(["-c", script])
                .stdout(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let mut line = [0u8; 1];
        child
            .0
            .stdout
            .take()
            .unwrap()
            .read_exact(&mut line)
            .unwrap();
        let pid = child.0.id();
        let s = Session::new(pid, Path::new("/image"), Path::new("/target"), false).unwrap();
        (child, s)
    }

    fn state() -> (tempfile::TempDir, StateDir) {
        let d = tempfile::tempdir().unwrap();
        let s = StateDir::open(&d.path().join("state")).unwrap();
        (d, s)
    }

    const IGNORES_TERM: &str = "trap '' TERM; echo; while :; do sleep 0.05; done";
    const SOON: Duration = Duration::from_millis(300);

    #[test]
    fn stop_reports_a_server_that_does_not_react() {
        let (_d, state) = state();
        let (mut child, s) = process(IGNORES_TERM);
        let begin = Instant::now();
        let e = stop_within(&state, &s, SOON).unwrap_err().to_string();
        assert!(e.contains("did not react"), "{e}");
        assert!(e.contains(&s.pid.to_string()), "{e}");
        assert!(begin.elapsed() >= SOON && begin.elapsed() < Duration::from_secs(5));
        assert!(child.0.try_wait().unwrap().is_none());
    }

    #[test]
    fn stop_waits_for_the_end_of_the_process() {
        let (_d, state) = state();
        let (_child, s) = process("echo; exec sleep 600");
        assert!(is_running(&s).unwrap());
        stop_within(&state, &s, Duration::from_secs(20)).unwrap();
        // Not reaped yet: a zombie does not count as running.
        assert!(!is_running(&s).unwrap());
        stop_within(&state, &s, SOON).unwrap();
    }

    #[test]
    fn stop_ignores_an_old_refusal_and_reports_a_new_one() {
        let (_d, state) = state();
        let (_child, s) = process(IGNORES_TERM);
        let busy = |request| Status::Busy {
            request,
            reason: format!("reason {request}"),
        };
        state.save_status(s.process(), &busy(1)).unwrap();
        let e = stop_within(&state, &s, SOON).unwrap_err().to_string();
        assert!(e.contains("did not react"), "{e}");
        std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(SOON);
                state.save_status(s.process(), &busy(2)).unwrap();
            });
            let e = stop_within(&state, &s, Duration::from_secs(20)).unwrap_err();
            assert!(e.to_string().contains("reason 2"), "{e}");
        });
    }

    #[test]
    fn simultaneous_stops_do_not_share_an_answer() {
        let (d, state) = state();
        let (_child, s) = process(IGNORES_TERM);
        let busy = |request| Status::Busy {
            request,
            reason: format!("reason {request}"),
        };
        let stop = || {
            let state = StateDir::open(&d.path().join("state")).unwrap();
            let e = stop_within(&state, &s, Duration::from_secs(20)).unwrap_err();
            e.to_string()
        };
        std::thread::scope(|scope| {
            let first = scope.spawn(stop);
            std::thread::sleep(SOON);
            let second = scope.spawn(stop);
            std::thread::sleep(SOON);
            state.save_status(s.process(), &busy(1)).unwrap();
            let first = first.join().unwrap();
            assert!(first.contains("reason 1"), "{first}");
            std::thread::sleep(SOON);
            state.save_status(s.process(), &busy(2)).unwrap();
            let second = second.join().unwrap();
            assert!(second.contains("reason 2"), "{second}");
        });
    }

    #[test]
    fn stop_reports_the_final_failure_of_a_server() {
        let (_d, state) = state();
        let (_child, s) = process("echo; exec sleep 600");
        let failed = Status::Failed("final save failed".into());
        state.save_status(s.process(), &failed).unwrap();
        for _ in 0..2 {
            // While it still runs, and again when it is gone already.
            let e = stop_within(&state, &s, Duration::from_secs(20)).unwrap_err();
            assert!(e.to_string().contains("final save failed"), "{e}");
        }
    }

    #[test]
    fn another_process_with_the_same_pid_is_not_the_server() {
        let (_d, state) = state();
        let (mut child, mut s) = process("echo; exec sleep 600");
        s.start_time += 1;
        assert!(!is_running(&s).unwrap());
        stop_within(&state, &s, SOON).unwrap();
        std::thread::sleep(Duration::from_millis(50));
        assert!(child.0.try_wait().unwrap().is_none(), "it was signalled");
    }

    #[test]
    fn impossible_pids_are_not_running() {
        let (_child, mut s) = process("echo; exec sleep 600");
        for pid in [0, u32::MAX, i32::MAX as u32] {
            s.pid = pid;
            assert!(!is_running(&s).unwrap(), "{pid}");
        }
    }

    /// Every lookup ends the worker thread that handles it.
    struct Fragile;
    impl fuser::Filesystem for Fragile {
        fn lookup(&self, _: &Request, _: INodeNo, _: &OsStr, _: ReplyEntry) {
            std::panic::resume_unwind(Box::new("deliberate"));
        }
    }

    #[test]
    fn server_ends_when_all_its_workers_are_gone() {
        if !fuse_available() {
            return;
        }
        let (_d, state) = state();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().canonicalize().unwrap();
        let me = Process::current().unwrap();
        let server = Server::mount(Fragile, &path, state, me, mpsc::channel()).unwrap();
        let guard = AbortOnDrop::new(&path);

        // Without a server that ends, one of these would wait forever.
        let user = {
            let path = path.join("x");
            std::thread::spawn(move || {
                for _ in 0..2 * THREADS {
                    assert!(std::fs::metadata(&path).is_err());
                }
            })
        };
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || tx.send(server.run(|_| {})));
        let result = rx.recv_timeout(Duration::from_secs(20));
        let mounted = mounts::topmost(&path).unwrap();
        drop(guard);
        let e = result.expect("the server hangs").unwrap_err();
        assert!(e.to_string().contains("ended with an error"), "{e}");
        assert_eq!(mounted, None);
        user.join().unwrap();
    }

    #[test]
    fn writing_is_not_offered_yet() {
        let e = start(Path::new("/a"), Path::new("/b"), true).unwrap_err();
        assert!(
            e.to_string().contains("writing is not supported yet"),
            "{e}"
        );
    }

    #[test]
    fn startup_output_is_success_only_if_it_ends_with_the_ready_line() {
        assert_eq!(startup_error(b"ready\n"), None);
        assert_eq!(startup_error(b"asif: /a: broken\n").unwrap(), "/a: broken");
        assert_eq!(startup_error(b"asif: ready\n").unwrap(), "ready");
        let e = startup_error(b"").unwrap();
        assert!(e.contains("ended without a message"), "{e}");
        assert!(startup_error(b"ready").is_some());
    }
}
