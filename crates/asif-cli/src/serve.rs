//! The server process behind an attached image: starting, serving and stopping it.

use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use asif::encrypted::Keys;
use asif::{AnyStorage, Storage};
use rustix::event::{PollFd, PollFlags, Timespec};
use rustix::io::Errno;
use rustix::process::{DumpableBehavior, Pid, PidfdFlags, Resource, Rlimit, Signal};
use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
use signal_hook::iterator::Signals;
use zeroize::Zeroizing;

use crate::attach::open_failure;
use crate::fs::{Access, Disk, DiskFs, Unsaved, mount_config};
use crate::mounts::MountIdentity;
use crate::state::{Process, Session, StateDir, Status, start_time};
use crate::util::{Failure, Result, print_error};

/// The hidden command that runs the background server.
pub const COMMAND: &str = "__serve";

/// The option that allows writing, for users and for the background server.
pub const WRITE_FLAG: &str = "experimental-write";

/// The option for a background server whose image holds a file system that is mounted for
/// writing, see [`Access::FileSystem`].
pub const FILE_SYSTEM_FLAG: &str = "file-system";

/// The option for a background server that reads the keys of an encrypted image from its
/// standard input: exactly [`KEY_LEN`] bytes, as [`Keys::to_bytes`] gives them.
pub const KEYS_FLAG: &str = "keys-on-stdin";

/// How many bytes of keys follow [`KEYS_FLAG`].
const KEY_LEN: usize = 52;

/// What the background server writes once the image is accessible.
const READY: &str = "ready";

/// How long [`stop`] waits for the server to end or to answer. One that answers that it is
/// saving changes gets all the time it needs.
pub const STOP_TIMEOUT: Duration = Duration::from_secs(10);

/// After this time [`stop`] tells the user why it is still waiting.
pub const LONG_SAVE: Duration = Duration::from_secs(3);

/// How often changes are saved that nobody has asked to save.
const SAVE_INTERVAL: Duration = Duration::from_secs(5);

/// How long the server waits for the kernel to let go after a successful unmount. Shorter than
/// [`STOP_TIMEOUT`], so that `stop` learns the reason.
const RELEASE_TIMEOUT: Duration = Duration::from_secs(3);

const POLL_INTERVAL: Duration = Duration::from_millis(20);

// ---------------------------------------------------------------- controlling a server

