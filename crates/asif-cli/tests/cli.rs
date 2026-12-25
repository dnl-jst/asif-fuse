//! End-to-end tests: every test runs the real `asif` binary.

#[path = "../../asif/tests/common/mod.rs"]
mod common;

use std::ffi::OsStr;
use std::fs;
use std::io::Read;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use common::{ImageBuilder, STATUS_FULL, pseudo_random, sample};

const CS: usize = 32768;

struct Run {
    code: i32,
    out: String,
    err: String,
}

fn asif<I, S>(args: I) -> Run
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let o = Command::new(env!("CARGO_BIN_EXE_asif"))
        .args(args)
        .output()
        .unwrap();
    run_of(o)
}

fn run_of(o: Output) -> Run {
    Run {
        code: o.status.code().unwrap(),
        out: String::from_utf8(o.stdout).unwrap(),
        err: String::from_utf8(o.stderr).unwrap(),
    }
}

/// Run `asif` under `sh` with the given umask.
fn asif_umask(umask: &str, args: &[&Path]) -> Run {
    let o = Command::new("sh")
        .arg("-c")
        .arg(format!("umask {umask}; exec \"$0\" \"$@\""))
        .arg(env!("CARGO_BIN_EXE_asif"))
        .args(args)
        .output()
        .unwrap();
    run_of(o)
}

fn write_image(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
    let p = dir.join(name);
    fs::write(&p, bytes).unwrap();
    p
}

/// 8 chunks (256 KiB): chunk 0 and 3 full, chunk 5 unmapped, chunk 6 partial (sector 0 only).
fn small_image() -> Vec<u8> {
    ImageBuilder::new()
        .full(0, &pseudo_random(1, CS))
        .full(3, &pseudo_random(2, CS))
        .unmapped(5)
        .partial(6, &pseudo_random(3, CS), &[1])
        .build()
}

/// Expected raw content of `small_image`.
fn small_raw() -> Vec<u8> {
    let mut raw = vec![0u8; 8 * CS];
    raw[..CS].copy_from_slice(&pseudo_random(1, CS));
    raw[3 * CS..4 * CS].copy_from_slice(&pseudo_random(2, CS));
    raw[6 * CS..6 * CS + 512].copy_from_slice(&pseudo_random(3, CS)[..512]);
    raw
}

/// The data of the last chunk (logical chunk 1) is cut short: opening works, reading fails.
fn cut_image() -> Vec<u8> {
    ImageBuilder::new()
        .full(0, &pseudo_random(1, CS))
        .full(1, &pseudo_random(2, CS))
        .truncate_last_chunk(1000)
        .build()
}

fn tmp() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

/// Wait until nobody has locked `file`. Tests that start programs at the same time copy our open
/// files for a moment, and with them their locks.
fn wait_until_free(file: &Path) {
    let deadline = Instant::now() + Duration::from_secs(10);
    let file = fs::File::open(file).unwrap();
    while file.try_lock().is_err() {
        assert!(Instant::now() < deadline, "still locked");
        std::thread::sleep(Duration::from_millis(1));
    }
    // Unlike closing it, this also ends copies of the lock.
    file.unlock().unwrap();
}

fn names(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    v.sort();
    v
}

// ---------------------------------------------------------------- general

#[test]
fn version_flag_works() {
    let r = asif(["--version"]);
    assert_eq!(r.code, 0);
    assert!(r.out.starts_with("asif "), "{}", r.out);
    assert!(r.out.contains(env!("CARGO_PKG_VERSION")));
}

#[test]
fn usage_errors_exit_2() {
    assert_eq!(asif::<[&str; 0], &str>([]).code, 2);
    assert_eq!(asif(["frobnicate"]).code, 2);
    assert_eq!(asif(["info"]).code, 2);
    assert_eq!(asif(["to-raw", "only-one"]).code, 2);
}

#[test]
fn usage_errors_carry_the_program_prefix_on_stderr() {
    let cases: [(&[&str], &str); 4] = [
        (&[], "requires a subcommand"),
        (&["frobnicate"], "frobnicate"),
        (&["info"], "<IMAGE>"),
        (&["info", "a", "--bogus"], "--bogus"),
    ];
    for (args, detail) in cases {
        let r = asif(args);
        assert_eq!(r.code, 2, "{args:?}: {}", r.err);
        assert!(r.err.starts_with("asif: "), "{args:?}: {}", r.err);
        assert!(!r.err.contains("error:"), "{args:?}: {}", r.err);
        assert!(r.err.contains(detail), "{args:?}: {}", r.err);
        assert_eq!(r.out, "", "{args:?}");
    }
}

#[test]
fn help_goes_to_stdout_and_succeeds() {
    for args in [&["--help"][..], &["to-raw", "--help"], &["help"]] {
        let r = asif(args);
        assert_eq!(r.code, 0, "{args:?}");
        assert!(r.out.contains("Usage: asif"), "{args:?}: {}", r.out);
        assert_eq!(r.err, "", "{args:?}");
    }
}

/// A crash while the target is replaced can leave the old file under the temporary name.
#[test]
fn the_help_on_force_says_where_an_old_file_can_be_left() {
    for command in ["to-raw", "create", "from-raw"] {
        let r = asif([command, "--help"]);
        assert_eq!(r.code, 0, "{command}");
        let help = r.out.split_whitespace().collect::<Vec<_>>().join(" ");
        let note = "a file .asif-new-* left next to it can hold the old file";
        assert!(help.contains(note), "{command}: {}", r.out);
    }
}

#[test]
fn closed_stdout_pipe_does_not_panic() {
    let d = tmp();
    let img = write_image(d.path(), "a.asif", &small_image());
    for cmd in ["info", "check"] {
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        let o = Command::new(env!("CARGO_BIN_EXE_asif"))
            .arg(cmd)
            .arg(&img)
            .stdout(writer)
            .output()
            .unwrap();
        let err = String::from_utf8(o.stderr).unwrap();
        assert!(!err.contains("panicked"), "{cmd}: {err}");
        assert!(!err.contains("Broken pipe"), "{cmd}: {err}");
        assert_eq!(o.status.code(), Some(1), "{cmd}");
    }
}

// ---------------------------------------------------------------- info

