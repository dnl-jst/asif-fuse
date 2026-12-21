//! Finding the APFS file system in an image: GUID partition table (UEFI specification, chapter
//! 5.3) or a bare APFS container. The content is untrusted.

use asif::{Image, Storage};

use crate::util::{Failure, Result, format_uuid};

/// Type of APFS partitions, 7C3457EF-0000-11AA-AA11-00306543ECAC, as it is stored.
pub const APFS_TYPE: [u8; 16] = [
    0xEF, 0x57, 0x34, 0x7C, 0x00, 0x00, 0xAA, 0x11, 0xAA, 0x11, 0x00, 0x30, 0x65, 0x43, 0xEC, 0xAC,
];

const SIGNATURE: &[u8; 8] = b"EFI PART";
/// Size of the header fields that the specification defines.
const HEADER_SIZE: usize = 92;
/// Size of the entry fields that the specification defines.
const ENTRY_SIZE: usize = 128;
/// Largest accepted size of an entry; the specification sets no limit.
const MAX_ENTRY_SIZE: usize = 4096;
/// Largest accepted number of entries. 128 are usual.
const MAX_ENTRIES: usize = 1024;

/// A used entry of the partition table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Partition {
    /// Position in the table, counted from 1, as in the kernel's device names.
    pub number: u32,
    /// As stored: the first three groups are little endian.
    pub type_guid: [u8; 16],
    pub first_lba: u64,
    /// Inclusive.
    pub last_lba: u64,
}

/// Where in the image the file system is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Location {
    Partition(u32),
    WholeDisk,
}

/// Find the file system: the partition `wanted` or the only APFS partition, or the whole disk if
/// it holds an APFS container instead of a partition table.
pub fn locate<S: Storage>(img: &Image<S>, wanted: Option<u32>) -> Result<Location> {
    if !starts_with_container(img)? || find_gpt(img)?.is_some() {
        return select(&read_gpt(img)?, wanted).map(Location::Partition);
    }
    match wanted {
        None => Ok(Location::WholeDisk),
        Some(n) => Err(Failure::Message(format!(
            "there is no partition {n}: the image holds an APFS container without a partition \
             table"
        ))),
    }
}

/// The used partitions in the order of the table.
pub fn read_gpt<S: Storage>(img: &Image<S>) -> Result<Vec<Partition>> {
    find_gpt(img)?.ok_or_else(|| {
        let reason = "the image contains neither a GPT partition table nor an APFS container";
        Failure::Message(reason.into())
    })
}

/// Choose the partition number to mount: `wanted`, whatever its type is, or the only one with
/// the APFS type.
pub fn select(parts: &[Partition], wanted: Option<u32>) -> Result<u32> {
    let reason = if let Some(n) = wanted {
        if parts.iter().any(|p| p.number == n) {
            return Ok(n);
        }
        format!("there is no partition {n}")
    } else {
        let mut apfs = parts.iter().filter(|p| p.type_guid == APFS_TYPE);
        match (apfs.next(), apfs.next()) {
            (Some(only), None) => return Ok(only.number),
            (None, _) => "there is no APFS partition".into(),
            _ => "there are several APFS partitions; choose one with --partition".into(),
        }
    };
    Err(Failure::Message(format!("{reason}{}", list(parts))))
}

/// One indented line for each partition.
fn list(parts: &[Partition]) -> String {
    if parts.is_empty() {
        return "\n  the partition table is empty".into();
    }
    let line = |p: &Partition| {
        // Stored little endian: the first group of 4 bytes and the next two of 2 bytes.
        let mut guid = p.type_guid;
        guid[..4].reverse();
        guid[4..6].reverse();
        guid[6..8].reverse();
        let name = if p.type_guid == APFS_TYPE {
            " (APFS)"
        } else {
            ""
        };
        format!(
            "\n  partition {}: type {}{name}, blocks {} to {}",
            p.number,
            format_uuid(&guid),
            p.first_lba,
            p.last_lba
        )
    };
    parts.iter().map(line).collect()
}

