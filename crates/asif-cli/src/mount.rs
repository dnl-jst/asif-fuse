//! `asif mount`: from an image to the APFS file system in it, and back again.
//!
//! The layers are a FUSE file system with `disk.raw` in a private directory, a loop device on
//! that file, and the APFS file system on the loop device or one of its partitions. All of them
//! are taken down in reverse order by [`take_down`], which only relies on what exists and not on
//! what was planned: the same code undoes a failed mount, cleans up after a crash and serves
//! `asif unmount`.
//!
//! After writing, every layer saves its changes before the one below can go. Neither `umount` nor
//! the driver tell when that fails, so each layer is asked separately, see [`Changes`].

use std::ffi::{OsStr, OsString};
use std::io::ErrorKind;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use asif::Error;
use asif::encrypted::Keys;
use serde::{Deserialize, Serialize};

use crate::attach;
use crate::fs::{DISK_INODE, DISK_NAME};
use crate::gpt::{self, Location};
use crate::mounts::MountEntry;
use crate::passphrase::{self, Source};
use crate::state::{self, Process, Session, StateDir};
use crate::system::{Held, Host, System, run};
use crate::util::{Failure, Result, print_error};

/// How long the kernel may take to show a partition or to release a loop device.
const DEVICE_TIMEOUT: Duration = Duration::from_secs(5);
const POLL_INTERVAL: Duration = Duration::from_millis(20);

/// Time limits for external programs. A file system may have to read a lot before it is mounted.
const MOUNT_LIMIT: Duration = Duration::from_secs(120);
const TOOL_LIMIT: Duration = Duration::from_secs(30);
/// For a question that we can do without; a server that does not answer can block it.
const QUERY_LIMIT: Duration = Duration::from_secs(5);

/// What reads the APFS file system.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Backend {
    /// The kernel module of linux-apfs-rw.
    Kernel,
    /// The FUSE program apfs-fuse. Cannot write.
    ApfsFuse,
}

/// How to mount the APFS file system.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountOpts {
    pub writable: bool,
    /// Number of the volume in the container.
    pub volume: u32,
    /// Uid and gid that all files get; `None` keeps the stored ones.
    pub owner: Option<(u32, u32)>,
}

/// Everything about a mount that is known before the first step.
#[derive(Debug, Clone)]
struct Plan {
    image: PathBuf,
    target: PathBuf,
    /// Private directory for the FUSE file system; does not exist yet.
    fuse_dir: PathBuf,
    block_size: u16,
    location: Location,
    options: MountOpts,
}

/// Mount the APFS file system in `image` on `dir`; an encrypted image is unlocked with a
/// passphrase from `source`.
pub fn mount(
    image: &Path,
    dir: &Path,
    writable: bool,
    partition: Option<u32>,
    volume: u32,
    keep_owner: bool,
    source: Source,
) -> Result<ExitCode> {
    require_root(rustix::process::geteuid().as_raw())?;
    let env = std::env::var_os;
    let owner = owner(keep_owner, env("SUDO_UID"), env("SUDO_GID"))?;
    let image = attach::canonical_image(image)?;
    let target = attach::canonical_target(dir)?;
    // Everything that can be wrong with the image, the passphrase included, shows before
    // anything is changed.
    let keys = passphrase::keys(&image, source)?;
    let content = asif::open_image(&image, false, &mut |_| {
        keys.as_ref().map(passphrase::copy).ok_or(Error::Encrypted)
    })
    .map_err(|e| attach::open_failure(&image, e))?;
    let location = gpt::locate(&content, partition).map_err(|e| Failure::at(&image, e))?;
    let block_size = content.header().block_size;
    drop(content);

    let _claim = state::claim(&target, Duration::ZERO)?;
    attach::prepare_target(&target)?;
    for failure in state::unseen_failures(&image, &target)? {
        print_error(&failure);
    }
    let caller = Process::current()
        .map_err(|e| Failure::Message(format!("cannot identify this process: {e}")))?;
    let fuse_dir = StateDir::open_default()?.private_dir(&target, caller)?;
    let host = Host::new();
    host.catch_signals()?;
    let options = MountOpts {
        writable,
        volume,
        owner,
    };
    let plan = Plan {
        image,
        target,
        fuse_dir,
        block_size,
        location,
        options,
    };
    // Taken over: dropped, and so zeroed, as soon as the server has its own copy.
    bring_up(&host, &plan, keys)?;
    if writable {
        print_error(&format!(
            "{}; writing is experimental in the APFS driver of Linux as well",
            attach::write_warning(&plan.image)
        ));
    }
    Ok(ExitCode::SUCCESS)
}

fn require_root(euid: u32) -> Result<()> {
    if euid == 0 {
        return Ok(());
    }
    Err(Failure::Message(
        "`asif mount` needs root for the loop device and the file system; run it with sudo. \
         Without root, `asif attach` shows the content of the image as a raw disk file"
            .into(),
    ))
}

/// Who gets the files: the user of sudo, whose ids are `uid` and `gid`. Nobody if the stored
/// owners shall be kept or if root is logged in directly.
fn owner(keep: bool, uid: Option<OsString>, gid: Option<OsString>) -> Result<Option<(u32, u32)>> {
    if keep || (uid.is_none() && gid.is_none()) {
        return Ok(None);
    }
    let number = |v: Option<OsString>| v?.to_str()?.parse().ok();
    match (number(uid), number(gid)) {
        (Some(uid), Some(gid)) => Ok(Some((uid, gid))),
        _ => Err(Failure::Message(
            "SUDO_UID and SUDO_GID are not both valid numbers; use --keep-owner to do without them"
                .into(),
        )),
    }
}

/// The command line that mounts the APFS file system on `dev`, starting with the program.
///
/// Images come from anywhere and root mounts them, so their setuid programs and device files
/// never have an effect.
pub fn mount_args(b: Backend, dev: &Path, dir: &Path, o: &MountOpts) -> Result<Vec<OsString>> {
    let mut options = String::from(if o.writable { "readwrite" } else { "ro" });
    options += ",nosuid,nodev";
    let mut args: Vec<OsString> = match b {
        Backend::Kernel => vec!["mount".into(), "-t".into(), "apfs".into()],
        Backend::ApfsFuse if o.writable => {
            return Err(Failure::Message(
                "apfs-fuse cannot write; install the kernel module linux-apfs-rw".into(),
            ));
        }
        Backend::ApfsFuse => {
            // FUSE lets nobody but root in by default, and then leaves all permission checks to
            // the program, which has none.
            options += ",allow_other,default_permissions";
            vec!["apfs-fuse".into()]
        }
    };
    options += &format!(",vol={}", o.volume);
    if let Some((uid, gid)) = o.owner {
        options += &format!(",uid={uid},gid={gid}");
    }
    args.extend(["-o".into(), options.into(), dev.into(), dir.into()]);
    Ok(args)
}

// ---------------------------------------------------------------- up

/// Do everything that `plan` says, or nothing.
fn bring_up(sys: &impl System, plan: &Plan, keys: Option<Keys>) -> Result<()> {
    let backend = find_backend(sys, plan.options.writable)?;
    let mut session = Session::for_mount(
        &plan.image,
        &plan.target,
        &plan.fuse_dir,
        backend,
        plan.options.writable,
    );
    let Err(cause) = assemble(sys, plan, backend, keys, &mut session) else {
        return Ok(());
    };
    let undone = release(sys, &session, &|_| {});
    Err(match undone {
        Ok(Ok(())) => cause,
        Ok(Err(last_words)) => Failure::Message(format!("{cause}\n{last_words}")),
        Err(e) => Failure::Message(format!(
            "{cause}\nundoing the previous steps failed as well: {e}\nrun `asif unmount` on {} \
             to finish that",
            plan.target.display()
        )),
    })
}

/// Choose the driver before anything is changed.
fn find_backend(sys: &impl System, writable: bool) -> Result<Backend> {
    if knows_apfs(sys)? {
        return Ok(Backend::Kernel);
    }
    let reason = match run(sys, &["modprobe", "apfs"], TOOL_LIMIT) {
        Ok(_) if knows_apfs(sys)? => return Ok(Backend::Kernel),
        Ok(_) => "`modprobe apfs` succeeded, but the kernel still does not know APFS".into(),
        Err(e) => e.to_string(),
    };
    if writable {
        return Err(Failure::Message(format!(
            "writing needs the APFS kernel module; install linux-apfs-rw ({reason})"
        )));
    }
    if sys.has_program("apfs-fuse") {
        return Ok(Backend::ApfsFuse);
    }
    Err(Failure::Message(format!(
        "no driver for APFS found; install linux-apfs-rw (kernel module) or apfs-fuse ({reason})"
    )))
}

fn knows_apfs(sys: &impl System) -> Result<bool> {
    let path = Path::new("/proc/filesystems");
    let table = sys.read(path).map_err(|e| Failure::at(path, e))?;
    // The name is the last column.
    let mut names = table.split(|&b| b == b'\n' || b == b'\t');
    Ok(names.any(|name| name == b"apfs"))
}

/// Set up one layer after the other. `s` is recorded before each step that relies on it, so it
/// always leads to everything that exists.
fn assemble(
    sys: &impl System,
    plan: &Plan,
    backend: Backend,
    keys: Option<Keys>,
    s: &mut Session,
) -> Result<()> {
    let go_on = || match sys.is_interrupted() {
        true => Err(Failure::at(&plan.target, "interrupted, not mounted")),
        false => Ok(()),
    };
    go_on()?;
    sys.save(s)?;
    sys.create_dir(&s.fuse_dir)?;

    let server = sys.start_server(
        &plan.image,
        &s.fuse_dir,
        plan.options.writable,
        keys.as_ref(),
    );
    // The server has its own copy now, or never gets one.
    drop(keys);
    let server = server?;
    (s.pid, s.start_time) = (server.pid, server.start_time);
    let table = mount_table(sys)?;
    let fuse = table.iter().rfind(|m| m.point == s.fuse_dir);
    let fuse = fuse.ok_or_else(|| Failure::at(&s.fuse_dir, "the FUSE file system is gone"))?;
    if let Some(record) = &mut s.mount {
        record.fuse_device = Some(fuse.device.clone());
    }
    sys.save(s)?;
    go_on()?;

    let device = attach_loop(sys, plan, s)?;
    s.loop_device = Some(device.node.clone());
    sys.save(s)?;
    go_on()?;

    let source = match plan.location {
        Location::WholeDisk => device.clone(),
        Location::Partition(n) => device.partition(n),
    };
    wait_for_node(sys, &source)?;
    go_on()?;

    let args = mount_args(backend, &source.node, &plan.target, &plan.options)?;
    run(sys, &args, MOUNT_LIMIT).map_err(|e| {
        // The driver itself only tells the kernel log.
        let hint = if plan.options.writable {
            "\nit may be that the driver only refuses to write to this volume; the kernel log \
             (`dmesg`) usually has the reason"
        } else {
            ""
        };
        Failure::Message(format!("cannot mount the APFS file system: {e}{hint}"))
    })?;
    // The directory may have been replaced by a link meanwhile, which `mount` follows.
    let table = mount_table(sys)?;
    let visible = table.iter().rfind(|m| m.point == plan.target);
    let Some(visible) = visible.filter(|m| device.shows(sys, s, m)) else {
        let reason = "the APFS file system did not appear at this directory";
        return Err(Failure::at(&plan.target, reason));
    };
    if plan.options.writable && !visible.is_writable() {
        let reason = "the driver mounted this volume read-only, although it was asked to write; \
                      it cannot write to every kind of volume, and the kernel log (`dmesg`) \
                      usually has the reason";
        return Err(Failure::at(&plan.target, reason));
    }
    if let Some(record) = &mut s.mount
        && (visible.is_fuse() || plan.options.writable)
    {
        record.file_system = visible.is_fuse().then(|| visible.device.clone());
        record.was_writable = plan.options.writable;
        sys.save(s)?;
    }
    go_on()
}

