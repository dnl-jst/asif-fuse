//! `asif to-raw`: convert an image to a sparse raw file.

use std::fs::{self, File, Permissions};
use std::io;
use std::os::unix::fs::{FileExt, MetadataExt, PermissionsExt};
use std::path::Path;
use std::process::ExitCode;

use asif::{ChunkState, Error, FileStorage, Image, Storage};
use tempfile::{Builder, NamedTempFile};

use crate::util::Failure;

/// Failure of [`write_raw`], told apart so the message can name the right file.
#[derive(Debug)]
pub enum RawError {
    /// The image could not be read.
    Read(Error),
    /// The output could not be written.
    Write(io::Error),
}

/// Write the full logical content of `image` into `out`, which must be empty and writable.
///
/// Chunks with status 0 or 2 and all-zero blocks are not written, so the output stays sparse on
/// file systems that support holes. The final length is exactly the logical image size.
pub fn write_raw<S: Storage>(image: &Image<S>, out: &File) -> Result<(), RawError> {
    let geometry = image.geometry();
    let (chunk_size, block_size, size) = (geometry.chunk_size, geometry.block_size, image.size());
    let mut buf = vec![0u8; chunk_size as usize];
    for chunk in 0..size.div_ceil(chunk_size) {
        match image.chunk_state(chunk).map_err(RawError::Read)? {
            ChunkState::Uninitialized | ChunkState::Unmapped => continue,
            ChunkState::Full(_) | ChunkState::Partial(_) => {}
        }
        let start = chunk * chunk_size;
        let len = (size - start).min(chunk_size) as usize;
        let data = &mut buf[..len];
        let got = image.read_at(data, start).map_err(RawError::Read)?;
        if got != len {
            return Err(RawError::Read(Error::Corrupt(format!(
                "short read in chunk {chunk}"
            ))));
        }
        write_nonzero_runs(out, data, start, block_size as usize).map_err(RawError::Write)?;
    }
    out.set_len(size).map_err(RawError::Write)
}

/// Write `data` (located at `start` in the output) except for blocks that are entirely zero;
/// neighbouring non-zero blocks are written with one call.
fn write_nonzero_runs(out: &File, data: &[u8], start: u64, block: usize) -> io::Result<()> {
    let mut run_start = None;
    let mut pos = 0;
    for b in data.chunks(block) {
        let zero = b.iter().all(|&x| x == 0);
        match (zero, run_start) {
            (false, None) => run_start = Some(pos),
            (true, Some(s)) => {
                out.write_all_at(&data[s..pos], start + s as u64)?;
                run_start = None;
            }
            _ => {}
        }
        pos += b.len();
    }
    if let Some(s) = run_start {
        out.write_all_at(&data[s..], start + s as u64)?;
    }
    Ok(())
}

/// Move the finished temporary file to `target`. Without `force` an existing target is never
/// replaced, even one that appeared after the caller last looked.
pub fn commit(tmp: NamedTempFile, target: &Path, force: bool) -> io::Result<()> {
    let result = if force {
        tmp.persist(target)
    } else {
        tmp.persist_noclobber(target)
    };
    // On failure the error owns the temporary file and removes it when dropped.
    result.map(drop).map_err(|e| e.error)
}

pub fn run(source: &Path, target: &Path, force: bool) -> Result<ExitCode, Failure> {
    let file = File::open(source).map_err(|e| Failure::at(source, e))?;
    let source_meta = file.metadata().map_err(|e| Failure::at(source, e))?;
    let image = Image::from_storage(FileStorage::new(file)).map_err(|e| Failure::at(source, e))?;
    check_target(target, &source_meta, force)?;

    let dir = match target.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    // Created with 0o666 minus the umask, so the result needs no permission fix-up.
    let tmp = Builder::new()
        .prefix(".asif-to-raw-")
        .permissions(Permissions::from_mode(0o666))
        .tempfile_in(dir)
        .map_err(|e| Failure::at(dir, format!("cannot create a temporary file: {e}")))?;

    write_raw(&image, tmp.as_file()).map_err(|e| match e {
        RawError::Read(e) => Failure::at(source, e),
        RawError::Write(e) => Failure::at(target, format!("cannot write: {e}")),
    })?;
    tmp.as_file()
        .sync_all()
        .map_err(|e| Failure::at(target, format!("cannot sync: {e}")))?;
    commit(tmp, target, force).map_err(|e| match e.kind() {
        io::ErrorKind::AlreadyExists => already_exists(target),
        _ => Failure::at(target, format!("cannot move the result into place: {e}")),
    })?;
    // Make the new directory entry durable as well.
    File::open(dir)
        .and_then(|d| d.sync_all())
        .map_err(|e| Failure::at(dir, format!("cannot sync the directory: {e}")))?;
    Ok(ExitCode::SUCCESS)
}