/// Whether an APFS container superblock is at the very beginning.
fn starts_with_container<S: Storage>(img: &Image<S>) -> Result<bool> {
    let mut magic = [0u8; 4];
    let n = img
        .read_at(&mut magic, 32)
        .map_err(|e| Failure::Message(format!("cannot read the beginning of the disk: {e}")))?;
    Ok(n == magic.len() && &magic == b"NXSB")
}

/// Why one of the two copies cannot be used.
enum Defect {
    /// Nothing there looks like a partition table.
    Missing,
    Damaged(String),
}

/// Read the primary table or, if that is damaged, the backup in the last block. `None` if there
/// is no trace of either.
fn find_gpt<S: Storage>(img: &Image<S>) -> Result<Option<Vec<Partition>>> {
    let block = u64::from(img.header().block_size);
    let blocks = img.size() / block;
    let read = |lba| read_copy(img, block, blocks, lba);
    let primary = match read(1) {
        Ok(parts) => return Ok(Some(parts)),
        Err(defect) => defect,
    };
    // Block 0 holds the protective MBR, block 1 the primary copy.
    let backup = match blocks.checked_sub(1).filter(|&last| last > 1) {
        Some(last) => match read(last) {
            Ok(parts) => return Ok(Some(parts)),
            Err(defect) => defect,
        },
        None => Defect::Missing,
    };
    let text = |d| match d {
        Defect::Missing => "missing".into(),
        Defect::Damaged(reason) => reason,
    };
    match (primary, backup) {
        (Defect::Missing, Defect::Missing) => Ok(None),
        (p, b) => Err(Failure::Message(format!(
            "the GPT partition table is damaged (primary copy: {}; backup copy: {})",
            text(p),
            text(b)
        ))),
    }
}

/// Read and validate the table whose header is in block `lba` of a disk with `blocks` blocks.
fn read_copy<S: Storage>(
    img: &Image<S>,
    block: u64,
    blocks: u64,
    lba: u64,
) -> std::result::Result<Vec<Partition>, Defect> {
    let damaged = |reason: String| Defect::Damaged(reason);
    if lba >= blocks {
        return Err(Defect::Missing);
    }
    // In range, because `lba < blocks` and the size in bytes fits.
    let mut header = vec![0u8; block as usize];
    read_exact(img, &mut header, lba * block)
        .map_err(|e| damaged(format!("cannot read the header: {e}")))?;
    if header[..8] != *SIGNATURE {
        return Err(Defect::Missing);
    }
    let size = le32(&header, 12) as usize;
    if size < HEADER_SIZE || size > header.len() {
        return Err(damaged(format!("header size {size}")));
    }
    let stored = le32(&header, 16);
    header[16..20].fill(0);
    if crc32fast::hash(&header[..size]) != stored {
        return Err(damaged("wrong header checksum".into()));
    }
    let own = le64(&header, 24);
    if own != lba {
        return Err(damaged(format!("the header in block {lba} is for {own}")));
    }
    let (first_usable, last_usable) = (le64(&header, 40), le64(&header, 48));
    if first_usable > last_usable || last_usable >= blocks {
        return Err(damaged(format!(
            "usable blocks {first_usable} to {last_usable} on a disk with {blocks} blocks"
        )));
    }

    let count = le32(&header, 80) as usize;
    if count == 0 || count > MAX_ENTRIES {
        return Err(damaged(format!("{count} partition entries")));
    }
    let entry_size = le32(&header, 84) as usize;
    if !(ENTRY_SIZE..=MAX_ENTRY_SIZE).contains(&entry_size) || !entry_size.is_power_of_two() {
        return Err(damaged(format!("partition entry size {entry_size}")));
    }
    // At most 4 MiB.
    let mut table = vec![0u8; count * entry_size];
    let table_lba = le64(&header, 72);
    let table_end = table_lba.checked_add((table.len() as u64).div_ceil(block));
    if table_end.is_none_or(|end| end > blocks) {
        return Err(damaged(format!(
            "partition entries in block {table_lba} on a disk with {blocks} blocks"
        )));
    }
    read_exact(img, &mut table, table_lba * block)
        .map_err(|e| damaged(format!("cannot read the partition entries: {e}")))?;
    if crc32fast::hash(&table) != le32(&header, 88) {
        return Err(damaged("wrong checksum of the partition entries".into()));
    }

    let mut parts = vec![];
    for (number, entry) in (1..).zip(table.chunks_exact(entry_size)) {
        let mut type_guid = [0u8; 16];
        type_guid.copy_from_slice(&entry[..16]);
        if type_guid == [0; 16] {
            continue;
        }
        let (first_lba, last_lba) = (le64(entry, 32), le64(entry, 40));
        if first_lba > last_lba || first_lba < first_usable || last_lba > last_usable {
            return Err(damaged(format!(
                "partition {number} covers blocks {first_lba} to {last_lba}, but {first_usable} \
                 to {last_usable} are usable"
            )));
        }
        parts.push(Partition {
            number,
            type_guid,
            first_lba,
            last_lba,
        });
    }
    Ok(parts)
}