/// Create a loop device on the disk file of `s`.
fn attach_loop(sys: &impl System, plan: &Plan, s: &Session) -> Result<Device> {
    let mut args: Vec<OsString> = ["losetup", "--find", "--show", "--partscan"]
        .map(OsString::from)
        .into();
    if !plan.options.writable {
        args.push("--read-only".into());
    }
    args.push("--sector-size".into());
    args.push(plan.block_size.to_string().into());
    args.push(disk_file(s).into());
    let output = run(sys, &args, TOOL_LIMIT)?;
    // Trust only what the kernel says about the device.
    let text = output.stdout.trim_ascii_end();
    let name = text.strip_prefix(b"/dev/").map(OsStr::from_bytes);
    let device = name.and_then(Device::loop_device);
    match device {
        Some(device) if is_ours(sys, &device, s)? => Ok(device),
        _ => Err(Failure::Message(format!(
            "losetup reported {:?}, which is no loop device on the image",
            String::from_utf8_lossy(text)
        ))),
    }
}

/// Wait until the device and its node in /dev exist and belong together. The kernel creates the
/// node; udev is not needed.
fn wait_for_node(sys: &impl System, device: &Device) -> Result<()> {
    let deadline = sys.now() + DEVICE_TIMEOUT;
    loop {
        let number = device.number(sys);
        if number.is_some() && sys.block_device(&device.node) == number {
            return Ok(());
        }
        if sys.is_interrupted() {
            return Err(Failure::at(
                &device.node,
                "interrupted while waiting for it",
            ));
        }
        if sys.now() >= deadline {
            let reason = match number {
                None => {
                    "the kernel did not find this partition. It ignores partition tables whose \
                     protective MBR or primary copy is damaged"
                }
                Some(_) => "the device node did not appear",
            };
            return Err(Failure::at(&device.node, reason));
        }
        sys.sleep(POLL_INTERVAL);
    }
}

// ---------------------------------------------------------------- down

/// Whether the mount of `s` is complete and can be used.
pub fn is_intact(sys: &impl System, s: &Session) -> Result<bool> {
    let devices = our_devices(sys, s)?;
    let table = mount_table(sys)?;
    let visible = table.iter().rfind(|m| m.point == s.target);
    let mounted = visible.is_some_and(|m| devices.iter().any(|d| d.shows(sys, s, m)));
    Ok(mounted && sys.is_server_running(s)?)
}

/// Undo the mount of `s`, however much of it exists, and tell `note` about anything unusual.
///
/// Stops at the first step that fails, so everything below stays usable; a further call
/// continues there. The inner result is what the user has to know about changes that may be lost,
/// from the upper layers and from the server at its end.
pub fn take_down(sys: &impl System, s: &Session, note: &dyn Fn(&str)) -> Result<Result<()>> {
    let devices = our_devices(sys, s)?;
    let is_ours = |m: &MountEntry| devices.iter().any(|d| d.shows(sys, s, m));
    let table = mount_table(sys)?;
    let (here, elsewhere): (Vec<_>, Vec<_>) = table.iter().partition(|m| m.point == s.target);
    if here.last().is_some_and(|top| !is_ours(top)) {
        let reason = if here.iter().any(|m| is_ours(m)) {
            "another file system is mounted on top; unmount that first"
        } else {
            "the file system mounted here does not come from the image; unmount it first"
        };
        return Err(Failure::at(&s.target, reason));
    }
    // It would keep the loop device in use after the first step.
    if let Some(other) = elsewhere.into_iter().find(|m| is_ours(m)) {
        let reason = format!(
            "the file system is also mounted on {}; unmount that first",
            other.point.display()
        );
        return Err(Failure::at(&s.target, reason));
    }
    if let Some(node) = &s.loop_device
        && !devices.iter().any(|d| d.node == *node)
    {
        note(&format!(
            "{} no longer belongs to this image and is left alone",
            node.display()
        ));
    }
    release(sys, s, note)
}

/// Remove everything that belongs to `s`, wherever it is mounted.
fn release(sys: &impl System, s: &Session, note: &dyn Fn(&str)) -> Result<Result<()>> {
    // A dead server cannot save anything. That it has died is reported in the end.
    let expected = s.writable && sys.is_server_running(s)?;
    let mut changes = Changes {
        session: s,
        expected,
        losses: vec![],
    };
    let result = remove_layers(sys, s, &mut changes, note);
    if changes.losses.is_empty() {
        return result;
    }
    // Nobody could find out about them later, so they are reported whatever else has happened.
    let losses = changes.losses.join("\n");
    match result {
        Ok(Ok(())) => Ok(Err(Failure::Message(losses))),
        Ok(Err(last_words)) => Ok(Err(Failure::Message(format!("{losses}\n{last_words}")))),
        Err(e) => Err(Failure::Message(format!("{e}\n{losses}"))),
    }
}

/// Finds out whether the changes in the layers above the server get there.
struct Changes<'a> {
    session: &'a Session,
    /// Whether there can be any that get there.
    expected: bool,
    /// Messages about changes that may be lost.
    losses: Vec<String>,
}

impl Changes<'_> {
    fn check(&mut self, layer: &Path, result: std::io::Result<()>) {
        if let Err(e) = result {
            let image = self.session.image.display();
            self.losses.push(format!(
                "{}: the last changes to {image} may be lost: {e}",
                layer.display()
            ));
        }
    }

    /// Save the file system `m` while it is still there to ask. Returns its present state.
    fn save_file_system(&mut self, sys: &impl System, m: &MountEntry) -> Result<MountEntry> {
        if !self.expected {
            return Ok(m.clone());
        }
        let saved = sys.explain_saving(&self.session.image, || sys.sync(m));
        self.check(&m.point, saved);
        let now = mount_table(sys)?.into_iter().find(|x| x.is_same(m));
        let now = now.unwrap_or_else(|| m.clone());
        // After a failed transaction the driver gives up all changes since the last one and only
        // tells the kernel log.
        let record = self.session.mount.as_ref();
        if record.is_some_and(|r| r.was_writable) && !now.is_writable() {
            self.losses.push(format!(
                "{}: the APFS driver stopped writing after an error, so changes to {} may be \
                 lost; the kernel log (`dmesg`) has the reason",
                m.point.display(),
                self.session.image.display()
            ));
        }
        Ok(now)
    }

    /// Save what the kernel holds for a device.
    fn save_device(&mut self, sys: &impl System, device: &Device, held: &dyn Held) {
        if self.expected {
            let saved = sys.explain_saving(&self.session.image, || held.sync());
            self.check(&device.node, saved);
        }
    }
}

fn remove_layers(
    sys: &impl System,
    s: &Session,
    changes: &mut Changes,
    note: &dyn Fn(&str),
) -> Result<Result<()>> {
    let devices = our_devices(sys, s)?;
    for m in mount_table(sys)?.iter().rev() {
        let Some(device) = devices.iter().find(|d| d.shows(sys, s, m)) else {
            continue;
        };
        let m = changes.save_file_system(sys, m)?;
        // The unmount writes as well, and does not tell whether it could. But whoever has the
        // device open learns about it.
        let source = device.source_of(sys, &m).filter(|_| changes.expected);
        let held = match &source {
            Some(source) => Some(open_device(sys, source)?),
            None => None,
        };
        sys.unmount(&m).map_err(|e| Failure::at(&m.point, e))?;
        if let (Some(source), Some(held)) = (source, held) {
            changes.save_device(sys, &source, &*held);
        }
    }
    for device in &devices {
        detach_loop(sys, device, s, changes)?;
    }
    let last_words = sys.end_server(s, note)?;
    sys.remove_dir(&s.fuse_dir)?;
    sys.forget(s)?;
    Ok(last_words)
}

fn open_device(sys: &impl System, device: &Device) -> Result<Box<dyn Held>> {
    let failed = |e| Failure::at(&device.node, format!("cannot open: {e}"));
    sys.hold(&device.node).map_err(failed)
}

/// Save a loop device, release it and wait until the kernel has let go of our disk file.
fn detach_loop(
    sys: &impl System,
    device: &Device,
    s: &Session,
    changes: &mut Changes,
) -> Result<()> {
    let is_bound = || device.is_bound_to(sys, &disk_file(s));
    // While it is open, it cannot get another backing file between the check and the command.
    let held = match open_device(sys, device) {
        Ok(held) => held,
        Err(_) if !is_bound()? => return Ok(()),
        Err(e) => return Err(e),
    };
    if !is_ours(sys, device, s)? {
        return Ok(());
    }
    changes.save_device(sys, device, &*held);
    let args = [
        "losetup".into(),
        "--detach".into(),
        device.node.clone().into_os_string(),
    ];
    let result = run(sys, &args, TOOL_LIMIT);
    drop(held);
    if let Err(e) = result {
        // Somebody else may have been faster.
        return if is_bound()? { Err(e) } else { Ok(()) };
    }
    let deadline = sys.now() + DEVICE_TIMEOUT;
    while is_bound()? {
        if sys.now() >= deadline {
            let reason = "is still in use by another program or mount namespace; run \
                          `asif unmount` again once that has ended";
            return Err(Failure::at(&device.node, reason));
        }
        sys.sleep(POLL_INTERVAL);
    }
    Ok(())
}

