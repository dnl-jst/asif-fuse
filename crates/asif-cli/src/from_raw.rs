//! `asif from-raw`: convert a raw disk image or a block device to a new image.

use std::fs::{self, File};
use std::io::{self, ErrorKind, Seek, SeekFrom};
use std::os::unix::fs::{FileExt, FileTypeExt};
use std::path::Path;
use std::process::ExitCode;

use asif::{Error, Image, Storage};
use rustix::io::Errno;

use crate::create::{SECTOR, new_image, new_passphrase, sector_count};
use crate::output::NewFile;
use crate::passphrase::Source;
use crate::util::{Failure, nonzero_runs, print_error};

/// Failure of [`copy_raw`], told apart so the message can name the right file.
#[derive(Debug)]
pub enum CopyError {
    Read(io::Error),
    /// The source has got another size meanwhile.
    SizeChanged,
    Write(Error),
    /// The caller asked to stop.
    Interrupted,
}

/// Convert `source` to the new image `target`; with `encrypt`, an image encrypted with a new
/// passphrase from there.
pub fn run(
    source: &Path,
    target: &Path,
    force: bool,
    encrypt: Option<Source>,
) -> Result<ExitCode, Failure> {
    let file = open_source(source)?;
    let size = size_of(&file).map_err(|e| Failure::at(source, e))?;
    let sectors = sector_count(size).map_err(|e| Failure::at(source, e))?;
    let meta = file.metadata().map_err(|e| Failure::at(source, e))?;
    // Before the question for a new passphrase, which a failure here would make in vain.
    if meta.file_type().is_block_device() {
        let sector = rustix::fs::ioctl_blksszget(&file)
            .map_err(|e| Failure::at(source, format!("cannot get the sector size: {e}")))?;
        if let Some(warning) = sector_warning(sector) {
            print_error(&format!("{}: {warning}", source.display()));
        }
    }
    let passphrase = new_passphrase(target, Some(&meta), force, encrypt)?;
    let new = NewFile::new(target, Some(&meta), force)?;

    let image = new_image(&new, target, sectors, passphrase)?;
    match copy_raw(&file, size, &image, 0, || new.is_interrupted()) {
        Ok(()) => {}
        Err(CopyError::Read(e)) => {
            return Err(Failure::at(source, format!("cannot read: {e}")));
        }
        Err(CopyError::SizeChanged) => {
            let reason = "has changed its size while it was read; nothing was created";
            return Err(Failure::at(source, reason));
        }
        Err(CopyError::Write(e)) => return Err(Failure::at(target, format!("cannot write: {e}"))),
        Err(CopyError::Interrupted) => return Ok(new.interrupted()),
    }
    image
        .flush()
        .map_err(|e| Failure::at(target, format!("cannot write: {e}")))?;
    drop(image);
    new.finish()
}

fn open_source(source: &Path) -> Result<File, Failure> {
    let is_suitable = |m: &fs::Metadata| m.is_file() || m.file_type().is_block_device();
    let refused = || Failure::at(source, "is neither a regular file nor a block device");
    // Looked at before it is opened, because opening a pipe waits for a writer.
    let meta = fs::metadata(source).map_err(|e| Failure::at(source, e))?;
    if !is_suitable(&meta) {
        return Err(refused());
    }
    let file = File::open(source).map_err(|e| Failure::at(source, e))?;
    let meta = file.metadata().map_err(|e| Failure::at(source, e))?;
    if is_suitable(&meta) {
        Ok(file)
    } else {
        Err(refused())
    }
}

/// What to say about a block device with sectors of `size` bytes. It is no reason to refuse it:
/// every byte is copied, and a device without a partition table, such as a single partition or an
/// encrypted volume, does not depend on the size of its sectors.
fn sector_warning(size: u32) -> Option<String> {
    (u64::from(size) != SECTOR).then(|| {
        format!(
            "warning: the device has sectors of {size} bytes, but images have {SECTOR}. If it \
             contains a partition table, no system will find the partitions in the image"
        )
    })
}

/// Size of a regular file or a block device. For the latter the metadata does not tell.
fn size_of(mut file: &File) -> io::Result<u64> {
    file.seek(SeekFrom::End(0))
}

