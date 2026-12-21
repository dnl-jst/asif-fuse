//! Giving a new APFS volume another owner.
//!
//! `mkfs.apfs` stores who has called it as the owner of the two directories that a volume begins
//! with. That is of no use on another computer, and nobody else could write there. This finds
//! the two inodes through the structures of Apple's "Apple File System Reference". It only
//! accepts exactly what `mkfs.apfs` writes: a container with one volume and one transaction, whose
//! trees consist of a single node. All numbers are little endian.

use std::fs::File;
use std::os::unix::fs::FileExt;

/// User and group.
pub type Owner = (u32, u32);

type Result<T> = std::result::Result<T, String>;

const BLOCK: usize = 4096;

/// Types of objects; the upper half tells how they are stored.
const SUPERBLOCK: u32 = 0x8000_0001;
const OBJECT_MAP: u32 = 0x4000_000B;
const OBJECT_MAP_TREE: u32 = 0x4000_0002;
const VOLUME: u32 = 0x0D;
const CATALOG: u32 = 0x02;

/// Flags of a node: the root, a leaf, and entries of fixed size.
const NODE_ROOT: u16 = 1;
const NODE_LEAF: u16 = 2;
const NODE_FIXED: u16 = 4;
/// Size of a node before its table of entries, and of the information at the end of a root.
const NODE_HEAD: usize = 56;
const NODE_INFO: usize = 40;

/// Kind of record in the catalog, and the inodes of `root` and `private-dir`.
const INODE_RECORD: u64 = 3;
const INODES: [u64; 2] = [2, 3];
/// Inode number that both have as their parent.
const PARENT: u64 = 1;

/// Change the owner of the directories of a new volume in the container `file` from `old`, which
/// they must have, to `new`. After an error nothing was changed, unless writing has failed.
pub fn change_owner(file: &File, old: Owner, new: Owner) -> Result<()> {
    let container = Block::read(file, "container superblock", 0)?;
    if container.bytes(32, 4)? != b"NXSB" {
        return Err(container.is("not an APFS container"));
    }
    if container.u32(36)? != BLOCK as u32 {
        return Err(container.has("an unknown block size"));
    }
    container.expect(SUPERBLOCK, 1)?;
    // Then there is no newer superblock either.
    if (container.u64(16)?, container.u64(96)?) != (1, 2) {
        return Err(container.is("not new"));
    }
    if container.bytes(192, 8 * 99)?.iter().any(|&b| b != 0) {
        return Err(container.has("more than one volume"));
    }
    let names = ["container object map", "container object map tree"];
    let number = look_up(file, names, container.u64(160)?, container.u64(184)?)?;

    let volume = Block::read(file, "volume superblock", number)?;
    if volume.bytes(32, 4)? != b"APSB" {
        return Err(volume.is("not an APFS volume"));
    }
    volume.expect(VOLUME, container.u64(184)?)?;
    if volume.u32(116)? != CATALOG {
        return Err(volume.has("an unknown tree type"));
    }
    let names = ["volume object map", "volume object map tree"];
    let root = volume.u64(136)?;
    let number = look_up(file, names, volume.u64(128)?, root)?;

    let mut catalog = Block::read(file, "catalog", number)?;
    catalog.expect(CATALOG, root)?;
    let mut owners = vec![];
    let mut found = vec![];
    for (key, value) in catalog.entries(NODE_ROOT | NODE_LEAF)? {
        let id = catalog.u64(key)?;
        // The upper 4 bits are the kind of the record.
        if id >> 60 != INODE_RECORD {
            continue;
        }
        let id = id << 4 >> 4;
        if catalog.u64(value)? != PARENT {
            return Err(catalog.has(&format!("an unknown parent for inode {id}")));
        }
        let owner = (catalog.u32(value + 72)?, catalog.u32(value + 76)?);
        if owner != old {
            return Err(catalog.is(&format!(
                "unexpected: inode {id} belongs to {}:{}, not {}:{}",
                owner.0, owner.1, old.0, old.1
            )));
        }
        found.push(id);
        owners.push(value + 72);
    }
    if found != INODES {
        return Err(catalog.has(&format!("the inodes {found:?}, not {INODES:?}")));
    }
    for at in owners {
        catalog.data[at..at + 4].copy_from_slice(&new.0.to_le_bytes());
        catalog.data[at + 4..at + 8].copy_from_slice(&new.1.to_le_bytes());
    }
    let sum = checksum(&catalog.data);
    catalog.data[..8].copy_from_slice(&sum.to_le_bytes());
    file.write_all_at(&catalog.data, number * BLOCK as u64)
        .map_err(|e| format!("catalog: cannot write block {number}: {e}"))
}

