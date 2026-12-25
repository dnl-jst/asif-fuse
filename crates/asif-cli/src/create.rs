//! `asif create`: new images, empty or with an APFS volume. Also what `asif from-raw` shares.

use std::ffi::OsStr;
use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

use asif::{AnyStorage, CREATE_ITERATIONS, CreateOptions, FileStorage, Image};
use zeroize::Zeroizing;

use crate::from_raw::{CopyError, copy_raw};
use crate::gpt;
use crate::output::NewFile;
use crate::passphrase::{self, Source};
use crate::system::{self, Host};
use crate::util::{Failure, Result, human_size, print_error, random_uuid};
use crate::volume;

pub const SECTOR: u64 = 512;
const MAX_SIZE: u64 = CreateOptions::MAX_SECTOR_COUNT * SECTOR;
const MKFS: &str = "mkfs.apfs";
/// Owner of a new volume. macOS shows 99 as whoever looks at the file, so everybody can use the
/// volume, and nothing about this computer is stored. Files that were created on a disk image on
/// a Mac have it as well.
const OWNER: volume::Owner = (99, 99);

/// The smallest container that mkfs.apfs of apfsprogs 0.2.1 creates: 128 blocks. It calls
/// anything below "such tiny containers".
const MIN_CONTAINER: u64 = 128 * 4096;
/// Longest name of an APFS volume in bytes, without the final zero.
const MAX_NAME: usize = 255;
/// Only writes some metadata, but on a slow disk and for a huge volume that can be a gigabyte.
const MKFS_LIMIT: Duration = Duration::from_secs(600);

/// Convert a size in bytes to sectors, if an image can have it.
pub fn sector_count(bytes: u64) -> std::result::Result<u64, String> {
    if bytes == 0 {
        return Err("the size must not be 0".into());
    }
    if bytes > MAX_SIZE {
        return Err(too_large());
    }
    if !bytes.is_multiple_of(SECTOR) {
        return Err(format!(
            "the size {bytes} is not a multiple of {SECTOR} (Apple's tools would round it down \
             to {})",
            bytes / SECTOR * SECTOR
        ));
    }
    Ok(bytes / SECTOR)
}

fn too_large() -> String {
    format!("an image can have at most {MAX_SIZE} bytes (4 PiB minus 1 MiB)")
}

/// Parse the argument of `--size` and return the number of sectors.
pub fn parse_size(text: &str) -> std::result::Result<u64, String> {
    let (digits, shift) = match text.chars().last().map(|c| c.to_ascii_lowercase()) {
        Some('k') => (&text[..text.len() - 1], 10),
        Some('m') => (&text[..text.len() - 1], 20),
        Some('g') => (&text[..text.len() - 1], 30),
        Some('t') => (&text[..text.len() - 1], 40),
        _ => (text, 0),
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(
            "expected a number of bytes, or a number followed by k, m, g or t for powers of 1024"
                .into(),
        );
    }
    // Only digits, so nothing but an overflow can go wrong.
    let bytes = digits.parse::<u64>().ok();
    let bytes = bytes.and_then(|n| n.checked_mul(1 << shift));
    sector_count(bytes.ok_or_else(too_large)?)
}

/// Check the argument of `--apfs`.
pub fn parse_volume_name(name: &str) -> std::result::Result<String, String> {
    if name.is_empty() {
        return Err("the name of the volume must not be empty".into());
    }
    if name.len() > MAX_NAME {
        return Err(format!(
            "the name of a volume can have at most {MAX_NAME} bytes, not {}",
            name.len()
        ));
    }
    if name.contains('\0') {
        return Err("the name of the volume must not contain a zero byte".into());
    }
    Ok(name.into())
}

/// Create the image `target` with `sectors` sectors, and in it an APFS volume called `name`. With
/// `encrypt`, the image is encrypted with a new passphrase from there.
pub fn run(
    sectors: u64,
    name: Option<&str>,
    target: &Path,
    force: bool,
    encrypt: Option<Source>,
) -> Result<ExitCode> {
    // Everything that can be found out before something is created.
    if name.is_some() {
        let min = gpt::disk_size_for(MIN_CONTAINER);
        if sectors * SECTOR < min {
            return Err(Failure::Message(format!(
                "an image with an APFS volume needs a size of at least {min} bytes ({})",
                human_size(min)
            )));
        }
        system::require_program(&Host::new(), MKFS)?;
    }
    let passphrase = new_passphrase(target, None, force, encrypt)?;
    let new = NewFile::new(target, None, force)?;
    let image = new_image(&new, target, sectors, passphrase)?;
    if let Some(name) = name
        && !add_volume(&image, name, &new, target)?
    {
        return Ok(new.interrupted());
    }
    image
        .flush()
        .map_err(|e| Failure::at(target, format!("cannot write: {e}")))?;
    drop(image);
    let code = new.finish()?;
    if code == ExitCode::SUCCESS && name.is_none() {
        print_error(&format!(
            "the image is empty: show it with `asif attach --experimental-write {} DIR`, then \
             partition DIR/disk.raw",
            target.display()
        ));
    }
    Ok(code)
}

