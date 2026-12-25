//! `scripts/root-tests.sh` ends processes and removes mounts as root. These tests make sure that
//! it never selects anything outside its own directory. All commands that change something are
//! replaced, so nothing can happen even if that fails.
//!
//! The complete script runs as well, against a test program that no signal can end. That happens
//! in namespaces of its own, where the user counts as root, sees no other processes and has an
//! empty /var/tmp.

#[path = "../../asif/tests/common/mod.rs"]
mod common;

use std::fs::{self, File};
use std::io::Write;
use std::os::unix::fs::{FileExt, OpenOptionsExt, PermissionsExt, symlink};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use common::ImageBuilder;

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
    hold_loops; detach_loops
    tests_pid=; stop_tests; kill_servers; remember; still_running
    unmount_all '='; unmount_all '!='; bounded 5 umount /nowhere
    [ "${#known[@]}" = 0 ] || echo "success: ${known[*]}"
    true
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

/// A large environment must not hide a process. Whoever looks only for the first match closes
/// the pipe early, and with pipefail the writer that gets SIGPIPE makes that look like no match.
#[test]
fn processes_with_a_large_environment_are_ours() {
    let code = r#"
        work=/nowhere/work
        is_work_dir() { :; }
        pad=$(printf '%0100000d' 0)
        env -i "TMPDIR=$work" P1=$pad P2=$pad P3=$pad P4=$pad P5=$pad P6=$pad sleep 30 &
        pid=$!
        until [ "$(tr '\0' ' ' < /proc/$pid/cmdline)" = "sleep 30 " ]; do command sleep 0.01; done
        found=" $(our_processes | tr '\n' ' ') "
        command kill $pid
        case $found in *" $pid "*) echo found ;; *) echo "missed $pid in$found" ;; esac
    "#;
    assert_eq!(with_functions(code, &[]), "found\n");
}

/// A second signal while cleaning up must not end the cleanup. `timeout --foreground` and sudo
/// pass on the signal that the terminal sends to the script as well, so it often comes twice,
/// and a user may press Control-C again.
#[test]
fn a_second_signal_does_not_end_the_cleanup() {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/root-tests.sh");
    for (first, status) in [("INT", 130), ("TERM", 143), ("HUP", 129), ("PIPE", 141)] {
        // Only the functions are loaded, and the cleanup is replaced: nothing is touched.
        let code = format!(
            r#"
            source "$SCRIPT" || exit 9
            set_traps
            clean_up() {{
                echo begun
                for s in INT TERM HUP PIPE; do kill -s $s $$; done
                echo ended
            }}
            kill -s {first} $$
            while :; do sleep 0.1; done
            "#
        );
        let o = Command::new("timeout")
            .args(["-k", "5", "20", "bash", "-c", &code])
            .env("SCRIPT", &script)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let out = String::from_utf8_lossy(&o.stdout);
        let err = String::from_utf8_lossy(&o.stderr);
        assert_eq!(out, "begun\nended\n", "{first}: {err}");
        assert_eq!(o.status.code(), Some(status), "{first}: {err}");
    }
}

/// A signal that arrives as the script ends must not skip the cleanup. Signals are ignored
/// before the cleanup begins, which then gets the status with which the script ended, also when
/// a signal ended it.
#[test]
fn a_signal_at_the_end_does_not_skip_the_cleanup() {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/root-tests.sh");
    let ends = [
        ("exit 3", 3),
        ("kill -s INT $$", 130),
        ("kill -s TERM $$", 143),
    ];
    for (end, status) in ends {
        for signal in ["INT", "TERM", "HUP", "PIPE"] {
            // Only the functions are loaded, and the cleanup is replaced: nothing is touched.
            // The replacement is hit by a signal as soon as it begins.
            let code = format!(
                r#"
                source "$SCRIPT" || exit 9
                set_traps
                clean_up() {{
                    kill -s {signal} $$
                    echo "cleaned up after ${{1-nothing}}"
                    exit "$1"
                }}
                {end}
                while :; do sleep 0.1; done
                "#
            );
            let o = Command::new("timeout")
                .args(["-k", "5", "20", "bash", "-c", &code])
                .env("SCRIPT", &script)
                .stdin(Stdio::null())
                .output()
                .unwrap();
            let out = String::from_utf8_lossy(&o.stdout);
            let err = String::from_utf8_lossy(&o.stderr);
            let what = format!("{end}, then {signal}: {err}");
            assert_eq!(out, format!("cleaned up after {status}\n"), "{what}");
            assert_eq!(o.status.code(), Some(status), "{what}");
        }
    }
}