fn already_exists(target: &Path) -> Failure {
    Failure::at(target, "already exists (use --force to replace it)")
}

/// Refuse targets that must not be written; the final move re-checks atomically.
fn check_target(target: &Path, source: &fs::Metadata, force: bool) -> Result<(), Failure> {
    // Follows symlinks: a link to the source or to a device counts as that file.
    match fs::metadata(target) {
        Ok(m) => {
            if m.dev() == source.dev() && m.ino() == source.ino() {
                return Err(Failure::at(target, "is the same file as the source"));
            }
            if !m.is_file() {
                return Err(Failure::at(target, "exists and is not a regular file"));
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(Failure::at(target, e)),
    }
    match fs::symlink_metadata(target) {
        Ok(_) if !force => Err(already_exists(target)),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(Failure::at(target, e)),
    }
}

#[cfg(test)]
#[path = "../../asif/tests/common/mod.rs"]
mod common;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::to_raw::common::{ImageBuilder, pseudo_random};
    use std::fs::OpenOptions;
    use std::io::Read;
    use std::os::unix::fs::MetadataExt;

    const CS: usize = 32768;

    fn image() -> ImageBuilder {
        ImageBuilder::new()
            .full(0, &pseudo_random(1, CS))
            .unmapped(2)
            .partial(4, &pseudo_random(2, CS), &[1, 0, 1])
    }

    fn expected() -> Vec<u8> {
        let mut raw = vec![0u8; 8 * CS];
        raw[..CS].copy_from_slice(&pseudo_random(1, CS));
        let p = pseudo_random(2, CS);
        raw[4 * CS..4 * CS + 512].copy_from_slice(&p[..512]);
        raw[4 * CS + 1024..4 * CS + 1536].copy_from_slice(&p[1024..1536]);
        raw
    }

    fn content(mut f: &File) -> Vec<u8> {
        use std::io::Seek;
        f.rewind().unwrap();
        let mut v = vec![];
        f.read_to_end(&mut v).unwrap();
        v
    }

    #[test]
    fn write_raw_works_on_any_storage() {
        let image = Image::from_storage(image().build_storage()).unwrap();
        let out = tempfile::tempfile().unwrap();
        write_raw(&image, &out).unwrap();
        assert!(content(&out) == expected());
    }

    #[test]
    fn write_raw_sets_exact_length_when_the_tail_is_empty() {
        let image = Image::from_storage(ImageBuilder::new().build_storage()).unwrap();
        let out = tempfile::tempfile().unwrap();
        write_raw(&image, &out).unwrap();
        assert_eq!(out.metadata().unwrap().len(), 8 * CS as u64);
        assert_eq!(out.metadata().unwrap().blocks(), 0);
    }

    #[test]
    fn write_raw_read_failure_is_a_read_error_not_zeros() {
        let storage = image().build_storage();
        let image = Image::from_storage(storage.clone()).unwrap();
        // Fail every read of file contents past the first chunks (data of the full chunk).
        storage.fail_reads(0x8000, u64::MAX);
        let out = tempfile::tempfile().unwrap();
        let e = write_raw(&image, &out).unwrap_err();
        assert!(matches!(e, RawError::Read(Error::Io(_))), "{e:?}");
    }

    #[test]
    fn write_raw_write_failure_is_a_write_error() {
        let image = Image::from_storage(image().build_storage()).unwrap();
        let full = OpenOptions::new().write(true).open("/dev/full").unwrap();
        match write_raw(&image, &full).unwrap_err() {
            RawError::Write(e) => assert_eq!(e.raw_os_error(), Some(28), "{e}"),
            other => panic!("unexpected {other:?}"),
        }
    }

    fn tmp_in(dir: &Path) -> NamedTempFile {
        let mut t = NamedTempFile::new_in(dir).unwrap();
        io::Write::write_all(&mut t, b"new").unwrap();
        t
    }

    #[test]
    fn commit_without_force_never_replaces_an_existing_target() {
        let d = tempfile::tempdir().unwrap();
        let target = d.path().join("t");
        std::fs::write(&target, b"old").unwrap();
        let e = commit(tmp_in(d.path()), &target, false).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&target).unwrap(), b"old");
        assert_eq!(
            std::fs::read_dir(d.path()).unwrap().count(),
            1,
            "temp file removed"
        );
    }

    #[test]
    fn commit_without_force_creates_a_missing_target() {
        let d = tempfile::tempdir().unwrap();
        let target = d.path().join("t");
        commit(tmp_in(d.path()), &target, false).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"new");
        assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 1);
    }

    #[test]
    fn commit_with_force_replaces_the_target() {
        let d = tempfile::tempdir().unwrap();
        let target = d.path().join("t");
        std::fs::write(&target, b"old").unwrap();
        commit(tmp_in(d.path()), &target, true).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"new");
        assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 1);
    }
}