// ---------------------------------------------------------------- devices

/// A loop device or one of its partitions.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Device {
    /// Like `/dev/loop7`.
    node: PathBuf,
    /// Its directory in /sys.
    sys: PathBuf,
}

const SYS_BLOCK: &str = "/sys/block";

impl Device {
    /// `None` unless `name` is exactly `loop` and a number.
    fn loop_device(name: &OsStr) -> Option<Self> {
        let digits = name.to_str()?.strip_prefix("loop")?;
        (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())).then(|| Device {
            node: Path::new("/dev").join(name),
            sys: Path::new(SYS_BLOCK).join(name),
        })
    }

    fn partition(&self, number: u32) -> Self {
        let mut name = self.sys.file_name().unwrap_or_default().to_owned();
        name.push(format!("p{number}"));
        Device {
            node: Path::new("/dev").join(&name),
            sys: self.sys.join(&name),
        }
    }

    /// The partitions of a loop device that the kernel has found.
    fn partitions(&self, sys: &impl System) -> Vec<Self> {
        let mut prefix = self.sys.file_name().unwrap_or_default().to_owned();
        prefix.push("p");
        // Nothing is mounted from a device that has just vanished.
        let names = sys.list(&self.sys).unwrap_or_default();
        let number = |name: &OsString| {
            let digits = name.as_bytes().strip_prefix(prefix.as_bytes())?;
            str::from_utf8(digits).ok()?.parse().ok()
        };
        let numbers = names.iter().filter_map(number);
        numbers.map(|n| self.partition(n)).collect()
    }

    /// `major:minor`; `None` if the device does not exist.
    fn number(&self, sys: &impl System) -> Option<String> {
        let text = String::from_utf8(sys.read(&self.sys.join("dev")).ok()?).ok()?;
        Some(text.trim_end().into())
    }

    /// The loop device or its partitions.
    fn with_partitions(&self, sys: &impl System) -> Vec<Self> {
        let mut devices = self.partitions(sys);
        devices.push(self.clone());
        devices
    }

    /// What `m` is mounted from, if a driver in the kernel has mounted it from here.
    fn source_of(&self, sys: &impl System, m: &MountEntry) -> Option<Self> {
        let is_source = |d: &Device| d.number(sys).as_deref() == Some(m.device.as_str());
        self.with_partitions(sys)
            .into_iter()
            .find(is_source)
            .filter(|_| !m.is_fuse())
    }

    /// Whether `m` is a mount of the APFS file system of `s`, which is on this loop device.
    fn shows(&self, sys: &impl System, s: &Session, m: &MountEntry) -> bool {
        if !m.is_fuse() {
            return self.source_of(sys, m).is_some();
        }
        // The kernel does not know what is behind a FUSE file system, and its source is just a
        // name. So it must come from root and, once that is recorded, have the right number. No
        // other file system can have that number as long as ours exists.
        let Some(record) = &s.mount else {
            return false;
        };
        record.backend == Some(Backend::ApfsFuse)
            && m.is_fuse_of_root()
            && self.with_partitions(sys).iter().any(|d| d.node == m.source)
            && record.file_system.as_ref().is_none_or(|n| *n == m.device)
    }

    /// Whether this loop device has `file` as its backing file.
    fn is_bound_to(&self, sys: &impl System, file: &Path) -> Result<bool> {
        const ENXIO: i32 = 6;
        const ENODEV: i32 = 19;
        let path = self.sys.join("loop/backing_file");
        let text = match sys.read(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
            // It vanished while we were reading.
            Err(e) if matches!(e.raw_os_error(), Some(ENXIO | ENODEV)) => return Ok(false),
            Err(e) => return Err(Failure::at(&path, e)),
        };
        // Exactly one line break is added, everything else belongs to the path.
        Ok(text.strip_suffix(b"\n") == Some(file.as_os_str().as_bytes()))
    }
}

fn disk_file(s: &Session) -> PathBuf {
    s.fuse_dir.join(DISK_NAME)
}

/// The loop devices on the disk file of `s`. Found by asking the kernel, since numbers are reused
/// and a crash can come before the number is recorded.
fn our_devices(sys: &impl System, s: &Session) -> Result<Vec<Device>> {
    let dir = Path::new(SYS_BLOCK);
    let names = sys.list(dir).map_err(|e| Failure::at(dir, e))?;
    let mut found = vec![];
    for device in names.iter().filter_map(|n| Device::loop_device(n)) {
        if is_ours(sys, &device, s)? {
            found.push(device);
        }
    }
    Ok(found)
}

/// Whether the backing file of `device` is the disk file of `s`: by its path, which no other
/// session ever has, and by its device and inode number, unless they cannot be found out.
fn is_ours(sys: &impl System, device: &Device, s: &Session) -> Result<bool> {
    if !device.is_bound_to(sys, &disk_file(s))? {
        return Ok(false);
    }
    let Some(fuse_device) = s.mount.as_ref().and_then(|m| m.fuse_device.as_ref()) else {
        return Ok(true);
    };
    let args = ["losetup", "--list", "--noheadings", "--raw", "--output"].map(OsString::from);
    let mut args = Vec::from(args);
    args.extend(["BACK-INO,BACK-MAJ:MIN".into(), device.node.clone().into()]);
    let Ok(output) = run(sys, &args, QUERY_LIMIT) else {
        return Ok(true);
    };
    let Some((inode, number)) = parse_backing(&output.stdout) else {
        return Ok(true);
    };
    Ok(inode == DISK_INODE && number == *fuse_device)
}

/// Inode and device number (`major:minor`) from the raw output of `losetup`; `None` if it does
/// not contain both. Before util-linux 2.40 the number is padded with blanks, which the raw
/// format shows as `\x20`.
fn parse_backing(output: &[u8]) -> Option<(u64, String)> {
    let text = str::from_utf8(output).ok()?.replace("\\x20", " ");
    let mut fields = text.split_whitespace();
    let (inode, number) = (fields.next()?, fields.next()?);
    let (major, minor) = number.split_once(':')?;
    let (major, minor): (u32, u32) = (major.parse().ok()?, minor.parse().ok()?);
    let inode = inode.parse().ok()?;
    fields
        .next()
        .is_none()
        .then(|| (inode, format!("{major}:{minor}")))
}

// ---------------------------------------------------------------- helpers

