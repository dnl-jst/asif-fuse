//! `scripts/root-tests.sh` ends processes and removes mounts as root. These tests make sure that
//! it never selects anything outside its own directory. All commands that change something are
//! replaced, so nothing can happen even if that fails.

use std::fs;
use std::io::Write;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::process::{Command, Stdio};

/// Load the functions of the script, replace the dangerous commands and run `code` with `args`.
fn with_functions(code: &str, args: &[&str]) -> String {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/root-tests.sh");
    let setup = r#"
        for f in umount losetup rm kill sleep; do eval "$f() { echo \"CALLED $f \$*\"; }"; done
        source "$SCRIPT" || exit 9
    "#;
    let o = Command::new("timeout")
        .args(["-k", "5", "60", "bash", "-c", &format!("{setup}{code}")])
        .arg("bash")
        .env("SCRIPT", script)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(
        o.status.success() && err.is_empty(),
        "{:?}: {err}",
        o.status
    );
    String::from_utf8(o.stdout).unwrap()
}

const SELECT: &str = r#"
    [ "$1" = unset ] && unset work || work=$2
    our_processes; our_mounts '='; our_mounts '!='; our_loops; left_over; true
"#;
const REMOVE: &str = r#"
    [ "$1" = unset ] && unset work || work=$2
    ! remove_left_over || echo "reported success"
    ! remove_work_dir || echo "reported success"
    hold_loops; detach_loops; true
"#;

fn assert_harmless(kind: &str, work: &str) {
    let selected = with_functions(SELECT, &[kind, work]);
    assert_eq!(selected, "", "{kind} {work:?}");
    let removed = with_functions(REMOVE, &[kind, work]);
    assert!(!removed.contains("CALLED"), "{kind} {work:?}: {removed}");
    assert!(!removed.contains("success"), "{kind} {work:?}: {removed}");
    assert!(removed.contains("refusing"), "{kind} {work:?}: {removed}");
}

#[test]
fn odd_directories_select_and_remove_nothing() {
    assert_harmless("unset", "");
    for work in [
        "",
        "/",
        "/var/tmp",
        "/var/tmp/",
        "/proc",
        "/sys",
        ".",
        "/var/tmp/asif-root-tests.",
        "/var/tmp/asif-root-tests.*",
        "/var/tmp/asif-root-tests.AAAAAAAA/..",
        "/var/tmp/asif-root-tests.AAAAAAAA/../..",
        "/tmp/asif-root-tests.AAAAAAAA",
        "x\n/var/tmp/asif-root-tests.AAAAAAAA",
        // Right, but it does not exist.
        "/var/tmp/asif-root-tests.AAAAAAAA",
    ] {
        assert_harmless("set", work);
    }
}

#[test]
fn links_and_directories_of_others_are_refused() {
    if rustix::process::geteuid().is_root() {
        let _ = writeln!(std::io::stderr(), "skipped: root owns the directory here");
        return;
    }
    let dir = tempfile::Builder::new()
        .prefix("asif-root-tests.")
        .rand_bytes(8)
        .tempdir_in("/var/tmp")
        .unwrap();
    assert_harmless("set", dir.path().to_str().unwrap());
    let link = dir.path().with_file_name(format!(
        "asif-root-tests.L{:07}",
        std::process::id() % 10_000_000
    ));
    symlink("/", &link).unwrap();
    let result = std::panic::catch_unwind(|| assert_harmless("set", link.to_str().unwrap()));
    fs::remove_file(&link).unwrap();
    result.unwrap();
}