/// The passphrase for a new encrypted image at `target`, if `encrypt` says where to read it.
///
/// Asked before anything is created, so that a mistake leaves nothing behind, and before
/// [`NewFile::new`] takes over the termination signals, so that they still end the process while
/// it waits for the passphrase. But not in vain: a target that [`NewFile::new`] would refuse is
/// refused first.
pub fn new_passphrase(
    target: &Path,
    source: Option<&std::fs::Metadata>,
    force: bool,
    encrypt: Option<Source>,
) -> Result<Option<Zeroizing<Vec<u8>>>> {
    let Some(from) = encrypt else {
        return Ok(None);
    };
    NewFile::precheck(target, source, force)?;
    passphrase::read_new(target, from).map(Some)
}

/// Create an empty image with new identifiers in the file of `new`; encrypted with `passphrase`
/// if there is one, which is dropped, and so zeroed, as soon as it has served.
pub fn new_image(
    new: &NewFile,
    target: &Path,
    sectors: u64,
    passphrase: Option<Zeroizing<Vec<u8>>>,
) -> Result<Image<AnyStorage>> {
    let options = CreateOptions {
        sector_count: sectors,
        uuid: random_uuid()?,
        stable_uuid: random_uuid()?,
    };
    let failed = |e: asif::Error| Failure::at(target, format!("cannot write: {e}"));
    let file = new
        .file()
        .try_clone()
        .map_err(|e| failed(asif::Error::Io(e)))?;
    let storage = FileStorage::new(file);
    let storage = match passphrase {
        None => AnyStorage::Plain(storage),
        Some(passphrase) => AnyStorage::Encrypted(
            asif::create_encrypted(storage, &passphrase, CREATE_ITERATIONS).map_err(failed)?,
        ),
    };
    asif::create(storage, &options).map_err(failed)
}

/// Partition `image` and create an APFS volume. False if the user wants to stop.
fn add_volume(image: &Image<AnyStorage>, name: &str, new: &NewFile, target: &Path) -> Result<bool> {
    let partition = gpt::write_gpt(image, random_uuid()?, random_uuid()?)
        .map_err(|e| Failure::at(target, e))?;
    let start = partition.first_lba * SECTOR;
    let size = (partition.last_lba + 1) * SECTOR - start;

    // The program needs a file or device of its own. It stays almost empty.
    let raw = new.scratch()?;
    raw.as_file().set_len(size).map_err(|e| {
        Failure::at(
            target,
            format!("cannot create a temporary file of {size} bytes next to it: {e}"),
        )
    })?;
    let command: [&OsStr; 4] = [
        MKFS.as_ref(),
        "-L".as_ref(),
        name.as_ref(),
        raw.path().as_os_str(),
    ];
    let result = system::run_until(&command, MKFS_LIMIT, &|| new.is_interrupted());
    // Whether the signal has reached the program as well or we have ended it.
    if new.is_interrupted() {
        return Ok(false);
    }
    result?;
    let (uid, gid) = (rustix::process::geteuid(), rustix::process::getegid());
    volume::change_owner(raw.as_file(), (uid.as_raw(), gid.as_raw()), OWNER).map_err(|e| {
        Failure::at(
            target,
            format!("cannot set the owner of the volume that {MKFS} has created: {e}"),
        )
    })?;
    match copy_raw(raw.as_file(), size, image, start, || new.is_interrupted()) {
        Ok(()) => Ok(true),
        Err(CopyError::Interrupted) => Ok(false),
        Err(CopyError::Write(e)) => Err(Failure::at(target, format!("cannot write: {e}"))),
        Err(CopyError::Read(e)) => Err(Failure::Message(format!(
            "cannot read the volume that {MKFS} has created: {e}"
        ))),
        Err(CopyError::SizeChanged) => Err(Failure::Message(format!(
            "{MKFS} has changed the size of the volume"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volume_names_have_limits() {
        assert_eq!(parse_volume_name("a b").unwrap(), "a b");
        assert!(parse_volume_name(&"x".repeat(255)).is_ok());
        for (name, reason) in [
            ("", "must not be empty"),
            (&"x".repeat(256)[..], "at most 255 bytes, not 256"),
            ("a\0b", "zero byte"),
        ] {
            let e = parse_volume_name(name).unwrap_err();
            assert!(e.contains(reason), "{e}");
        }
    }

    #[test]
    fn sizes_become_sectors() {
        for (text, sectors) in [
            ("512", 1),
            ("1k", 2),
            ("0001K", 2),
            ("3m", 6144),
            ("1t", 1 << 31),
        ] {
            assert_eq!(parse_size(text), Ok(sectors), "{text}");
        }
        assert_eq!(sector_count(MAX_SIZE), Ok(CreateOptions::MAX_SECTOR_COUNT));
        assert!(sector_count(MAX_SIZE + 512).is_err());
    }
}
