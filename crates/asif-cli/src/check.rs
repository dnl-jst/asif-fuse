//! `asif check`: full structural check with every problem listed.

use std::fmt::Write as _;
use std::path::Path;
use std::process::ExitCode;

use asif::Image;

use crate::attach::open_failure;
use crate::util::{Failure, emit};

/// Most unreferenced chunk numbers listed individually.
const LISTED_UNREFERENCED: usize = 16;

pub fn run(path: &Path) -> Result<ExitCode, Failure> {
    let image = Image::open(path).map_err(|e| open_failure(path, e))?;
    let report = image.check().map_err(|e| Failure::at(path, e))?;

    let mut text = String::new();
    let _ = writeln!(text, "File:        {}", path.display());
    let _ = writeln!(
        text,
        "Chunks:      uninitialized {}, full {}, unmapped {}, partial {}",
        report.uninitialized, report.full, report.unmapped, report.partial
    );
    if !report.unreferenced.is_empty() {
        let shown: Vec<String> = report
            .unreferenced
            .iter()
            .take(LISTED_UNREFERENCED)
            .map(u64::to_string)
            .collect();
        let more = report
            .unreferenced
            .len()
            .saturating_sub(LISTED_UNREFERENCED);
        let _ = write!(
            text,
            "Unreferenced chunks: {} (harmless: file space that no table uses; numbers {}",
            report.unreferenced.len(),
            shown.join(", ")
        );
        if more > 0 {
            let _ = write!(text, ", and {more} more");
        }
        text.push_str(")\n");
    }
    if report.problems.is_empty() {
        text.push_str("No problems found\n");
    } else {
        let _ = writeln!(text, "{} problems found:", report.problems.len());
        for p in &report.problems {
            let _ = writeln!(text, "  - {p}");
        }
    }
    emit(&text)?;
    Ok(if report.problems.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    })
}
