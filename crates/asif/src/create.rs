//! Creating new images with the layout that Apple's images have.
//!
//! A new image consists of four chunks: header and directories, the table for the metadata, the
//! metadata, and the bitmap for the metadata. Everything else is allocated when it is written.

use crate::encrypted::{EncryptedStorage, new_header};
use crate::entry::ChunkState;
use crate::write::mark_allocated;
use crate::{Error, Geometry, Header, Image, Storage};

/// PBKDF2 iteration count of the passphrase entry of new encrypted images, in the range macOS
/// uses (macOS calibrates its count to the machine; a fixed one is simpler).
pub const CREATE_ITERATIONS: u32 = 300_000;

const CHUNK_SIZE: u32 = 1 << 20;
const BLOCK_SIZE: u16 = 512;
/// Maximum size that Apple writes into every header, whatever the size of the image is.
const ADDRESSABLE_SECTORS: u64 = 0x800_0000_0000;
/// Logical chunk with the metadata: the very last one that can be addressed.
const METADATA_CHUNK: u64 = ADDRESSABLE_SECTORS / SECTORS_PER_CHUNK - 1;
const SECTORS_PER_CHUNK: u64 = CHUNK_SIZE as u64 / BLOCK_SIZE as u64;
const DIRECTORY_OFFSETS: [u64; 2] = [0x200, 0x41400];

/// Physical chunks of a new image, after the header chunk 0.
const TABLE: u64 = 1;
const METADATA: u64 = 2;
const BITMAP: u64 = 3;
const CHUNKS: u64 = 4;

/// Size of the metadata header, which the property list follows.
const METADATA_HEADER: u32 = 0x200;

/// What can be chosen for a new image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateOptions {
    /// Logical size in sectors of 512 bytes, from 1 to
    /// [`MAX_SECTOR_COUNT`](Self::MAX_SECTOR_COUNT).
    pub sector_count: u64,
    /// Identifier in the header. Apple uses random (version 4) UUIDs for both.
    pub uuid: [u8; 16],
    /// Identifier in the metadata.
    pub stable_uuid: [u8; 16],
}

impl CreateOptions {
    /// Largest possible size. It is one chunk less than the maximum in the header, because the
    /// last chunk of the address space holds the metadata.
    pub const MAX_SECTOR_COUNT: u64 = METADATA_CHUNK * SECTORS_PER_CHUNK;
}

/// Create an image in `storage`, which must be empty, and return it opened for writing.
///
/// The image is durable when this returns. After an error or a crash the storage may hold parts
/// of it, but never something that passes for an image: the header is written last. As with
/// [`Image::from_storage_writable`], the caller must make sure that nobody else modifies the
/// storage.
pub fn create<S: Storage>(storage: S, options: &CreateOptions) -> Result<Image<S>, Error> {
    let refuse = |reason: &str| Err(Error::InvalidOptions(reason.into()));
    if options.sector_count == 0 {
        return refuse("the size is 0");
    }
    if options.sector_count > CreateOptions::MAX_SECTOR_COUNT {
        return refuse("the size is larger than the maximum");
    }
    if storage.len()? != 0 {
        return refuse("the storage is not empty");
    }
    let header = Header {
        directory_offsets: DIRECTORY_OFFSETS,
        uuid: options.uuid,
        sector_count: options.sector_count,
        max_sector_count: ADDRESSABLE_SECTORS,
        chunk_size: CHUNK_SIZE,
        block_size: BLOCK_SIZE,
        metadata_chunk: METADATA_CHUNK,
    };
    let slot = Geometry::new(&header)?.slot(METADATA_CHUNK);
    let start = |chunk: u64| chunk * u64::from(CHUNK_SIZE);
    let put_word = |at: u64, word: u64| storage.write_all_at(&word.to_be_bytes(), at);

    // Everything that is not written below is zero.
    storage.set_len(start(CHUNKS))?;
    // As in Apple's images, both directory copies map the table of the metadata, and the second
    // one is active with version 1. The first keeps version 0.
    for (directory, version) in DIRECTORY_OFFSETS.into_iter().zip([0, 1]) {
        put_word(directory, version)?;
        put_word(directory + 8 + 8 * slot.table as u64, TABLE)?;
    }

    let entry = |index: usize| start(TABLE) + 8 * index as u64;
    let data = ChunkState::Partial(METADATA).encode();
    put_word(entry(slot.data_index), data)?;
    put_word(entry(slot.bitmap_index), BITMAP)?;

    let metadata = metadata(&options.stable_uuid);
    storage.write_all_at(&metadata, start(METADATA))?;
    let sectors = (metadata.len() as u64).div_ceil(u64::from(BLOCK_SIZE));
    let mut states = vec![0; sectors.div_ceil(4) as usize];
    mark_allocated(&mut states, 0..sectors);
    storage.write_all_at(&states, start(BITMAP) + slot.bitmap_offset)?;

    storage.sync_data()?;
    storage.write_all_at(&header.encode(), 0)?;
    storage.sync_data()?;
    Image::from_storage_writable(storage)
}

/// Make `storage`, which must be empty, an encrypted image with an empty payload: write a new
/// header (see [`new_header`]) with one passphrase entry for `passphrase` and `iterations`
/// PBKDF2 iterations (normally [`CREATE_ITERATIONS`]), and return the decrypted view of the
/// payload. [`create`] then makes the image inside it.
///
/// Nothing is synced here; `create` syncs before it writes the ASIF header, which is what makes
/// the result an image.
pub fn create_encrypted<S: Storage>(
    storage: S,
    passphrase: &[u8],
    iterations: u32,
) -> Result<EncryptedStorage<S>, Error> {
    if storage.len()? != 0 {
        return Err(Error::InvalidOptions("the storage is not empty".into()));
    }
    let (header, keys) = new_header(passphrase, iterations)?;
    storage.write_all_at(&header.serialize(), 0)?;
    EncryptedStorage::new(storage, &header, keys)
}

/// The metadata: a header and a property list, written exactly as Apple does it.
fn metadata(stable_uuid: &[u8; 16]) -> Vec<u8> {
    let mut out = vec![0; METADATA_HEADER as usize];
    out[..4].copy_from_slice(b"meta");
    out[4..8].copy_from_slice(&1u32.to_be_bytes());
    out[8..12].copy_from_slice(&METADATA_HEADER.to_be_bytes());
    // Offset of the property list; the field is not aligned.
    out[12..20].copy_from_slice(&u64::from(METADATA_HEADER).to_be_bytes());

    let hex = format!("{:032x}", u128::from_be_bytes(*stable_uuid));
    let groups = [
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..],
    ];
    out.extend_from_slice(
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>internal metadata</key>
	<dict>
		<key>stable uuid</key>
		<string>{}</string>
	</dict>
	<key>user metadata</key>
	<dict/>
</dict>
</plist>
"#,
            groups.join("-")
        )
        .as_bytes(),
    );
    out
}