fn mount_table(sys: &impl System) -> Result<Vec<MountEntry>> {
    sys.mounts()
        .map_err(|e| Failure::Message(format!("cannot read the mount table: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mounts;
    use crate::system::Output;
    use std::cell::RefCell;
    use std::collections::{BTreeMap, BTreeSet};
    use std::io;
    use std::rc::Rc;

    const IMAGE: &str = "/images/a.asif";
    const TARGET: &str = "/mnt/a";
    const FUSE_DIR: &str = "/run/asif-fuse/x.mnt";

    // ------------------------------------------------------------ a simulated system

    /// What goes wrong at one of the steps that change something.
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Fault {
        /// The step reports a failure and has done nothing.
        Fails,
        /// The step reports a failure although it was done.
        FailsAfterwards,
        /// Our process ends before the step.
        Crash,
        /// Our process ends right after the step.
        CrashAfterwards,
    }

    #[derive(Debug, Clone, PartialEq)]
    struct Loop {
        file: String,
        /// Output of the `losetup` query.
        query: String,
        partitions: u32,
        autoclear: bool,
        /// Kept open by other programs.
        users: u32,
        held: u32,
    }

    impl Loop {
        fn on(file: &str, query: &str) -> Self {
            Loop {
                file: file.into(),
                query: query.into(),
                partitions: 1,
                autoclear: false,
                users: 0,
                held: 0,
            }
        }
    }

    struct World {
        /// The steps that change something, in their order.
        log: Vec<String>,
        fault: Option<(usize, Fault)>,
        steps: usize,
        crashed: bool,
        filesystems: &'static str,
        module_exists: bool,
        missing: BTreeSet<&'static str>,
        loops: BTreeMap<u32, Loop>,
        mounts: Vec<MountEntry>,
        busy: bool,
        /// Where `mount` really mounts, if not at the directory it was told.
        mount_goes_to: Option<&'static str>,
        /// Output of the `losetup` query for new devices.
        new_loops_say: &'static str,
        /// Instead of the device name.
        losetup_says: Option<&'static str>,
        server: Option<Process>,
        /// The keys the server got.
        server_keys: Option<Vec<u8>>,
        last_words: Option<&'static str>,
        dirs: BTreeSet<PathBuf>,
        record: Option<Session>,
        time: Duration,
        /// When partitions and their nodes appear.
        partitions_from: Duration,
        nodes_from: Duration,
        /// Other device behind the nodes in /dev.
        wrong_nodes: bool,
        interrupt_at_step: Option<usize>,
        /// Runs once when a loop device is opened.
        on_hold: Option<fn(&mut World)>,
        can_hold: bool,
        /// What the driver mounts although it was asked to write.
        falls_back: bool,
        /// Runs when changes of the file system are written back.
        on_sync: Option<fn(&mut World)>,
        /// Whether that, or saving the devices with these names, fails.
        sync_fails: bool,
        flush_fails: Option<&'static str>,
        /// Whether the user would learn that the present step takes long, and the steps for
        /// which that is so.
        explains: bool,
        explained: Vec<String>,
    }

    #[derive(Clone)]
    struct Fake(Rc<RefCell<World>>);

    fn entry(point: &str, device: &str, fstype: &str, source: &str) -> MountEntry {
        entry_of(0, point, device, fstype, source)
    }

    /// Like [`entry`], but mounted by `user` if it is a FUSE file system.
    fn entry_of(user: u32, point: &str, device: &str, fstype: &str, source: &str) -> MountEntry {
        let options = if fstype.starts_with("fuse") {
            format!("rw,user_id={user},group_id=0,allow_other")
        } else {
            "ro".into()
        };
        let line = format!("1 1 {device} / {point} ro - {fstype} {source} {options}");
        mounts::parse(line.as_bytes()).remove(0)
    }

    impl World {
        fn number(&self, n: u32) -> String {
            format!("7:{n}")
        }

        fn release_unused(&mut self) {
            let mounted: Vec<String> = self.mounts.iter().map(|m| m.device.clone()).collect();
            // Only the simulated apfs-fuse has this number and really uses its source.
            let real = self.mounts.iter().filter(|m| m.device == "0:90");
            let sources: Vec<PathBuf> = real.map(|m| m.source.clone()).collect();
            self.loops.retain(|n, l| {
                let in_use = l.users + l.held > 0
                    || mounted.contains(&format!("7:{n}"))
                    || mounted.contains(&format!("259:{n}"))
                    || sources.contains(&format!("/dev/loop{n}p1").into());
                !l.autoclear || in_use
            });
        }

        fn attach_loop(&mut self, file: &str) -> u32 {
            let n = (5..).find(|n| !self.loops.contains_key(n)).unwrap();
            self.loops.insert(n, Loop::on(file, self.new_loops_say));
            n
        }
    }

    impl Fake {
        fn new() -> Self {
            let mut w = World {
                log: vec![],
                fault: None,
                steps: 0,
                crashed: false,
                filesystems: "nodev\tproc\n\text4\n\tapfs\n",
                module_exists: true,
                missing: ["apfs-fuse"].into(),
                loops: BTreeMap::new(),
                mounts: vec![entry("/", "259:77", "ext4", "/dev/nvme0n1p2")],
                busy: false,
                mount_goes_to: None,
                new_loops_say: "2 0:80\n",
                losetup_says: None,
                server: None,
                server_keys: None,
                last_words: None,
                dirs: BTreeSet::new(),
                record: None,
                time: Duration::ZERO,
                partitions_from: Duration::ZERO,
                nodes_from: Duration::ZERO,
                wrong_nodes: false,
                interrupt_at_step: None,
                on_hold: None,
                can_hold: true,
                falls_back: false,
                on_sync: None,
                sync_fails: false,
                flush_fails: None,
                explains: false,
                explained: vec![],
            };
            // Devices of the user, which must never be touched.
            w.loops
                .insert(0, Loop::on("/home/user/cd.iso", "99 259:77\n"));
            w.loops
                .insert(6, Loop::on("/run/asif-fuse/y.mnt/disk.raw", "2 0:81\n"));
            let other = entry("/mnt/other", "259:6", "apfs", "/dev/loop6p1");
            w.mounts.push(other);
            Fake(Rc::new(RefCell::new(w)))
        }

        fn w(&self) -> std::cell::RefMut<'_, World> {
            self.0.borrow_mut()
        }

        /// One step that changes something. `None`: it is reported as failed.
        fn step<T>(&self, name: String, effect: impl FnOnce(&mut World) -> T) -> Option<T> {
            let mut w = self.w();
            if w.crashed {
                return None;
            }
            if w.explains {
                w.explained.push(name.clone());
            }
            w.log.push(name);
            w.steps += 1;
            let fault = w.fault.filter(|(at, _)| *at == w.steps).map(|(_, f)| f);
            w.crashed = matches!(fault, Some(Fault::Crash | Fault::CrashAfterwards));
            if matches!(fault, Some(Fault::Fails | Fault::Crash)) {
                return None;
            }
            let result = effect(&mut w);
            w.release_unused();
            fault.is_none().then_some(result)
        }

        fn do_step<T>(&self, name: String, effect: impl FnOnce(&mut World) -> T) -> Result<T> {
            let text = format!("{name}: simulated failure");
            self.step(name, effect).ok_or(Failure::Message(text))
        }

        fn with_fault(at: usize, fault: Fault) -> Self {
            let f = Fake::new();
            f.w().fault = Some((at, fault));
            f
        }

        /// Our process ends, everything else stays. A new process starts without faults.
        fn restart(&self) {
            let mut w = self.w();
            w.crashed = false;
            w.fault = None;
            w.log.clear();
            for l in w.loops.values_mut() {
                l.held = 0;
            }
            w.release_unused();
        }

        fn take_log(&self) -> Vec<String> {
            std::mem::take(&mut self.w().log)
        }

        /// What `asif unmount` does with a recorded session.
        fn unmount(&self) -> (Result<Result<()>>, Vec<String>) {
            let s = self.w().record.clone().expect("nothing recorded");
            let notes = RefCell::new(vec![]);
            let result = take_down(self, &s, &|n| notes.borrow_mut().push(n.to_owned()));
            (result, notes.into_inner())
        }

        fn unmount_ok(&self) -> Vec<String> {
            let (result, notes) = self.unmount();
            result.unwrap().unwrap();
            notes
        }

        fn unmount_err(&self) -> String {
            self.unmount().0.unwrap_err().to_string()
        }

        fn is_intact(&self) -> bool {
            let s = self.w().record.clone();
            s.is_some_and(|s| is_intact(self, &s).unwrap())
        }

        /// Nothing of ours exists, and everything of the user still does.
        fn assert_clean(&self, context: &str) {
            let w = self.w();
            let loops: Vec<_> = w.loops.iter().map(|(n, l)| (*n, l.file.as_str())).collect();
            let users = [
                (0, "/home/user/cd.iso"),
                (6, "/run/asif-fuse/y.mnt/disk.raw"),
            ];
            assert_eq!(loops, users, "{context}: {:?}", w.log);
            assert!(w.loops.values().all(|l| !l.autoclear), "{context}");
            let points: Vec<_> = w.mounts.iter().map(|m| m.point.to_str().unwrap()).collect();
            assert_eq!(points, ["/", "/mnt/other"], "{context}: {:?}", w.log);
            assert_eq!(w.server, None, "{context}: {:?}", w.log);
            assert!(w.dirs.is_empty(), "{context}: {:?}", w.log);
            assert_eq!(w.record, None, "{context}: {:?}", w.log);
        }
    }

    struct Open(Fake, PathBuf);

    impl Held for Open {
        fn sync(&self) -> io::Result<()> {
            let name = self.1.display();
            let done = self.0.step(format!("flush {name}"), |_| ());
            let fails = self.0.w().flush_fails;
            match done {
                Some(()) if fails.is_none_or(|n| Path::new(n) != self.1) => Ok(()),
                _ => Err(io::Error::from_raw_os_error(5)),
            }
        }
    }

    impl Drop for Open {
        fn drop(&mut self) {
            let mut w = self.0.w();
            if let Some(l) = w.loops.get_mut(&loop_number(&self.1)) {
                l.held = l.held.saturating_sub(1);
            }
            w.release_unused();
        }
    }

    fn loop_number(path: &Path) -> u32 {
        let text = path.to_str().unwrap().strip_prefix("/dev/loop").unwrap();
        text.trim_end_matches("p1").parse().unwrap()
    }

    fn failed(text: &str) -> Output {
        Output {
            success: false,
            status: "exit status: 32".into(),
            stderr: format!("{text}\n").into(),
            ..Output::default()
        }
    }

    fn done(text: &str) -> Output {
        Output {
            success: true,
            stdout: text.into(),
            ..Output::default()
        }
    }

    impl System for Fake {
        fn has_program(&self, name: &str) -> bool {
            !self.w().missing.contains(name)
        }

        fn run(&self, name: &str, args: &[OsString], _: Duration) -> io::Result<Output> {
            if !self.has_program(name) {
                return Err(ErrorKind::NotFound.into());
            }
            let args: Vec<&str> = args.iter().map(|a| a.to_str().unwrap()).collect();
            let line = format!("{name} {}", args.join(" "));
            let last = *args.last().unwrap();
            let result = match (name, args[0]) {
                ("modprobe", _) => {
                    let mut w = self.w();
                    if w.module_exists {
                        w.filesystems = "\tapfs\n";
                        return Ok(done(""));
                    }
                    return Ok(failed("modprobe: FATAL: Module apfs not found"));
                }
                ("losetup", "--list") => {
                    let w = self.w();
                    let found = w.loops.get(&loop_number(Path::new(last)));
                    return Ok(found.map_or(failed("losetup: gone"), |l| done(&l.query)));
                }
                ("losetup", "--find") => self.step(line, |w| {
                    let n = w.attach_loop(last);
                    let name = format!("/dev/loop{n}\n");
                    done(w.losetup_says.unwrap_or(&name))
                }),
                ("losetup", "--detach") => self.step(line, |w| {
                    let l = w.loops.get_mut(&loop_number(Path::new(last)));
                    l.expect("no such loop device").autoclear = true;
                    done("")
                }),
                ("mount" | "apfs-fuse", _) => self.step(line, |w| {
                    let source = args[args.len() - 2];
                    let point = w.mount_goes_to.unwrap_or(last);
                    let n = source.trim_start_matches("/dev/loop").replace("p1", "");
                    let major = if source.ends_with("p1") { 259 } else { 7 };
                    let mut mount = match name {
                        "mount" => entry(point, &format!("{major}:{n}"), "apfs", source),
                        _ => entry(point, "0:90", "fuse", source),
                    };
                    if args.iter().any(|a| a.starts_with("readwrite,")) && !w.falls_back {
                        mount.set_options("rw,vol=0");
                    }
                    w.mounts.push(mount);
                    done("")
                }),
                _ => panic!("unexpected program: {line}"),
            };
            Ok(result.unwrap_or_else(|| failed(&format!("{name}: simulated failure"))))
        }

        fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
            let w = self.w();
            let path = path.to_str().unwrap();
            if path == "/proc/filesystems" {
                return Ok(w.filesystems.into());
            }
            let rest = path.strip_prefix("/sys/block/loop").expect(path);
            let (n, rest) = rest.split_once('/').unwrap();
            let l = n.parse().ok().and_then(|n: u32| w.loops.get(&n));
            let text = match (l, rest) {
                (Some(l), "loop/backing_file") => format!("{}\n", l.file),
                (_, "dev") => format!("{}\n", w.number(n.parse().unwrap())),
                (Some(l), _)
                    if l.partitions > 0
                        && w.time >= w.partitions_from
                        && rest == format!("loop{n}p1/dev") =>
                {
                    format!("259:{n}\n")
                }
                _ => return Err(ErrorKind::NotFound.into()),
            };
            Ok(text.into())
        }

        fn list(&self, path: &Path) -> io::Result<Vec<OsString>> {
            let w = self.w();
            let path = path.to_str().unwrap();
            if path == "/sys/block" {
                let mut names: Vec<OsString> = ["nvme0n1", "loop", "loopback", "loop+1", "loop9"]
                    .map(Into::into)
                    .into();
                names.extend(w.loops.keys().map(|n| format!("loop{n}").into()));
                return Ok(names);
            }
            let n = path.strip_prefix("/sys/block/loop").expect(path);
            let names = ["dev", "loop", "size"].map(String::from).into_iter();
            Ok(names
                .chain([format!("loop{n}p1")])
                .map(Into::into)
                .collect())
        }

        fn block_device(&self, path: &Path) -> Option<String> {
            let w = self.w();
            let name = path.to_str()?.strip_prefix("/dev/loop")?;
            if w.time < w.nodes_from {
                return None;
            }
            if w.wrong_nodes {
                return Some("259:999".into());
            }
            Some(match name.strip_suffix("p1") {
                Some(n) => format!("259:{n}"),
                None => format!("7:{name}"),
            })
        }

        fn hold(&self, path: &Path) -> io::Result<Box<dyn Held>> {
            let hook = self.w().on_hold.take();
            if let Some(hook) = hook {
                hook(&mut self.w());
            }
            if !self.w().can_hold {
                return Err(ErrorKind::PermissionDenied.into());
            }
            let n = loop_number(path);
            if let Some(l) = self.w().loops.get_mut(&n) {
                l.held += 1;
            }
            Ok(Box::new(Open(self.clone(), path.into())))
        }

        fn mounts(&self) -> io::Result<Vec<MountEntry>> {
            Ok(self.w().mounts.clone())
        }

        fn sync(&self, m: &MountEntry) -> io::Result<()> {
            let done = self.step(format!("sync {}", m.point.display()), |w| {
                assert!(w.mounts.iter().any(|x| x.is_same(m)), "not mounted");
                if let Some(hook) = w.on_sync {
                    hook(w);
                }
            });
            match done {
                Some(()) if !self.w().sync_fails => Ok(()),
                _ => Err(io::Error::from_raw_os_error(5)),
            }
        }

        fn explain_saving<T>(&self, image: &Path, work: impl FnOnce() -> T) -> T {
            assert_eq!(image, Path::new("/images/a.asif"));
            self.w().explains = true;
            let result = work();
            self.w().explains = false;
            result
        }

        fn unmount(&self, m: &MountEntry) -> std::result::Result<(), String> {
            if self.w().busy {
                self.w().log.push("busy".into());
                return Err("still in use".into());
            }
            let name = format!("unmount {}", m.point.display());
            let step = self.step(name, |w| {
                let at = w.mounts.iter().rposition(|x| x == m).expect("not mounted");
                w.mounts.remove(at);
            });
            step.ok_or("simulated failure".into())
        }

        fn create_dir(&self, path: &Path) -> Result<()> {
            self.do_step("create directory".into(), |w| {
                assert!(w.record.is_some(), "not recorded yet");
                assert!(w.dirs.insert(path.into()));
            })
        }

        fn remove_dir(&self, path: &Path) -> Result<()> {
            assert!(self.w().mounts.iter().all(|m| m.point != path), "mounted");
            self.do_step("remove directory".into(), |w| {
                w.dirs.remove(path);
            })
        }

        fn save(&self, s: &Session) -> Result<()> {
            self.do_step("save".into(), |w| w.record = Some(s.clone()))
        }

        fn forget(&self, s: &Session) -> Result<()> {
            self.do_step("forget".into(), |w| {
                if w.record.as_ref().is_some_and(|r| r.fuse_dir == s.fuse_dir) {
                    w.record = None;
                }
            })
        }

        fn start_server(
            &self,
            image: &Path,
            dir: &Path,
            writable: bool,
            keys: Option<&Keys>,
        ) -> Result<Process> {
            assert_eq!(image, Path::new(IMAGE));
            let keys = keys.map(|k| k.to_bytes().to_vec());
            self.do_step("start server".into(), |w| {
                w.server_keys = keys;
                assert!(w.dirs.contains(dir));
                let server = Process {
                    pid: 42,
                    start_time: 7,
                };
                w.server = Some(server);
                let dir = dir.to_str().unwrap();
                let mut mount = entry(dir, "0:80", "fuse.asif", "asif");
                if writable {
                    mount.set_options("rw,user_id=0");
                }
                w.mounts.push(mount);
                server
            })
        }

        fn is_server_running(&self, s: &Session) -> Result<bool> {
            Ok(self.w().server == Some(s.process()))
        }

        fn end_server(&self, s: &Session, note: &dyn Fn(&str)) -> Result<Result<()>> {
            let disk = disk_file(s);
            let in_use = |l: &Loop| Path::new(&l.file) == disk;
            assert!(!self.w().loops.values().any(in_use), "still in use");
            if !self.is_server_running(s)? {
                note("no server");
            }
            self.do_step("end server".into(), |w| {
                w.server = None;
                w.mounts.retain(|m| m.point != s.fuse_dir);
                match w.last_words {
                    Some(text) => Err(Failure::Message(text.into())),
                    None => Ok(()),
                }
            })
        }

        fn is_interrupted(&self) -> bool {
            let w = self.w();
            w.interrupt_at_step.is_some_and(|n| w.steps >= n)
        }

        fn now(&self) -> Duration {
            self.w().time
        }

        fn sleep(&self, time: Duration) {
            self.w().time += time;
        }
    }

    // ------------------------------------------------------------ tests

    fn options() -> MountOpts {
        MountOpts {
            writable: false,
            volume: 0,
            owner: Some((1000, 1000)),
        }
    }

    fn plan() -> Plan {
        Plan {
            image: IMAGE.into(),
            target: TARGET.into(),
            fuse_dir: FUSE_DIR.into(),
            block_size: 512,
            location: Location::Partition(1),
            options: options(),
        }
    }

    #[test]
    fn the_keys_of_an_encrypted_image_go_to_the_server() {
        let f = Fake::new();
        bring_up(&f, &plan(), None).unwrap();
        assert_eq!(f.w().server_keys, None);
        let f = Fake::new();
        let keys = Keys::from_bytes(&[5; 52]);
        bring_up(&f, &plan(), Some(keys)).unwrap();
        assert_eq!(f.w().server_keys, Some(vec![5; 52]));
    }

    fn mounted() -> Fake {
        let f = Fake::new();
        bring_up(&f, &plan(), None).unwrap();
        f.restart();
        f
    }

    /// Mount with the given change to the world; it must fail and leave nothing.
    fn refused(change: impl FnOnce(&mut World)) -> (String, Vec<String>) {
        let f = Fake::new();
        change(&mut f.w());
        let e = bring_up(&f, &plan(), None).unwrap_err().to_string();
        f.assert_clean(&e);
        (e, f.take_log())
    }

    const UP: [&str; 7] = [
        "save",
        "create directory",
        "start server",
        "save",
        "losetup --find --show --partscan --read-only --sector-size 512 \
         /run/asif-fuse/x.mnt/disk.raw",
        "save",
        "mount -t apfs -o ro,nosuid,nodev,vol=0,uid=1000,gid=1000 /dev/loop5p1 /mnt/a",
    ];
    const DOWN: [&str; 5] = [
        "unmount /mnt/a",
        "losetup --detach /dev/loop5",
        "end server",
        "remove directory",
        "forget",
    ];

    #[test]
    fn layers_are_built_in_order_and_removed_in_reverse() {
        let f = Fake::new();
        bring_up(&f, &plan(), None).unwrap();
        assert_eq!(f.take_log(), UP);
        assert!(f.is_intact());
        let s = f.w().record.clone().unwrap();
        assert_eq!((s.pid, s.start_time), (42, 7));
        assert_eq!(s.loop_device.as_deref(), Some(Path::new("/dev/loop5")));
        assert_eq!(s.mount.unwrap().fuse_device.as_deref(), Some("0:80"));
        assert_eq!((s.fuse_dir, s.target), (FUSE_DIR.into(), TARGET.into()));

        assert_eq!(f.unmount_ok(), Vec::<String>::new());
        assert_eq!(f.take_log(), DOWN);
        f.assert_clean("after unmount");
    }

    #[test]
    fn every_output_format_of_losetup_works() {
        for query in [
            "2 0:80\n",
            "2 \\x20\\x20\\x20\\x20\\x20\\x20\\x200:80\\x20\n",
            "",
        ] {
            let f = Fake::new();
            f.w().new_loops_say = query;
            bring_up(&f, &plan(), None).unwrap();
            assert_eq!(f.take_log(), UP, "{query:?}");
            assert!(f.is_intact(), "{query:?}");
            f.unmount_ok();
            assert_eq!(f.take_log(), DOWN, "{query:?}");
            f.assert_clean(query);
            // The rollback as well.
            let (e, log) = refused(|w| {
                w.new_loops_say = query;
                w.fault = Some((7, Fault::Fails));
            });
            assert!(!e.contains("undoing"), "{e}");
            assert!(log.contains(&DOWN[1].into()), "{log:?}");
        }
    }

    #[test]
    fn a_container_without_partition_table_uses_the_whole_device() {
        let f = Fake::new();
        f.w().partitions_from = Duration::MAX;
        let mut p = plan();
        p.location = Location::WholeDisk;
        p.block_size = 4096;
        bring_up(&f, &p, None).unwrap();
        let log = f.take_log();
        assert!(log[4].contains("--sector-size 4096 "), "{log:?}");
        assert!(log[6].ends_with(" /dev/loop5 /mnt/a"), "{log:?}");
        assert!(f.is_intact());
        f.unmount_ok();
        f.assert_clean("after unmount");
    }

    #[test]
    fn a_failure_at_any_step_leaves_nothing() {
        for fault in [Fault::Fails, Fault::FailsAfterwards] {
            for at in 1..=7 {
                let f = Fake::with_fault(at, fault);
                let e = bring_up(&f, &plan(), None).unwrap_err().to_string();
                assert!(e.contains("simulated failure"), "{fault:?} at {at}: {e}");
                assert!(!e.contains("undoing"), "{fault:?} at {at}: {e}");
                f.assert_clean(&format!("{fault:?} at {at}"));
            }
            let f = Fake::with_fault(8, fault);
            bring_up(&f, &plan(), None).unwrap();
        }
    }

    #[test]
    fn unmount_cleans_up_after_a_crash_at_any_step() {
        for fault in [Fault::Crash, Fault::CrashAfterwards] {
            for at in 1..=7 {
                let f = Fake::with_fault(at, fault);
                bring_up(&f, &plan(), None).unwrap_err();
                f.restart();
                assert_eq!(f.is_intact(), (at, fault) == (7, Fault::CrashAfterwards));
                if f.w().record.is_some() {
                    f.unmount_ok();
                }
                f.assert_clean(&format!("{fault:?} at {at}"));
            }
        }
    }

    #[test]
    fn a_failed_undo_is_reported_and_can_be_finished() {
        // Without its partition the mount fails after six steps; undoing them takes four more.
        const DETACHED: (usize, Fault) = (7, Fault::FailsAfterwards);
        for fault in [Fault::Fails, Fault::FailsAfterwards] {
            for at in 7..=10 {
                let f = Fake::with_fault(at, fault);
                f.w().partitions_from = Duration::MAX;
                let e = bring_up(&f, &plan(), None).unwrap_err().to_string();
                assert!(e.contains("did not find this partition"), "{at}: {e}");
                if (at, fault) == DETACHED {
                    f.assert_clean("the loop device is gone, whatever losetup says");
                    continue;
                }
                assert!(e.contains("undoing the previous steps failed"), "{at}: {e}");
                assert!(e.contains("run `asif unmount` on /mnt/a"), "{at}: {e}");
                f.restart();
                if f.w().record.is_some() {
                    f.unmount_ok();
                }
                f.assert_clean(&format!("{fault:?} at {at}"));
            }
        }
    }

    #[test]
    fn a_repeated_unmount_finishes_an_interrupted_one() {
        use Fault::*;
        for fault in [Fails, FailsAfterwards, Crash, CrashAfterwards] {
            for at in 1..=5 {
                let f = mounted();
                f.w().steps = 0;
                f.w().fault = Some((at, fault));
                // Only the result counts for the loop device, not what losetup says.
                let detached = (at, fault) == (2, FailsAfterwards);
                assert_eq!(f.unmount().0.is_ok(), detached, "{fault:?} at {at}");
                f.restart();
                if f.w().record.is_some() {
                    f.unmount_ok();
                }
                f.assert_clean(&format!("{fault:?} at {at}"));
            }
        }
    }

    #[test]
    fn a_failed_step_of_unmount_keeps_the_layers_below() {
        for at in 1..=5 {
            let f = mounted();
            f.w().steps = 0;
            f.w().fault = Some((at, Fault::Fails));
            f.unmount().0.unwrap_err();
            assert_eq!(f.take_log(), DOWN[..at], "nothing after the failed step");
        }
    }

    #[test]
    fn a_busy_file_system_stays_completely_usable() {
        let f = mounted();
        f.w().busy = true;
        for _ in 0..2 {
            let e = f.unmount_err();
            assert_eq!(e, "/mnt/a: still in use");
            assert_eq!(f.take_log(), ["busy"]);
            assert!(f.is_intact());
        }
        f.w().busy = false;
        f.unmount_ok();
        f.assert_clean("after the second attempt");
    }

    #[test]
    fn the_failure_a_server_reports_at_its_end_is_passed_on() {
        let f = mounted();
        f.w().last_words = Some("final words");
        let e = f.unmount().0.unwrap().unwrap_err().to_string();
        assert_eq!(e, "final words");
        f.assert_clean("nevertheless");
        let (e, _) = refused(|w| {
            w.last_words = Some("final words");
            w.fault = Some((7, Fault::Fails));
        });
        assert!(e.contains("simulated failure\nfinal words"), "{e}");
    }

    #[test]
    fn a_dead_server_does_not_prevent_unmounting() {
        let f = mounted();
        f.w().server = None;
        assert!(!f.is_intact());
        assert_eq!(f.unmount_ok(), ["no server"]);
        f.assert_clean("after unmount");
    }

    // ------------------------------------------------------------ writing

    fn writable_plan() -> Plan {
        let mut p = plan();
        p.options.writable = true;
        p
    }

    fn mounted_writable() -> Fake {
        let f = Fake::new();
        bring_up(&f, &writable_plan(), None).unwrap();
        f.restart();
        f
    }

    /// What `asif unmount` tells the user although it has removed everything.
    fn losses(f: &Fake) -> String {
        let e = f.unmount().0.unwrap().unwrap_err().to_string();
        f.assert_clean(&e);
        assert!(e.contains(IMAGE), "{e}");
        assert!(e.contains("may be lost"), "{e}");
        e
    }

    const UP_WRITABLE: [&str; 8] = [
        "save",
        "create directory",
        "start server",
        "save",
        "losetup --find --show --partscan --sector-size 512 /run/asif-fuse/x.mnt/disk.raw",
        "save",
        "mount -t apfs -o readwrite,nosuid,nodev,vol=0,uid=1000,gid=1000 /dev/loop5p1 /mnt/a",
        "save",
    ];
    /// Every layer is saved before the one below can go.
    const DOWN_WRITABLE: [&str; 8] = [
        "sync /mnt/a",
        "unmount /mnt/a",
        "flush /dev/loop5p1",
        "flush /dev/loop5",
        "losetup --detach /dev/loop5",
        "end server",
        "remove directory",
        "forget",
    ];

    #[test]
    fn changes_are_saved_layer_by_layer_from_the_top() {
        let f = Fake::new();
        bring_up(&f, &writable_plan(), None).unwrap();
        assert_eq!(f.take_log(), UP_WRITABLE);
        let s = f.w().record.clone().unwrap();
        assert!(s.writable && s.mount.unwrap().was_writable);
        assert!(f.is_intact());
        assert_eq!(f.unmount_ok(), Vec::<String>::new());
        assert_eq!(f.take_log(), DOWN_WRITABLE);
        f.assert_clean("after unmount");
        // The user learns why it takes long.
        let saving = ["sync /mnt/a", "flush /dev/loop5p1", "flush /dev/loop5"];
        assert_eq!(f.w().explained, saving);

        // Without partitions as well.
        let f = Fake::new();
        let mut p = writable_plan();
        p.location = Location::WholeDisk;
        bring_up(&f, &p, None).unwrap();
        f.take_log();
        f.unmount_ok();
        let log = f.take_log();
        assert_eq!(log[2..4], ["flush /dev/loop5", "flush /dev/loop5"]);
        f.assert_clean("after unmount");
    }

    #[test]
    fn a_driver_that_only_reads_is_refused() {
        let f = Fake::new();
        f.w().falls_back = true;
        let e = bring_up(&f, &writable_plan(), None)
            .unwrap_err()
            .to_string();
        assert!(e.starts_with("/mnt/a: "), "{e}");
        assert!(e.contains("mounted this volume read-only"), "{e}");
        assert!(e.contains("dmesg"), "{e}");
        // Nothing was written, so nothing can be lost.
        assert!(!e.contains("lost") && !e.contains("undoing"), "{e}");
        f.assert_clean("rollback");
    }

    /// It only tells the kernel log that it would mount the volume for reading.
    #[test]
    fn a_refused_writable_mount_points_to_the_kernel_log() {
        for (plan, hint) in [(plan(), false), (writable_plan(), true)] {
            let f = Fake::with_fault(7, Fault::Fails);
            let e = bring_up(&f, &plan, None).unwrap_err().to_string();
            assert_eq!(e.contains("dmesg"), hint, "{e}");
            f.assert_clean("refused");
        }
    }

    #[test]
    fn a_driver_that_gave_up_writing_is_reported() {
        let give_up = |w: &mut World| {
            let ours = w.mounts.iter_mut().find(|m| m.point == Path::new(TARGET));
            ours.unwrap().set_options("ro,vol=0");
        };
        // Long before, and when the last changes are written back.
        let f = mounted_writable();
        give_up(&mut f.w());
        assert!(losses(&f).contains("stopped writing"));
        let f = mounted_writable();
        f.w().on_sync = Some(give_up);
        assert!(losses(&f).contains("stopped writing"));
        // It is said again as long as the file system is there.
        let f = mounted_writable();
        give_up(&mut f.w());
        f.w().busy = true;
        for _ in 0..2 {
            let e = f.unmount_err();
            assert!(e.starts_with("/mnt/a: still in use\n"), "{e}");
            assert!(e.contains("stopped writing"), "{e}");
        }
    }

    #[test]
    fn a_failure_to_save_a_layer_is_reported_but_the_rest_goes_on() {
        for (what, change) in [
            ("sync", (|w| w.sync_fails = true) as fn(&mut World)),
            ("/dev/loop5p1", |w| w.flush_fails = Some("/dev/loop5p1")),
            ("/dev/loop5:", |w| w.flush_fails = Some("/dev/loop5")),
        ] {
            let f = mounted_writable();
            change(&mut f.w());
            f.w().last_words = Some("final words");
            let (result, _) = f.unmount();
            let e = result.unwrap().unwrap_err().to_string();
            assert_eq!(f.take_log(), DOWN_WRITABLE, "{what}");
            f.assert_clean(what);
            let what = if what == "sync" { "/mnt/a:" } else { what };
            assert!(e.contains(what), "{what}: {e}");
            assert!(
                e.contains("/images/a.asif may be lost: ") && e.contains("(os error 5)"),
                "{e}"
            );
            assert!(e.ends_with("\nfinal words"), "{e}");
        }
    }

    #[test]
    fn a_loss_is_reported_even_if_a_later_step_fails() {
        for at in [2, 5, 6, 7, 8] {
            let f = mounted_writable();
            f.w().sync_fails = true;
            f.w().steps = 0;
            f.w().fault = Some((at, Fault::Fails));
            let e = f.unmount_err();
            assert!(e.contains("simulated failure"), "{at}: {e}");
            assert!(e.contains("/images/a.asif may be lost"), "{at}: {e}");
        }
    }

    #[test]
    fn a_failure_at_any_step_of_a_writable_mount_leaves_nothing() {
        for fault in [Fault::Fails, Fault::FailsAfterwards] {
            for at in 1..=8 {
                let f = Fake::with_fault(at, fault);
                let e = bring_up(&f, &writable_plan(), None)
                    .unwrap_err()
                    .to_string();
                assert!(e.contains("simulated failure"), "{fault:?} at {at}: {e}");
                assert!(!e.contains("undoing"), "{fault:?} at {at}: {e}");
                assert!(!e.contains("lost"), "{fault:?} at {at}: {e}");
                f.assert_clean(&format!("{fault:?} at {at}"));
            }
        }
    }

    #[test]
    fn unmount_saves_after_a_crash_at_any_step_of_a_writable_mount() {
        for fault in [Fault::Crash, Fault::CrashAfterwards] {
            for at in 1..=8 {
                let f = Fake::with_fault(at, fault);
                bring_up(&f, &writable_plan(), None).unwrap_err();
                f.restart();
                let context = format!("{fault:?} at {at}");
                let is_mounted =
                    |f: &Fake| f.w().mounts.iter().any(|m| m.point == Path::new(TARGET));
                let mounted = is_mounted(&f);
                if f.w().record.is_some() {
                    f.unmount_ok();
                }
                let log = f.take_log();
                assert_eq!(
                    log.contains(&DOWN_WRITABLE[0].into()),
                    mounted,
                    "{context}: {log:?}"
                );
                f.assert_clean(&context);
            }
        }
    }

    #[test]
    fn a_repeated_unmount_finishes_an_interrupted_one_and_saves_before() {
        use Fault::*;
        for fault in [Fails, FailsAfterwards, Crash, CrashAfterwards] {
            for at in 1..=8 {
                let f = mounted_writable();
                f.w().steps = 0;
                f.w().fault = Some((at, fault));
                let (first, _) = f.unmount();
                // Only the result counts for the loop device, not what losetup says.
                let silent = (at, fault) == (5, FailsAfterwards);
                assert_eq!(matches!(first, Ok(Ok(()))), silent, "{fault:?} at {at}");
                f.restart();
                if f.w().record.is_some() {
                    f.unmount_ok();
                    let log = f.take_log();
                    let detach = log.iter().position(|l| l == DOWN_WRITABLE[4]);
                    let flush = log.iter().rposition(|l| l == DOWN_WRITABLE[3]);
                    assert!(
                        detach.is_none() || flush.is_some_and(|n| Some(n) < detach),
                        "{log:?}"
                    );
                }
                f.assert_clean(&format!("{fault:?} at {at}"));
            }
        }
    }

    /// `umount -l` takes the file system out of the tree, but it lives on.
    #[test]
    fn a_detached_file_system_keeps_its_server() {
        let f = mounted_writable();
        f.w().mounts.retain(|m| m.point != Path::new(TARGET));
        f.w().loops.get_mut(&5).unwrap().users = 1;
        for _ in 0..2 {
            let e = f.unmount_err();
            assert!(e.contains("/dev/loop5: is still in use"), "{e}");
            let log = f.take_log();
            assert!(!log.contains(&"end server".into()), "{log:?}");
        }
        f.w().loops.get_mut(&5).unwrap().users = 0;
        f.unmount_ok();
        f.assert_clean("after the last user");
    }

    #[test]
    fn nothing_is_written_back_through_a_dead_server() {
        let f = mounted_writable();
        f.w().server = None;
        f.w().sync_fails = true;
        f.w().last_words = Some("it died");
        let (result, notes) = f.unmount();
        assert_eq!(result.unwrap().unwrap_err().to_string(), "it died");
        assert_eq!(notes, ["no server"]);
        assert_eq!(f.take_log(), DOWN);
        f.assert_clean("after unmount");
    }

    #[test]
    fn a_device_that_cannot_be_watched_is_not_unmounted() {
        let f = mounted_writable();
        f.w().can_hold = false;
        let e = f.unmount_err();
        assert!(e.contains("/dev/loop5p1: cannot open"), "{e}");
        assert!(f.is_intact());
    }

    #[test]
    fn writing_needs_the_kernel_module() {
        for apfs_fuse in [false, true] {
            let f = Fake::new();
            f.w().filesystems = "\text4\n";
            f.w().module_exists = false;
            if apfs_fuse {
                f.w().missing.remove("apfs-fuse");
            }
            let e = bring_up(&f, &writable_plan(), None)
                .unwrap_err()
                .to_string();
            assert!(e.contains("install linux-apfs-rw"), "{e}");
            assert!(!e.contains("apfs-fuse"), "{e}");
            assert_eq!(f.take_log(), Vec::<String>::new());
            f.assert_clean("nothing was started");
        }
    }

    // ------------------------------------------------------------ foreign devices and mounts

    #[test]
    fn a_loop_device_with_another_file_is_left_alone() {
        let f = mounted();
        // Everything was removed by hand, then the number was used again.
        f.w().mounts.retain(|m| m.point != Path::new(TARGET));
        let other = Loop::on("/home/user/other.img", "2 0:80\n");
        f.w().loops.insert(5, other.clone());
        let notes = f.unmount_ok();
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(
            notes[0].contains("/dev/loop5 no longer belongs"),
            "{notes:?}"
        );
        assert_eq!(f.take_log(), DOWN[2..]);
        assert_eq!(f.w().loops.remove(&5), Some(other));
        f.assert_clean("apart from the other device");
    }

    #[test]
    fn a_similar_backing_file_is_not_enough() {
        let similar = [
            "/run/asif-fuse/x.mnt/disk.raw (deleted)",
            "/run/asif-fuse/x.mnt/disk.raw\n",
            "/disk.raw",
            "",
        ];
        for file in similar {
            let f = mounted();
            f.w().mounts.retain(|m| m.point != Path::new(TARGET));
            f.w().loops.get_mut(&5).unwrap().file = file.into();
            f.unmount_ok();
            assert!(f.w().loops.contains_key(&5), "{file:?}");
        }
    }

    #[test]
    fn device_and_inode_of_the_backing_file_count_if_they_are_known() {
        for (query, ours) in [
            ("2 0:80\n", true),
            ("3 0:80\n", false),
            ("2 0:81\n", false),
            // The question had no answer.
            ("", true),
            ("0:80\n", true),
            ("- 0:80\n", true),
            ("2 unknown\n", true),
            ("2 0:\n", true),
            ("2 0:80:1\n", true),
            ("2 0:81 1\n", true),
            // Padded and escaped by util-linux before 2.40.
            ("2 \\x20\\x20\\x20\\x20\\x20\\x20\\x200:80\\x20\n", true),
            ("2 \\x20\\x20\\x20\\x20\\x20\\x20\\x200:81\\x20\n", false),
            ("3 \\x20\\x20\\x20\\x20\\x20\\x20\\x200:80\\x20\n", false),
            // Broken escapes are no answer.
            ("2 \\x2\n", true),
            ("2 \\xZZ0:81\n", true),
        ] {
            let f = mounted();
            f.w().mounts.retain(|m| m.point != Path::new(TARGET));
            let s = f.w().record.clone().unwrap();
            f.w().loops.get_mut(&5).unwrap().query = query.into();
            let devices = our_devices(&f, &s).unwrap();
            assert_eq!(devices.len(), usize::from(ours), "{query:?}");
        }
        let f = mounted();
        f.w().missing.insert("losetup");
        assert!(f.is_intact(), "the path alone must do then");
    }

    #[test]
    fn a_loop_device_that_is_replaced_at_the_last_moment_is_left_alone() {
        let f = mounted();
        f.w().on_hold = Some(|w| {
            w.loops
                .insert(5, Loop::on("/home/user/other.img", "9 1:1\n"));
        });
        f.unmount_ok();
        let log = f.take_log();
        assert!(!log.iter().any(|l| l.contains("--detach")), "{log:?}");
        assert!(!f.w().loops.remove(&5).unwrap().autoclear);
        f.assert_clean("apart from the other device");
    }

    #[test]
    fn a_loop_device_that_cannot_be_opened_is_only_a_problem_if_it_is_ours() {
        let f = mounted();
        f.w().can_hold = false;
        let e = f.unmount_err();
        assert!(e.contains("/dev/loop5: cannot open"), "{e}");
        f.w().on_hold = Some(|w| {
            w.loops.remove(&5);
        });
        f.unmount_ok();
        f.assert_clean("it was gone");
    }

    #[test]
    fn a_foreign_mount_on_the_directory_is_never_unmounted() {
        let foreign = [
            entry(TARGET, "0:50", "tmpfs", "/dev/loop5p1"),
            entry(TARGET, "259:6", "apfs", "/dev/loop6p1"),
            entry(TARGET, "0:51", "fuse", "/dev/loop6p1"),
            entry(TARGET, "0:52", "fuse", "/dev/loop55p1"),
        ];
        for other in foreign {
            let f = mounted();
            f.w().mounts.push(other.clone());
            let e = f.unmount_err();
            assert!(e.contains("mounted on top"), "{e}");
            assert!(!f.is_intact());
            f.w()
                .mounts
                .retain(|m| m.point != Path::new(TARGET) || *m == other);
            let e = f.unmount_err();
            assert!(e.contains("does not come from the image"), "{e}");
            assert_eq!(f.take_log(), Vec::<String>::new());
            assert!(f.w().mounts.contains(&other));
        }
    }

    /// A world whose only APFS driver is apfs-fuse.
    fn with_apfs_fuse() -> Fake {
        let f = Fake::new();
        f.w().filesystems = "\text4\n";
        f.w().module_exists = false;
        f.w().missing.remove("apfs-fuse");
        f
    }

    /// Anybody can mount a FUSE file system and choose its source name.
    #[test]
    fn a_fuse_mount_that_only_claims_our_device_is_foreign() {
        for name in ["/dev/loop5p1", "/dev/loop5"] {
            for fuse_driver in [false, true] {
                let f = if fuse_driver {
                    with_apfs_fuse()
                } else {
                    Fake::new()
                };
                let fake = entry_of(1000, "/home/user/x", "0:95", "fuse", name);
                f.w().mounts.push(fake.clone());
                let context = format!("{name}, apfs-fuse: {fuse_driver}");
                // It survives a rollback and does not block unmounting.
                f.w().fault = Some((7, Fault::Fails));
                let e = bring_up(&f, &plan(), None).unwrap_err().to_string();
                assert!(!e.contains("undoing"), "{context}: {e}");
                assert!(f.w().mounts.contains(&fake), "{context}: rollback");
                f.restart();
                bring_up(&f, &plan(), None).unwrap();
                f.unmount_ok();
                assert!(f.w().mounts.contains(&fake), "{context}: unmount");
                f.w().mounts.retain(|m| *m != fake);
                f.assert_clean(&context);
            }
        }
    }

    #[test]
    fn root_mounts_of_other_fuse_programs_are_foreign() {
        // The kernel module was used, so no FUSE file system can be ours.
        let f = mounted();
        let other = entry("/mnt/x", "0:95", "fuse", "/dev/loop5p1");
        f.w().mounts.push(other.clone());
        f.unmount_ok();
        assert!(f.w().mounts.contains(&other));
        // Another one than the one that we have recorded.
        let f = with_apfs_fuse();
        bring_up(&f, &plan(), None).unwrap();
        f.w().mounts.push(other.clone());
        f.unmount_ok();
        assert!(f.w().mounts.contains(&other));
    }

    #[test]
    fn mounts_of_apfs_fuse_are_cleaned_up_at_every_step() {
        // The last step records the device number of the new file system.
        for fault in [Fault::Fails, Fault::FailsAfterwards] {
            for at in 1..=8 {
                let f = with_apfs_fuse();
                f.w().fault = Some((at, fault));
                bring_up(&f, &plan(), None).unwrap_err();
                f.assert_clean(&format!("{fault:?} at {at}"));
            }
        }
        for fault in [Fault::Crash, Fault::CrashAfterwards] {
            for at in 1..=8 {
                let f = with_apfs_fuse();
                f.w().fault = Some((at, fault));
                bring_up(&f, &plan(), None).unwrap_err();
                f.restart();
                if f.w().record.is_some() {
                    f.unmount_ok();
                }
                f.assert_clean(&format!("{fault:?} at {at}"));
            }
        }
        let f = with_apfs_fuse();
        f.w().mount_goes_to = Some("/etc");
        let e = bring_up(&f, &plan(), None).unwrap_err().to_string();
        assert!(e.contains("did not appear"), "{e}");
        f.assert_clean("mounted elsewhere");
    }

    #[test]
    fn a_second_mount_of_the_file_system_blocks_unmounting() {
        let f = mounted();
        let copy = entry("/mnt/copy", "259:5", "apfs", "/dev/loop5p1");
        f.w().mounts.push(copy);
        let e = f.unmount_err();
        assert!(e.contains("also mounted on /mnt/copy"), "{e}");
        assert_eq!(f.take_log(), Vec::<String>::new());
        assert!(f.is_intact());
    }

    #[test]
    fn a_loop_device_in_use_elsewhere_is_reported_and_released_later() {
        let f = mounted();
        f.w().loops.get_mut(&5).unwrap().users = 1;
        let begin = f.now();
        for _ in 0..2 {
            let e = f.unmount_err();
            assert!(e.contains("/dev/loop5: is still in use"), "{e}");
            assert!(f.w().server.is_some(), "it still needs the content");
        }
        assert!(f.now() - begin < 3 * DEVICE_TIMEOUT);
        f.w().loops.get_mut(&5).unwrap().users = 0;
        f.unmount_ok();
        f.assert_clean("after the last user");
    }

    // ------------------------------------------------------------ devices

    #[test]
    fn only_loop_and_a_number_names_a_loop_device() {
        let device = Device::loop_device(OsStr::new("loop12")).unwrap();
        assert_eq!(device.node, Path::new("/dev/loop12"));
        assert_eq!(device.sys, Path::new("/sys/block/loop12"));
        let partition = device.partition(3);
        assert_eq!(partition.node, Path::new("/dev/loop12p3"));
        assert_eq!(partition.sys, Path::new("/sys/block/loop12/loop12p3"));
        for name in [
            "loop",
            "loop+1",
            "loop1p1",
            "loop1/..",
            "sda",
            "loop-control",
        ] {
            assert_eq!(Device::loop_device(OsStr::new(name)), None, "{name}");
        }
    }

    #[test]
    fn partitions_and_nodes_may_appear_late() {
        let f = Fake::new();
        f.w().partitions_from = Duration::from_secs(2);
        f.w().nodes_from = Duration::from_secs(4);
        bring_up(&f, &plan(), None).unwrap();
        assert!(f.now() >= Duration::from_secs(4));
    }

    #[test]
    fn missing_or_wrong_nodes_end_the_wait_after_five_seconds() {
        let (e, log) = refused(|w| w.partitions_from = Duration::MAX);
        assert!(e.contains("/dev/loop5p1: the kernel did not find"), "{e}");
        assert_eq!(log[6], DOWN[1]);
        let (e, _) = refused(|w| w.nodes_from = Duration::MAX);
        assert!(e.contains("/dev/loop5p1: the device node did not"), "{e}");
        let (e, _) = refused(|w| w.wrong_nodes = true);
        assert!(e.contains("/dev/loop5p1: the device node did not"), "{e}");
        let f = Fake::new();
        f.w().partitions_from = Duration::MAX;
        bring_up(&f, &plan(), None).unwrap_err();
        let waited = f.now();
        assert!(waited >= Duration::from_secs(5) && waited < Duration::from_secs(6));
    }

    #[test]
    fn only_a_loop_device_on_our_file_is_accepted_from_losetup() {
        for text in [
            "",
            "/dev/loop0\n",
            "/dev/loop6",
            "/dev/sda",
            "loop5",
            "/dev/loop5p1",
        ] {
            let (e, log) = refused(|w| w.losetup_says = Some(text));
            assert!(e.contains("losetup reported"), "{text}: {e}");
            assert!(!log.iter().any(|l| l.starts_with("mount")), "{log:?}");
        }
    }

    #[test]
    fn a_mount_that_ends_up_elsewhere_is_undone() {
        let (e, log) = refused(|w| w.mount_goes_to = Some("/etc"));
        assert!(
            e.contains("/mnt/a: the APFS file system did not appear"),
            "{e}"
        );
        assert!(log.contains(&"unmount /etc".into()), "{log:?}");
    }

    #[test]
    fn an_interruption_undoes_everything() {
        for step in 0..=7 {
            let (e, _) = refused(|w| w.interrupt_at_step = Some(step));
            assert!(e.contains("interrupted"), "{step}: {e}");
        }
        let (e, _) = refused(|w| {
            w.interrupt_at_step = Some(6);
            w.partitions_from = Duration::MAX;
        });
        assert!(e.contains("interrupted"), "{e}");
    }

    // ------------------------------------------------------------ drivers and command lines

    #[test]
    fn the_kernel_module_is_loaded_if_needed() {
        let f = Fake::new();
        // A similar name is not enough.
        f.w().filesystems = "nodev\tapfsx\n\text4\n";
        f.w().missing.remove("apfs-fuse");
        assert_eq!(find_backend(&f, false).unwrap(), Backend::Kernel);
        assert_eq!(find_backend(&f, true).unwrap(), Backend::Kernel);
        f.w().filesystems = "nodev\tapfsx\n\text4\n";
        f.w().module_exists = false;
        assert_eq!(find_backend(&f, false).unwrap(), Backend::ApfsFuse);
    }

    #[test]
    fn apfs_fuse_replaces_a_missing_kernel_module() {
        let f = Fake::new();
        f.w().filesystems = "\text4\n";
        f.w().module_exists = false;
        f.w().missing.remove("apfs-fuse");
        let e = find_backend(&f, true).unwrap_err().to_string();
        assert!(e.contains("install linux-apfs-rw"), "{e}");
        bring_up(&f, &plan(), None).unwrap();
        let log = f.take_log();
        assert_eq!(
            log[6],
            "apfs-fuse -o ro,nosuid,nodev,allow_other,default_permissions,vol=0,uid=1000,\
             gid=1000 /dev/loop5p1 /mnt/a"
        );
        assert!(f.is_intact());
        f.unmount_ok();
        f.assert_clean("after unmount");
    }

    #[test]
    fn without_any_driver_nothing_is_started() {
        let (e, log) = refused(|w| {
            w.filesystems = "\text4\n";
            w.module_exists = false;
        });
        assert!(
            e.contains("linux-apfs-rw") && e.contains("apfs-fuse"),
            "{e}"
        );
        assert!(e.contains("Module apfs not found"), "{e}");
        assert_eq!(log, Vec::<String>::new());
        // Without modprobe as well.
        let (e, _) = refused(|w| {
            w.filesystems = "";
            w.missing.insert("modprobe");
        });
        assert!(e.contains("linux-apfs-rw"), "{e}");
        assert!(
            e.contains("`modprobe` is not installed; it is part of kmod"),
            "{e}"
        );
    }

    #[test]
    fn missing_programs_are_reported_with_their_package() {
        for name in ["losetup", "mount"] {
            let (e, _) = refused(|w| {
                w.missing.insert(name);
            });
            let want = format!("`{name}` is not installed; it is part of util-linux");
            assert!(e.contains(&want), "{e}");
        }
    }

    #[test]
    fn messages_of_failed_programs_are_passed_on() {
        let (e, _) = refused(|w| w.fault = Some((7, Fault::Fails)));
        assert!(e.starts_with("cannot mount the APFS file system: "), "{e}");
        let want = "`mount` failed (exit status: 32): mount: simulated failure";
        assert!(e.ends_with(want), "{e}");
    }

    fn command(b: Backend, o: &MountOpts) -> String {
        let args = mount_args(b, Path::new("DEV"), Path::new("a dir"), o).unwrap();
        let args: Vec<_> = args.iter().map(|a| a.to_str().unwrap()).collect();
        args.join("|")
    }

    #[test]
    fn mount_command_of_the_kernel_module() {
        let mut o = options();
        assert_eq!(
            command(Backend::Kernel, &o),
            "mount|-t|apfs|-o|ro,nosuid,nodev,vol=0,uid=1000,gid=1000|DEV|a dir"
        );
        o.writable = true;
        o.volume = 3;
        assert_eq!(
            command(Backend::Kernel, &o),
            "mount|-t|apfs|-o|readwrite,nosuid,nodev,vol=3,uid=1000,gid=1000|DEV|a dir"
        );
        o.owner = None;
        o.writable = false;
        assert_eq!(
            command(Backend::Kernel, &o),
            "mount|-t|apfs|-o|ro,nosuid,nodev,vol=3|DEV|a dir"
        );
    }

    #[test]
    fn apfs_fuse_is_never_asked_to_write() {
        let mut o = options();
        o.owner = None;
        let want = "apfs-fuse|-o|ro,nosuid,nodev,allow_other,default_permissions,vol=0|DEV|a dir";
        assert_eq!(command(Backend::ApfsFuse, &o), want);
        o.writable = true;
        let e = mount_args(Backend::ApfsFuse, Path::new("D"), Path::new("M"), &o).unwrap_err();
        assert!(e.to_string().contains("apfs-fuse cannot write"), "{e}");
    }

    #[test]
    fn owner_comes_from_sudo() {
        let of = |keep, uid: Option<&str>, gid: Option<&str>| {
            owner(keep, uid.map(Into::into), gid.map(Into::into)).map_err(|e| e.to_string())
        };
        assert_eq!(of(false, Some("1000"), Some("985")), Ok(Some((1000, 985))));
        assert_eq!(of(true, Some("1000"), Some("985")), Ok(None));
        assert_eq!(of(false, None, None), Ok(None));
        for (uid, gid) in [
            (Some("1000"), None),
            (None, Some("1000")),
            (Some("1000,suid"), Some("1000")),
            (Some("1000"), Some("-1")),
            (Some(""), Some("1000")),
        ] {
            let e = of(false, uid, gid).unwrap_err();
            assert!(e.contains("SUDO_UID"), "{e}");
        }
    }

    #[test]
    fn only_root_can_mount() {
        require_root(0).unwrap();
        let e = require_root(1000).unwrap_err().to_string();
        assert!(e.contains("sudo") && e.contains("`asif attach`"), "{e}");
    }
}
