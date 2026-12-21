//! Helpers for unit tests that mount FUSE file systems inside the test process.

use std::fs::OpenOptions;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::common::skip;
use crate::mounts;

/// False after reporting a skip if FUSE cannot be used; `ASIF_REQUIRE_FUSE=1` makes that fail.
pub fn fuse_available() -> bool {
    let Err(reason) = check_fuse("/dev/fuse", "fusermount3") else {
        return true;
    };
    assert!(
        std::env::var_os("ASIF_REQUIRE_FUSE").is_none_or(|v| v != "1"),
        "ASIF_REQUIRE_FUSE=1, but {reason}"
    );
    skip(&reason);
    false
}

fn check_fuse(device: &str, helper: &str) -> Result<(), String> {
    let opened = OpenOptions::new().read(true).write(true).open(device);
    opened.map_err(|e| format!("{device} is not usable: {e}"))?;
    let run = Command::new(helper).arg("-V").output();
    run.map_err(|e| format!("{helper} is not usable: {e}"))?;
    Ok(())
}

#[test]
fn fuse_needs_the_device_and_the_helper() {
    let e = check_fuse("/does/not/exist", "true").unwrap_err();
    assert!(e.contains("/does/not/exist is not usable"), "{e}");
    let e = check_fuse("/dev/null", "no-such-helper").unwrap_err();
    assert!(e.contains("no-such-helper is not usable"), "{e}");
    check_fuse("/dev/null", "true").unwrap();
}

/// Ends the FUSE connection behind a mount when dropped and removes the mount.
///
/// A test process that waits for its own unserved mount cannot even be killed, and everybody
/// else who touches the mount hangs as well. Only aborting the connection resolves that.
pub struct AbortOnDrop {
    dir: PathBuf,
    control: PathBuf,
}

impl AbortOnDrop {
    /// `dir` is the canonical path of a mount of ours.
    pub fn new(dir: &Path) -> Self {
        let mount = mounts::topmost(dir).unwrap().expect("not mounted");
        assert!(mount.is_ours());
        let minor = mount.device.split_once(':').unwrap().1;
        AbortOnDrop {
            dir: dir.into(),
            control: format!("/sys/fs/fuse/connections/{minor}/abort").into(),
        }
    }
}

impl AbortOnDrop {
    /// End the connection, but keep the dead mount.
    pub fn abort(&self) {
        let _ = std::fs::write(&self.control, "1");
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        // Gone already if the mount ended in order.
        let ours = |m: mounts::MountEntry| m.is_ours();
        if mounts::topmost(&self.dir).is_ok_and(|m| m.is_some_and(ours)) {
            self.abort();
            let _ = mounts::detach(&self.dir);
        }
    }
}
