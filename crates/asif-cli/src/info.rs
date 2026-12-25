//! `asif info`: header facts, sizes and chunk counters.

use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::ExitCode;

use asif::{Error, Header, Image};

use crate::attach::open_failure;
use crate::util::{Failure, emit, format_uuid, human_size};

pub fn run(path: &Path) -> Result<ExitCode, Failure> {
    let meta = fs::metadata(path).map_err(|e| Failure::at(path, e))?;
    let mut text = String::new();
    let _ = writeln!(text, "File:        {}", path.display());

    match Image::open(path) {
        Ok(image) => {
            let report = image.check().map_err(|e| Failure::at(path, e))?;
            describe_header(&mut text, image.header(), Some(image.size()));
            describe_file(&mut text, &meta);
            let _ = writeln!(
                text,
                "Chunks:      uninitialized {}, full {}, unmapped {}, partial {}",
                report.uninitialized, report.full, report.unmapped, report.partial
            );
            if !report.problems.is_empty() {
                let _ = writeln!(
                    text,
                    "Warning:     {} problem(s) found; run `asif check` for details",
                    report.problems.len()
                );
            }
        }
        // The header may still be readable although the structure behind it is damaged.
        Err(Error::Io(e)) => return Err(Failure::at(path, e)),
        Err(e @ Error::Locked) => return Err(open_failure(path, e)),
        Err(e) => {
            let header = read_header(path).map_err(|_| Failure::at(path, &e))?;
            describe_header(&mut text, &header, None);
            describe_file(&mut text, &meta);
            let _ = writeln!(text, "Chunks:      unavailable ({e})");
            let _ = writeln!(
                text,
                "Warning:     the image structure is damaged; run `asif check` for details"
            );
        }
    }
    emit(&text)?;
    Ok(ExitCode::SUCCESS)
}

fn read_header(path: &Path) -> Result<Header, Error> {
    let mut raw = [0u8; 512];
    File::open(path)?.read_exact(&mut raw)?;
    Header::parse(&raw)
}

fn describe_header(text: &mut String, h: &Header, size: Option<u64>) {
    let size = size.or_else(|| h.sector_count.checked_mul(u64::from(h.block_size)));
    match size {
        Some(s) => {
            let _ = writeln!(text, "Size:        {s} bytes ({})", human_size(s));
        }
        None => {
            let _ = writeln!(text, "Size:        invalid (size overflows)");
        }
    }
    let _ = writeln!(text, "Chunk size:  {} bytes", h.chunk_size);
    let _ = writeln!(text, "Block size:  {} bytes", h.block_size);
    let _ = writeln!(text, "UUID:        {}", format_uuid(&h.uuid));
}

fn describe_file(text: &mut String, m: &fs::Metadata) {
    let on_disk = m.blocks().saturating_mul(512);
    let _ = writeln!(
        text,
        "File size:   {} bytes ({} bytes on disk, {})",
        m.len(),
        on_disk,
        human_size(on_disk)
    );
}