fn read_exact<S: Storage>(
    img: &Image<S>,
    buf: &mut [u8],
    off: u64,
) -> std::result::Result<(), asif::Error> {
    if img.read_at(buf, off)? == buf.len() {
        Ok(())
    } else {
        Err(asif::Error::OutOfRange)
    }
}

/// The caller guarantees that the field is inside `b`.
fn le32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

/// The caller guarantees that the field is inside `b`.
fn le64(b: &[u8], at: usize) -> u64 {
    u64::from(le32(b, at)) | u64::from(le32(b, at + 4)) << 32
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::{ImageBuilder, MemStorage, sample};
    use proptest::prelude::*;

    const CS: usize = 32768;
    const BLOCK: usize = 512;
    /// 8 chunks of 64 blocks.
    const BLOCKS: u64 = 512;
    const OTHER_TYPE: [u8; 16] = [0x11; 16];

    /// The first and the last chunk of a disk with a GPT, and what goes into its headers.
    #[derive(Clone)]
    struct Disk {
        first: Vec<u8>,
        last: Vec<u8>,
        entry_size: usize,
        count: u32,
    }

    impl Disk {
        /// Without any content.
        fn empty() -> Self {
            Disk {
                first: vec![0; CS],
                last: vec![0; CS],
                entry_size: 128,
                count: 128,
            }
        }

        fn new(parts: &[(u32, [u8; 16], u64, u64)]) -> Self {
            Self::with_entry_size(parts, 128)
        }

        fn with_entry_size(parts: &[(u32, [u8; 16], u64, u64)], entry_size: usize) -> Self {
            let mut d = Disk {
                entry_size,
                // 32 blocks in any case.
                count: (128 * 128 / entry_size) as u32,
                ..Self::empty()
            };
            for primary in [true, false] {
                for &(number, guid, first, last) in parts {
                    let e = (number - 1) as usize * entry_size;
                    let table = d.table(primary);
                    table[e..e + 16].copy_from_slice(&guid);
                    table[e + 32..e + 40].copy_from_slice(&first.to_le_bytes());
                    table[e + 40..e + 48].copy_from_slice(&last.to_le_bytes());
                }
                let (own, other, table) = if primary {
                    (1, BLOCKS - 1, 2)
                } else {
                    (BLOCKS - 1, 1, BLOCKS - 33)
                };
                let count = d.count;
                let h = d.header(primary);
                h[..8].copy_from_slice(b"EFI PART");
                h[8..12].copy_from_slice(&0x10000u32.to_le_bytes());
                h[12..16].copy_from_slice(&92u32.to_le_bytes());
                h[24..32].copy_from_slice(&own.to_le_bytes());
                h[32..40].copy_from_slice(&other.to_le_bytes());
                h[40..48].copy_from_slice(&34u64.to_le_bytes());
                h[48..56].copy_from_slice(&(BLOCKS - 34).to_le_bytes());
                h[72..80].copy_from_slice(&table.to_le_bytes());
                h[80..84].copy_from_slice(&count.to_le_bytes());
                h[84..88].copy_from_slice(&(entry_size as u32).to_le_bytes());
                d.seal(primary);
            }
            d
        }

        fn header(&mut self, primary: bool) -> &mut [u8] {
            if primary {
                &mut self.first[BLOCK..2 * BLOCK]
            } else {
                &mut self.last[CS - BLOCK..]
            }
        }

        fn table(&mut self, primary: bool) -> &mut [u8] {
            if primary {
                &mut self.first[2 * BLOCK..34 * BLOCK]
            } else {
                &mut self.last[CS - 33 * BLOCK..CS - BLOCK]
            }
        }

        /// Make both checksums right.
        fn seal(&mut self, primary: bool) {
            let len = self.entry_size * self.count as usize;
            let table = crc32fast::hash(&self.table(primary)[..len]);
            self.header(primary)[88..92].copy_from_slice(&table.to_le_bytes());
            self.seal_header(primary);
        }

        fn seal_header(&mut self, primary: bool) {
            let h = self.header(primary);
            let size = (le32(h, 12) as usize).min(BLOCK);
            h[16..20].fill(0);
            let crc = crc32fast::hash(&h[..size]);
            h[16..20].copy_from_slice(&crc.to_le_bytes());
        }

        /// Change header bytes of both copies, with a right checksum.
        fn poke(&mut self, at: usize, bytes: &[u8]) -> &mut Self {
            for primary in [true, false] {
                self.header(primary)[at..at + bytes.len()].copy_from_slice(bytes);
                self.seal_header(primary);
            }
            self
        }

        fn image(&self) -> Image<MemStorage> {
            let b = ImageBuilder::new().full(0, &self.first).full(7, &self.last);
            Image::from_storage(b.build_storage()).unwrap()
        }

        fn read(&self) -> std::result::Result<Vec<Partition>, String> {
            read_gpt(&self.image()).map_err(|e| e.to_string())
        }
    }

    fn part(number: u32, type_guid: [u8; 16], first_lba: u64, last_lba: u64) -> Partition {
        Partition {
            number,
            type_guid,
            first_lba,
            last_lba,
        }
    }

    fn typical() -> Disk {
        Disk::new(&[(1, OTHER_TYPE, 34, 39), (3, APFS_TYPE, 40, 478)])
    }

    #[test]
    fn used_entries_are_read_with_their_position() {
        let want = [part(1, OTHER_TYPE, 34, 39), part(3, APFS_TYPE, 40, 478)];
        assert_eq!(typical().read().unwrap(), want);
        assert_eq!(Disk::new(&[]).read().unwrap(), []);
        let last = Disk::new(&[(128, APFS_TYPE, 40, 40)]);
        assert_eq!(last.read().unwrap(), [part(128, APFS_TYPE, 40, 40)]);
        // Larger entries only add fields that we do not know.
        for size in [256, 4096] {
            let d = Disk::with_entry_size(&[(2, APFS_TYPE, 40, 478)], size);
            assert_eq!(d.read().unwrap(), [part(2, APFS_TYPE, 40, 478)], "{size}");
        }
    }

    #[test]
    fn klein_holds_one_apfs_partition() {
        let Some(path) = sample("klein.asif") else {
            return;
        };
        let img = Image::open(&path).unwrap();
        let parts = read_gpt(&img).unwrap();
        assert_eq!(parts, [part(1, APFS_TYPE, 40, 499_959)]);
        assert_eq!(locate(&img, None).unwrap(), Location::Partition(1));
    }

    #[test]
    fn gross_holds_an_apfs_partition() {
        let Some(path) = sample("gross.asif") else {
            return;
        };
        let img = Image::open(&path).unwrap();
        assert_eq!(locate(&img, None).unwrap(), Location::Partition(1));
    }

    #[test]
    fn every_defect_of_a_table_is_found() {
        let le = |v: u32| v.to_le_bytes();
        let le8 = |v: u64| v.to_le_bytes();
        let cases: [(usize, &[u8], &str); 16] = [
            (12, &le(91), "header size 91"),
            (12, &le(513), "header size 513"),
            (12, &le(u32::MAX), "header size 4294967295"),
            (24, &le8(2), "the header in block 1 is for 2"),
            (48, &le8(BLOCKS), "usable blocks 34 to 512"),
            (40, &le8(479), "usable blocks 479 to 478"),
            (80, &le(0), "0 partition entries"),
            (80, &le(1025), "1025 partition entries"),
            (80, &le(u32::MAX), "4294967295 partition entries"),
            (84, &le(64), "partition entry size 64"),
            (84, &le(192), "partition entry size 192"),
            (84, &le(8192), "partition entry size 8192"),
            (72, &le8(BLOCKS - 31), "partition entries in block 481"),
            (72, &le8(u64::MAX), "partition entries in block 1844"),
            (88, &le(1), "wrong checksum of the partition entries"),
            (80, &le(127), "wrong checksum of the partition entries"),
        ];
        for (at, bytes, message) in cases {
            let e = typical().poke(at, bytes).read().unwrap_err();
            assert!(e.contains("partition table is damaged"), "{message}: {e}");
            assert!(e.contains(&format!("primary copy: {message}")), "{e}");
        }
        // The first unused field and the CRC itself.
        for at in [20, 16] {
            let mut d = typical();
            d.header(true)[at] ^= 1;
            d.header(false)[at] ^= 1;
            let e = d.read().unwrap_err();
            let want = "primary copy: wrong header checksum; backup copy: wrong header checksum";
            assert!(e.contains(want), "{e}");
        }
    }

    #[test]
    fn partitions_outside_the_usable_blocks_are_refused() {
        for (first, last) in [(33, 40), (40, 479), (41, 40), (0, u64::MAX)] {
            let e = Disk::new(&[(5, APFS_TYPE, first, last)])
                .read()
                .unwrap_err();
            let want = format!("partition 5 covers blocks {first} to {last}");
            assert!(e.contains(&want), "{e}");
        }
        Disk::new(&[(5, APFS_TYPE, 34, 478)]).read().unwrap();
    }

    #[test]
    fn a_longer_header_is_covered_by_its_checksum() {
        let mut d = typical();
        d.poke(12, &512u32.to_le_bytes());
        assert_eq!(d.read().unwrap().len(), 2);
        d.header(true)[511] = 1;
        d.header(false)[511] = 1;
        assert!(d.read().unwrap_err().contains("wrong header checksum"));
    }

    #[test]
    fn the_backup_replaces_a_damaged_primary() {
        let want = typical().read().unwrap();
        for at in [0, 16, 60] {
            let mut d = typical();
            d.header(true)[at] ^= 0xFF;
            assert_eq!(d.read().unwrap(), want, "header byte {at}");
        }
        let mut d = typical();
        d.table(true)[40] ^= 0xFF;
        assert_eq!(d.read().unwrap(), want);
        // The primary counts if both are fine.
        let mut d = typical();
        d.table(false)[32] = 35;
        d.seal(false);
        assert_eq!(d.read().unwrap(), want);
    }

    #[test]
    fn an_unreadable_primary_is_replaced_by_the_backup() {
        let storage = {
            let d = typical();
            let b = ImageBuilder::new().full(0, &d.first).full(7, &d.last);
            b.build_storage()
        };
        let img = Image::from_storage(storage.clone()).unwrap();
        // Physical chunk 2 is the first data chunk; blocks 1 and 2 are header and entries.
        for (start, end) in [(512, 1024), (1024, 1536)] {
            let base = 2 * CS as u64;
            storage.fail_reads(base + start, base + end);
            assert_eq!(read_gpt(&img).unwrap().len(), 2, "{start}");
        }
    }

    #[test]
    fn a_disk_without_any_signature_has_no_table() {
        let e = Disk::empty().read().unwrap_err();
        assert!(e.contains("neither a GPT partition table"), "{e}");
        let mut d = typical();
        d.header(true)[0] = b'X';
        d.header(false)[7] = b'X';
        let e = d.read().unwrap_err();
        assert!(e.contains("neither a GPT partition table"), "{e}");
        let mut d = typical();
        d.header(true)[0] = b'X';
        d.header(false)[60] ^= 1;
        let e = d.read().unwrap_err();
        let want = "primary copy: missing; backup copy: wrong header checksum";
        assert!(e.contains(want), "{e}");
    }

    #[test]
    fn tiny_disks_have_no_table() {
        for sectors in [0, 1, 2, 3] {
            let b = ImageBuilder::new().size_sectors(sectors);
            let img = Image::from_storage(b.build_storage()).unwrap();
            let e = read_gpt(&img).unwrap_err().to_string();
            assert!(e.contains("neither a GPT"), "{sectors}: {e}");
        }
    }

    #[test]
    fn a_container_without_partition_table_is_found() {
        let mut d = Disk::empty();
        d.first[32..36].copy_from_slice(b"NXSB");
        assert_eq!(locate(&d.image(), None).unwrap(), Location::WholeDisk);
        let e = locate(&d.image(), Some(1)).unwrap_err().to_string();
        assert!(e.contains("no partition 1"), "{e}");
        assert!(e.contains("without a partition table"), "{e}");
        d.first[35] = b'X';
        let e = locate(&d.image(), None).unwrap_err().to_string();
        assert!(e.contains("nor an APFS container"), "{e}");
    }

    #[test]
    fn a_partition_table_counts_more_than_a_container() {
        let mut d = typical();
        d.first[32..36].copy_from_slice(b"NXSB");
        assert_eq!(locate(&d.image(), None).unwrap(), Location::Partition(3));
        d.poke(80, &0u32.to_le_bytes());
        let e = locate(&d.image(), None).unwrap_err().to_string();
        assert!(e.contains("damaged"), "{e}");
    }

    #[test]
    fn the_only_apfs_partition_is_selected() {
        let parts = [part(1, OTHER_TYPE, 34, 39), part(3, APFS_TYPE, 40, 478)];
        assert_eq!(select(&parts, None).unwrap(), 3);
        assert_eq!(select(&parts, Some(3)).unwrap(), 3);
        assert_eq!(select(&parts, Some(1)).unwrap(), 1, "the type may be wrong");
    }

    #[test]
    fn an_unclear_selection_lists_the_partitions() {
        let other = part(1, OTHER_TYPE, 34, 39);
        let (a, b) = (part(2, APFS_TYPE, 40, 99), part(7, APFS_TYPE, 100, 478));
        let fails = |parts: &[Partition], wanted| select(parts, wanted).unwrap_err().to_string();
        let e = fails(&[], None);
        assert!(e.contains("no APFS partition"), "{e}");
        assert!(e.contains("table is empty"), "{e}");
        let e = fails(std::slice::from_ref(&other), None);
        assert!(e.contains("no APFS partition"), "{e}");
        assert!(
            e.contains(
                "\n  partition 1: type 11111111-1111-1111-1111-111111111111, blocks 34 to 39"
            ),
            "{e}"
        );
        let all = [other, a, b];
        let e = fails(&all, None);
        assert!(e.contains("several APFS partitions"), "{e}");
        assert!(e.contains("--partition"), "{e}");
        let apfs = "type 7c3457ef-0000-11aa-aa11-00306543ecac (APFS)";
        assert!(
            e.contains(&format!("\n  partition 2: {apfs}, blocks 40 to 99")),
            "{e}"
        );
        assert!(
            e.contains(&format!("\n  partition 7: {apfs}, blocks 100 to 478")),
            "{e}"
        );
        let e = fails(&all, Some(4));
        assert!(e.contains("no partition 4\n  partition 1: "), "{e}");
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(2000))]

        /// Whatever the table says: no panic, and only partitions inside the disk.
        #[test]
        fn mutated_tables_never_panic(
            header in prop::collection::vec((0usize..100, any::<u8>()), 0..6),
            table in prop::collection::vec((0usize..256, any::<u8>()), 0..4),
            extreme in prop::option::of((
                prop::sample::select(vec![24usize, 32, 40, 48, 72, 80]),
                prop::sample::select(vec![0u64, 1, 511, 512, 1 << 32, u64::MAX / 512, u64::MAX]),
            )),
            sealed in any::<bool>(),
            both in any::<bool>(),
        ) {
            let mut d = typical();
            for primary in [true, false] {
                if !primary && !both {
                    continue;
                }
                for &(at, value) in &header {
                    d.header(primary)[at] = value;
                }
                if let Some((at, value)) = extreme {
                    d.header(primary)[at..at + 8].copy_from_slice(&value.to_le_bytes());
                }
                for &(at, value) in &table {
                    d.table(primary)[at] = value;
                }
                if sealed {
                    d.seal(primary);
                }
            }
            let img = d.image();
            if let Ok(parts) = read_gpt(&img) {
                for p in &parts {
                    prop_assert!(p.first_lba <= p.last_lba && p.last_lba < BLOCKS);
                }
                let _ = select(&parts, None);
            }
            let _ = locate(&img, Some(1));
        }
    }
}