/// Copy the first `size` bytes of `source`, which are all of it, to `start` in `image`. Both
/// numbers are multiples of the sector size.
///
/// Whatever is zero is not written, so `image` must be empty there. Holes in the source are not
/// even read. `stop` is asked before every chunk; once it returns true the copy is abandoned.
/// Nothing is flushed.
pub fn copy_raw<S: Storage>(
    source: &File,
    size: u64,
    image: &Image<S>,
    start: u64,
    stop: impl Fn() -> bool,
) -> Result<(), CopyError> {
    let chunk_size = image.geometry().chunk_size;
    let block = image.geometry().block_size;
    let mut buf = vec![0u8; chunk_size as usize];
    let mut pos = 0;
    // Up to here the source is known to hold data.
    let mut data_end = 0;
    while pos < size {
        if stop() {
            return Err(CopyError::Interrupted);
        }
        if pos >= data_end {
            let Some((from, to)) = next_data(source, pos, size) else {
                break;
            };
            // Something was appended behind a hole at the end.
            if from >= size {
                return Err(CopyError::SizeChanged);
            }
            pos = pos.max(from / block * block);
            data_end = to;
        }
        // Up to the end of a chunk of the image, so that each one is written only once.
        let len = (chunk_size - (start + pos) % chunk_size).min(size - pos);
        let data = &mut buf[..len as usize];
        source
            .read_exact_at(data, pos)
            .map_err(|e| match e.kind() {
                ErrorKind::UnexpectedEof => CopyError::SizeChanged,
                _ => CopyError::Read(e),
            })?;
        for run in nonzero_runs(data, block as usize) {
            let at = start + pos + run.start as u64;
            image.write_at(&data[run], at).map_err(CopyError::Write)?;
        }
        pos += len;
    }
    if size_of(source).map_err(CopyError::Read)? != size {
        return Err(CopyError::SizeChanged);
    }
    Ok(())
}

