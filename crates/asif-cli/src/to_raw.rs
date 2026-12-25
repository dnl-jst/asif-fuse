//! `asif to-raw`: convert an image to a sparse raw file.

use std::fs::{self, File};
use std::io;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::process::ExitCode;

use asif::{ChunkState, Error, Image, Storage};

use crate::output::NewFile;
use crate::passphrase::{self, Source};
use crate::util::{Failure, nonzero_runs};

/// Failure of [`write_raw`], told apart so the message can name the right file.
#[derive(Debug)]
pub enum RawError {
    /// The image could not be read.
    Read(Error),
    /// The output could not be written.
    Write(io::Error),
    /// The caller asked to stop.
    Interrupted,
}

/// Write the full logical content of `image` into `out`, which must be empty and writable.
///
/// Chunks with status 0 or 2 and all-zero blocks are not written, so the output stays sparse on
/// file systems that support holes. The final length is exactly the logical image size.
/// `stop` is asked before every chunk; once it returns true the conversion is abandoned.
pub fn write_raw<S: Storage>(
    image: &Image<S>,
    out: &File,
    stop: impl Fn() -> bool,
) -> Result<(), RawError> {
    let geometry = image.geometry();
    let (chunk_size, block_size, size) = (geometry.chunk_size, geometry.block_size, image.size());
    let mut buf = vec![0u8; chunk_size as usize];
    for chunk in 0..size.div_ceil(chunk_size) {
        if stop() {
            return Err(RawError::Interrupted);
        }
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
        for run in nonzero_runs(data, block_size as usize) {
            let at = start + run.start as u64;
            out.write_all_at(&data[run], at).map_err(RawError::Write)?;
        }
    }
    out.set_len(size).map_err(RawError::Write)
}

pub fn run(
    source: &Path,
    target: &Path,
    force: bool,
    passphrase: Source,
) -> Result<ExitCode, Failure> {
    let source_meta = fs::metadata(source).map_err(|e| Failure::at(source, e))?;
    let image = passphrase::open(source, false, passphrase)?;
    // The plaintext of an encrypted image is for this user only.
    let new = if image.is_encrypted() {
        NewFile::new_private(target, Some(&source_meta), force)?
    } else {
        NewFile::new(target, Some(&source_meta), force)?
    };
    match write_raw(&image, new.file(), || new.is_interrupted()) {
        Ok(()) => new.finish(),
        Err(RawError::Read(e)) => Err(Failure::at(source, e)),
        Err(RawError::Write(e)) => Err(Failure::at(target, format!("cannot write: {e}"))),
        Err(RawError::Interrupted) => Ok(new.interrupted()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::{ImageBuilder, pseudo_random};
    use std::fs::OpenOptions;
    use std::io::Read;
    use std::os::unix::fs::MetadataExt;
    use std::sync::atomic::{AtomicUsize, Ordering};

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
        write_raw(&image, &out, || false).unwrap();
        assert!(content(&out) == expected());
    }

    #[test]
    fn write_raw_sets_exact_length_when_the_tail_is_empty() {
        let image = Image::from_storage(ImageBuilder::new().build_storage()).unwrap();
        let out = tempfile::tempfile().unwrap();
        write_raw(&image, &out, || false).unwrap();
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
        let e = write_raw(&image, &out, || false).unwrap_err();
        assert!(matches!(e, RawError::Read(Error::Io(_))), "{e:?}");
    }

    #[test]
    fn write_raw_write_failure_is_a_write_error() {
        let image = Image::from_storage(image().build_storage()).unwrap();
        let full = OpenOptions::new().write(true).open("/dev/full").unwrap();
        match write_raw(&image, &full, || false).unwrap_err() {
            RawError::Write(e) => assert_eq!(e.raw_os_error(), Some(28), "{e}"),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn write_raw_stops_before_the_next_chunk_when_asked() {
        let image = Image::from_storage(image().build_storage()).unwrap();
        let out = tempfile::tempfile().unwrap();
        let asked = AtomicUsize::new(0);
        // Let chunks 0 to 3 pass, stop before the partial chunk 4.
        let e = write_raw(&image, &out, || asked.fetch_add(1, Ordering::Relaxed) == 4);
        assert!(matches!(e, Err(RawError::Interrupted)), "{e:?}");
        assert_eq!(out.metadata().unwrap().len(), CS as u64);
    }
}