#[test]
fn info_states_size_chunk_size_and_counters() {
    let d = tmp();
    let img = write_image(d.path(), "a.asif", &small_image());
    let r = asif([OsStr::new("info"), img.as_os_str()]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(r.err.is_empty());
    let want = [
        "Size:        262144 bytes (256.0 KiB)",
        "Chunk size:  32768 bytes",
        "Block size:  512 bytes",
        "Chunks:      uninitialized 4, full 2, unmapped 1, partial 1",
    ];
    for line in want {
        assert!(
            r.out.lines().any(|l| l == line),
            "missing {line:?} in:\n{}",
            r.out
        );
    }
    let uuid = r.out.lines().find(|l| l.starts_with("UUID:")).unwrap();
    let id = uuid.trim_start_matches("UUID:").trim();
    assert_eq!(id.len(), 36, "{id}");
    assert_eq!(id.matches('-').count(), 4);
    assert!(
        r.out
            .lines()
            .any(|l| l.starts_with("File size:") && l.contains("on disk")),
        "{}",
        r.out
    );
}

#[test]
fn info_reports_file_size_and_allocation_of_the_file() {
    let d = tmp();
    let bytes = small_image();
    let img = write_image(d.path(), "a.asif", &bytes);
    let r = asif([OsStr::new("info"), img.as_os_str()]);
    let line = r.out.lines().find(|l| l.starts_with("File size:")).unwrap();
    assert!(line.contains(&format!("{} bytes", bytes.len())), "{line}");
    let on_disk = fs::metadata(&img).unwrap().blocks() * 512;
    assert!(line.contains(&format!("{on_disk} bytes on disk")), "{line}");
}

#[test]
fn info_works_for_non_ascii_and_spaced_paths() {
    let d = tmp();
    let dir = d.path().join("naïve café");
    fs::create_dir(&dir).unwrap();
    let img = write_image(&dir, "my image ü.asif", &small_image());
    let r = asif([OsStr::new("info"), img.as_os_str()]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(r.out.contains("my image ü.asif"), "{}", r.out);
}

#[test]
fn info_on_structurally_broken_image_still_shows_header_and_points_to_check() {
    let d = tmp();
    // Directory entry with high bits set: opening fails, the header stays readable.
    let bytes = ImageBuilder::new()
        .full(0, &[1; CS])
        .raw_dir_entry_both(0, 0xFF00_0000_0000_0000)
        .build();
    let img = write_image(d.path(), "bad.asif", &bytes);
    let r = asif([OsStr::new("info"), img.as_os_str()]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(r.out.contains("Size:        262144 bytes"), "{}", r.out);
    assert!(r.out.contains("Chunk size:  32768 bytes"), "{}", r.out);
    assert!(r.out.contains("asif check"), "{}", r.out);
    assert!(r.out.contains("unavailable"), "{}", r.out);
}

#[test]
fn info_notes_problems_found_by_the_check() {
    let d = tmp();
    // A data entry with reserved bits set: the image opens, the check reports a problem.
    let bytes = ImageBuilder::new()
        .full(0, &[1; CS])
        .raw_entry(1, 0x0100_0000_0000_0000)
        .build();
    let img = write_image(d.path(), "bad.asif", &bytes);
    let r = asif([OsStr::new("info"), img.as_os_str()]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(r.out.contains("problem"), "{}", r.out);
    assert!(r.out.contains("asif check"), "{}", r.out);
}

#[test]
fn info_missing_file_names_the_file() {
    let d = tmp();
    let p = d.path().join("nope.asif");
    let r = asif([OsStr::new("info"), p.as_os_str()]);
    assert_eq!(r.code, 1);
    assert!(r.out.is_empty());
    assert!(r.err.starts_with("asif: "), "{}", r.err);
    assert!(r.err.contains("nope.asif"), "{}", r.err);
    assert!(r.err.contains("No such file or directory"), "{}", r.err);
    assert!(!r.err.contains("Os {"), "{}", r.err);
}

#[test]
fn info_non_asif_file_is_refused() {
    let d = tmp();
    let p = write_image(d.path(), "text.txt", &vec![b'x'; 4096]);
    let r = asif([OsStr::new("info"), p.as_os_str()]);
    assert_eq!(r.code, 1);
    assert!(r.err.contains("text.txt"), "{}", r.err);
    assert!(r.err.contains("not an ASIF image"), "{}", r.err);
}

#[test]
fn info_empty_file_is_not_asif() {
    let d = tmp();
    let p = write_image(d.path(), "empty", b"");
    let r = asif([OsStr::new("info"), p.as_os_str()]);
    assert_eq!(r.code, 1);
    assert!(r.err.contains("not an ASIF image"), "{}", r.err);
}

// ---------------------------------------------------------------- check

#[test]
fn check_clean_image_exits_0() {
    let d = tmp();
    let img = write_image(d.path(), "a.asif", &small_image());
    let r = asif([OsStr::new("check"), img.as_os_str()]);
    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    assert!(
        r.out
            .contains("uninitialized 4, full 2, unmapped 1, partial 1"),
        "{}",
        r.out
    );
    assert!(r.out.contains("No problems found"), "{}", r.out);
}

#[test]
fn check_with_problems_exits_1_and_lists_every_problem() {
    let d = tmp();
    let bytes = ImageBuilder::new()
        .full(0, &[1; CS])
        .raw_entry(1, 0x0100_0000_0000_0000)
        .raw_entry(2, 0x0200_0000_0000_0000)
        .build();
    let img = write_image(d.path(), "bad.asif", &bytes);
    let r = asif([OsStr::new("check"), img.as_os_str()]);
    assert_eq!(r.code, 1, "{}{}", r.out, r.err);
    let problems: Vec<&str> = r.out.lines().filter(|l| l.starts_with("  - ")).collect();
    assert_eq!(problems.len(), 2, "{}", r.out);
    assert!(r.out.contains("2 problems found"), "{}", r.out);
    assert!(r.out.contains("reserved bits"), "{}", r.out);
}

#[test]
fn check_unreferenced_chunks_are_harmless_information() {
    let d = tmp();
    let mut b = ImageBuilder::new().full(0, &[1; CS]);
    b.alloc_chunk(); // physical chunk nothing points to
    let img = write_image(d.path(), "a.asif", &b.build());
    let r = asif([OsStr::new("check"), img.as_os_str()]);
    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    assert!(
        r.out.contains("Unreferenced chunks: 1 (harmless"),
        "{}",
        r.out
    );
    assert!(r.out.contains("No problems found"), "{}", r.out);
}

/// Sixteen unreferenced chunks are listed; beyond that, only their number.
#[test]
fn check_lists_at_most_sixteen_unreferenced_chunks() {
    let d = tmp();
    for (count, tail) in [(16, ")"), (17, ", and 1 more)")] {
        let mut b = ImageBuilder::new().full(0, &[1; CS]);
        for _ in 0..count {
            b.alloc_chunk();
        }
        let img = write_image(d.path(), &format!("{count}.asif"), &b.build());
        let r = asif([OsStr::new("check"), img.as_os_str()]);
        assert_eq!(r.code, 0, "{}{}", r.out, r.err);
        let line = r
            .out
            .lines()
            .find(|l| l.starts_with("Unreferenced"))
            .unwrap();
        assert!(
            line.starts_with(&format!("Unreferenced chunks: {count} (")),
            "{line}"
        );
        let listed = line.split("numbers ").nth(1).unwrap();
        assert_eq!(
            listed.matches(", ").count(),
            15 + usize::from(count > 16),
            "{line}"
        );
        assert!(line.ends_with(tail), "{line}");
    }
}

#[test]
fn check_on_image_that_cannot_be_opened_fails_with_reason() {
    let d = tmp();
    let bytes = ImageBuilder::new()
        .raw_dir_entry_both(0, 0xFF00_0000_0000_0000)
        .build();
    let img = write_image(d.path(), "bad.asif", &bytes);
    let r = asif([OsStr::new("check"), img.as_os_str()]);
    assert_eq!(r.code, 1);
    assert!(r.err.starts_with("asif: "), "{}", r.err);
    assert!(r.err.contains("bad.asif"), "{}", r.err);
    assert!(r.err.contains("corrupt ASIF image"), "{}", r.err);
}

#[test]
fn check_missing_and_non_asif_files() {
    let d = tmp();
    let p = d.path().join("missing.asif");
    let r = asif([OsStr::new("check"), p.as_os_str()]);
    assert_eq!(r.code, 1);
    assert!(
        r.err.contains("missing.asif") && r.err.contains("No such file"),
        "{}",
        r.err
    );
    let t = write_image(d.path(), "t.txt", b"plain text, definitely not an image");
    let r = asif([OsStr::new("check"), t.as_os_str()]);
    assert_eq!(r.code, 1);
    assert!(
        r.err.contains("t.txt") && r.err.contains("not an ASIF image"),
        "{}",
        r.err
    );
}

#[test]
fn check_works_for_non_ascii_and_spaced_paths() {
    let d = tmp();
    let dir = d.path().join("naïve café");
    fs::create_dir(&dir).unwrap();
    let img = write_image(&dir, "my image.asif", &small_image());
    let r = asif([OsStr::new("check"), img.as_os_str()]);
    assert_eq!(r.code, 0, "{}", r.err);
}

// ---------------------------------------------------------------- to-raw

fn to_raw(src: &Path, dst: &Path, extra: &[&str]) -> Run {
    let mut a: Vec<&OsStr> = vec![OsStr::new("to-raw"), src.as_os_str(), dst.as_os_str()];
    a.extend(extra.iter().map(OsStr::new));
    asif(a)
}

#[test]
fn to_raw_produces_the_exact_content() {
    let d = tmp();
    let src = write_image(d.path(), "a.asif", &small_image());
    let dst = d.path().join("a.raw");
    let r = to_raw(&src, &dst, &[]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(r.out.is_empty() && r.err.is_empty());
    assert!(fs::read(&dst).unwrap() == small_raw());
    assert_eq!(
        names(d.path()),
        ["a.asif", "a.raw"],
        "no temporary file may remain"
    );
}

#[test]
fn to_raw_klein_sample_matches_reference() {
    let Some(img) = sample("klein.asif") else {
        return;
    };
    let Some(gz) = sample("klein.raw.gz") else {
        return;
    };
    let d = tmp();
    let dst = d.path().join("klein.raw");
    let r = to_raw(&img, &dst, &[]);
    assert_eq!(r.code, 0, "{}", r.err);
    let mut want = Vec::new();
    flate2::read::GzDecoder::new(fs::File::open(gz).unwrap())
        .read_to_end(&mut want)
        .unwrap();
    assert!(fs::read(&dst).unwrap() == want);
}

#[test]
fn to_raw_is_sparse_and_exactly_as_long_as_the_image() {
    let d = tmp();
    // 64 MiB nominal, only chunk 0 and the very last chunk hold data.
    let sectors = 64 * 1024 * 1024 / 512;
    let last = 64 * 1024 * 1024 / CS as u64 - 1;
    let b = ImageBuilder::new()
        .size_sectors(sectors)
        .max_sectors(sectors)
        .full(0, &[7; CS])
        .full(last, &[9; CS])
        .unmapped(10);
    let src = write_image(d.path(), "big.asif", &b.build());
    let dst = d.path().join("big.raw");
    let r = to_raw(&src, &dst, &[]);
    assert_eq!(r.code, 0, "{}", r.err);
    let m = fs::metadata(&dst).unwrap();
    assert_eq!(m.len(), 64 * 1024 * 1024);
    assert!(
        m.blocks() * 512 <= 1024 * 1024,
        "allocated {} bytes",
        m.blocks() * 512
    );
    let raw = fs::read(&dst).unwrap();
    assert!(raw[..CS].iter().all(|&x| x == 7));
    assert!(raw[CS..raw.len() - CS].iter().all(|&x| x == 0));
    assert!(raw[raw.len() - CS..].iter().all(|&x| x == 9));
}

#[test]
fn to_raw_does_not_allocate_all_zero_blocks_of_allocated_chunks() {
    let d = tmp();
    // A full chunk holding data only in its first block.
    let mut data = vec![0u8; CS];
    data[..512].fill(5);
    let b = ImageBuilder::new().full(0, &data).full(1, &vec![0u8; CS]);
    let src = write_image(d.path(), "z.asif", &b.build());
    let dst = d.path().join("z.raw");
    assert_eq!(to_raw(&src, &dst, &[]).code, 0);
    let m = fs::metadata(&dst).unwrap();
    assert_eq!(m.len(), 8 * CS as u64);
    assert!(
        m.blocks() * 512 < CS as u64,
        "allocated {} bytes",
        m.blocks() * 512
    );
    assert_eq!(&fs::read(&dst).unwrap()[..512], &[5u8; 512][..]);
}

#[test]
fn to_raw_refuses_existing_target_without_force() {
    let d = tmp();
    let src = write_image(d.path(), "a.asif", &small_image());
    let dst = write_image(d.path(), "a.raw", b"precious");
    let r = to_raw(&src, &dst, &[]);
    assert_eq!(r.code, 1);
    assert!(r.err.starts_with("asif: "), "{}", r.err);
    assert!(
        r.err.contains("a.raw") && r.err.contains("already exists"),
        "{}",
        r.err
    );
    assert!(r.err.contains("--force"), "{}", r.err);
    assert_eq!(fs::read(&dst).unwrap(), b"precious");
    assert_eq!(names(d.path()), ["a.asif", "a.raw"]);
}

#[test]
fn to_raw_refuses_dangling_symlink_target_without_force() {
    let d = tmp();
    let src = write_image(d.path(), "a.asif", &small_image());
    let dst = d.path().join("link.raw");
    symlink(d.path().join("nowhere"), &dst).unwrap();
    let r = to_raw(&src, &dst, &[]);
    assert_eq!(r.code, 1);
    assert!(r.err.contains("already exists"), "{}", r.err);
    assert!(!d.path().join("nowhere").exists());
}

#[test]
fn to_raw_force_replaces_existing_file() {
    let d = tmp();
    let src = write_image(d.path(), "a.asif", &small_image());
    let dst = write_image(d.path(), "a.raw", b"old and longer than nothing");
    let r = to_raw(&src, &dst, &["--force"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(fs::read(&dst).unwrap() == small_raw());
    assert_eq!(names(d.path()), ["a.asif", "a.raw"]);
}

#[test]
fn to_raw_output_permissions_follow_the_umask() {
    let d = tmp();
    let src = write_image(d.path(), "a.asif", &small_image());
    for (umask, mode) in [("022", 0o644), ("077", 0o600), ("002", 0o664)] {
        let dst = d.path().join(format!("out-{umask}.raw"));
        let r = asif_umask(umask, &[Path::new("to-raw"), &src, &dst]);
        assert_eq!(r.code, 0, "{}", r.err);
        let got = fs::metadata(&dst).unwrap().permissions().mode() & 0o7777;
        assert_eq!(got, mode, "umask {umask}");
    }
}

#[test]
fn to_raw_refuses_the_source_as_target() {
    let d = tmp();
    let bytes = small_image();
    let src = write_image(d.path(), "a.asif", &bytes);
    let sym = d.path().join("sym.raw");
    symlink(&src, &sym).unwrap();
    let hard = d.path().join("hard.raw");
    fs::hard_link(&src, &hard).unwrap();
    for target in [&src, &sym, &hard] {
        for extra in [&[][..], &["--force"][..]] {
            let r = to_raw(&src, target, extra);
            assert_eq!(r.code, 1, "{target:?} {extra:?}");
            assert!(r.err.contains("same file as the source"), "{}", r.err);
            assert!(fs::read(&src).unwrap() == bytes);
        }
    }
    assert!(fs::symlink_metadata(&sym).unwrap().file_type().is_symlink());
    assert_eq!(names(d.path()), ["a.asif", "hard.raw", "sym.raw"]);
}

#[test]
fn to_raw_refuses_targets_that_are_not_regular_files() {
    let d = tmp();
    let src = write_image(d.path(), "a.asif", &small_image());
    let sub = d.path().join("adir");
    fs::create_dir(&sub).unwrap();
    for target in [Path::new("/dev/null"), sub.as_path()] {
        let r = to_raw(&src, target, &["--force"]);
        assert_eq!(r.code, 1, "{target:?}");
        assert!(r.err.contains("not a regular file"), "{}", r.err);
    }
    assert!(sub.is_dir());
    assert_eq!(names(d.path()), ["a.asif", "adir"]);
}

#[test]
fn to_raw_missing_source_creates_nothing() {
    let d = tmp();
    let src = d.path().join("gone.asif");
    let dst = d.path().join("out.raw");
    let r = to_raw(&src, &dst, &[]);
    assert_eq!(r.code, 1);
    assert!(
        r.err.contains("gone.asif") && r.err.contains("No such file"),
        "{}",
        r.err
    );
    assert!(names(d.path()).is_empty());
}

#[test]
fn to_raw_non_asif_source_is_refused() {
    let d = tmp();
    let src = write_image(d.path(), "t.txt", &vec![b'q'; 2048]);
    let dst = d.path().join("out.raw");
    let r = to_raw(&src, &dst, &[]);
    assert_eq!(r.code, 1);
    assert!(
        r.err.contains("t.txt") && r.err.contains("not an ASIF image"),
        "{}",
        r.err
    );
    assert_eq!(names(d.path()), ["t.txt"]);
}

#[test]
fn images_open_for_writing_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let image = ImageBuilder::new().dir_versions(1, 2).build();
    let src = write_image(dir.path(), "busy.asif", &image);
    let dst = dir.path().join("out.raw");
    let writer = asif::Image::open_writable(&src).unwrap();
    for r in [to_raw(&src, &dst, &[]), asif(["check".as_ref(), &*src])] {
        assert_eq!(r.code, 1, "{}", r.err);
        assert!(r.err.contains("locked by another process"), "{}", r.err);
    }
    assert!(!dst.exists());
    drop(writer);
    wait_until_free(&src);
    assert_eq!(to_raw(&src, &dst, &[]).code, 0);
}

#[test]
fn to_raw_missing_target_directory_is_reported() {
    let d = tmp();
    let src = write_image(d.path(), "a.asif", &small_image());
    let dst = d.path().join("no-such-dir").join("out.raw");
    let r = to_raw(&src, &dst, &[]);
    assert_eq!(r.code, 1);
    assert!(
        r.err.contains("no-such-dir") && r.err.contains("No such file"),
        "{}",
        r.err
    );
    assert_eq!(names(d.path()), ["a.asif"]);
}

#[test]
fn to_raw_read_error_leaves_no_target_and_no_temporary_file() {
    let d = tmp();
    let src = write_image(d.path(), "cut.asif", &cut_image());
    let dst = d.path().join("out.raw");
    let r = to_raw(&src, &dst, &["--force"]);
    assert_eq!(r.code, 1, "{}", r.err);
    assert!(r.err.starts_with("asif: "), "{}", r.err);
    assert!(r.err.contains("cut.asif"), "{}", r.err);
    assert_eq!(names(d.path()), ["cut.asif"]);
}

#[test]
fn to_raw_read_error_keeps_an_existing_target_intact() {
    let d = tmp();
    let src = write_image(d.path(), "cut.asif", &cut_image());
    let dst = write_image(d.path(), "out.raw", b"keep me");
    let r = to_raw(&src, &dst, &["--force"]);
    assert_eq!(r.code, 1);
    assert_eq!(fs::read(&dst).unwrap(), b"keep me");
    assert_eq!(names(d.path()), ["cut.asif", "out.raw"]);
}

#[test]
fn to_raw_works_for_non_ascii_and_spaced_paths() {
    let d = tmp();
    let dir = d.path().join("naïve café");
    fs::create_dir(&dir).unwrap();
    let src = write_image(&dir, "my image ü.asif", &small_image());
    let dst = dir.join("my output ü.raw");
    let r = to_raw(&src, &dst, &[]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(fs::read(&dst).unwrap() == small_raw());
}

#[test]
fn to_raw_relative_target_in_current_directory() {
    let d = tmp();
    write_image(d.path(), "a.asif", &small_image());
    let o = Command::new(env!("CARGO_BIN_EXE_asif"))
        .current_dir(d.path())
        .args(["to-raw", "a.asif", "rel.raw"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert_eq!(
        o.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert!(fs::read(d.path().join("rel.raw")).unwrap() == small_raw());
    assert_eq!(names(d.path()), ["a.asif", "rel.raw"]);
}

/// 8 GiB of allocated chunks whose data is one large hole: slow to convert, cheap to create.
fn slow_image(dir: &Path) -> PathBuf {
    const CHUNK: u64 = 1 << 20;
    const CHUNKS: u64 = 8192;
    let mut b = ImageBuilder::with_chunk_size(CHUNK).size_sectors(CHUNKS * CHUNK / 512);
    for c in 0..CHUNKS {
        b = b.raw_entry(c, STATUS_FULL | (2 + c));
    }
    let img = write_image(dir, "slow.asif", &b.build());
    let f = fs::OpenOptions::new().write(true).open(&img).unwrap();
    f.set_len((2 + CHUNKS) * CHUNK).unwrap();
    img
}

#[test]
fn to_raw_interrupted_by_a_signal_removes_the_temporary_file() {
    for (signal, code) in [("INT", 130), ("TERM", 143)] {
        let d = tmp();
        let img = slow_image(d.path());
        let out = d.path().join("out");
        fs::create_dir(&out).unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_asif"))
            .arg("to-raw")
            .arg(&img)
            .arg(out.join("t.raw"))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        while names(&out).is_empty() {
            assert!(Instant::now() < deadline, "no temporary file appeared");
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(names(&out)[0].starts_with(".asif-new-"));
        let sent = Command::new("kill")
            .arg(format!("-{signal}"))
            .arg(child.id().to_string())
            .status()
            .unwrap();
        assert!(sent.success());
        let o = child.wait_with_output().unwrap();
        let err = String::from_utf8(o.stderr).unwrap();
        assert_eq!(o.status.code(), Some(code), "{signal}: {err}");
        assert!(err.contains("interrupted"), "{signal}: {err}");
        assert_eq!(names(&out), Vec::<String>::new(), "{signal}");
    }
}

#[test]
fn to_raw_says_that_the_file_exists_when_only_the_directory_sync_fails() {
    let d = tmp();
    let img = write_image(d.path(), "a.asif", &small_image());
    let out = d.path().join("out");
    fs::create_dir(&out).unwrap();
    // Creating and renaming files needs write and search permission, opening the directory for
    // syncing needs read permission.
    fs::set_permissions(&out, fs::Permissions::from_mode(0o300)).unwrap();
    if fs::File::open(&out).is_ok() {
        common::skip("running with privileges that ignore directory permissions");
        return;
    }
    let target = out.join("t.raw");
    let r = to_raw(&img, &target, &[]);
    fs::set_permissions(&out, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(r.code, 1, "{}", r.err);
    assert!(r.err.contains("t.raw: was written completely"), "{}", r.err);
    assert!(r.err.contains("syncing the directory"), "{}", r.err);
    assert!(fs::read(&target).unwrap() == small_raw());
    assert_eq!(names(&out), ["t.raw"]);
}

// ---------------------------------------------------------------- create

const MIB: usize = 1 << 20;

fn create(image: &Path, options: &[&str]) -> Run {
    let mut args: Vec<&OsStr> = vec![OsStr::new("create")];
    args.extend(options.iter().map(OsStr::new));
    args.push(image.as_os_str());
    asif(args)
}

fn from_raw(source: &Path, image: &Path, extra: &[&str]) -> Run {
    let mut args: Vec<&OsStr> = vec!["from-raw".as_ref(), source.as_ref(), image.as_ref()];
    args.extend(extra.iter().map(OsStr::new));
    asif(args)
}

fn assert_sound(image: &Path) {
    let r = asif([OsStr::new("check"), image.as_os_str()]);
    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    assert!(!r.out.contains("Unreferenced"), "{}", r.out);
}

fn allocated(path: &Path) -> u64 {
    fs::metadata(path).unwrap().blocks() * 512
}

fn be64(bytes: &[u8], at: usize) -> u64 {
    u64::from_be_bytes(bytes[at..at + 8].try_into().unwrap())
}

#[test]
fn create_makes_an_empty_image_and_says_what_is_next() {
    let d = tmp();
    let img = d.path().join("new.asif");
    let r = create(&img, &["--size", "10m"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(r.out, "");
    assert_eq!(r.err.lines().count(), 1, "{}", r.err);
    let next = r.err.lines().last().unwrap();
    for part in ["asif attach --experimental-write", "new.asif", "partition"] {
        assert!(next.contains(part), "{next}");
    }
    assert_eq!(
        names(d.path()),
        ["new.asif"],
        "no temporary file may remain"
    );
    assert_sound(&img);
    assert_eq!(fs::metadata(&img).unwrap().len(), 4 * MIB as u64);

    let raw = d.path().join("new.raw");
    assert_eq!(to_raw(&img, &raw, &[]).code, 0);
    assert_eq!(fs::read(&raw).unwrap(), vec![0; 10 * MIB]);
}

#[test]
fn create_accepts_sizes_in_powers_of_1024() {
    let d = tmp();
    let sizes = [
        ("512", 512),
        ("1048576", 1 << 20),
        ("1k", 1 << 10),
        ("3K", 3 << 10),
        ("5m", 5 << 20),
        ("5M", 5 << 20),
        ("500g", 500 << 30),
        ("2G", 2 << 30),
        ("16t", 16 << 40),
        ("4095T", 4095 << 40),
        ("4503599626321920", (4 << 50) - (1u64 << 20)),
    ];
    for (n, (text, bytes)) in sizes.into_iter().enumerate() {
        let img = d.path().join(format!("{n}.asif"));
        let r = create(&img, &["--size", text]);
        assert_eq!(r.code, 0, "{text}: {}", r.err);
        assert_eq!(be64(&fs::read(&img).unwrap(), 0x30) * 512, bytes, "{text}");
        assert_sound(&img);
        assert!(allocated(&img) < 100_000, "{text}");
    }
}

#[test]
fn create_refuses_impossible_sizes_and_creates_nothing() {
    let d = tmp();
    let img = d.path().join("new.asif");
    for (text, reason) in [
        ("0", "must not be 0"),
        ("0g", "must not be 0"),
        ("511", "multiple of 512"),
        ("1025", "multiple of 512"),
        (
            "100000769",
            "Apple's tools would round it down to 100000768",
        ),
        ("4096t", "at most 4503599626321920 bytes"),
        ("4503599626321921", "at most 4503599626321920 bytes"),
        ("4503599626322432", "at most 4503599626321920 bytes"),
        ("18014398509481985k", "at most 4503599626321920 bytes"),
        ("99999999999999999999999", "at most 4503599626321920 bytes"),
        ("", "a number"),
        ("g", "a number"),
        ("1.5g", "a number"),
        ("+5m", "a number"),
        ("-5m", "a number"),
        ("5 m", "a number"),
        ("5mm", "a number"),
        ("5mb", "a number"),
        ("5p", "a number"),
        ("0x100000", "a number"),
        ("5\u{b5}", "a number"),
    ] {
        let r = create(&img, &[&format!("--size={text}")]);
        assert_eq!(r.code, 2, "{text}: {}", r.err);
        assert!(r.err.starts_with("asif: "), "{text}: {}", r.err);
        assert!(r.err.contains(reason), "{text}: {}", r.err);
        assert_eq!(names(d.path()), Vec::<String>::new(), "{text}");
    }
    let r = create(&img, &[]);
    assert_eq!(r.code, 2);
    assert!(r.err.contains("--size"), "{}", r.err);
}

/// The two identifiers of an image: from the header and from the metadata.
fn identifiers(image: &[u8]) -> [String; 2] {
    let header: String = image[0x20..0x30]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let text = std::str::from_utf8(&image[2 * MIB + 0x200..][..351]).unwrap();
    let stable = text.split("<string>").nth(1).unwrap();
    [header, stable[..36].replace('-', "")]
}

#[test]
fn every_new_image_gets_its_own_random_identifiers() {
    let d = tmp();
    let mut all = std::collections::BTreeSet::new();
    for n in 0..8 {
        let img = d.path().join(format!("{n}.asif"));
        assert_eq!(create(&img, &["--size", "1m"]).code, 0);
        for id in identifiers(&fs::read(&img).unwrap()) {
            // Version 4 and the usual variant, as in Apple's images.
            assert_eq!(&id[12..13], "4", "{id}");
            assert!("89ab".contains(&id[16..17]), "{id}");
            assert!(all.insert(id));
        }
    }
    assert_eq!(all.len(), 16);
}

#[test]
fn create_replaces_an_existing_file_only_with_force() {
    let d = tmp();
    let img = write_image(d.path(), "a.asif", b"precious");
    let r = create(&img, &["--size", "1m"]);
    assert_eq!(r.code, 1);
    assert!(r.err.contains("a.asif: already exists"), "{}", r.err);
    assert!(r.err.contains("--force"), "{}", r.err);
    assert_eq!(fs::read(&img).unwrap(), b"precious");
    let r = create(&img, &["--size", "1m", "--force"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_sound(&img);
    assert_eq!(names(d.path()), ["a.asif"]);
}

#[test]
fn no_command_replaces_an_image_that_is_in_use() {
    let d = tmp();
    let raw = write_image(d.path(), "a.raw", &pseudo_random(1, 4096));
    let other = write_image(d.path(), "other.asif", &small_image());
    let img = d.path().join("busy.asif");
    assert_eq!(create(&img, &["--size", "1m"]).code, 0);
    let link = d.path().join("link.asif");
    symlink(&img, &link).unwrap();
    let before = fs::read(&img).unwrap();
    for writable in [true, false] {
        let user = if writable {
            asif::Image::open_writable(&img).unwrap()
        } else {
            asif::Image::open(&img).unwrap()
        };
        for target in [&img, &link] {
            for r in [
                create(target, &["--size", "2m", "--force"]),
                from_raw(&raw, target, &["--force"]),
                to_raw(&other, target, &["--force"]),
            ] {
                // Reading `other` does not collide with anything.
                assert_eq!(r.code, 1, "{}", r.err);
                assert!(r.err.contains("locked by another process"), "{}", r.err);
            }
        }
        drop(user);
        wait_until_free(&img);
        assert!(fs::read(&img).unwrap() == before);
        assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
    }
    let all = ["a.raw", "busy.asif", "link.asif", "other.asif"];
    assert_eq!(names(d.path()), all);
    assert_eq!(create(&img, &["--size", "2m", "--force"]).code, 0);
}

#[test]
fn new_images_only_replace_regular_files() {
    let d = tmp();
    let raw = write_image(d.path(), "a.raw", &[1; 512]);
    let sub = d.path().join("adir");
    fs::create_dir(&sub).unwrap();
    for target in [Path::new("/dev/null"), &sub] {
        for r in [
            create(target, &["--size", "1m", "--force"]),
            from_raw(&raw, target, &["--force"]),
        ] {
            assert_eq!(r.code, 1);
            assert!(r.err.contains("not a regular file"), "{}", r.err);
        }
    }
    let missing = d.path().join("no-such-dir/a.asif");
    let r = create(&missing, &["--size", "1m"]);
    assert_eq!(r.code, 1);
    assert!(r.err.contains("no-such-dir"), "{}", r.err);
    assert_eq!(names(d.path()), ["a.raw", "adir"]);
}

#[test]
fn permissions_of_new_images_follow_the_umask() {
    let d = tmp();
    let raw = write_image(d.path(), "a.raw", &[1; 512]);
    for (umask, mode) in [("022", 0o644), ("077", 0o600)] {
        let created = d.path().join(format!("c-{umask}.asif"));
        let converted = d.path().join(format!("f-{umask}.asif"));
        let size = Path::new("--size=1m");
        let r = asif_umask(umask, &[Path::new("create"), size, &created]);
        assert_eq!(r.code, 0, "{}", r.err);
        let r = asif_umask(umask, &[Path::new("from-raw"), &raw, &converted]);
        assert_eq!(r.code, 0, "{}", r.err);
        for file in [created, converted] {
            let got = fs::metadata(&file).unwrap().permissions().mode() & 0o7777;
            assert_eq!(got, mode, "umask {umask}");
        }
    }
}

// ---------------------------------------------------------------- create --apfs

/// False after reporting a skip if `program` is not installed.
fn installed(program: &str) -> bool {
    let dirs = ["/usr/sbin", "/usr/bin", "/sbin", "/bin"];
    let found = dirs.iter().any(|d| Path::new(d).join(program).exists());
    if !found {
        common::skip(&format!("{program} is not installed"));
    }
    found
}

/// Run a program that distributions may hide from normal users.
fn tool(program: &str, args: &[&OsStr]) -> Run {
    let o = Command::new(program)
        .args(args)
        .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
        .env("LC_ALL", "C")
        .output()
        .unwrap();
    run_of(o)
}

/// Partition table and file system of `image` as other programs see them. Returns the partition.
fn judge_apfs(dir: &Path, image: &Path) -> Vec<u8> {
    let raw = dir.join("judge.raw");
    assert_eq!(to_raw(image, &raw, &["--force"]).code, 0);
    judge_apfs_raw(dir, &raw)
}

/// Like [`judge_apfs`] for `raw`, the content of an image, which is removed afterwards.
fn judge_apfs_raw(dir: &Path, raw: &Path) -> Vec<u8> {
    if installed("sfdisk") {
        let r = tool("sfdisk", &["--verify".as_ref(), raw.as_os_str()]);
        assert_eq!(r.code, 0, "{}{}", r.out, r.err);
        assert!(r.out.contains("No errors detected"), "{}{}", r.out, r.err);
        assert_eq!(r.err, "");
        let r = tool("sfdisk", &["--dump".as_ref(), raw.as_os_str()]);
        let part = r.out.lines().find(|l| l.contains("start=")).unwrap();
        assert!(part.contains("start=          40,"), "{part}");
        assert!(
            part.contains("type=7C3457EF-0000-11AA-AA11-00306543ECAC"),
            "{part}"
        );
    }
    let bytes = fs::read(raw).unwrap();
    let end = (bytes.len() / 512 - 33) / 8 * 8 * 512;
    let content = bytes[40 * 512..end].to_vec();
    if installed("apfsck") {
        let part = write_image(dir, "part.raw", &content);
        for options in [&[][..], &["-c"], &["-w"], &["-u"]] {
            let mut args: Vec<&OsStr> = options.iter().map(OsStr::new).collect();
            args.push(part.as_ref());
            let r = tool("apfsck", &args);
            assert_eq!((r.code, r.out, r.err), (0, String::new(), String::new()));
        }
        fs::remove_file(part).unwrap();
    }
    fs::remove_file(raw).unwrap();
    content
}

/// Identifier, uid and gid of every inode in a new APFS container, by way of the superblock, the
/// object map, the volume, its object map and the catalog.
fn stored_owners(container: &[u8]) -> Vec<(u64, u32, u32)> {
    let le = |at: usize, len: usize| {
        let bytes = container[at..at + len].iter().rev();
        bytes.fold(0u64, |n, &b| n << 8 | u64::from(b))
    };
    // The only entry of an object map: its value ends before the 40 bytes at the end.
    let resolve = |map: u64| {
        let tree = le(map as usize * 4096 + 48, 8) as usize;
        le(tree * 4096 + 4096 - 48, 8)
    };
    let volume = resolve(le(160, 8)) as usize * 4096;
    assert_eq!(&container[volume + 32..volume + 36], b"APSB");
    let node = resolve(le(volume + 128, 8)) as usize * 4096;
    let toc = node + 56 + le(node + 40, 2) as usize;
    let keys = toc + le(node + 42, 2) as usize;
    let mut found = vec![];
    for entry in (0..le(node + 36, 4) as usize).map(|n| toc + 8 * n) {
        let key = le(keys + le(entry, 2) as usize, 8);
        if key >> 60 == 3 {
            let value = node + 4096 - 40 - le(entry + 4, 2) as usize;
            let [uid, gid] = [72, 76].map(|at| le(value + at, 4) as u32);
            found.push((key << 4 >> 4, uid, gid));
        }
    }
    found
}

/// The owner that macOS shows as whoever looks at a file.
const NOBODY_IN_PARTICULAR: [(u64, u32, u32); 2] = [(2, 99, 99), (3, 99, 99)];

#[test]
fn new_volumes_do_not_belong_to_the_user_who_created_them() {
    if !installed("mkfs.apfs") {
        return;
    }
    let d = tmp();
    let (user, root) = (d.path().join("user.asif"), d.path().join("root.asif"));
    let r = create(&user, &["--size", "3m", "--apfs", "A"]);
    assert_eq!(r.code, 0, "{}", r.err);
    let content = judge_apfs(d.path(), &user);
    assert_eq!(stored_owners(&content), NOBODY_IN_PARTICULAR);
    let script = "\"$asif\" create --size 3m --apfs A root.asif";
    if in_namespace(d.path(), script).is_some() {
        let content = judge_apfs(d.path(), &root);
        assert_eq!(stored_owners(&content), NOBODY_IN_PARTICULAR);
    }
}

#[test]
fn a_volume_that_is_not_understood_leaves_no_image() {
    if !installed("mkfs.apfs") {
        return;
    }
    let d = tmp();
    fs::create_dir(d.path().join("out")).unwrap();
    // Does nothing, but successfully.
    let script = r#"
        printf '#!/bin/sh\n' > fake; chmod 755 fake
        mount --bind fake "$(PATH=/usr/sbin:/usr/bin:/sbin:/bin command -v mkfs.apfs)"
        "$asif" create --size 1m --apfs A out/a.asif; echo "code $?"; ls -A out
    "#;
    let Some((out, err)) = in_namespace(d.path(), script) else {
        return;
    };
    assert_eq!(out, "code 1\n", "{err}");
    assert!(err.contains("out/a.asif: cannot set the owner"), "{err}");
    assert!(err.contains("container superblock"), "{err}");
}

#[test]
fn a_signal_ends_a_slow_mkfs_apfs_at_once() {
    if !installed("mkfs.apfs") {
        return;
    }
    let d = tmp();
    fs::create_dir(d.path().join("out")).unwrap();
    // Only asif gets the signal, not the program.
    let script = r#"
        printf '%s\n' '#!/bin/sh' "echo \$\$ > $PWD/pid" "kill -\$(cat $PWD/signal) \$PPID" 'exec sleep 20' > fake
        chmod 755 fake
        mount --bind fake "$(PATH=/usr/sbin:/usr/bin:/sbin:/bin command -v mkfs.apfs)"
        for signal in TERM HUP; do
            echo $signal > signal
            (trap - HUP; exec "$asif" create --size 1m --apfs A out/a.asif); echo "code $?"
            ls -A out; kill -0 "$(cat pid)" 2>/dev/null && echo "still running"
        done
        :
    "#;
    let begin = Instant::now();
    let Some((out, err)) = in_namespace(d.path(), script) else {
        return;
    };
    let took = begin.elapsed();
    assert_eq!(out, "code 143\ncode 129\n", "{err}");
    assert!(took < Duration::from_secs(15), "{took:?}");
}

fn contains(data: &[u8], text: &[u8]) -> bool {
    data.windows(text.len()).any(|w| w == text)
}

#[test]
fn create_with_apfs_makes_a_sound_volume() {
    if !installed("mkfs.apfs") {
        return;
    }
    let d = tmp();
    // The smallest one, one that ends inside a chunk and inside an APFS block, a usual one.
    let long = "x".repeat(255);
    let cases = [
        ("561664", "Tiny"),
        ("5000704", "na\u{ef}ve caf\u{e9}"),
        ("64m", "-L $HOME `id` \"x\""),
        ("3m", long.as_str()),
    ];
    for (size, name) in cases {
        let img = d.path().join("new.asif");
        let r = create(&img, &["--size", size, &format!("--apfs={name}")]);
        assert_eq!(r.code, 0, "{size}: {}", r.err);
        assert_eq!(r.out, "");
        assert_eq!(r.err, "");
        assert_eq!(names(d.path()), ["new.asif"]);
        assert_sound(&img);
        let content = judge_apfs(d.path(), &img);
        assert_eq!(&content[32..36], b"NXSB");
        // The label ends with a zero byte.
        let label = [name.as_bytes(), b"\0"].concat();
        assert!(contains(&content, &label), "{name}");
        fs::remove_file(&img).unwrap();
    }
}

#[test]
fn create_with_apfs_works_for_large_sizes() {
    if !installed("mkfs.apfs") {
        return;
    }
    let d = tmp();
    let img = d.path().join("new.asif");
    let r = create(&img, &["--size", "2t", "--apfs", "Large"]);
    if r.err.contains("File too large") {
        common::skip("the file system of the temporary directory limits files to less than 2 TiB");
        return;
    }
    assert_eq!(r.code, 0, "{}", r.err);
    assert_sound(&img);
    assert!(allocated(&img) < 100 << 20, "{}", allocated(&img));
    let image = asif::Image::open(&img).unwrap();
    let mut superblock = [0; 48];
    image.read_at(&mut superblock, 40 * 512).unwrap();
    assert_eq!(&superblock[32..36], b"NXSB");
    let blocks = u64::from_le_bytes(superblock[40..].try_into().unwrap());
    let sectors = image.size() / 512;
    assert_eq!(blocks, (sectors - 33) / 8 - 5);
}

#[test]
fn volume_names_are_checked_before_anything_is_created() {
    use std::os::unix::ffi::OsStrExt;
    let d = tmp();
    let img = d.path().join("new.asif");
    let long = "x".repeat(256);
    // 128 characters, but 256 bytes.
    let wide = "\u{e9}".repeat(128);
    let cases: [(&[u8], &str); 4] = [
        (b"", "must not be empty"),
        (long.as_bytes(), "at most 255 bytes"),
        (wide.as_bytes(), "at most 255 bytes"),
        (b"\xff\xfe", "invalid UTF-8"),
    ];
    for (name, reason) in cases {
        let option = [b"--apfs=", name].concat();
        let r = asif([
            OsStr::new("create"),
            "--size=1m".as_ref(),
            OsStr::from_bytes(&option),
            img.as_ref(),
        ]);
        assert_eq!(r.code, 2, "{}", r.err);
        assert!(r.err.contains(reason), "{reason}: {}", r.err);
        assert_eq!(names(d.path()), Vec::<String>::new());
    }
}

#[test]
fn sizes_without_room_for_apfs_are_refused_before_anything_is_created() {
    let d = tmp();
    let img = write_image(d.path(), "old.asif", b"old");
    for size in ["512", "10k", "561152"] {
        let r = create(&img, &["--size", size, "--apfs", "A", "--force"]);
        assert_eq!(r.code, 1, "{size}: {}", r.err);
        assert!(r.err.contains("at least 561664 bytes"), "{}", r.err);
        assert_eq!(fs::read(&img).unwrap(), b"old");
        assert_eq!(names(d.path()), ["old.asif"]);
    }
}

/// Run a script as root of a user namespace, where programs can be replaced and small file
/// systems mounted. `None` after reporting a skip if that is not possible.
fn in_namespace(dir: &Path, script: &str) -> Option<(String, String)> {
    let run = |script: &str| {
        let o = Command::new("timeout")
            .args(["-k", "5", "60", "unshare", "--user", "--map-root-user"])
            .args(["--mount", "sh", "-c", script])
            .env("asif", env!("CARGO_BIN_EXE_asif"))
            .current_dir(dir)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        run_of(o)
    };
    let probe =
        run("mkdir probe && mount -t tmpfs none probe; r=$?; umount probe; rmdir probe; exit $r");
    if probe.code != 0 {
        common::skip_without_namespaces(&format!(
            "no user namespace with mounts: {}",
            probe.err.trim()
        ));
        return None;
    }
    let r = run(script);
    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    Some((r.out, r.err))
}

#[test]
fn a_missing_mkfs_apfs_names_its_package_and_is_only_needed_for_apfs() {
    if !installed("mkfs.apfs") {
        return;
    }
    let d = tmp();
    // Not a regular file any more, so it does not count as a program.
    let script = r#"
        mount --bind /dev/null "$(PATH=/usr/sbin:/usr/bin:/sbin:/bin command -v mkfs.apfs)"
        "$asif" create --size 1m --apfs A a.asif; echo "code $?"; ls -A
        # Found out before anything else, even before the target.
        "$asif" create --size 1m --apfs A probe/a.asif; echo "code $?"
        "$asif" create --size 1m b.asif; echo "code $?"; ls -A
    "#;
    let Some((out, err)) = in_namespace(d.path(), script) else {
        return;
    };
    assert_eq!(out, "code 1\ncode 1\ncode 0\nb.asif\n", "{err}");
    let want = "asif: `mkfs.apfs` is not installed; it is part of apfsprogs";
    assert_eq!(err.lines().take(2).collect::<Vec<_>>(), [want, want]);
}

#[test]
fn a_failing_or_interrupted_mkfs_apfs_leaves_nothing() {
    if !installed("mkfs.apfs") {
        return;
    }
    let d = tmp();
    fs::create_dir(d.path().join("out")).unwrap();
    let script = r#"
        replace() {
            printf '%s\n' '#!/bin/sh' "$1" > fake
            chmod 755 fake
            mount --bind fake "$(PATH=/usr/sbin:/usr/bin:/sbin:/bin command -v mkfs.apfs)"
        }
        replace 'echo "args: $1 $2"; ls -l "$3" >&2; echo deliberate >&2; exit 3'
        "$asif" create --size 1m --apfs 'My Name' out/a.asif; echo "code $?"; ls -A out
        replace 'kill -TERM $PPID; sleep 0.2'
        "$asif" create --size 1m --apfs A out/a.asif; echo "code $?"; ls -A out
        # Ctrl-C ends both, which is not a failure of the program.
        replace 'kill -INT $PPID; exit 1'
        "$asif" create --size 1m --apfs A out/a.asif; echo "code $?"; ls -A out
    "#;
    let Some((out, err)) = in_namespace(d.path(), script) else {
        return;
    };
    assert_eq!(out, "code 1\ncode 143\ncode 130\n", "{err}");
    assert!(err.contains("`mkfs.apfs` failed (exit status: 3)"), "{err}");
    assert!(err.contains("deliberate"), "{err}");
    assert!(err.contains("args: -L My Name"), "{err}");
    // The size of the partition: blocks 40 to 2015.
    assert!(err.contains(&(1968 * 512).to_string()), "{err}");
    assert_eq!(err.matches("interrupted, not written").count(), 2, "{err}");
    assert_eq!(err.matches("`mkfs.apfs` failed").count(), 1, "{err}");
}

#[test]
fn a_failing_or_interrupted_mkfs_apfs_leaves_nothing_of_an_encrypted_image() {
    if !installed("mkfs.apfs") {
        return;
    }
    let d = tmp();
    fs::create_dir(d.path().join("out")).unwrap();
    let script = r#"
        replace() {
            printf '%s\n' '#!/bin/sh' "$1" > fake
            chmod 755 fake
            mount --bind fake "$(PATH=/usr/sbin:/usr/bin:/sbin:/bin command -v mkfs.apfs)"
        }
        new() { printf pw | "$asif" create --encrypt --stdin-passphrase --size 1m --apfs A out/a.asif; }
        replace 'echo deliberate >&2; exit 3'
        new; echo "code $?"; ls -A out
        replace 'kill -TERM $PPID; sleep 0.2'
        new; echo "code $?"; ls -A out
        replace 'kill -INT $PPID; exit 1'
        new; echo "code $?"; ls -A out
    "#;
    let Some((out, err)) = in_namespace(d.path(), script) else {
        return;
    };
    assert_eq!(out, "code 1\ncode 143\ncode 130\n", "{err}");
    assert!(err.contains("deliberate"), "{err}");
    assert_eq!(err.matches("interrupted, not written").count(), 2, "{err}");
}

#[test]
fn nothing_about_this_computer_gets_into_an_image() {
    if !installed("mkfs.apfs") {
        return;
    }
    let d = tmp();
    let img = d.path().join("secret-name.asif");
    let r = create(&img, &["--size", "2m", "--apfs", "Volume"]);
    assert_eq!(r.code, 0, "{}", r.err);
    let bytes = fs::read(&img).unwrap();
    assert!(contains(&bytes, b"Volume"));
    let host = fs::read_to_string("/proc/sys/kernel/hostname").unwrap();
    let id = tool("id", &["-un".as_ref()]).out;
    let dir = d.path().to_str().unwrap();
    for word in ["secret-name", dir, host.trim(), id.trim()] {
        // Too short words are there by chance.
        if word.len() >= 5 {
            assert!(!contains(&bytes, word.as_bytes()), "{word}");
        }
    }
}

// ---------------------------------------------------------------- from-raw

fn random(seed: &mut u64, below: usize) -> usize {
    *seed += 1;
    let b = pseudo_random(*seed, 8);
    (u64::from_le_bytes(b.try_into().unwrap()) % below as u64) as usize
}

#[test]
fn from_raw_and_to_raw_give_the_source_again() {
    use std::os::unix::fs::FileExt;
    let d = tmp();
    let [raw, img, again] = ["a.raw", "a.asif", "b.raw"].map(|n| d.path().join(n));
    let mut seed = 77;
    for round in 0..40 {
        // Often at the end of a chunk or close to it.
        let sectors = match round % 4 {
            0 => 2048 * (1 + random(&mut seed, 5)),
            1 => 2048 * random(&mut seed, 5) + 1,
            2 => 2048 * (1 + random(&mut seed, 5)) - 1,
            _ => 1 + random(&mut seed, 5 * 2048),
        };
        let size = sectors * 512;
        let file = fs::File::create(&raw).unwrap();
        file.set_len(size as u64).unwrap();
        for _ in 0..random(&mut seed, 8) {
            let at = random(&mut seed, size);
            let len = 1 + random(&mut seed, [600, 5000, 2_000_000][round % 3]);
            let len = len.min(size - at);
            // Zeros that are stored, or data.
            let data = match random(&mut seed, 3) {
                0 => vec![0; len],
                _ => pseudo_random(seed, len),
            };
            file.write_all_at(&data, at as u64).unwrap();
        }
        let r = from_raw(&raw, &img, &["--force"]);
        assert_eq!(r.code, 0, "round {round}: {}", r.err);
        assert_eq!(r.out, "");
        assert_eq!(r.err, "");
        assert_sound(&img);
        assert_eq!(to_raw(&img, &again, &["--force"]).code, 0);
        let (want, got) = (fs::read(&raw).unwrap(), fs::read(&again).unwrap());
        assert!(want == got, "round {round}, {sectors} sectors");
        // Chunks without data are not allocated. Without a lock: a child that another test starts
        // in the meantime inherits the descriptor until it calls exec, and with it the lock, which
        // could make the next round's `--force` find the image in use.
        let file = fs::File::open(&img).unwrap();
        let image = asif::Image::from_storage(asif::FileStorage::new(file)).unwrap();
        for (n, chunk) in want.chunks(MIB).enumerate() {
            let state = image.chunk_state(n as u64).unwrap();
            let empty = chunk.iter().all(|&b| b == 0);
            let unused = state == asif::ChunkState::Uninitialized;
            assert_eq!(empty, unused, "round {round}, chunk {n}: {state:?}");
        }
    }
    assert_eq!(names(d.path()), ["a.asif", "a.raw", "b.raw"]);
}

/// Compare the logical content of two images, however large they are.
fn assert_same_content(a: &Path, b: &Path) {
    let [a, b] = [a, b].map(|p| asif::Image::open(p).unwrap());
    assert_eq!(a.size(), b.size());
    let (mut x, mut y) = (vec![0; MIB], vec![0; MIB]);
    let mut compared = 0;
    for n in 0..a.size().div_ceil(MIB as u64) {
        use asif::ChunkState::{Uninitialized, Unmapped};
        let states = [&a, &b].map(|i| i.chunk_state(n).unwrap());
        if states.iter().all(|s| matches!(s, Uninitialized | Unmapped)) {
            continue;
        }
        compared += 1;
        let at = n * MIB as u64;
        let len = a.read_at(&mut x, at).unwrap();
        assert_eq!(b.read_at(&mut y, at).unwrap(), len);
        assert!(x[..len] == y[..len], "chunk {n}");
    }
    assert!(compared > 10, "{compared}");
}

#[test]
fn from_raw_of_apples_conversion_equals_klein() {
    let (Some(img), Some(gz)) = (sample("klein.asif"), sample("klein.raw.gz")) else {
        return;
    };
    let d = tmp();
    let (raw, ours) = (d.path().join("klein.raw"), d.path().join("klein.asif"));
    let mut source = flate2::read::GzDecoder::new(fs::File::open(gz).unwrap());
    std::io::copy(&mut source, &mut fs::File::create(&raw).unwrap()).unwrap();
    let r = from_raw(&raw, &ours, &[]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_sound(&ours);
    assert_same_content(&ours, &img);
    // Not a byte more than Apple needs for the same content, apart from the header and tables.
    let [ours, apple] = [&ours, &img].map(|p| fs::metadata(p).unwrap().len());
    assert!(ours <= apple + 4 * MIB as u64, "{ours} {apple}");
}

#[test]
fn a_huge_sparse_image_survives_the_way_to_raw_and_back() {
    let Some(img) = sample("gross.asif") else {
        return;
    };
    let d = tmp();
    let (raw, ours) = (d.path().join("gross.raw"), d.path().join("gross.asif"));
    let r = to_raw(&img, &raw, &[]);
    assert_eq!(r.code, 0, "{}", r.err);
    let begin = Instant::now();
    let r = from_raw(&raw, &ours, &[]);
    assert_eq!(r.code, 0, "{}", r.err);
    // Reading 500 GB would take much longer.
    assert!(begin.elapsed() < Duration::from_secs(30));
    assert_sound(&ours);
    assert_same_content(&ours, &img);
    assert!(allocated(&ours) < 60 << 20);
}

#[test]
fn from_raw_refuses_unsuitable_sources() {
    let d = tmp();
    let img = d.path().join("a.asif");
    let empty = write_image(d.path(), "empty.raw", b"");
    let odd = write_image(d.path(), "odd.raw", &[1; 1000]);
    let huge = write_image(d.path(), "huge.raw", b"");
    let missing = d.path().join("missing.raw");
    let pipe = d.path().join("pipe");
    assert!(tool("mkfifo", &[pipe.as_ref()]).code == 0);
    let mut cases: Vec<(&Path, &str)> = vec![
        (&empty, "must not be 0"),
        (&odd, "multiple of 512"),
        (&missing, "No such file"),
        (d.path(), "neither a regular file nor a block device"),
        (
            Path::new("/dev/zero"),
            "neither a regular file nor a block device",
        ),
        // Must not wait for somebody who writes.
        (&pipe, "neither a regular file nor a block device"),
    ];
    let file = fs::OpenOptions::new().write(true).open(&huge).unwrap();
    if file.set_len(1 << 52).is_ok() {
        cases.push((&huge, "at most 4503599626321920 bytes"));
    } else {
        common::skip("the temporary directory does not allow files of 4 PiB");
    }
    for (source, reason) in cases {
        let r = from_raw(source, &img, &[]);
        assert_eq!(r.code, 1, "{source:?}: {}", r.err);
        assert!(r.err.contains(reason), "{source:?}: {}", r.err);
        assert!(r.err.contains(source.to_str().unwrap()), "{}", r.err);
    }
    let all = ["empty.raw", "huge.raw", "odd.raw", "pipe"];
    assert_eq!(names(d.path()), all);
}

#[test]
fn from_raw_never_replaces_its_source_or_an_existing_file() {
    let d = tmp();
    let content = pseudo_random(1, 5120);
    let raw = write_image(d.path(), "a.raw", &content);
    let (sym, hard) = (d.path().join("sym"), d.path().join("hard"));
    symlink(&raw, &sym).unwrap();
    fs::hard_link(&raw, &hard).unwrap();
    for target in [&raw, &sym, &hard] {
        for source in [&raw, &sym] {
            let r = from_raw(source, target, &["--force"]);
            assert_eq!(r.code, 1);
            assert!(r.err.contains("same file as the source"), "{}", r.err);
        }
    }
    let old = write_image(d.path(), "old", b"precious");
    let r = from_raw(&raw, &old, &[]);
    assert_eq!(r.code, 1);
    assert!(r.err.contains("--force"), "{}", r.err);
    assert_eq!(fs::read(&old).unwrap(), b"precious");
    assert!(fs::read(&raw).unwrap() == content);
    assert_eq!(names(d.path()), ["a.raw", "hard", "old", "sym"]);
}

/// Start `from-raw` with a source that takes a while and send `signal` in the middle.
fn interrupt_from_raw(shell: &str, signal: &str) -> (Option<i32>, String, Vec<String>) {
    let d = tmp();
    // Stored zeros are the slowest: each of them is looked at.
    let raw = write_image(d.path(), "a.raw", &vec![0; 192 * MIB]);
    let out = d.path().join("out");
    fs::create_dir(&out).unwrap();
    let child = Command::new("sh")
        .args(["-c", shell, env!("CARGO_BIN_EXE_asif")])
        .arg("from-raw")
        .arg(&raw)
        .arg(out.join("t.asif"))
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    while names(&out).is_empty() {
        assert!(Instant::now() < deadline, "no temporary file appeared");
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(names(&out)[0].starts_with(".asif-"), "{:?}", names(&out));
    let pid = child.id().to_string();
    let mut kill = Command::new("kill");
    let sent = kill.args([&format!("-{signal}"), &pid]).status();
    assert!(sent.unwrap().success());
    let o = child.wait_with_output().unwrap();
    let err = String::from_utf8(o.stderr).unwrap();
    (o.status.code(), err, names(&out))
}

#[test]
fn from_raw_interrupted_by_a_signal_leaves_nothing() {
    let ignored = fs::read_to_string("/proc/self/status").unwrap();
    let ignored = ignored.lines().find(|l| l.starts_with("SigIgn")).unwrap();
    let hup_ignored = !"02468ace".contains(ignored.chars().last().unwrap());
    for (signal, code) in [("INT", 130), ("TERM", 143), ("HUP", 129)] {
        if signal == "HUP" && hup_ignored {
            common::skip("the tests run with SIGHUP ignored");
            continue;
        }
        let (status, err, left) = interrupt_from_raw("exec \"$0\" \"$@\"", signal);
        assert_eq!(status, Some(code), "{signal}: {err}");
        assert!(err.contains("t.asif: interrupted"), "{signal}: {err}");
        assert_eq!(left, Vec::<String>::new(), "{signal}");
    }
}

/// As under `nohup`.
#[test]
fn a_hangup_that_is_ignored_stays_ignored() {
    let (status, err, left) = interrupt_from_raw("trap '' HUP; exec \"$0\" \"$@\"", "HUP");
    assert_eq!(status, Some(0), "{err}");
    assert_eq!(left, ["t.asif"]);
}

#[test]
fn a_full_disk_is_reported_and_leaves_no_half_image() {
    let d = tmp();
    write_image(d.path(), "a.raw", &pseudo_random(1, 3 * MIB));
    fs::create_dir(d.path().join("small")).unwrap();
    let script = r#"
        mount -t tmpfs -o size=2m none small
        "$asif" from-raw a.raw small/a.asif; echo "code $?"; ls -A small
        "$asif" create --size 1m small/b.asif; echo "code $?"; ls -A small
    "#;
    let Some((out, err)) = in_namespace(d.path(), script) else {
        return;
    };
    assert_eq!(out, "code 1\ncode 0\nb.asif\n", "{err}");
    let first = err.lines().next().unwrap();
    assert!(first.contains("small/a.asif: cannot write"), "{err}");
    assert!(first.contains("No space left on device"), "{err}");
}

#[test]
fn new_images_work_for_non_ascii_and_spaced_paths() {
    let d = tmp();
    let dir = d.path().join("na\u{ef}ve caf\u{e9}");
    fs::create_dir(&dir).unwrap();
    let raw = write_image(&dir, "my disk.raw", &pseudo_random(1, 1024));
    let (a, b) = (dir.join("a \u{fc}.asif"), dir.join("b \u{fc}.asif"));
    assert_eq!(from_raw(&raw, &a, &[]).code, 0);
    assert_sound(&a);
    if installed("mkfs.apfs") {
        let r = create(&b, &["--size", "1m", "--apfs", "A"]);
        assert_eq!(r.code, 0, "{}", r.err);
        judge_apfs(&dir, &b);
    }
    // Relative to the current directory, which the external program does not have.
    let o = Command::new(env!("CARGO_BIN_EXE_asif"))
        .current_dir(&dir)
        .args(["create", "--size", "1m", "c.asif"])
        .output()
        .unwrap();
    assert_eq!(run_of(o).code, 0);
    if installed("mkfs.apfs") {
        let o = Command::new(env!("CARGO_BIN_EXE_asif"))
            .current_dir(&dir)
            .args(["create", "--size", "1m", "--apfs", "A", "d.asif"])
            .output()
            .unwrap();
        let r = run_of(o);
        assert_eq!(r.code, 0, "{}", r.err);
        judge_apfs(&dir, &dir.join("d.asif"));
    }
}

/// The man pages and shell completions that the packages install.
#[test]
fn generate_docs_writes_man_pages_and_completions() {
    let d = tmp();
    let out = d.path().join("docs");
    let r = asif([OsStr::new("__generate-docs"), out.as_os_str()]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(r.err, "");

    let names = |dir: &Path| {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    };
    let man = out.join("man");
    let pages = [
        "asif-attach.1",
        "asif-check.1",
        "asif-create.1",
        "asif-from-raw.1",
        "asif-info.1",
        "asif-mount.1",
        "asif-to-raw.1",
        "asif-unmount.1",
        "asif.1",
    ];
    assert_eq!(names(&man), pages);
    let main_page = fs::read_to_string(man.join("asif.1")).unwrap();
    assert!(main_page.starts_with(".ie"), "{main_page}");
    assert!(main_page.contains(".TH asif 1"), "{main_page}");
    assert!(main_page.contains(env!("CARGO_PKG_VERSION")), "{main_page}");
    assert!(main_page.contains("asif\\-from\\-raw(1)"), "{main_page}");
    let create_page = fs::read_to_string(man.join("asif-create.1")).unwrap();
    assert!(create_page.contains("\\-\\-apfs"), "{create_page}");

    let completions = out.join("completions");
    assert_eq!(names(&completions), ["_asif", "asif.bash", "asif.fish"]);
    for file in names(&completions) {
        let text = fs::read_to_string(completions.join(&file)).unwrap();
        assert!(text.contains("from-raw"), "{file}: {text}");
        assert!(text.contains("experimental-write"), "{file}: {text}");
    }

    // The commands for internal use appear nowhere.
    for (dir, file) in pages
        .iter()
        .map(|p| (&man, p.to_string()))
        .chain(names(&completions).into_iter().map(|c| (&completions, c)))
    {
        let text = fs::read_to_string(dir.join(&file)).unwrap();
        for hidden in ["__serve", "__probe", "__generate"] {
            assert!(!text.contains(hidden), "{file} mentions {hidden}");
        }
    }
}

#[test]
fn generate_docs_into_an_existing_directory_replaces_old_files() {
    let d = tmp();
    fs::create_dir_all(d.path().join("man")).unwrap();
    fs::write(d.path().join("man/asif.1"), "old").unwrap();
    let r = asif([OsStr::new("__generate-docs"), d.path().as_os_str()]);
    assert_eq!(r.code, 0, "{}", r.err);
    let page = fs::read_to_string(d.path().join("man/asif.1")).unwrap();
    assert!(page.contains(".TH asif 1"), "{page}");
}

#[test]
fn generate_docs_names_the_directory_it_cannot_create() {
    let d = tmp();
    let file = write_image(d.path(), "file", b"x");
    let r = asif([OsStr::new("__generate-docs"), file.as_os_str()]);
    assert_eq!(r.code, 1, "{}", r.err);
    assert!(r.err.starts_with("asif: "), "{}", r.err);
    assert!(
        r.err.contains(&format!("{}/man", file.display())),
        "{}",
        r.err
    );
}

#[test]
fn generate_docs_is_not_listed_in_the_help() {
    let r = asif(["--help"]);
    assert_eq!(r.code, 0);
    assert!(!r.out.contains("__generate"), "{}", r.out);
}

// ---------------------------------------------------------------- encrypted images

/// Passphrase of the encrypted test images; `NFC` is "Prüfung" with a composed ü.
const PASSPHRASE: &[u8] = b"s3cret-pass";
const NFC: &[u8] = "Pr\u{fc}fung".as_bytes();
const NFD: &[u8] = "Pru\u{308}fung".as_bytes();

/// Write `plain`, a complete ASIF file, as an encrypted image with `passphrase`. Few iterations,
/// so the tests stay fast.
fn write_encrypted(dir: &Path, name: &str, plain: &[u8], passphrase: &[u8]) -> PathBuf {
    use asif::Storage;
    let p = dir.join(name);
    let file = fs::File::options()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&p)
        .unwrap();
    let storage = asif::create_encrypted(asif::FileStorage::new(file), passphrase, 1000).unwrap();
    storage.write_all_at(plain, 0).unwrap();
    storage.sync_data().unwrap();
    p
}

/// The UUID in the encryption header of `image`, formatted like `info` shows UUIDs.
fn encryption_uuid(image: &Path) -> String {
    let storage = asif::FileStorage::new(fs::File::open(image).unwrap());
    let header = asif::encrypted::EncryptionHeader::read(&storage).unwrap();
    let hex: String = header.uuid.iter().map(|b| format!("{b:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    )
}

/// Run `asif` with `input` on standard input.
fn asif_input<I, S>(args: I, input: &[u8]) -> Run
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    use std::io::Write;
    let mut child = Command::new(env!("CARGO_BIN_EXE_asif"))
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    // A command that does not read its input may already have ended.
    let _ = stdin.write_all(input);
    drop(stdin);
    run_of(child.wait_with_output().unwrap())
}

/// Run `asif` without a terminal and with `/dev/null` as standard input, or `None` if that is not
/// possible here.
fn asif_without_terminal(args: &[&OsStr]) -> Option<Run> {
    let mut command = if fs::File::options()
        .read(true)
        .write(true)
        .open("/dev/tty")
        .is_err()
    {
        Command::new(env!("CARGO_BIN_EXE_asif"))
    } else if Path::new("/usr/bin/setsid").exists() {
        // A new session has no controlling terminal.
        let mut c = Command::new("/usr/bin/setsid");
        c.args(["--wait", env!("CARGO_BIN_EXE_asif")]);
        c
    } else {
        skip_without_tty_tools("a terminal is open and setsid is missing");
        return None;
    };
    let o = command.args(args).stdin(Stdio::null()).output().unwrap();
    Some(run_of(o))
}

/// Report a terminal test skipped because `script` or `setsid` is missing.
/// `ASIF_REQUIRE_TTY_TOOLS=1`, which CI sets, makes that a failure.
fn skip_without_tty_tools(reason: &str) {
    assert!(
        std::env::var_os("ASIF_REQUIRE_TTY_TOOLS").is_none_or(|v| v != "1"),
        "ASIF_REQUIRE_TTY_TOOLS=1, but {reason}"
    );
    common::skip(reason);
}

fn no_terminal_message(image: &Path) -> String {
    format!(
        "asif: {}: encrypted, but there is no terminal to ask for the passphrase on; give it \
         with --stdin-passphrase\n",
        image.display()
    )
}

#[test]
fn check_unlocks_with_the_passphrase_from_stdin() {
    let d = tmp();
    let img = write_encrypted(d.path(), "e.asif", &small_image(), PASSPHRASE);
    let mut input = PASSPHRASE.to_vec();
    input.push(b'\n');
    let r = asif_input(
        [
            OsStr::new("check"),
            OsStr::new("--stdin-passphrase"),
            img.as_os_str(),
        ],
        &input,
    );
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(r.out.contains("No problems found"), "{}", r.out);
    assert_eq!(r.err, "");
}

#[test]
fn a_wrong_passphrase_is_reported_and_nothing_else() {
    let d = tmp();
    let img = write_encrypted(d.path(), "e.asif", &small_image(), PASSPHRASE);
    let r = asif_input(
        [
            OsStr::new("check"),
            OsStr::new("--stdin-passphrase"),
            img.as_os_str(),
        ],
        b"wrong\n",
    );
    assert_eq!(r.code, 1);
    assert_eq!(r.out, "");
    assert_eq!(
        r.err,
        format!("asif: {}: wrong passphrase\n", img.display())
    );
}

#[test]
fn a_wrong_non_ascii_passphrase_explains_the_byte_comparison() {
    let d = tmp();
    let img = write_encrypted(d.path(), "e.asif", &small_image(), NFC);
    let r = asif_input(
        [
            OsStr::new("check"),
            OsStr::new("--stdin-passphrase"),
            img.as_os_str(),
        ],
        NFD,
    );
    assert_eq!(r.code, 1);
    assert_eq!(
        r.err,
        format!(
            "asif: {}: wrong passphrase; passphrases are compared byte for byte, so a differently \
             composed accented letter does not match\n",
            img.display()
        )
    );
    // The exact bytes unlock.
    let r = asif_input(
        [
            OsStr::new("check"),
            OsStr::new("--stdin-passphrase"),
            img.as_os_str(),
        ],
        NFC,
    );
    assert_eq!(r.code, 0, "{}", r.err);
}

#[test]
fn an_empty_passphrase_on_stdin_is_refused() {
    let d = tmp();
    let img = write_encrypted(d.path(), "e.asif", &small_image(), PASSPHRASE);
    for input in [&b""[..], b"\n"] {
        let r = asif_input(
            [
                OsStr::new("check"),
                OsStr::new("--stdin-passphrase"),
                img.as_os_str(),
            ],
            input,
        );
        assert_eq!(r.code, 1, "{input:?}");
        assert_eq!(
            r.err, "asif: the passphrase on standard input is empty\n",
            "{input:?}"
        );
    }
}

#[test]
fn without_terminal_and_flag_the_error_names_the_flag() {
    let d = tmp();
    let img = write_encrypted(d.path(), "e.asif", &small_image(), PASSPHRASE);
    for command in ["check", "info"] {
        let Some(r) = asif_without_terminal(&[OsStr::new(command), img.as_os_str()]) else {
            return;
        };
        assert_eq!(r.code, 1, "{command}");
        assert_eq!(r.err, no_terminal_message(&img), "{command}");
    }
    let raw = d.path().join("e.raw");
    let Some(r) = asif_without_terminal(&[OsStr::new("to-raw"), img.as_os_str(), raw.as_os_str()])
    else {
        return;
    };
    assert_eq!(r.code, 1);
    assert_eq!(r.err, no_terminal_message(&img));
    assert!(!raw.exists());
}

#[test]
fn plain_images_never_ask_and_never_read_stdin() {
    let d = tmp();
    let img = write_image(d.path(), "a.asif", &small_image());
    let r = asif_input(
        [
            OsStr::new("check"),
            OsStr::new("--stdin-passphrase"),
            img.as_os_str(),
        ],
        &pseudo_random(9, 1000),
    );
    assert_eq!(r.code, 0, "{}", r.err);
    if let Some(r) = asif_without_terminal(&[OsStr::new("check"), img.as_os_str()]) {
        assert_eq!(r.code, 0, "{}", r.err);
        assert_eq!(r.err, "");
    }
}

#[test]
fn to_raw_of_an_encrypted_image_writes_the_decrypted_content() {
    let d = tmp();
    let plain = write_image(d.path(), "p.asif", &small_image());
    let img = write_encrypted(d.path(), "e.asif", &small_image(), PASSPHRASE);
    let (from_plain, from_encrypted) = (d.path().join("p.raw"), d.path().join("e.raw"));
    assert_eq!(to_raw(&plain, &from_plain, &[]).code, 0);
    let r = asif_input(
        [
            OsStr::new("to-raw"),
            OsStr::new("--stdin-passphrase"),
            img.as_os_str(),
            from_encrypted.as_os_str(),
        ],
        PASSPHRASE,
    );
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(fs::read(&from_encrypted).unwrap() == fs::read(&from_plain).unwrap());
    assert!(fs::read(&from_encrypted).unwrap() == small_raw());
    // The plaintext is for this user only, whatever the umask lets others read otherwise.
    let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&from_encrypted), 0o600);

    // A wrong passphrase leaves no file behind.
    let raw = d.path().join("wrong.raw");
    let r = asif_input(
        [
            OsStr::new("to-raw"),
            OsStr::new("--stdin-passphrase"),
            img.as_os_str(),
            raw.as_os_str(),
        ],
        b"wrong\n",
    );
    assert_eq!(r.code, 1);
    assert_eq!(
        r.err,
        format!("asif: {}: wrong passphrase\n", img.display())
    );
    assert!(!raw.exists());
}

#[test]
fn to_raw_help_says_that_it_decrypts() {
    let r = asif(["to-raw", "--help"]);
    assert_eq!(r.code, 0);
    assert!(r.out.contains("decrypted"), "{}", r.out);
    assert!(r.out.contains("--stdin-passphrase"), "{}", r.out);
}

#[test]
fn info_of_an_encrypted_image_adds_the_encryption_line() {
    let d = tmp();
    let img = write_encrypted(d.path(), "e.asif", &small_image(), PASSPHRASE);
    let encrypted = format!(
        "Encrypted:   yes (AES-256, encrcdsa v2, UUID {})",
        encryption_uuid(&img)
    );
    let r = asif_input(
        [
            OsStr::new("info"),
            OsStr::new("--stdin-passphrase"),
            img.as_os_str(),
        ],
        PASSPHRASE,
    );
    assert_eq!(r.code, 0, "{}", r.err);
    let lines: Vec<&str> = r.out.lines().collect();
    assert_eq!(lines[0], format!("File:        {}", img.display()));
    assert_eq!(lines[1], encrypted);
    for line in [
        "Size:        262144 bytes (256.0 KiB)",
        "Chunk size:  32768 bytes",
        "Chunks:      uninitialized 4, full 2, unmapped 1, partial 1",
    ] {
        assert!(lines.contains(&line), "missing {line:?} in:\n{}", r.out);
    }
    let file_size = fs::metadata(&img).unwrap().len();
    assert!(
        r.out.contains(&format!("File size:   {file_size} bytes")),
        "{}",
        r.out
    );

    // Without a passphrase: the facts of the encryption header, then the error.
    let head = format!("File:        {}\n{encrypted}\n", img.display());
    let r = asif_input(
        [
            OsStr::new("info"),
            OsStr::new("--stdin-passphrase"),
            img.as_os_str(),
        ],
        b"wrong",
    );
    assert_eq!((r.code, r.out.as_str()), (1, head.as_str()));
    assert_eq!(
        r.err,
        format!("asif: {}: wrong passphrase\n", img.display())
    );
    if let Some(r) = asif_without_terminal(&[OsStr::new("info"), img.as_os_str()]) {
        assert_eq!((r.code, r.out.as_str()), (1, head.as_str()));
        assert_eq!(r.err, no_terminal_message(&img));
    }
}

#[test]
fn info_of_a_broken_encrypted_image_still_shows_the_header() {
    let d = tmp();
    let bytes = ImageBuilder::new()
        .full(0, &[1; CS])
        .raw_dir_entry_both(0, 0xFF00_0000_0000_0000)
        .build();
    let img = write_encrypted(d.path(), "bad.asif", &bytes, PASSPHRASE);
    let r = asif_input(
        [
            OsStr::new("info"),
            OsStr::new("--stdin-passphrase"),
            img.as_os_str(),
        ],
        PASSPHRASE,
    );
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(r.out.contains("Encrypted:   yes"), "{}", r.out);
    assert!(r.out.contains("Size:        262144 bytes"), "{}", r.out);
    assert!(r.out.contains("unavailable"), "{}", r.out);
}

/// Run `shell` in a new terminal made by `script`, with `ASIF` and `IMG` in the environment;
/// once `Passphrase` appears on the terminal, type `keys`. The terminal's output and the exit
/// code of `script`, or `None` without `script`.
fn on_terminal(shell: &str, img: &Path, keys: &[u8]) -> Option<(String, i32)> {
    on_terminal_typing(shell, img, &[keys])
}

/// Like [`on_terminal`], but with one line for each prompt: `lines[n]` is typed once the prompt
/// has appeared `n + 1` times. A prompt is anything that asks for a passphrase.
fn on_terminal_typing(shell: &str, img: &Path, lines: &[&[u8]]) -> Option<(String, i32)> {
    use std::io::Write;
    if !Path::new("/usr/bin/script").exists() {
        skip_without_tty_tools("script (util-linux) is not installed");
        return None;
    }
    let mut child = Command::new("/usr/bin/script")
        .args(["--quiet", "--return", "--command", shell, "/dev/null"])
        .env("ASIF", env!("CARGO_BIN_EXE_asif"))
        .env("IMG", img)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        let mut all = Vec::new();
        let mut buf = [0; 4096];
        while let Ok(n @ 1..) = stdout.read(&mut buf) {
            all.extend_from_slice(&buf[..n]);
            let _ = tx.send(String::from_utf8_lossy(&all).into_owned());
        }
        String::from_utf8_lossy(&all).into_owned()
    });
    let mut stdin = child.stdin.take().unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    for (n, line) in lines.iter().enumerate() {
        loop {
            let seen = rx.recv_timeout(deadline.saturating_duration_since(Instant::now()));
            let seen = seen.expect("no prompt on the terminal");
            if seen.matches("assphrase").count() > n {
                break;
            }
        }
        stdin.write_all(line).unwrap();
    }
    // A command that asks once more than expected would wait forever.
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("still running: {}", reader.join().unwrap());
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    drop(stdin);
    Some((reader.join().unwrap(), status.code().unwrap()))
}

#[test]
fn the_passphrase_is_read_from_the_terminal_without_echo() {
    let d = tmp();
    let img = write_encrypted(d.path(), "e.asif", &small_image(), PASSPHRASE);
    // A typo erased with backspace on the way.
    let mut keys = b"s3cX\x7fret-pass".to_vec();
    keys.push(b'\r');
    let shell = "\"$ASIF\" check \"$IMG\"; echo \"code=$?\"; stty -a";
    let Some((out, _)) = on_terminal(shell, &img, &keys) else {
        return;
    };
    assert!(out.contains("No problems found"), "{out}");
    assert!(out.contains("code=0"), "{out}");
    assert!(!out.contains("ret-pass"), "echoed: {out}");
    let modes: Vec<&str> = out.split_whitespace().collect();
    for mode in ["echo", "icanon", "isig"] {
        assert!(modes.contains(&mode), "{mode} not restored: {out}");
    }
}

#[test]
fn ctrl_c_at_the_passphrase_prompt_restores_the_terminal() {
    let d = tmp();
    let img = write_encrypted(d.path(), "e.asif", &small_image(), PASSPHRASE);
    let shell = "\"$ASIF\" check \"$IMG\"; echo \"code=$?\"; stty -a";
    let Some((out, _)) = on_terminal(shell, &img, b"zq9\x03") else {
        return;
    };
    assert!(out.contains("code=130"), "{out}");
    assert!(!out.contains("zq9"), "echoed: {out}");
    let modes: Vec<&str> = out.split_whitespace().collect();
    for mode in ["echo", "icanon", "isig"] {
        assert!(modes.contains(&mode), "{mode} not restored: {out}");
    }
}

// ---------------------------------------------------------------- creating encrypted images

/// `asif ARGS` with `--encrypt --stdin-passphrase` after the command name and `passphrase` on
/// standard input.
fn encrypting(command: &str, args: &[&OsStr], passphrase: &[u8]) -> Run {
    let mut all: Vec<&OsStr> = vec![command.as_ref(), "--encrypt".as_ref()];
    all.push("--stdin-passphrase".as_ref());
    all.extend(args);
    asif_input(all, passphrase)
}

/// `asif COMMAND --stdin-passphrase IMAGE` with [`PASSPHRASE`].
fn unlocked(command: &str, image: &Path) -> Run {
    let args = [
        command.as_ref(),
        "--stdin-passphrase".as_ref(),
        image.as_os_str(),
    ];
    asif_input(args, PASSPHRASE)
}

#[test]
fn create_encrypt_makes_an_encrypted_image() {
    let d = tmp();
    let img = d.path().join("e.asif");
    let r = encrypting(
        "create",
        &["--size".as_ref(), "64m".as_ref(), img.as_ref()],
        PASSPHRASE,
    );
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(r.out, "");
    assert_eq!(names(d.path()), ["e.asif"], "no temporary file may remain");

    let bytes = fs::read(&img).unwrap();
    assert_eq!(&bytes[..8], b"encrcdsa");
    let storage = asif::FileStorage::new(fs::File::open(&img).unwrap());
    let header = asif::encrypted::EncryptionHeader::read(&storage).unwrap();
    assert_eq!(header.passphrases.len(), 1);
    assert_eq!(header.passphrases[0].iterations, 300_000);

    let r = unlocked("info", &img);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(r.out.contains("Encrypted:   yes"), "{}", r.out);
    assert!(r.out.contains("Size:        67108864 bytes"), "{}", r.out);
    let r = unlocked("check", &img);
    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
    assert!(r.out.contains("No problems found"), "{}", r.out);
    assert!(!r.out.contains("Unreferenced"), "{}", r.out);

    let raw = d.path().join("e.raw");
    let args = [
        "to-raw".as_ref(),
        "--stdin-passphrase".as_ref(),
        img.as_os_str(),
        raw.as_os_str(),
    ];
    assert_eq!(asif_input(args, PASSPHRASE).code, 0);
    assert!(fs::read(&raw).unwrap() == vec![0; 64 * MIB]);

    // Each image gets its own salt and keys.
    let other = d.path().join("f.asif");
    let r = encrypting(
        "create",
        &["--size".as_ref(), "1m".as_ref(), other.as_ref()],
        PASSPHRASE,
    );
    assert_eq!(r.code, 0, "{}", r.err);
    let other = asif::FileStorage::new(fs::File::open(&other).unwrap());
    let other = asif::encrypted::EncryptionHeader::read(&other).unwrap();
    assert_ne!(other.uuid, header.uuid);
    assert_ne!(other.passphrases[0].salt, header.passphrases[0].salt);
    assert_ne!(other.passphrases[0].wrapped, header.passphrases[0].wrapped);
}

#[test]
fn from_raw_encrypt_keeps_the_content() {
    let d = tmp();
    let content = pseudo_random(31, 3 * MIB);
    let raw = write_image(d.path(), "a.raw", &content);
    let img = d.path().join("e.asif");
    let r = encrypting("from-raw", &[raw.as_ref(), img.as_ref()], PASSPHRASE);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!((r.out.as_str(), r.err.as_str()), ("", ""));
    assert_eq!(names(d.path()), ["a.raw", "e.asif"]);
    let bytes = fs::read(&img).unwrap();
    assert_eq!(&bytes[..8], b"encrcdsa");
    assert!(
        !contains(&bytes, &content[MIB..MIB + 64]),
        "stored in plain text"
    );

    let back = d.path().join("b.raw");
    let args = [
        "to-raw".as_ref(),
        "--stdin-passphrase".as_ref(),
        img.as_os_str(),
        back.as_os_str(),
    ];
    let r = asif_input(args, PASSPHRASE);
    assert_eq!(r.code, 0, "{}", r.err);
    assert!(fs::read(&back).unwrap() == content);
    let r = unlocked("check", &img);
    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
}

#[test]
fn an_empty_new_passphrase_creates_nothing() {
    let d = tmp();
    let raw = write_image(d.path(), "a.raw", &[7; 4096]);
    let img = d.path().join("e.asif");
    for input in [&b""[..], b"\n"] {
        let r = encrypting(
            "create",
            &["--size".as_ref(), "1m".as_ref(), img.as_ref()],
            input,
        );
        assert_eq!(r.code, 1, "{input:?}");
        assert_eq!(r.err, "asif: the passphrase on standard input is empty\n");
        assert_eq!(names(d.path()), ["a.raw"]);
        let r = encrypting("from-raw", &[raw.as_ref(), img.as_ref()], input);
        assert_eq!(r.code, 1, "{input:?}");
        assert_eq!(r.err, "asif: the passphrase on standard input is empty\n");
        assert_eq!(names(d.path()), ["a.raw"]);
    }
}

#[test]
fn the_passphrase_options_need_encrypt() {
    let d = tmp();
    let img = d.path().join("e.asif");
    let raw = write_image(d.path(), "a.raw", &[7; 4096]);
    let create = asif_input(
        [
            "create".as_ref(),
            "--stdin-passphrase".as_ref(),
            "--size".as_ref(),
            "1m".as_ref(),
            img.as_os_str(),
        ],
        PASSPHRASE,
    );
    let from_raw = asif_input(
        [
            "from-raw".as_ref(),
            "--stdin-passphrase".as_ref(),
            raw.as_os_str(),
            img.as_os_str(),
        ],
        PASSPHRASE,
    );
    for r in [create, from_raw] {
        assert_eq!(r.code, 2, "{}", r.err);
        assert!(r.err.contains("--encrypt"), "{}", r.err);
    }
    assert_eq!(names(d.path()), ["a.raw"]);
    for command in ["create", "from-raw"] {
        let r = asif([command, "--help"]);
        assert!(r.out.contains("--encrypt"), "{}", r.out);
        assert!(r.out.contains("--stdin-passphrase"), "{}", r.out);
    }
}

#[test]
fn an_existing_target_is_refused_before_the_passphrase_is_asked() {
    let d = tmp();
    let img = write_image(d.path(), "e.asif", b"old");
    let raw = write_image(d.path(), "a.raw", &[7; 4096]);
    // Without a terminal, asking would fail with another message.
    let args = [
        "create".as_ref(),
        "--encrypt".as_ref(),
        "--size".as_ref(),
        "1m".as_ref(),
        img.as_os_str(),
    ];
    let Some(r) = asif_without_terminal(&args) else {
        return;
    };
    assert_eq!(r.code, 1);
    assert!(r.err.contains("exists"), "{}", r.err);
    let args = [
        "from-raw".as_ref(),
        "--encrypt".as_ref(),
        raw.as_os_str(),
        img.as_os_str(),
    ];
    let Some(r) = asif_without_terminal(&args) else {
        return;
    };
    assert_eq!(r.code, 1);
    assert!(r.err.contains("exists"), "{}", r.err);
    assert_eq!(fs::read(&img).unwrap(), b"old");
    assert_eq!(names(d.path()), ["a.raw", "e.asif"]);
}

#[test]
fn create_encrypt_without_terminal_or_flag_names_the_flag() {
    let d = tmp();
    let img = d.path().join("e.asif");
    let args = [
        "create".as_ref(),
        "--encrypt".as_ref(),
        "--size".as_ref(),
        "1m".as_ref(),
        img.as_os_str(),
    ];
    let Some(r) = asif_without_terminal(&args) else {
        return;
    };
    assert_eq!(r.code, 1);
    assert_eq!(
        r.err,
        format!(
            "asif: {}: to be encrypted, but there is no terminal to ask for the passphrase on; \
             give it with --stdin-passphrase\n",
            img.display()
        )
    );
    assert_eq!(names(d.path()), Vec::<String>::new());
}

#[test]
fn create_encrypt_with_apfs_makes_a_sound_volume() {
    if !installed("mkfs.apfs") {
        return;
    }
    let d = tmp();
    let img = d.path().join("e.asif");
    let args = [
        "--size".as_ref(),
        "64m".as_ref(),
        "--apfs=Secret".as_ref(),
        img.as_os_str(),
    ];
    let r = encrypting("create", &args, PASSPHRASE);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!((r.out.as_str(), r.err.as_str()), ("", ""));
    assert_eq!(names(d.path()), ["e.asif"], "no scratch file may remain");
    let bytes = fs::read(&img).unwrap();
    assert_eq!(&bytes[..8], b"encrcdsa");
    assert!(
        !contains(&bytes, b"NXSB"),
        "the volume is stored in plain text"
    );
    assert!(
        !contains(&bytes, b"EFI PART"),
        "the GPT is stored in plain text"
    );
    let r = unlocked("check", &img);
    assert_eq!(r.code, 0, "{}{}", r.out, r.err);

    let raw = d.path().join("judge.raw");
    let args = [
        "to-raw".as_ref(),
        "--stdin-passphrase".as_ref(),
        img.as_os_str(),
        raw.as_os_str(),
    ];
    assert_eq!(asif_input(args, PASSPHRASE).code, 0);
    let content = judge_apfs_raw(d.path(), &raw);
    assert_eq!(&content[32..36], b"NXSB");
    assert!(contains(&content, b"Secret\0"));
    assert_eq!(stored_owners(&content), NOBODY_IN_PARTICULAR);
}

/// `create --encrypt OPTIONS` of `IMG` on a terminal, with the given lines typed at the prompts.
fn create_on_terminal(options: &str, img: &Path, lines: &[&[u8]]) -> Option<String> {
    let shell = format!("\"$ASIF\" create --encrypt {options} \"$IMG\"; echo \"code=$?\"; stty -a");
    let (out, _) = on_terminal_typing(&shell, img, lines)?;
    let modes: Vec<&str> = out.split_whitespace().collect();
    for mode in ["echo", "icanon", "isig"] {
        assert!(modes.contains(&mode), "{mode} not restored: {out}");
    }
    Some(out)
}

#[test]
fn create_encrypt_asks_twice_on_the_terminal() {
    let d = tmp();
    let img = d.path().join("e.asif");
    let Some(out) = create_on_terminal(
        "--size 1m",
        &img,
        &[b"s3cX\x7fret-pass\r", b"s3cret-pass\r"],
    ) else {
        return;
    };
    assert!(out.contains("New passphrase"), "{out}");
    assert!(out.contains("Repeat"), "{out}");
    assert!(out.contains("code=0"), "{out}");
    assert!(!out.contains("ret-pass"), "echoed: {out}");
    assert_eq!(names(d.path()), ["e.asif"]);
    let r = unlocked("check", &img);
    assert_eq!(r.code, 0, "{}{}", r.out, r.err);
}

#[test]
fn different_passphrases_on_the_terminal_create_nothing() {
    let d = tmp();
    let img = d.path().join("e.asif");
    // With an APFS volume, if possible: no scratch file may be left either.
    let mkfs = ["/usr/sbin", "/usr/bin", "/sbin", "/bin"]
        .iter()
        .any(|d| Path::new(d).join("mkfs.apfs").exists());
    let options = if mkfs {
        "--size 1m --apfs A"
    } else {
        "--size 1m"
    };
    let Some(out) = create_on_terminal(options, &img, &[b"s3cret-pass\r", b"s3cret-pasS\r"]) else {
        return;
    };
    assert!(out.contains("the passphrases do not match"), "{out}");
    assert!(out.contains("code=1\r"), "{out}");
    assert_eq!(names(d.path()), Vec::<String>::new());
}

#[test]
fn control_characters_in_a_new_passphrase_are_refused_on_the_terminal() {
    let d = tmp();
    let img = d.path().join("e.asif");
    // A habitual Ctrl-W (erase a word) is no editing key here and would stay invisible.
    let Some(out) = create_on_terminal("--size 1m", &img, &[b"s3cret\x17pass\r"]) else {
        return;
    };
    assert!(out.contains("control character"), "{out}");
    assert!(out.contains("code=1\r"), "{out}");
    assert!(!out.contains("Repeat"), "{out}");
    assert_eq!(names(d.path()), Vec::<String>::new());
}

/// Whether process `pid` holds a core file size limit of 0, soft and hard, and cannot be dumped.
fn has_no_core_dumps(pid: u32) -> bool {
    let limits = fs::read_to_string(format!("/proc/{pid}/limits")).unwrap();
    let line = limits
        .lines()
        .find(|l| l.starts_with("Max core file size"))
        .unwrap();
    let fields: Vec<&str> = line.split_whitespace().collect();
    // Max core file size <soft> <hard> bytes
    fields[4..6] == ["0", "0"] && is_not_dumpable(pid)
}

/// Whether process `pid`, which runs as this user, cannot be dumped (`PR_SET_DUMPABLE` 0): the
/// kernel then gives the files below `/proc/PID` to root. Root cannot see that difference, so
/// for root this only checks that the process runs as root.
fn is_not_dumpable(pid: u32) -> bool {
    let status = format!("/proc/{pid}/status");
    let Ok(owner) = fs::metadata(&status).map(|m| m.uid()) else {
        return false;
    };
    let me = rustix::process::geteuid().as_raw();
    let text = fs::read_to_string(&status).unwrap_or_default();
    let euid = text
        .lines()
        .find_map(|l| l.strip_prefix("Uid:"))
        .and_then(|l| l.split_whitespace().nth(1)?.parse::<u32>().ok());
    euid == Some(me) && (me == 0 || owner != me)
}

#[test]
fn every_command_dumps_no_core_once_it_reads_a_passphrase() {
    use std::io::Write;
    let own = rustix::process::getrlimit(rustix::process::Resource::Core);
    if own.maximum == Some(0) {
        common::skip("core dumps are off for the tests already, so nothing would be shown");
        return;
    }
    let d = tmp();
    let img = write_encrypted(d.path(), "e.asif", &small_image(), PASSPHRASE);
    let raw = write_image(d.path(), "s.raw", &small_raw());
    let (new, from, to) = (
        d.path().join("new.asif"),
        d.path().join("from.asif"),
        d.path().join("e.raw"),
    );
    let commands: [&[&OsStr]; 5] = [
        &[
            "create".as_ref(),
            "--encrypt".as_ref(),
            "--size".as_ref(),
            "1m".as_ref(),
            new.as_ref(),
        ],
        &[
            "from-raw".as_ref(),
            "--encrypt".as_ref(),
            raw.as_ref(),
            from.as_ref(),
        ],
        &["info".as_ref(), img.as_ref()],
        &["check".as_ref(), img.as_ref()],
        &["to-raw".as_ref(), img.as_ref(), to.as_ref()],
    ];
    for args in commands {
        let mut child = Command::new(env!("CARGO_BIN_EXE_asif"))
            .args(args)
            .arg("--stdin-passphrase")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // The command waits for the end of the passphrase meanwhile, so this is no race.
        let deadline = Instant::now() + Duration::from_secs(20);
        while !has_no_core_dumps(child.id()) {
            if child.try_wait().unwrap().is_some() {
                let r = run_of(child.wait_with_output().unwrap());
                panic!("{args:?}: ended before reading the passphrase: {}", r.err);
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                panic!("{args:?}: core dumps are still on while the passphrase is read");
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(PASSPHRASE).unwrap();
        drop(stdin);
        let r = run_of(child.wait_with_output().unwrap());
        assert_eq!(r.code, 0, "{args:?}: {}{}", r.out, r.err);
    }
}
