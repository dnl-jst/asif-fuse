//! `scripts/release-check.sh`, which the release workflow runs before it builds anything: the tag
//! must match the workspace version and `CHANGELOG.md` must have a dated entry for it.

use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};

const CARGO: &str = r#"[workspace]
members = ["crates/asif"]

[workspace.dependencies]
version = "9.9.9"

[workspace.package]
version = "0.2.0"
edition = "2024"

[package]
version = "7.7.7"
"#;

const CHANGELOG: &str = "# Changelog

## [Unreleased]

## [0.2.0] - 2027-01-15

### Added

- Something new.

## [0.1.0] - 2026-12-31

- First release.
";

struct Run {
    code: i32,
    out: String,
    err: String,
}

/// Run the script in a directory that holds `cargo` and `changelog` as its files.
fn check(cargo: &str, changelog: Option<&str>, args: &[&str]) -> (Run, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("Cargo.toml"), cargo).unwrap();
    if let Some(text) = changelog {
        fs::write(dir.path().join("CHANGELOG.md"), text).unwrap();
    }
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/release-check.sh");
    let o = Command::new("timeout")
        .args(["-k", "5", "30", "bash"])
        .arg(script)
        .args(args)
        .current_dir(dir.path())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let run = Run {
        code: o.status.code().unwrap(),
        out: String::from_utf8(o.stdout).unwrap(),
        err: String::from_utf8(o.stderr).unwrap(),
    };
    (run, dir)
}

fn assert_fails(run: &Run, message: &str) {
    assert_eq!(run.code, 1, "{}", run.err);
    assert!(run.err.starts_with("release-check: "), "{}", run.err);
    assert!(run.err.contains(message), "{}", run.err);
    assert_eq!(run.out, "");
}

#[test]
fn a_matching_tag_passes_and_the_notes_are_its_entry() {
    let (r, dir) = check(CARGO, Some(CHANGELOG), &["v0.2.0", "notes.md"]);
    assert_eq!(r.code, 0, "{}", r.err);
    assert_eq!(r.err, "");
    assert_eq!(
        r.out,
        "release-check: v0.2.0 matches Cargo.toml and CHANGELOG.md\n"
    );
    let notes = fs::read_to_string(dir.path().join("notes.md")).unwrap();
    assert_eq!(notes, "### Added\n\n- Something new.\n");
}

#[test]
fn the_last_entry_runs_to_the_end_of_the_file() {
    let cargo = CARGO.replace("\"0.2.0\"", "\"0.1.0\"");
    let (r, dir) = check(&cargo, Some(CHANGELOG), &["v0.1.0", "notes.md"]);
    assert_eq!(r.code, 0, "{}", r.err);
    let notes = fs::read_to_string(dir.path().join("notes.md")).unwrap();
    assert_eq!(notes, "- First release.\n");
}

#[test]
fn notes_are_optional() {
    let (r, _dir) = check(CARGO, Some(CHANGELOG), &["v0.2.0"]);
    assert_eq!(r.code, 0, "{}", r.err);
}

#[test]
fn pre_release_versions_are_accepted() {
    let cargo = CARGO.replace("\"0.2.0\"", "\"0.3.0-rc.1\"");
    let changelog = CHANGELOG.replace("[Unreleased]", "[0.3.0-rc.1] - 2027-02-01\n\n- Test.");
    let (r, _dir) = check(&cargo, Some(&changelog), &["v0.3.0-rc.1"]);
    assert_eq!(r.code, 0, "{}", r.err);
}

#[test]
fn a_tag_that_is_not_a_version_fails() {
    for tag in [
        "0.2.0",
        "v0.2",
        "v0.2.0.1",
        "version-0.2.0",
        "v0.2.0 ",
        "v0.2.0\nv0.2.0",
        "",
    ] {
        let (r, _dir) = check(CARGO, Some(CHANGELOG), &[tag]);
        assert_fails(&r, "is not v<version>, for example v1.2.3");
    }
}