/// Find the block of object `id` with the object map in block `map`. The names are those of the
/// map and its tree.
fn look_up(file: &File, names: [&'static str; 2], map: u64, id: u64) -> Result<u64> {
    let map_block = Block::read(file, names[0], map)?;
    map_block.expect(OBJECT_MAP, map)?;
    let number = map_block.u64(48)?;
    let tree = Block::read(file, names[1], number)?;
    tree.expect(OBJECT_MAP_TREE, number)?;
    let entries = tree.entries(NODE_ROOT | NODE_LEAF | NODE_FIXED)?;
    let [(key, value)] = entries[..] else {
        return Err(tree.is("not a node with one entry"));
    };
    if tree.u64(key)? != id {
        return Err(tree.has(&format!("no entry for object {id}")));
    }
    // Anything else is deleted, encrypted or larger than a block.
    if (tree.u32(value)?, tree.u32(value + 4)?) != (0, BLOCK as u32) {
        return Err(tree.has("unknown flags or sizes"));
    }
    tree.u64(value + 8)
}

/// A block with a valid checksum.
struct Block {
    name: &'static str,
    data: Vec<u8>,
}

impl Block {
    fn read(file: &File, name: &'static str, number: u64) -> Result<Self> {
        let len = file.metadata().map_err(|e| format!("{name}: {e}"))?.len();
        if number >= len / BLOCK as u64 {
            return Err(format!(
                "{name}: cannot read block {number}, it is beyond the end"
            ));
        }
        let mut data = vec![0; BLOCK];
        file.read_exact_at(&mut data, number * BLOCK as u64)
            .map_err(|e| format!("{name}: cannot read block {number}: {e}"))?;
        let block = Block { name, data };
        if block.u64(0)? != checksum(&block.data) {
            return Err(format!("{name}: wrong checksum"));
        }
        Ok(block)
    }

    fn is(&self, what: &str) -> String {
        format!("{}: is {what}", self.name)
    }

    fn has(&self, what: &str) -> String {
        format!("{}: has {what}", self.name)
    }

    /// Check the type and the number in the head of the object.
    fn expect(&self, kind: u32, id: u64) -> Result<()> {
        if self.u32(24)? != kind {
            return Err(self.has("the wrong type"));
        }
        if self.u64(8)? != id {
            return Err(self.has("the wrong number"));
        }
        Ok(())
    }

    fn bytes(&self, at: usize, len: usize) -> Result<&[u8]> {
        let end = at.checked_add(len);
        end.and_then(|end| self.data.get(at..end))
            .ok_or_else(|| format!("{}: refers to something beyond the block", self.name))
    }

    fn number(&self, at: usize, len: usize) -> Result<u64> {
        let bytes = self.bytes(at, len)?.iter().rev();
        Ok(bytes.fold(0, |n, &b| n << 8 | u64::from(b)))
    }

    fn u16(&self, at: usize) -> Result<usize> {
        Ok(self.number(at, 2)? as usize)
    }

    fn u32(&self, at: usize) -> Result<u32> {
        Ok(self.number(at, 4)? as u32)
    }

    fn u64(&self, at: usize) -> Result<u64> {
        self.number(at, 8)
    }

    /// Where the keys and values of a tree are that consists of this node, which must have
    /// exactly these `flags`.
    fn entries(&self, flags: u16) -> Result<Vec<(usize, usize)>> {
        let level = self.u16(34)?;
        if self.u16(32)? != usize::from(flags) || level != 0 {
            return Err(self.is("not the only node of its tree"));
        }
        let table = NODE_HEAD + self.u16(40)?;
        let keys = table + self.u16(42)?;
        // Offset of the key and the value, or offset and length of both.
        let (size, value_at) = if flags & NODE_FIXED != 0 {
            (4, 2)
        } else {
            (8, 4)
        };
        let mut entries = vec![];
        // Ends with an error at the end of the block, however large the count is.
        for n in 0..self.u32(36)? as usize {
            let entry = table + n * size;
            let key = keys + self.u16(entry)?;
            let value = (BLOCK - NODE_INFO)
                .checked_sub(self.u16(entry + value_at)?)
                .ok_or_else(|| self.has("a value beyond the block"))?;
            entries.push((key, value));
        }
        Ok(entries)
    }
}

/// Fletcher's checksum with 64 bits over everything behind its own field, in the variant of APFS.
fn checksum(block: &[u8]) -> u64 {
    const MOD: u64 = 0xFFFF_FFFF;
    let (mut a, mut b) = (0u64, 0u64);
    for word in block[8..].as_chunks::<4>().0 {
        a = (a + u64::from(u32::from_le_bytes(*word))) % MOD;
        b = (b + a) % MOD;
    }
    let low = MOD - (a + b) % MOD;
    let high = MOD - (a + low) % MOD;
    high << 32 | low
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::system::{self, Host};
    use std::time::Duration;

    const NEW: Owner = (99, 99);

    fn own() -> Owner {
        let (uid, gid) = (rustix::process::geteuid(), rustix::process::getegid());
        (uid.as_raw(), gid.as_raw())
    }

    /// A new file system as mkfs.apfs leaves it. `None` after reporting a skip.
    fn fresh(size: u64) -> Option<tempfile::NamedTempFile> {
        if system::require_program(&Host::new(), "mkfs.apfs").is_err() {
            crate::common::skip("mkfs.apfs is not installed");
            return None;
        }
        let file = tempfile::NamedTempFile::new().unwrap();
        file.as_file().set_len(size).unwrap();
        let command = ["mkfs.apfs".as_ref(), file.path().as_os_str()];
        system::run(&Host::new(), &command, Duration::from_secs(60)).unwrap();
        Some(file)
    }

    fn block(file: &File, number: u64) -> Vec<u8> {
        let mut data = vec![0; BLOCK];
        file.read_exact_at(&mut data, number * BLOCK as u64)
            .unwrap();
        data
    }

    fn le64(data: &[u8], at: usize) -> u64 {
        u64::from_le_bytes(data[at..at + 8].try_into().unwrap())
    }

    /// Numbers of the blocks on the way: superblock, object map and its tree, volume, its object
    /// map and tree, catalog.
    fn way(file: &File) -> [u64; 7] {
        let omap = le64(&block(file, 0), 160);
        let next = |omap| {
            let tree = le64(&block(file, omap), 48);
            // The value of the only entry is right before the information at the end.
            (tree, le64(&block(file, tree), BLOCK - 40 - 8))
        };
        let (tree, volume) = next(omap);
        let volume_omap = le64(&block(file, volume), 128);
        let (volume_tree, catalog) = next(volume_omap);
        [0, omap, tree, volume, volume_omap, volume_tree, catalog]
    }

    #[test]
    fn only_the_owners_and_one_checksum_change() {
        for size in [128 * 4096, 64 << 20, 3 << 40] {
            let Some(file) = fresh(size) else { return };
            let file = file.as_file();
            let way = way(file);
            let before = way.map(|b| block(file, b));
            change_owner(file, own(), NEW).unwrap();
            let after = way.map(|b| block(file, b));
            assert!(before[..6] == after[..6]);
            let (old, new) = (&before[6], &after[6]);
            let changed: Vec<usize> = (8..BLOCK)
                .step_by(4)
                .filter(|&at| old[at..at + 4] != new[at..at + 4])
                .collect();
            assert_eq!(changed.len(), 4, "{changed:?}");
            for at in changed {
                assert_eq!(new[at..at + 4], 99u32.to_le_bytes());
            }
            assert_ne!(old[..8], new[..8]);
            assert_eq!(le64(new, 0), checksum(new));
        }
    }

    /// Whatever is not as expected is an error, and then nothing is written.
    #[test]
    fn everything_unexpected_is_refused() {
        let Some(file) = fresh(1 << 20) else { return };
        let file = file.as_file();
        let way = way(file);
        let names = [
            "container superblock",
            "container object map",
            "container object map tree",
            "volume superblock",
            "volume object map",
            "volume object map tree",
            "catalog",
        ];
        let catalog = block(file, way[6]);
        let inode = (0..BLOCK - 92)
            .rev()
            .find(|&at| catalog[at..at + 16] == [1u64, 3].map(u64::to_le_bytes).concat())
            .unwrap();
        // Position in the block, new bytes, whether the checksum is made right again, message.
        let ones = [0xFF; 8];
        let cases: [(usize, usize, &[u8], &str); 27] = [
            (0, 24, &[2], "wrong type"),
            (0, 32, b"X", "is not an APFS container"),
            (0, 36, &[0, 0x20], "block size"),
            (0, 96, &[3], "is not new"),
            (0, 160, &ones, "beyond the end"),
            (0, 184, &[1], "no entry"),
            (0, 192, &[1], "more than one volume"),
            (1, 24, &[3], "type"),
            (1, 48, &ones, "beyond the end"),
            (2, 24, &[5], "type"),
            (2, 32, &[3], "node"),
            (2, 34, &[1], "node"),
            (2, 36, &[2], "node"),
            (2, 40, &[0xFF, 0xFF], "beyond the block"),
            (2, BLOCK - 40 - 16, &[1], "flags"),
            (3, 24, &[2], "wrong type"),
            (3, 32, b"X", "is not an APFS volume"),
            (3, 116, &[1], "tree type"),
            (3, 136, &[1], "no entry"),
            (4, 48, &ones, "beyond the end"),
            (5, BLOCK - 40 - 16, &[4], "flags"),
            (6, 8, &[1], "wrong number"),
            (6, 32, &[1], "node"),
            (6, 36, &[3], "inodes"),
            (6, 36, &ones[..4], "beyond the block"),
            (6, inode, &[2], "parent"),
            (6, inode + 72, &[1, 2, 3, 4], "belongs to"),
        ];
        for (at, offset, bytes, reason) in cases {
            let good = block(file, way[at]);
            let mut bad = good.clone();
            bad[offset..offset + bytes.len()].copy_from_slice(bytes);
            assert!(bad != good, "{reason}");
            let sum = checksum(&bad).to_le_bytes();
            bad[..8].copy_from_slice(&sum);
            let put = |data: &[u8]| {
                let off = way[at] * BLOCK as u64;
                file.write_all_at(data, off).unwrap();
            };
            put(&bad);
            let e = change_owner(file, own(), NEW).unwrap_err();
            assert!(e.contains(reason), "{} {offset}: {reason}: {e}", names[at]);
            assert!(block(file, way[at]) == bad);
            assert!(at == 6 || block(file, way[6]) == catalog);
            put(&good);
        }
        // Without a right checksum nothing counts.
        for (at, name) in names.iter().enumerate() {
            let good = block(file, way[at]);
            let mut bad = good.clone();
            bad[4000] ^= 1;
            let off = way[at] * BLOCK as u64;
            file.write_all_at(&bad, off).unwrap();
            let e = change_owner(file, own(), NEW).unwrap_err();
            assert!(e.contains(&format!("{name}: wrong checksum")), "{e}");
            file.write_all_at(&good, off).unwrap();
        }
        let e = change_owner(file, (own().0 + 1, own().1), NEW).unwrap_err();
        assert!(e.contains("belongs to"), "{e}");
        assert!(block(file, way[6]) == catalog);
        change_owner(file, own(), NEW).unwrap();
    }

    #[test]
    fn files_that_are_no_container_are_refused() {
        let file = tempfile::tempfile().unwrap();
        let e = change_owner(&file, own(), NEW).unwrap_err();
        assert!(e.contains("cannot read"), "{e}");
        file.set_len(1 << 20).unwrap();
        // All zero: even the checksum does not fit.
        assert!(change_owner(&file, own(), NEW).is_err());
    }
}
