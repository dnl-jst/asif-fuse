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
        assert!(names(&out)[0].starts_with(".asif-to-raw-"));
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