#[test]
fn a_tag_of_another_version_fails() {
    for tag in ["v0.1.0", "v0.2.1", "v10.2.0", "v0.2.0-rc.1"] {
        let (r, _dir) = check(CARGO, Some(CHANGELOG), &[tag]);
        assert_fails(
            &r,
            "does not match the workspace version 0.2.0 in Cargo.toml",
        );
    }
}

#[test]
fn the_version_must_be_in_the_workspace_package_section() {
    let cargo = "[workspace]\nmembers = []\n\n[package]\nversion = \"0.2.0\"\n";
    let (r, _dir) = check(cargo, Some(CHANGELOG), &["v0.2.0"]);
    assert_fails(&r, "no version in [workspace.package] of Cargo.toml");
}

#[test]
fn an_entry_is_required() {
    let changelog = CHANGELOG.replace("## [0.2.0] - 2027-01-15", "## [0.2.1] - 2027-01-15");
    let (r, _dir) = check(CARGO, Some(&changelog), &["v0.2.0"]);
    assert_fails(&r, "CHANGELOG.md has no entry \"## [0.2.0] - YYYY-MM-DD\"");
}

#[test]
fn the_entry_needs_a_date() {
    for heading in [
        "## [0.2.0]",
        "## [0.2.0] - Unreleased",
        "## [0.2.0] - 2027-1-15",
    ] {
        let changelog = CHANGELOG.replace("## [0.2.0] - 2027-01-15", heading);
        let (r, _dir) = check(CARGO, Some(&changelog), &["v0.2.0"]);
        assert_fails(&r, "CHANGELOG.md has no entry \"## [0.2.0] - YYYY-MM-DD\"");
    }
}

/// The dots of the version are no wildcards, the version must be the whole name, and the heading
/// must be one of the second level.
#[test]
fn only_the_exact_version_counts() {
    for heading in [
        "## [0x2x0] - 2027-01-15",
        "## [10.2.0] - 2027-01-15",
        "## [0.2.00] - 2027-01-15",
        "### [0.2.0] - 2027-01-15",
    ] {
        let changelog = CHANGELOG.replace("## [0.2.0] - 2027-01-15", heading);
        let (r, _dir) = check(CARGO, Some(&changelog), &["v0.2.0"]);
        assert_fails(&r, "CHANGELOG.md has no entry");
    }
}

#[test]
fn blank_lines_around_the_entry_are_left_out() {
    let changelog = CHANGELOG.replace(
        "### Added\n\n- Something new.\n",
        " \n\t\n- Item.\n  \n\t\n",
    );
    let (r, dir) = check(CARGO, Some(&changelog), &["v0.2.0", "notes.md"]);
    assert_eq!(r.code, 0, "{}", r.err);
    let notes = fs::read_to_string(dir.path().join("notes.md")).unwrap();
    assert_eq!(notes, "- Item.\n");
}

#[test]
fn an_empty_entry_fails() {
    let changelog = CHANGELOG.replace("### Added\n\n- Something new.\n", "\n \n");
    let (r, _dir) = check(CARGO, Some(&changelog), &["v0.2.0"]);
    assert_fails(&r, "the entry for 0.2.0 in CHANGELOG.md is empty");
}

#[test]
fn a_missing_changelog_fails() {
    let (r, _dir) = check(CARGO, None, &["v0.2.0"]);
    assert_fails(&r, "CHANGELOG.md has no entry");
}

#[test]
fn wrong_usage_exits_2() {
    for args in [&[][..], &["v0.2.0", "notes.md", "extra"]] {
        let (r, _dir) = check(CARGO, Some(CHANGELOG), args);
        assert_eq!(r.code, 2, "{args:?}: {}", r.err);
        assert!(
            r.err
                .contains("usage: scripts/release-check.sh TAG [NOTES]"),
            "{}",
            r.err
        );
    }
}