/// The next range at or after `pos` that may hold data; `None` if there are only holes. It ends
/// at `size` at the latest, but can begin behind it if the source has grown. Sources that do not
/// know about holes consist of data.
fn next_data(source: &File, pos: u64, size: u64) -> Option<(u64, u64)> {
    use rustix::fs::{SeekFrom, seek};
    let from = match seek(source, SeekFrom::Data(pos)) {
        Ok(from) => from,
        // Also if the file has become shorter, which the caller finds out.
        Err(Errno::NXIO) => return None,
        Err(_) => return Some((pos, size)),
    };
    let to = seek(source, SeekFrom::Hole(from)).unwrap_or(size);
    Some((from, to.min(size)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::{MemStorage, pseudo_random};
    use asif::{ChunkState, CreateOptions};
    use std::cell::Cell;

    const CS: usize = 1 << 20;

    fn image(size: usize) -> Image<MemStorage> {
        let options = CreateOptions {
            sector_count: size as u64 / 512,
            uuid: [1; 16],
            stable_uuid: [2; 16],
        };
        asif::create(MemStorage::default(), &options).unwrap()
    }

    fn source(content: &[u8]) -> File {
        let file = tempfile::tempfile().unwrap();
        file.write_all_at(content, 0).unwrap();
        file
    }

    #[test]
    fn a_source_can_be_put_anywhere_into_an_image() {
        let content = pseudo_random(1, 2 * CS + 1024);
        let image = image(4 * CS);
        let start = 20480;
        copy_raw(
            &source(&content),
            content.len() as u64,
            &image,
            start,
            || false,
        )
        .unwrap();
        let mut want = vec![0; 4 * CS];
        want[start as usize..][..content.len()].copy_from_slice(&content);
        let mut found = vec![1; 4 * CS];
        image.read_at(&mut found, 0).unwrap();
        assert!(found == want);
        assert_eq!(image.chunk_state(3).unwrap(), ChunkState::Uninitialized);
    }

    #[test]
    fn holes_are_not_read() {
        let file = tempfile::tempfile().unwrap();
        let size = 1u64 << 40;
        file.set_len(size).unwrap();
        file.write_all_at(b"x", (size / 2) + 4_099).unwrap();
        file.write_all_at(b"y", size - 1).unwrap();
        if rustix::fs::seek(&file, rustix::fs::SeekFrom::Data(0)) == Ok(0) {
            crate::common::skip("the temporary directory does not report holes");
            return;
        }
        let image = image(size as usize);
        let asked = Cell::new(0);
        let stop = || {
            asked.set(asked.get() + 1);
            false
        };
        copy_raw(&file, size, &image, 0, stop).unwrap();
        assert!(asked.get() < 10, "{} steps", asked.get());
        for (at, want) in [(size / 2 + 4_099, b'x'), (size - 1, b'y')] {
            let mut found = [0];
            image.read_at(&mut found, at).unwrap();
            assert_eq!(found[0], want);
        }
    }

    #[test]
    fn a_source_without_seekable_holes_is_all_data() {
        // The kernel does not support looking for holes in this file.
        let file = File::open("/proc/self/status").unwrap();
        assert_eq!(next_data(&file, 5, 100), Some((5, 100)));
    }

    #[test]
    fn a_source_that_changes_its_size_is_an_error() {
        let size = 3 * CS as u64;
        // New size, whether there are only holes from the start, whether data is appended.
        let changes: [(u64, bool, bool); 7] = [
            (size - 512, false, false),
            (CS as u64, false, false),
            (0, false, false),
            (size + 512, false, false),
            (size + 512, true, false),
            // The next data is found beyond the end.
            (size, true, true),
            (size + 8 * CS as u64, true, true),
        ];
        for (new_size, sparse, append) in changes {
            let file = source(if sparse { &[] } else { &[7; 3 * CS] });
            file.set_len(size).unwrap();
            let asked = Cell::new(0);
            let stop = || {
                // Before the second chunk, or at once if there is nothing to read.
                asked.set(asked.get() + 1);
                if asked.get() == if sparse { 1 } else { 2 } {
                    file.set_len(new_size).unwrap();
                    if append {
                        file.write_all_at(&[7; 5000], new_size).unwrap();
                    }
                }
                false
            };
            let result = copy_raw(&file, size, &image(3 * CS), 0, stop);
            assert!(
                matches!(result, Err(CopyError::SizeChanged)),
                "{new_size} {sparse} {append}: {result:?}"
            );
        }
    }

    #[test]
    fn ranges_of_data_end_at_the_size() {
        let file = source(&[7; 3 * CS]);
        assert_eq!(next_data(&file, 0, CS as u64), Some((0, CS as u64)));
    }

    #[test]
    fn devices_with_large_sectors_get_a_warning() {
        assert_eq!(sector_warning(512), None);
        let text = sector_warning(4096).unwrap();
        for part in ["sectors of 4096 bytes", "512", "partition table"] {
            assert!(text.contains(part), "{text}");
        }
    }

    #[test]
    fn a_copy_stops_before_the_next_chunk_when_asked() {
        let image = image(3 * CS);
        let asked = Cell::new(0);
        let stop = || {
            asked.set(asked.get() + 1);
            asked.get() == 2
        };
        let result = copy_raw(&source(&[7; 3 * CS]), 3 * CS as u64, &image, 0, stop);
        assert!(matches!(result, Err(CopyError::Interrupted)), "{result:?}");
        assert!(matches!(image.chunk_state(0).unwrap(), ChunkState::Full(_)));
        assert_eq!(image.chunk_state(1).unwrap(), ChunkState::Uninitialized);
    }

    #[test]
    fn failures_name_their_side() {
        // Reading a directory fails with an error of its own.
        let dir = File::open("/").unwrap();
        let result = copy_raw(&dir, 512, &image(CS), 0, || false);
        assert!(matches!(result, Err(CopyError::Read(_))), "{result:?}");

        let read_only = Image::from_storage(crate::common::ImageBuilder::new().build_storage());
        let result = copy_raw(&source(&[7; 512]), 512, &read_only.unwrap(), 0, || false);
        assert!(
            matches!(result, Err(CopyError::Write(Error::ReadOnly))),
            "{result:?}"
        );
    }
}