/// Start a background server that shows `image` at `fuse_dir` (both absolute) and return its
/// pid once the content is accessible. On failure nothing stays behind.
///
/// The `keys` of an encrypted image go through a pipe on the server's standard input, never
/// through its arguments or environment.
///
/// Until the caller ends or waits for it, the server is its child, so the pid cannot be reused
/// before the caller has built a [`Session`] from it.
pub fn start(image: &Path, fuse_dir: &Path, access: Access, keys: Option<&Keys>) -> Result<u32> {
    let cannot = |e: io::Error| Failure::Message(format!("cannot start the server: {e}"));
    let (mut reader, writer) = io::pipe().map_err(cannot)?;
    let mut child = Command::new(std::env::current_exe().map_err(cannot)?)
        .arg(COMMAND)
        .args(access.is_writable().then(|| format!("--{WRITE_FLAG}")))
        .args((access == Access::FileSystem).then(|| format!("--{FILE_SYSTEM_FLAG}")))
        .args(keys.is_some().then(|| format!("--{KEYS_FLAG}")))
        .arg(image)
        .arg(fuse_dir)
        .current_dir("/")
        .stdin(if keys.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        // Both end up in the pipe, so the text of a panic is reported as well.
        .stdout(writer.try_clone().map_err(cannot)?)
        .stderr(writer)
        .spawn()
        .map_err(cannot)?;
    if let (Some(keys), Some(mut stdin)) = (keys, child.stdin.take()) {
        // Fits into the pipe, so this does not wait for the server. If the server has died
        // already, its output says why; the pipe closes when `stdin` is dropped.
        let _ = stdin.write_all(&keys.to_bytes()[..]);
    }
    // Ends when the server lets go of the pipe: detached and ready, or dead.
    let mut output = vec![];
    reader.read_to_end(&mut output).map_err(cannot)?;
    match startup_error(&output) {
        None => {
            // What comes before the ready line are warnings.
            let text = String::from_utf8_lossy(&output);
            for line in text.lines().filter(|&line| line != READY) {
                print_error(line.strip_prefix("asif: ").unwrap_or(line));
            }
            Ok(child.id())
        }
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
/// keeps running), if it does not react in time, or if it reported a problem at its end. As long
/// as the server is saving changes there is no time limit, only a message to the user.
///
/// A server that is gone already is only checked for such a report. If it served the image for
/// writing and did not end in order, that is a failure as well.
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
        let answer = |status: Option<Status>| match status {
            Some(status) => {
                let (request, reason) = status.answer();
                (request, reason.map(String::from))
            }
            None => (0, None),
        };
        let (known, _) = answer(state.status(s.process())?);
        match rustix::process::pidfd_send_signal(&pidfd, Signal::TERM) {
            Ok(()) | Err(Errno::SRCH) => {}
            Err(e) => {
                let e = io::Error::from(e);
                let reason = format!("cannot signal the server process {}: {e}", s.pid);
                return Err(Failure::at(&s.target, reason));
            }
        }
        let begin = Instant::now();
        let (mut saving, mut explained) = (false, false);
        while !has_ended(&pidfd, POLL_INTERVAL)? {
            match answer(state.status(s.process())?) {
                (request, Some(reason)) if request > known => {
                    return Err(Failure::at(&s.target, reason));
                }
                (request, None) => saving |= request > known,
                _ => {}
            }
            if saving {
                if !explained && begin.elapsed() >= LONG_SAVE {
                    print_error(&still_saving(&s.image));
                    explained = true;
                }
            } else if begin.elapsed() >= timeout {
                let reason = format!(
                    "the server process {} did not react within {timeout:?}; it is still running",
                    s.pid
                );
                return Err(Failure::at(&s.target, reason));
            }
        }
    }
    let status = state.status(s.process())?;
    if let Some(reason) = status.as_ref().and_then(Status::last_words) {
        return Err(Failure::at(&s.target, reason));
    }
    if s.mount.is_some() && s.is_loss(status.as_ref()) {
        return Err(Failure::at(&s.target, s.died()));
    }
    // A server removes its own record at the end, but not that of an `asif mount`.
    if s.writable && s.mount.is_none() {
        match state.load(&s.target) {
            Ok(found) if found.process() == s.process() => {
                return Err(Failure::at(&s.target, s.died()));
            }
            Ok(_) | Err(Failure::NoSession(_)) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// The server that serves `target` for writing without being recorded, if exactly one process
/// looks like it. Only from its command line, so a mistake must not do any harm.
pub fn find_unrecorded(target: &Path) -> Option<Session> {
    let me = rustix::process::geteuid().as_raw();
    let mut found = vec![];
    for entry in std::fs::read_dir("/proc").ok()?.flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(|s| s.parse().ok()) else {
            continue;
        };
        let command = std::fs::read(entry.path().join("cmdline")).unwrap_or_default();
        match served_image(&command, target) {
            Some(image) if entry.metadata().is_ok_and(|m| m.uid() == me) => {
                found.push((pid, image));
            }
            _ => {}
        }
    }
    let [(pid, Some(image))] = &found[..] else {
        return None;
    };
    Session::new(*pid, image, target, true).ok()
}

/// The image if `command` (arguments that end with NUL) is a server for `target`; an inner
/// `None` if it may be one.
fn served_image(command: &[u8], target: &Path) -> Option<Option<PathBuf>> {
    let mut args = command.split(|&b| b == 0).skip(1);
    let background = match args.next()? {
        command if command == COMMAND.as_bytes() => true,
        b"attach" => false,
        _ => return None,
    };
    let (options, paths): (Vec<_>, Vec<_>) = args
        .filter(|a| !a.is_empty())
        .partition(|a| a.starts_with(b"-"));
    if !background && !options.contains(&&b"--foreground"[..]) {
        return None;
    }
    let [image, dir] = paths[..] else {
        return (!background).then_some(None);
    };
    let (image, dir) = (OsStr::from_bytes(image), Path::new(OsStr::from_bytes(dir)));
    if dir == target {
        return Some(Some(image.into()));
    }
    // What the user has typed can name the directory in many ways.
    let differs = background
        || dir
            .file_name()
            .is_some_and(|n| Some(n) != target.file_name());
    (!differs).then_some(None)
}

/// What a server that has ended has left for the user.
pub fn last_words(s: &Session) -> Result<Option<String>> {
    let status = StateDir::open_default()?.status(s.process())?;
    Ok(status.and_then(|status| status.last_words()))
}

/// What the user learns while the server of `subject` does not say anything.
pub fn still_waiting(subject: &Path) -> String {
    format!("{}: waiting for the server to answer", subject.display())
}

/// What the user learns while the changes to `subject` take long to save.
pub fn still_saving(subject: &Path) -> String {
    format!(
        "{}: still saving the last changes, which can take a while on a slow disk; the server \
         goes on even if you interrupt this command",
        subject.display()
    )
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

/// Entry point of the background process: detach, serve, tell [`start`] about it. With
/// `keys_on_stdin`, the keys of the encrypted image come first on standard input.
pub fn run_background(
    image: &Path,
    dir: &Path,
    access: Access,
    keys_on_stdin: bool,
) -> Result<ExitCode> {
    // Before anything else, so that nothing can fail with the keys still in the pipe.
    let keys = if keys_on_stdin {
        Some(receive_keys()?)
    } else {
        None
    };
    let cannot = |e: io::Error| Failure::Message(format!("cannot detach the server: {e}"));
    close_inherited_descriptors().map_err(cannot)?;
    rustix::process::setsid().map_err(|e| cannot(e.into()))?;
    // Opened early, as nothing may fail once the image is reported as ready.
    let null = OpenOptions::new().read(true).write(true).open("/dev/null");
    let null = null.map_err(cannot)?;

    if access == Access::FileSystem {
        // When memory is short, the kernel writes back changed files. If we then waited for
        // memory in the middle of a request, it could decide to write to our own file system
        // first and wait for us. It also must not slow us down for the changes that are waiting
        // for us. All threads inherit this. Needs CAP_SYS_RESOURCE, which real root has;
        // without it everything works as long as memory is not short.
        if let Err(e) = rustix::process::configure_io_flusher_behavior(true) {
            print_error(&format!(
                "{}: warning: writing may hang when memory is short, as PR_SET_IO_FLUSHER failed: \
                 {}",
                image.display(),
                io::Error::from(e)
            ));
        }
    }
    let server = Server::launch(image, dir, access, keys)?;
    let mut out = io::stdout().lock();
    // Fails if whoever started us is gone; then nobody knows about the mount.
    if let Err(e) = writeln!(out, "{READY}").and_then(|()| detach_stdio(&null)) {
        server.abandon();
        return Err(cannot(e));
    }
    drop((out, null));
    serve(server, |_| {})
}

/// Serve in the calling process until interrupted or unmounted. `ready` runs once the content is
/// accessible; if it fails, the image is unmounted again.
///
/// The `keys` of an encrypted image stay in this process, which then never dumps core.
pub fn run_foreground(
    image: &Path,
    dir: &Path,
    access: Access,
    keys: Option<Keys>,
    ready: impl FnOnce() -> Result<()>,
) -> Result<ExitCode> {
    if keys.is_some() {
        forbid_core_dumps()?;
    }
    let server = Server::launch(image, dir, access, keys)?;
    if let Err(e) = ready() {
        server.abandon();
        return Err(e);
    }
    serve(server, |message| print_error(&message.to_string()))
}

/// Run `server` beside the main thread, which stays idle. The kernel gives signals to the main
/// thread if it does not block them. While that waits for a slow disk, it could not even note
/// that there is a request to stop, and no other thread would.
fn serve(server: Server, tell: impl Fn(&Failure) + Send) -> Result<ExitCode> {
    let ended = std::thread::scope(|scope| scope.spawn(|| server.run(tell)).join());
    ended.unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

/// Read the keys that [`start`] sends, then let go of the pipe: standard input becomes
/// `/dev/null`. From now on the process never dumps core.
fn receive_keys() -> Result<Keys> {
    let cannot = |e: io::Error| Failure::Message(format!("cannot receive the keys: {e}"));
    forbid_core_dumps()?;
    let mut bytes = Zeroizing::new([0u8; KEY_LEN]);
    let mut done = 0;
    while done < KEY_LEN {
        let n = rustix::io::retry_on_intr(|| rustix::io::read(io::stdin(), &mut bytes[done..]))
            .map_err(|e| cannot(e.into()))?;
        if n == 0 {
            return Err(Failure::Message(
                "cannot receive the keys: they ended early".into(),
            ));
        }
        done += n;
    }
    let null = File::open("/dev/null").map_err(cannot)?;
    rustix::stdio::dup2_stdin(&null).map_err(|e| cannot(e.into()))?;
    Ok(Keys::from_bytes(&bytes))
}

/// Make sure that no core dump can write the keys to disk: the soft and the hard limit of its
/// size are 0, so they cannot be raised again. The process also stops being dumpable: a core
/// handler that the kernel feeds through a pipe (systemd-coredump, apport) ignores the size
/// limit, but gets nothing from such a process. Other processes of the same user can no longer
/// read its memory or attach to it with ptrace either, and the kernel gives the files in its
/// `/proc` directory to root (the directory itself stays with the user, which
/// [`find_unrecorded`] relies on).
pub fn forbid_core_dumps() -> Result<()> {
    let cannot = |e: Errno| {
        let e = io::Error::from(e);
        Failure::Message(format!("cannot switch off core dumps: {e}"))
    };
    let none = Rlimit {
        current: Some(0),
        maximum: Some(0),
    };
    rustix::process::setrlimit(Resource::Core, none).map_err(cannot)?;
    rustix::process::set_dumpable_behavior(DumpableBehavior::NotDumpable).map_err(cannot)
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
    /// Somebody wants the server to end. Requests are counted from 1.
    StopRequested(u64),
    /// The FUSE threads have ended.
    SessionEnded,
}

/// Reports the end of the FUSE session when dropped. The file system owns it, so it is dropped
/// with the last thread that could answer requests, however that thread ended.
struct SessionEnd(Sender<Event>);

impl Drop for SessionEnd {
    fn drop(&mut self) {
        let _ = self.0.send(Event::SessionEnded);
    }
}

/// A mounted image and what is needed to end it in order.
struct Server<S: Storage = AnyStorage> {
    disk: Arc<Disk<S>>,
    events: Receiver<Event>,
    dir: PathBuf,
    /// To never touch somebody else's mount.
    mount: MountIdentity,
    state: StateDir,
    process: Process,
    save_interval: Duration,
    /// The last request to stop.
    request: u64,
    /// Why the changes are not saved, since the last attempt.
    trouble: Option<Unsaved>,
    ending: Ending,
}

/// Whether the server has said its last words. Holding the lock keeps others from doing so.
type Ending = Arc<Mutex<bool>>;

impl Server {
    /// Open and mount `image`; an encrypted one with `keys`, which are dropped if it is plain.
    fn launch(image: &Path, dir: &Path, access: Access, mut keys: Option<Keys>) -> Result<Self> {
        let state = StateDir::open_default()?;
        let process = Process::current()
            .map_err(|e| Failure::Message(format!("cannot identify this process: {e}")))?;
        // Without keys, `open_failure` says that the image is encrypted.
        let content = asif::open_image(image, access.is_writable(), &mut |_| {
            keys.take().ok_or(asif::Error::Encrypted)
        });
        drop(keys);
        let content = content.map_err(|e| open_failure(image, e))?;
        // Before mounting: from then on a signal must never just kill the process.
        let mut signals = Signals::new([SIGTERM, SIGINT, SIGHUP])
            .map_err(|e| Failure::Message(format!("cannot install signal handlers: {e}")))?;
        let (tx, events) = mpsc::channel();
        let on_signal = tx.clone();
        let ending = Ending::default();
        // The server itself may be busy with saving. Whoever asks shall know that it is alive.
        let acknowledge = if access.is_writable() {
            Some((StateDir::open_default()?, Arc::clone(&ending)))
        } else {
            None
        };
        let name = image.display().to_string();
        std::thread::spawn(move || {
            for (request, _) in (1..).zip(signals.forever()) {
                if let Some((state, ending)) = &acknowledge {
                    let ending = ending.lock().unwrap_or_else(PoisonError::into_inner);
                    let image = name.clone();
                    if !*ending {
                        let _ = state.save_status(process, &Status::Saving { request, image });
                    }
                }
                if on_signal.send(Event::StopRequested(request)).is_err() {
                    break;
                }
            }
        });
        let disk = Arc::new(Disk::new(content, image.into(), access));
        let fs = DiskFs::new(
            Arc::clone(&disk),
            rustix::process::getuid().as_raw(),
            rustix::process::getgid().as_raw(),
        );
        let fs = fs.with_companion(SessionEnd(tx));
        let server = Self::mount(disk, fs, dir, state, process, events)?;
        Ok(Server { ending, ..server })
    }
}

impl<S: Storage> Server<S> {
    /// Mount `fs`, which shows `disk` and must own a [`SessionEnd`] that sends to `events`. When
    /// the session ends, for whatever reason, [`run`] saves the last changes and returns, and the
    /// process exits: a process that kept the connection open without serving it would block
    /// everybody who touches the directory.
    ///
    /// [`run`]: Self::run
    fn mount(
        disk: Arc<Disk<S>>,
        fs: impl fuser::Filesystem,
        dir: &Path,
        state: StateDir,
        process: Process,
        events: Receiver<Event>,
    ) -> Result<Self> {
        let visible = || {
            MountIdentity::at(dir)
                .map_err(|e| Failure::Message(format!("cannot read the mount table: {e}")))
        };
        let before = visible()?;
        let (session, connection) = fuser::Session::new(fs, dir, &mount_config(disk.is_writable()))
            .and_then(|session| {
                let connection = session.as_fd().try_clone_to_owned()?;
                Ok((session.spawn()?, connection))
            })
            .map_err(|e| {
                let reason = format!("cannot mount through FUSE: {}", e.to_string().trim());
                Failure::at(dir, reason)
            })?;
        // Everything later relies on finding the mount under this path. If this fails, dropping
        // the session unmounts it where it really is.
        let is_new = |m: &MountIdentity| {
            m.entry().is_ours() && Some(m.entry()) != before.as_ref().map(MountIdentity::entry)
        };
        let Some(mount) = visible()?.filter(is_new) else {
            let reason = "the mount did not appear at this directory; is it a canonical path?";
            return Err(Failure::at(dir, reason));
        };
        let mount = mount.with_connection(connection);
        // Never drop or join it: fuser would then unmount by path, whatever is mounted there.
        std::mem::forget(session);
        Ok(Server {
            disk,
            events,
            dir: dir.into(),
            mount,
            state,
            process,
            save_interval: SAVE_INTERVAL,
            request: 0,
            trouble: None,
            ending: Ending::default(),
        })
    }

    /// Serve until the file system is released, by request or from outside, and all changes are
    /// saved. Requests that cannot be followed and failures to save are recorded for [`stop`] and
    /// passed to `tell`.
    fn run(mut self, tell: impl Fn(&Failure)) -> Result<ExitCode> {
        let mut next_save = Instant::now() + self.save_interval;
        loop {
            let event = if self.disk.is_writable() {
                let left = next_save.saturating_duration_since(Instant::now());
                self.events.recv_timeout(left)
            } else {
                self.events.recv().map_err(RecvTimeoutError::from)
            };
            match event {
                Ok(Event::StopRequested(request)) => {
                    self.request = request;
                    self.acknowledge();
                    match self.release() {
                        Ok(()) => break,
                        Err(reason) => self.refuse(reason, &tell),
                    }
                }
                Ok(Event::SessionEnded) | Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => self.save_unasked(&tell),
            }
            next_save = Instant::now() + self.save_interval;
        }
        // Normally the kernel ends the session. If it did not, the FUSE threads are broken.
        let failed = self.mount.is_connected();
        // Still there if the connection was aborted or the threads are broken.
        if self.mount.is_visible() {
            let _ = self.mount.detach();
        }
        // Only now nothing can change any more.
        let saved = self.save_finally(&tell);

        let broken = "the server ended with an error: no thread is left to answer requests";
        let reasons = [failed.then(|| broken.into()), saved.err()];
        let reasons: Vec<String> = reasons.into_iter().flatten().collect();
        *self.ending.lock().unwrap_or_else(PoisonError::into_inner) = true;
        if reasons.is_empty() {
            if self.disk.access() == Access::FileSystem {
                self.state.save_status(self.process, &Status::Ended)?;
            } else {
                self.state.remove_of_process(self.process)?;
            }
            return Ok(ExitCode::SUCCESS);
        }
        let reason = reasons.join("; ");
        // Kept together with the session until `asif unmount` has reported it.
        self.state
            .save_status(self.process, &Status::Failed(reason.clone()))?;
        Err(Failure::at(&self.dir, reason))
    }

    /// Follow a request to stop. The error is a reason for the user; then the server goes on.
    fn release(&mut self) -> std::result::Result<(), String> {
        // As long as programs can get at the data, a full disk is no reason to give it up.
        // Nothing would be gained by waiting after any other failure.
        self.save();
        if let Some(trouble) = &self.trouble
            && trouble.can_retry
        {
            return Err(trouble.reason.clone());
        }
        self.unmount()?;
        if self.wait_for_end() {
            return Ok(());
        }
        Err(
            "unmounted, but still in use elsewhere (another mount of it or another mount \
             namespace); the server ends with its last user"
                .into(),
        )
    }

    /// Say that the last request is being followed. The signal thread has already done so, but a
    /// save that was running at that time may have replaced it by its own outcome.
    fn acknowledge(&self) {
        if self.disk.is_writable() {
            let (request, image) = (self.request, self.disk.name());
            let _ = self
                .state
                .save_status(self.process, &Status::Saving { request, image });
        }
    }

    /// Answer the last request with `reason`.
    fn refuse(&self, reason: String, tell: &impl Fn(&Failure)) {
        let request = self.request;
        let status = match &self.trouble {
            None => Status::Busy { request, reason },
            Some(trouble) if trouble.reason == reason => Status::Unsaved { request, reason },
            Some(trouble) => Status::Unsaved {
                request,
                reason: format!("{reason}; {}", trouble.reason),
            },
        };
        // Without the record, `stop` reports a timeout. Nothing better can be done here.
        let _ = self.state.save_status(self.process, &status);
        if let (_, Some(reason)) = status.answer() {
            tell(&Failure::at(&self.dir, reason));
        }
    }

    /// Save all changes and note the outcome.
    fn save(&mut self) {
        self.trouble = self.disk.save().err().map(|mut unsaved| {
            if unsaved.can_retry {
                unsaved.reason += &format!(
                    "; nothing is lost yet: the server keeps the changes in memory, so free some \
                     space and try again (only killing process {} gives them up)",
                    self.process.pid
                );
            }
            unsaved
        });
    }

    /// Save what has changed since the last time. A failure is kept until saving works again:
    /// for whoever uses the disk, by the image itself, and for `asif unmount`, even if the server
    /// is killed, by the status.
    fn save_unasked(&mut self, tell: &impl Fn(&Failure)) {
        let before = self.trouble.clone();
        let idle = !self.disk.is_dirty() && !self.disk.has_lost_changes();
        if idle && before.is_none() {
            return;
        }
        self.save();
        if self.trouble == before {
            return;
        }
        match &self.trouble {
            Some(trouble) => self.refuse(trouble.reason.clone(), tell),
            None => {
                let _ = self.state.remove_status(self.process);
            }
        }
    }

    /// Save the last changes when nobody can make any more. Waits for room as long as it takes,
    /// since they only exist in this process now. Other failures are final.
    fn save_finally(&mut self, tell: &impl Fn(&Failure)) -> std::result::Result<(), String> {
        // What the periodic save has reported already is not news.
        let known = self.trouble.as_ref();
        let mut answered = known.map(|trouble| (self.request, trouble.reason.clone()));
        loop {
            self.save();
            let Some(trouble) = &self.trouble else {
                return Ok(());
            };
            if !trouble.can_retry {
                return Err(trouble.reason.clone());
            }
            let current = Some((self.request, trouble.reason.clone()));
            if answered != current {
                self.refuse(trouble.reason.clone(), tell);
                answered = current;
            }
            match self.events.recv_timeout(self.save_interval) {
                Ok(Event::StopRequested(request)) => self.request = request,
                Ok(Event::SessionEnded) | Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => std::thread::sleep(self.save_interval),
            }
        }
    }

    /// Unmount if nothing uses the file system. The error is a reason for the user.
    fn unmount(&self) -> std::result::Result<(), String> {
        let result = self.mount.unmount();
        if result.is_ok() || !self.mount.is_connected() {
            // Also if somebody else was faster: then only the end of the session is due.
            return Ok(());
        }
        if self.mount.is_visible() {
            return result;
        }
        Err(if self.mount.is_covered() {
            "another file system is mounted on top; unmount that first".into()
        } else {
            "still in use, although already detached from the directory; the server ends with \
             its last user"
                .into()
        })
    }

    /// Whether the session ends within [`RELEASE_TIMEOUT`].
    fn wait_for_end(&mut self) -> bool {
        let deadline = Instant::now() + RELEASE_TIMEOUT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.events.recv_timeout(left) {
                Ok(Event::SessionEnded) => return true,
                Ok(Event::StopRequested(request)) => self.request = request,
                Err(_) => return false,
            }
        }
    }

    /// Give up right after mounting, when nobody has learned about the mount yet.
    fn abandon(self) {
        let _ = self.mount.detach();
        // In case somebody has found it nevertheless.
        let _ = self.disk.save();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::{Fault, ImageBuilder, MemStorage, Op, SimStorage};
    use crate::fs::THREADS;
    use crate::mounts;
    use crate::testing::{AbortOnDrop, fuse_available};
    use asif::Image;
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

    /// Ends some time after the longest wait of a test, so that no failure lets a test hang.
    const IGNORES_TERM: &str = "trap '' TERM; echo; for i in $(seq 400); do sleep 0.05; done";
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
    struct Fragile(#[allow(dead_code)] SessionEnd);
    impl fuser::Filesystem for Fragile {
        fn lookup(&self, _: &Request, _: INodeNo, _: &OsStr, _: ReplyEntry) {
            std::panic::resume_unwind(Box::new("deliberate"));
        }
    }

    fn empty_disk() -> Arc<Disk<MemStorage>> {
        let image = Image::from_storage(ImageBuilder::new().build_storage()).unwrap();
        Arc::new(Disk::new(image, "/a.asif".into(), Access::ReadOnly))
    }

    fn disk_server(path: &Path, state: StateDir) -> Server<MemStorage> {
        let disk = empty_disk();
        let me = Process::current().unwrap();
        let (tx, events) = mpsc::channel();
        let fs = DiskFs::new(Arc::clone(&disk), 0, 0).with_companion(SessionEnd(tx));
        Server::mount(disk, fs, path, state, me, events).unwrap()
    }

    fn fragile_server(path: &Path, state: StateDir) -> Server<MemStorage> {
        let me = Process::current().unwrap();
        let (tx, events) = mpsc::channel();
        let fs = Fragile(SessionEnd(tx));
        Server::mount(empty_disk(), fs, path, state, me, events).unwrap()
    }

    /// Run `server` while `lookup`, which must fail, is repeated until no worker is left.
    /// Bounded: if the server does not end, its connection is aborted.
    fn run_while_workers_die(
        server: Server<MemStorage>,
        guard: &AbortOnDrop,
        lookup: impl Fn() + Send + 'static,
    ) -> Result<ExitCode> {
        let user = std::thread::spawn(move || (0..2 * THREADS).for_each(|_| lookup()));
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || tx.send(server.run(|_| {})));
        let result = rx.recv_timeout(Duration::from_secs(20));
        // Time for anything that would still act behind the server's back.
        std::thread::sleep(SOON);
        // What the end of the process does for a real server; until then it is connected.
        guard.abort();
        user.join().unwrap();
        result.expect("the server hangs")
    }

    #[test]
    fn server_ends_when_all_its_workers_are_gone() {
        if !fuse_available() {
            return;
        }
        let (_d, state) = state();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().canonicalize().unwrap();
        let server = fragile_server(&path, state);
        let guard = AbortOnDrop::new(&path);
        let file = path.join("x");
        let result = run_while_workers_die(server, &guard, move || {
            assert!(std::fs::metadata(&file).is_err());
        });
        let e = result.unwrap_err().to_string();
        assert!(e.contains("no thread is left"), "{e}");
        assert_eq!(mounts::topmost(&path).unwrap(), None);
    }

    #[test]
    fn a_request_after_the_end_of_the_mount_is_not_refused() {
        if !fuse_available() {
            return;
        }
        let (_d, state) = state();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().canonicalize().unwrap();
        let mut server = disk_server(&path, state);
        let _guard = AbortOnDrop::new(&path);
        assert!(server.mount.is_connected());
        server.unmount().unwrap();
        assert!(server.wait_for_end());
        assert!(!server.mount.is_connected());
        server.unmount().unwrap();
    }

    #[test]
    fn a_broken_server_leaves_a_newer_mount_alone() {
        if !fuse_available() {
            return;
        }
        struct Empty;
        impl fuser::Filesystem for Empty {}
        let (_d, state) = state();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().canonicalize().unwrap();
        let server = fragile_server(&path, state);
        let old = AbortOnDrop::new(&path);
        // Keeps the old file system in use after it is detached.
        let root = File::open(&path).unwrap();
        server.mount.detach().unwrap();
        let session = fuser::Session::new(Empty, &path, &mount_config(false)).unwrap();
        let session = session.spawn().unwrap();
        let new = AbortOnDrop::new(&path);
        let entry = mounts::topmost(&path).unwrap();

        let result = run_while_workers_die(server, &old, move || {
            let flags = rustix::fs::AtFlags::empty();
            assert!(rustix::fs::statat(&root, "x", flags).is_err());
        });
        assert!(result.is_err());
        assert_eq!(mounts::topmost(&path).unwrap(), entry);
        drop(new);
        drop(session);
    }

    /// A server of a writable image on a simulated disk, running in a thread.
    struct Writable {
        storage: SimStorage,
        disk: Arc<Disk<SimStorage>>,
        requests: Sender<Event>,
        result: Receiver<Result<ExitCode>>,
        told: Receiver<String>,
        guard: AbortOnDrop,
        path: PathBuf,
        state: StateDir,
        me: Process,
        _dirs: [tempfile::TempDir; 2],
    }

    impl Writable {
        /// `None` after reporting a skip.
        fn start(save_interval: Duration) -> Option<Self> {
            Self::start_for(Access::Programs, save_interval)
        }

        fn start_for(access: Access, save_interval: Duration) -> Option<Self> {
            if !fuse_available() {
                return None;
            }
            let (state_dir, state) = state();
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().canonicalize().unwrap();
            let bytes = ImageBuilder::new().dir_versions(1, 2).build();
            let storage = SimStorage::new(bytes);
            let image = Image::from_storage_writable(storage.clone()).unwrap();
            let disk = Arc::new(Disk::new(image, "/a.asif".into(), access));
            let me = Process::current().unwrap();
            let (requests, events) = mpsc::channel();
            let end = SessionEnd(requests.clone());
            let uid = rustix::process::getuid().as_raw();
            let gid = rustix::process::getgid().as_raw();
            let fs = DiskFs::new(Arc::clone(&disk), uid, gid).with_companion(end);
            let server_disk = Arc::clone(&disk);
            let server = Server::mount(server_disk, fs, &path, state, me, events).unwrap();
            let guard = AbortOnDrop::new(&path);
            let server = Server {
                save_interval,
                ..server
            };
            let (done, result) = mpsc::channel();
            let (tell, told) = mpsc::channel();
            std::thread::spawn(move || {
                let tell = |f: &Failure| tell.send(f.to_string()).unwrap();
                done.send(server.run(tell))
            });
            Some(Writable {
                storage,
                disk,
                requests,
                result,
                told,
                guard,
                path,
                state: StateDir::open(&state_dir.path().join("state")).unwrap(),
                me,
                _dirs: [state_dir, dir],
            })
        }

        fn fail(&self, errno: i32, which: fn(&Op) -> bool) {
            self.storage
                .fail_if(move |op| which(op).then_some(Fault { errno, written: 0 }));
        }

        fn told(&self) -> String {
            self.told.recv_timeout(Duration::from_secs(20)).unwrap()
        }

        fn stop(&self, request: u64) {
            self.requests.send(Event::StopRequested(request)).unwrap();
        }

        fn result(&self) -> Result<ExitCode> {
            self.result.recv_timeout(Duration::from_secs(20)).unwrap()
        }

        fn status(&self) -> Option<Status> {
            self.state.status(self.me).unwrap()
        }

        /// The first bytes of what a crash now would leave for sure.
        fn saved(&self) -> Vec<u8> {
            let none_of_the_rest = self.storage.crash_images(0).next().unwrap();
            let image = Image::from_storage(MemStorage::new(none_of_the_rest)).unwrap();
            let mut data = vec![0; 100];
            image.read_at(&mut data, 0).unwrap();
            data
        }

        fn is_mounted(&self) -> bool {
            mounts::topmost(&self.path).unwrap().is_some()
        }
    }

    const NEVER: Duration = Duration::from_secs(3600);
    const ENOSPC: i32 = 28;

    /// The record of an `asif mount` stays, so it does not tell how the server has ended.
    #[test]
    fn the_server_of_a_mount_says_that_it_ended_in_order() {
        for (access, want) in [
            (Access::Programs, None),
            (Access::FileSystem, Some(Status::Ended)),
        ] {
            let Some(s) = Writable::start_for(access, NEVER) else {
                return;
            };
            s.disk.write(&[1; 100], 0);
            s.stop(1);
            assert!(s.result().is_ok());
            assert_eq!(s.status(), want);
            assert_eq!(s.saved(), [1; 100]);
        }
        let Some(s) = Writable::start_for(Access::FileSystem, NEVER) else {
            return;
        };
        s.disk.write(&[1; 100], 0);
        s.fail(5, |_| true);
        s.stop(1);
        s.result().unwrap_err();
        assert!(matches!(s.status(), Some(Status::Failed(_))));
    }

    fn is_metadata(op: &Op) -> bool {
        matches!(op, Op::Write { data, .. } if data.len() == 512)
    }

    #[test]
    fn the_last_changes_are_saved_however_the_server_ends() {
        for by_request in [true, false] {
            let Some(s) = Writable::start(NEVER) else {
                return;
            };
            s.disk.write(&[7; 100], 0);
            assert_eq!(s.saved(), [0; 100]);
            if by_request {
                s.stop(1);
            } else {
                s.guard.abort();
            }
            assert_eq!(s.result().unwrap(), ExitCode::SUCCESS);
            assert_eq!(s.saved(), [7; 100], "by request: {by_request}");
            assert!(!s.is_mounted());
            assert_eq!(s.status(), None);
        }
    }

    #[test]
    fn changes_during_the_unmount_are_saved_too() {
        let Some(s) = Writable::start(NEVER) else {
            return;
        };
        s.disk.write(&[7; 100], 0);
        // A further write arrives while the first save is running.
        let (saving, at_save) = mpsc::channel();
        let (go_on, wait) = mpsc::channel::<()>();
        let mut first = true;
        s.storage.fail_if(move |op| {
            if *op == Op::Sync && std::mem::take(&mut first) {
                saving.send(()).unwrap();
                let _ = wait.recv();
            }
            None
        });
        s.stop(1);
        at_save.recv_timeout(Duration::from_secs(20)).unwrap();
        std::thread::scope(|scope| {
            scope.spawn(|| s.disk.write(&[8; 50], 0));
            std::thread::sleep(Duration::from_millis(50));
            drop(go_on);
        });
        assert_eq!(s.result().unwrap(), ExitCode::SUCCESS);
        assert_eq!(s.saved(), [[8; 50], [7; 50]].concat());
    }

    /// Fill the first 100 bytes through a memory mapping, after closing the file. `false` after
    /// reporting a skip.
    fn change_through_mapping(s: &Writable) -> bool {
        let script = "import mmap, os, sys
fd = os.open(sys.argv[1], os.O_RDWR)
try:
    m = mmap.mmap(fd, 0, trackfd=False)
except TypeError:
    # Before Python 3.13 it keeps a copy of fd, which is closed last.
    m = mmap.mmap(fd, 0)
os.close(fd)
m[0:100] = bytes([7]) * 100
";
        let mut python = Command::new("python3");
        python.args(["-c", script]).arg(s.path.join("disk.raw"));
        match python.status() {
            Err(_) => crate::common::skip("python3 is not installed"),
            Ok(status) => {
                assert!(status.success());
                return true;
            }
        }
        false
    }

    #[test]
    fn a_mapping_is_saved_when_it_ends() {
        let Some(s) = Writable::start(NEVER) else {
            return;
        };
        // Only the release of the file is left to save it.
        if !change_through_mapping(&s) {
            return;
        }
        // Nobody waits for the release.
        let deadline = Instant::now() + Duration::from_secs(20);
        while s.saved() != [7; 100] {
            assert!(Instant::now() < deadline, "not saved");
            std::thread::sleep(POLL_INTERVAL);
        }
        s.stop(1);
        assert_eq!(s.result().unwrap(), ExitCode::SUCCESS);
    }

    #[test]
    fn a_lost_mapping_is_reported_although_later_changes_are_saved() {
        for save_interval in [NEVER, Duration::from_millis(50)] {
            let Some(s) = Writable::start(save_interval) else {
                return;
            };
            s.fail(ENOSPC, |op| *op != Op::Sync);
            if !change_through_mapping(&s) {
                return;
            }
            let text = "changes to /a.asif made through a memory mapping are lost";
            if save_interval != NEVER {
                // Without a request, and only once.
                let told = s.told();
                assert!(told.contains(text), "{told}");
                std::thread::sleep(SOON);
                assert!(s.told.try_recv().is_err(), "reported again");
                let status = s.status().unwrap();
                assert!(matches!(status, Status::Unsaved { request: 0, .. }));
            }
            s.storage.heal();
            s.disk.write(&[8; 100], 0);
            // Waiting for something else would not bring the changes back.
            s.stop(1);
            let e = s.result().unwrap_err().to_string();
            assert!(e.contains(text) && e.contains("No space left"), "{e}");
            assert_eq!(s.saved(), [8; 100]);
            assert!(!s.is_mounted());
            let words = s.status().unwrap().last_words().unwrap();
            assert!(words.contains(text), "{words}");
        }
    }

    #[test]
    fn the_timer_saves_only_when_something_has_changed() {
        let Some(s) = Writable::start(Duration::from_millis(50)) else {
            return;
        };
        std::thread::sleep(SOON);
        assert_eq!(s.storage.op_count(), 0);
        s.disk.write(&[7; 100], 0);
        std::thread::sleep(SOON);
        assert_eq!(s.saved(), [7; 100]);
        let ops = s.storage.op_count();
        std::thread::sleep(SOON);
        assert_eq!(s.storage.op_count(), ops);
        s.stop(1);
        assert_eq!(s.result().unwrap(), ExitCode::SUCCESS);
    }

    #[test]
    fn the_timer_reports_a_full_disk_once_and_goes_on_trying() {
        let Some(s) = Writable::start(Duration::from_millis(50)) else {
            return;
        };
        s.fail(ENOSPC, is_metadata);
        s.disk.write(&[7; 100], 0);
        let text = s.told();
        assert!(text.contains("/a.asif cannot be saved"), "{text}");
        std::thread::sleep(SOON);
        assert!(s.told.try_recv().is_err(), "reported again");
        let status = s.status().unwrap();
        assert!(matches!(status, Status::Unsaved { request: 0, .. }));
        assert_eq!(s.saved(), [0; 100]);

        s.storage.heal();
        std::thread::sleep(SOON);
        assert_eq!(s.saved(), [7; 100]);
        assert_eq!(s.status(), None, "the failure is over");
        s.stop(1);
        assert_eq!(s.result().unwrap(), ExitCode::SUCCESS);
    }

    #[test]
    fn a_full_disk_keeps_the_image_attached() {
        let Some(s) = Writable::start(NEVER) else {
            return;
        };
        s.disk.write(&[7; 100], 0);
        s.fail(ENOSPC, is_metadata);
        for request in 1..3 {
            s.stop(request);
            let text = s.told();
            assert!(text.contains("nothing is lost yet"), "{text}");
            let status = s.status().unwrap();
            assert_eq!(status.answer().0, request);
            assert!(status.last_words().is_some());
            assert!(s.is_mounted());
        }
        s.storage.heal();
        s.stop(3);
        assert_eq!(s.result().unwrap(), ExitCode::SUCCESS);
        assert_eq!(s.saved(), [7; 100]);
    }

    #[test]
    fn a_request_is_acknowledged_before_the_changes_are_saved() {
        let Some(s) = Writable::start(NEVER) else {
            return;
        };
        s.disk.write(&[7; 100], 0);
        let (saving, at_save) = mpsc::channel();
        let (go_on, wait) = mpsc::channel::<()>();
        s.storage.fail_if(move |op| {
            if *op == Op::Sync {
                let _ = saving.send(());
                let _ = wait.recv();
            }
            None
        });
        s.stop(4);
        at_save.recv_timeout(Duration::from_secs(20)).unwrap();
        assert_eq!(s.status(), Some(super::tests::saving(4)));
        drop(go_on);
        assert_eq!(s.result().unwrap(), ExitCode::SUCCESS);
    }

    #[test]
    fn a_server_that_lost_its_mount_waits_for_room() {
        let Some(s) = Writable::start(Duration::from_millis(50)) else {
            return;
        };
        s.fail(ENOSPC, is_metadata);
        s.disk.write(&[7; 100], 0);
        s.told();
        s.guard.abort();
        std::thread::sleep(SOON);
        assert!(s.result.try_recv().is_err(), "it gave the changes up");
        assert!(s.told.try_recv().is_err(), "reported again");
        s.stop(5);
        s.told();
        assert_eq!(s.status().unwrap().answer().0, 5);
        s.storage.heal();
        assert_eq!(s.result().unwrap(), ExitCode::SUCCESS);
        assert_eq!(s.saved(), [7; 100]);
        assert_eq!(s.status(), None);
    }

    #[test]
    fn a_final_failure_is_left_for_unmount() {
        let Some(s) = Writable::start(NEVER) else {
            return;
        };
        s.disk.write(&[7; 100], 0);
        s.fail(5, |op| *op == Op::Sync);
        s.stop(1);
        let e = s.result().unwrap_err().to_string();
        assert!(e.contains("/a.asif could not be saved"), "{e}");
        assert!(!s.is_mounted());
        let words = s.status().unwrap().last_words().unwrap();
        assert!(words.contains("/a.asif could not be saved"), "{words}");
        assert!(words.contains("os error 5"), "{words}");
    }

    #[test]
    fn a_busy_server_that_cannot_save_says_both() {
        let Some(s) = Writable::start(NEVER) else {
            return;
        };
        let user = File::open(&s.path).unwrap();
        s.disk.write(&[7; 100], 0);
        s.fail(5, |op| *op == Op::Sync);
        s.stop(1);
        let text = s.told();
        assert!(text.contains("still in use"), "{text}");
        assert!(text.contains("/a.asif could not be saved"), "{text}");
        assert!(matches!(s.status(), Some(Status::Unsaved { .. })));
        drop(user);
        // A program that another test starts can have a copy of the file for a moment.
        let result = (2..100).find_map(|request| {
            s.stop(request);
            s.result.recv_timeout(SOON).ok()
        });
        result.expect("still in use").unwrap_err();
    }

    fn saving(request: u64) -> Status {
        let image = "/a.asif".into();
        Status::Saving { request, image }
    }

    #[test]
    fn stop_waits_for_a_server_that_is_saving() {
        let (_d, state) = state();
        let (mut child, s) = process(IGNORES_TERM);
        // Left over from an earlier request, so it says nothing about this one.
        state.save_status(s.process(), &saving(1)).unwrap();
        let e = stop_within(&state, &s, SOON).unwrap_err().to_string();
        assert!(e.contains("did not react"), "{e}");
        std::thread::scope(|scope| {
            let stop = scope.spawn(|| stop_within(&state, &s, SOON));
            std::thread::sleep(SOON / 3);
            state.save_status(s.process(), &saving(2)).unwrap();
            std::thread::sleep(3 * SOON);
            assert!(!stop.is_finished(), "it did not wait");
            state.remove_status(s.process()).unwrap();
            child.0.kill().unwrap();
            stop.join().unwrap().unwrap();
        });
    }

    #[test]
    fn a_server_that_died_with_unsaved_changes_is_reported() {
        let (dir, state) = state();
        let (mut child, mut s) = process(IGNORES_TERM);
        child.0.kill().unwrap();
        let words = |s: &Session| {
            let e = stop_within(&state, s, SOON).err();
            e.map(|e| e.to_string()).unwrap_or_default()
        };
        s.writable = true;
        assert_eq!(
            words(&s),
            "",
            "it has removed its record, so it ended in order"
        );
        state.save(&s).unwrap();
        assert!(words(&s).contains("/image ended unexpectedly"));
        s.writable = false;
        assert_eq!(words(&s), "");
        // A record that cannot be read proves nothing.
        s.writable = true;
        let record = std::fs::read_dir(dir.path().join("state")).unwrap();
        let record = record.map(|e| e.unwrap().path());
        let record = record.filter(|p| p.extension().is_some_and(|e| e == "json"));
        let record = record.last().unwrap();
        std::fs::remove_file(&record).unwrap();
        std::fs::create_dir(&record).unwrap();
        assert!(words(&s).contains("Is a directory"), "{}", words(&s));
        s.writable = false;
        state.save_status(s.process(), &saving(1)).unwrap();
        assert!(words(&s).contains("while it was saving /a.asif"));
        let reason = "no room".into();
        let unsaved = Status::Unsaved { request: 1, reason };
        state.save_status(s.process(), &unsaved).unwrap();
        assert!(words(&s).contains("may be lost: no room"));
    }

    #[test]
    fn a_dead_server_of_a_mount_is_reported_unless_it_said_goodbye() {
        let (_d, state) = state();
        let (mut child, mut s) = process(IGNORES_TERM);
        child.0.kill().unwrap();
        (s.writable, s.mount) = (true, Some(crate::state::MountRecord::default()));
        let words = |s: &Session| {
            let e = stop_within(&state, s, SOON).err();
            e.map(|e| e.to_string()).unwrap_or_default()
        };
        let died = "/image ended unexpectedly; changes since the last save may be lost";
        state.save(&s).unwrap();
        assert!(words(&s).contains(died), "{}", words(&s));
        // It was alive after that request.
        let reason = "in use".into();
        let busy = Status::Busy { request: 1, reason };
        state.save_status(s.process(), &busy).unwrap();
        assert!(words(&s).contains(died), "{}", words(&s));
        let failed = Status::Failed("no room".into());
        state.save_status(s.process(), &failed).unwrap();
        assert!(words(&s).ends_with("no room"), "{}", words(&s));
        state.save_status(s.process(), &Status::Ended).unwrap();
        assert_eq!(words(&s), "");
        // Read-only, and before the server was recorded.
        state.remove_status(s.process()).unwrap();
        s.writable = false;
        assert_eq!(words(&s), "");
        (s.writable, s.pid) = (true, 0);
        assert_eq!(words(&s), "");
    }

    /// [`forbid_core_dumps`] in a process of its own: the files of its `/proc` directory belong
    /// to root then, but the directory, by which [`find_unrecorded`] recognises our servers,
    /// still to the user.
    #[test]
    fn a_process_that_cannot_be_dumped_still_shows_its_user() {
        let me = rustix::process::geteuid().as_raw();
        let mut child = Reap(
            Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "serve::tests::undumpable_child"])
                .args(["--ignored", "--nocapture", "--test-threads=1"])
                .stdout(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let out = io::BufReader::new(child.0.stdout.take().unwrap());
        let ready = io::BufRead::lines(out).any(|l| l.unwrap() == "ready");
        assert!(ready, "the helper process ended early");
        let proc = PathBuf::from(format!("/proc/{}", child.0.id()));
        assert_eq!(std::fs::metadata(&proc).unwrap().uid(), me);
        if !rustix::process::geteuid().is_root() {
            let owner = std::fs::metadata(proc.join("status")).unwrap().uid();
            assert_ne!(owner, me, "the process can still be dumped");
        }
    }

    /// Run by the test above in a process of its own: forbids core dumps, says so, waits.
    #[test]
    #[ignore = "a helper process of a_process_that_cannot_be_dumped_still_shows_its_user"]
    fn undumpable_child() {
        forbid_core_dumps().unwrap();
        println!("\nready");
        std::thread::sleep(Duration::from_secs(30));
    }

    #[test]
    fn servers_are_recognised_by_their_command_line() {
        let check = |args: &[&str]| {
            let command: String = args.iter().map(|a| format!("{a}\0")).collect();
            served_image(command.as_bytes(), Path::new("/a/mnt"))
        };
        let image = Some(Some(PathBuf::from("/i")));
        assert_eq!(check(&["asif", COMMAND, "/i", "/a/mnt"]), image);
        let flag = format!("--{WRITE_FLAG}");
        assert_eq!(check(&["asif", COMMAND, &flag, "/i", "/a/mnt"]), image);
        assert_eq!(
            check(&["x", "attach", "/i", "/a/mnt", "--foreground"]),
            image
        );
        // It could be that directory, or a server that cannot be understood.
        for dir in ["mnt", "/link/mnt", ".", ".."] {
            let found = check(&["asif", "attach", "--foreground", "/i", dir]);
            assert_eq!(found, Some(None), "{dir}");
        }
        for args in [
            &["asif", COMMAND, "/i", "/b/mnt"][..],
            &["asif", COMMAND, "/i"],
            &["asif", "attach", "--foreground", "/i", "/a/other"],
            &["asif", "attach", "/i", "/a/mnt"],
            &["asif", "unmount", "/a/mnt"],
            &["asif"],
            &[],
        ] {
            assert_eq!(check(args), None, "{args:?}");
        }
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