// ---------------------------------------------------------------- tests that cannot be ended

const STUCK: &str = "ASIF_TEST_GET_STUCK";

/// Not a test, but what the script runs instead of the root tests: it waits for a server that
/// has accepted its request and cannot answer it, so not even SIGKILL ends it. With `foreign` the
/// servers do not look like ours, so the script must leave them alone.
#[test]
#[ignore = "only started by the tests of the script"]
fn get_stuck() {
    let Some(kind) = std::env::var_os(STUCK) else {
        return;
    };
    let foreign = kind == "foreign";
    let dir = match foreign {
        true => Path::new("/var/tmp/foreign").to_owned(),
        false => Path::new(&std::env::var_os("TMPDIR").unwrap()).join("stuck"),
    };
    for name in ["", "state", "a", "b"] {
        fs::create_dir(dir.join(name)).unwrap();
        fs::set_permissions(dir.join(name), fs::Permissions::from_mode(0o700)).unwrap();
    }
    // An image in an image: the first server can only answer with the help of the second.
    let inner = ImageBuilder::new().full(2, &[7; 32768]).build();
    let mut outer = ImageBuilder::new().size_sectors(64 * 64);
    for (n, chunk) in inner.chunks(32768).enumerate() {
        let mut data = chunk.to_vec();
        data.resize(32768, 0);
        outer = outer.full(n as u64, &data);
    }
    fs::write(dir.join("outer.asif"), outer.build()).unwrap();
    let attach = |image: &str, at: &str| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_asif"));
        c.arg("attach").arg(dir.join(image)).arg(dir.join(at));
        c.env("ASIF_STATE_DIR", dir.join("state"));
        if foreign {
            c.env_remove("TMPDIR");
        }
        assert!(c.status().unwrap().success(), "{image}");
    };
    attach("outer.asif", "a");
    attach("a/disk.raw", "b");
    // The second server reads the inner image through the page cache, and what is in there it
    // answers without the first server. Readahead while attaching may have read any part of it,
    // depending on the kernel and on timing; reading all of it is the worst case.
    let mut cached = File::open(dir.join("a/disk.raw")).unwrap();
    std::io::copy(&mut cached, &mut std::io::sink()).unwrap();
    let second = Command::new("pkill")
        .args(["-STOP", "-f", "__serve .*/outer.asif"])
        .status();
    assert!(second.unwrap().success());
    // It stops only when one of its threads handles the signal. Until then the others still
    // answer requests, and under load that can take a while.
    let first = server_of(&dir.join("outer.asif")).unwrap();
    wait_until("the first server stops", 10, || {
        let states = thread_states(&first);
        let stopped = !states.is_empty() && states.iter().all(|&s| s == 'T');
        (stopped, format!("first server {first}: {states:?}"))
    });
    // Only the first server can fill the page cache, so now this empties it for good. Pages it
    // has not answered yet stay locked and make readers wait as well.
    rustix::fs::fadvise(&cached, 0, None, rustix::fs::Advice::DontNeed).unwrap();
    // Closing it would wait for the first server; it is closed when the process ends.
    std::mem::forget(cached);
    // The script and its tests wait for this. A signal ends us until our read waits in the
    // kernel: with O_DIRECT, FUSE waits for the answer without letting signals in. The second
    // server waiting as well shows that it has to ask the first one.
    let server = dir.join("a/disk.raw");
    std::thread::spawn(move || {
        // A panic here only shows in the log; the test waits for `is-stuck` in vain then.
        wait_until("our read and the second server wait", 15, || {
            let ours = thread_states("self");
            let second = server_of(&server).map(|p| (thread_states(&p), p));
            let waits = ours.contains(&'D') && second.as_ref().is_some_and(|s| s.0.contains(&'D'));
            (
                waits,
                format!("ours: {ours:?}, second server (states, pid): {second:?}"),
            )
        });
        println!("STUCK");
        let _ = std::io::stdout().flush();
        fs::write("/var/tmp/is-stuck", "").unwrap();
    });
    // Waiting for the page cache could be ended.
    let direct = rustix::fs::OFlags::DIRECT.bits().cast_signed();
    let mut options = File::options();
    options.read(true).custom_flags(direct);
    let disk = options.open(dir.join("b/disk.raw")).unwrap();
    let read = disk.read_at(&mut [0; 4096], 2 * 32768);
    panic!("the read was answered, so nothing got stuck: {read:?}");
}

/// Wait until `check` says yes; after `seconds`, panic with what it saw last.
fn wait_until(what: &str, seconds: u64, mut check: impl FnMut() -> (bool, String)) {
    let begin = Instant::now();
    loop {
        let (done, seen) = check();
        if done {
            return;
        }
        if begin.elapsed() > Duration::from_secs(seconds) {
            panic!("waited {seconds} s in vain until {what}; last seen: {seen}");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The states of the threads of process `pid` (a number or `self`), such as D for waiting in
/// the kernel and T for stopped.
fn thread_states(pid: &str) -> Vec<char> {
    let Ok(tasks) = fs::read_dir(format!("/proc/{pid}/task")) else {
        return vec![];
    };
    let state = |task: fs::DirEntry| {
        let stat = fs::read_to_string(task.path().join("stat")).ok()?;
        // The name in field 2 may contain anything.
        stat.rsplit_once(") ")?.1.chars().next()
    };
    tasks.flatten().filter_map(state).collect()
}

/// The pid of the server of `image`.
fn server_of(image: &Path) -> Option<String> {
    let image = image.as_os_str().as_encoded_bytes();
    fs::read_dir("/proc").ok()?.flatten().find_map(|entry| {
        let cmdline = fs::read(entry.path().join("cmdline")).unwrap_or_default();
        let args: Vec<&[u8]> = cmdline.split(|&b| b == 0).collect();
        let found = args.get(1) == Some(&&b"__serve"[..]) && args.get(2) == Some(&image);
        found.then(|| entry.file_name().to_string_lossy().into_owned())
    })
}

/// How the script is told to end.
#[derive(Debug, Clone, Copy, PartialEq)]
enum End {
    Limit,
    ControlC,
    ClosedTerminal,
}

/// Closed when dropped.
struct Terminal(Child);

impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Run the script with [`get_stuck`] in a terminal. Returns its exit status, its log and what is
/// left in /var/tmp; `None` after reporting a skip.
fn run_stuck(kind: &str, end: End) -> Option<(String, String, String)> {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let write = |name: &str, text: &str| {
        let path = root.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, text).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    };
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/root-tests.sh");
    let mut script = fs::read_to_string(script).unwrap();
    let limit = if end == End::Limit { 3 } else { 600 };
    for (name, value) in [("LIMIT", limit), ("GRACE", 2)] {
        let line = script.lines().find(|l| l.starts_with(&format!("{name}=")));
        if let Some(line) = line.map(String::from) {
            script = script.replacen(&line, &format!("{name}={value}"), 1);
        }
    }
    write("repo/scripts/root-tests.sh", &script);
    write("repo/Cargo.toml", "");
    write("repo/crates/asif-cli/x", "");
    let me = std::env::current_exe().unwrap();
    write(
        "stuck-tests",
        &format!(
            "#!/bin/sh\nexec env {STUCK}={kind} {} --ignored --exact get_stuck --nocapture\n",
            me.display()
        ),
    );
    write(
        "bin/cargo",
        &format!(
            "#!/bin/sh\necho '{{\"name\":\"mount_root\",\"executable\":\"{}/stuck-tests\"}}'\n",
            root.display()
        ),
    );
    // Changing the user is not possible here.
    write("runuser", "#!/bin/sh\nshift 3\nexec \"$@\"\n");
    write(
        "inside.sh",
        &format!(
            "trap : INT HUP
            cd {root} || exit
            mount -t tmpfs none /var/tmp && mount --bind bin /usr/local/bin &&
                mount --bind runuser \"$(command -v runuser)\" && [ -w /dev/fuse ] || exit
            touch namespace
            (while [ ! -e /var/tmp/is-stuck ]; do sleep 0.1; done; touch is-stuck) &
            env -u SUDO_USER timeout --foreground -s KILL 60 bash repo/scripts/root-tests.sh log
            echo $? > status.new
            ls -d /var/tmp/asif-root-tests.* > left 2>/dev/null
            mv status.new status",
            root = root.display()
        ),
    );
    let inside = format!(
        "exec unshare --user --map-root-user --mount --pid --fork --mount-proc bash {}/inside.sh",
        root.display()
    );
    let terminal = Command::new("script")
        .args(["-qefc", &inside, "/dev/null"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    let mut terminal = Terminal(terminal.unwrap());
    let begin = Instant::now();
    let wait_for = |name: &str, seconds: u64| {
        while !root.join(name).exists() {
            if begin.elapsed() > Duration::from_secs(seconds) {
                return false;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        true
    };
    if !wait_for("namespace", 10) {
        common::skip_without_namespaces("no user namespace with mounts and FUSE");
        return None;
    }
    let read = |name: &str| fs::read_to_string(root.join(name)).unwrap_or_default();
    assert!(wait_for("is-stuck", 30), "{}", read("log"));
    match end {
        End::Limit => {}
        End::ControlC => terminal
            .0
            .stdin
            .as_mut()
            .unwrap()
            .write_all(b"\x03")
            .unwrap(),
        End::ClosedTerminal => terminal.0.kill().unwrap(),
    }
    // Longer than the time after which the script is killed from inside.
    let ended = wait_for("status", 100);
    drop(terminal);
    assert!(ended, "{end:?}: nothing has ended\n{}", read("log"));
    Some((read("status").trim().into(), read("log"), read("left")))
}

fn assert_ends_stuck_tests(end: End, status: &str) {
    let Some((found, log, left)) = run_stuck("ours", end) else {
        return;
    };
    assert_eq!(
        found, status,
        "{end:?}: 137 means that it was killed\n{log}"
    );
    assert!(log.contains("ending server"), "{end:?}: {log}");
    // Without their servers the tests end, so nothing is left to be killed one by one.
    assert!(!log.contains("left over: process"), "{end:?}: {log}");
    assert!(!log.contains("could not"), "{end:?}: {log}");
    assert_eq!(left, "", "{end:?}: {log}");
}

#[test]
fn stuck_tests_end_at_the_time_limit() {
    assert_ends_stuck_tests(End::Limit, "124");
}

#[test]
fn stuck_tests_end_with_control_c() {
    assert_ends_stuck_tests(End::ControlC, "130");
}

#[test]
fn stuck_tests_end_with_the_terminal() {
    assert_ends_stuck_tests(End::ClosedTerminal, "129");
}

#[test]
fn what_cannot_be_ended_is_reported_and_kept() {
    for (end, status) in [(End::Limit, "124"), (End::ControlC, "130")] {
        let Some((found, log, left)) = run_stuck("foreign", end) else {
            return;
        };
        assert_eq!(
            found, status,
            "{end:?}: 137 means that it was killed\n{log}"
        );
        assert!(
            log.contains("could not remove everything"),
            "{end:?}: {log}"
        );
        let reported = log
            .lines()
            .any(|l| l.starts_with("still running: process ") && l.contains("get_stuck"));
        assert!(reported, "{end:?}: {log}");
        assert!(!log.contains("ending server"), "{end:?}: {log}");
        assert_eq!(left.lines().count(), 1, "{end:?}: {left}");
    }
}
