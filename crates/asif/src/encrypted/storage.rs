//! [`EncryptedStorage`]: the decrypted view of an encrypted image's payload.

use super::{BLOCK, EncryptionHeader, Keys};
use crate::{Error, Storage};
use aes::Aes256;
use aes::cipher::block_padding::NoPadding;
use aes::cipher::{BlockModeDecrypt, BlockModeEncrypt, InnerIvInit};
use hmac::{Hmac, KeyInit, Mac};
use sha1::Sha1;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};

const B: u64 = BLOCK as u64;
/// Block numbers go into the IV as 32 bits: the payload holds at most 2^32 blocks (2 TiB).
const MAX_BLOCKS: u64 = 1 << 32;
/// Number of locks the blocks are spread over (block n uses lock n % STRIPES).
const STRIPES: usize = 64;
/// Most bytes encrypted and written in one call to the inner storage.
const SEGMENT: usize = 1 << 20;
/// Bytes of a run of blocks each thread gets at least; a run below twice this is done in place.
const PARALLEL_MIN: usize = 128 * 1024;
/// Most threads one run is spread over.
const MAX_THREADS: usize = 4;

/// The payload of an encrypted image, decrypted: a [`Storage`] whose bytes are the ASIF file
/// inside the container. Reads decrypt, writes encrypt; the header is never written.
///
/// Offset 0 is the first byte after the header. Every 512-byte block n of the payload is
/// AES-256-CBC encrypted on its own, with the first 16 bytes of HMAC-SHA1(HMAC key, n as a 32-bit
/// big-endian number) as its IV. A write to part of a block reads, decrypts, changes and
/// re-encrypts the whole block; such read-modify-writes of the same block are serialized, so
/// concurrent writes to different bytes of one block keep each other's bytes.
///
/// The keys are not kept as bytes but as the set-up cipher and MAC state, which are zeroed when
/// dropped like the keys themselves.
///
/// # Deviation from the [`Storage`] contract
///
/// The format stores whole blocks only, so the length is always a multiple of 512: a write that
/// ends past the end extends the length to its end rounded up to 512, and `set_len(n)` sets `n`
/// rounded up to 512. The bytes between the requested and the rounded length read as zeros, like
/// every other byte that was never written. ASIF files are a whole number of chunks long, so the
/// ASIF code never notices. Also unlike a file, `punch_hole` writes encrypted zeros instead of
/// deallocating (a hole in the outer file would decrypt to garbage), and the payload can hold at
/// most 2^32 blocks (2 TiB); accesses beyond that fail with [`io::ErrorKind::InvalidInput`].
///
/// Growing the payload is lazy: `set_len` beyond the end of the inner file only raises the
/// length this storage reports, and the bytes up to it read as zeros. They are written as
/// encrypted zeros at the next [`sync_data`](Storage::sync_data), or as the gap before a write
/// that starts beyond the inner file's end; so after `sync_data` the inner file holds exactly
/// what writing the zeros at once would have given. Until then the inner file is shorter than
/// [`len`](Storage::len), and dropping this storage (or [`into_inner`](Self::into_inner))
/// without `sync_data` leaves it as if the growth had not happened, like a crash before a sync.
///
/// A write that ends past the inner file's end holds the resize lock exclusively until all of it
/// is stored, so reads of existing data wait for writes into new space.
pub struct EncryptedStorage<S: Storage> {
    inner: S,
    /// Where the payload starts in `inner`.
    offset: u64,
    /// AES-256 with the payload key, set up once; cloned for every block.
    cipher: Aes256,
    /// HMAC-SHA1 keyed with the HMAC key, set up once; cloned for every IV.
    mac: Hmac<Sha1>,
    /// Held shared by reads and writes inside the payload, exclusively by anything that changes
    /// its length.
    resize: RwLock<()>,
    /// The length of the payload when it is past the end of the inner file's payload (the part
    /// between reads as zeros and is not written yet), else 0 or a length the inner file has
    /// reached, which means the same. Changed only while `resize` is held exclusively, read
    /// while it is held.
    lazy_end: AtomicU64,
    /// Per-block locks, shared for reading a block, exclusive for writing it. Taken after
    /// `resize`, in ascending order.
    stripes: Box<[RwLock<()>]>,
}

fn invalid(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg.to_string())
}

fn too_many_blocks() -> io::Error {
    invalid("encrypted payload is limited to 2^32 blocks of 512 bytes")
}

/// The IV of block `n`.
fn block_iv(mac: &Hmac<Sha1>, n: u64) -> io::Result<[u8; 16]> {
    let n = u32::try_from(n).map_err(|_| too_many_blocks())?;
    let mut mac = mac.clone();
    mac.update(&n.to_be_bytes());
    let digest = mac.finalize().into_bytes();
    Ok(digest[..16].try_into().unwrap())
}

/// Encrypt or decrypt block `n` in place.
fn crypt_block(
    cipher: &Aes256,
    mac: &Hmac<Sha1>,
    n: u64,
    block: &mut [u8],
    encrypt: bool,
) -> io::Result<()> {
    let iv = block_iv(mac, n)?;
    let cipher = cipher.clone();
    if encrypt {
        cbc::Encryptor::<Aes256>::inner_iv_init(cipher, &iv.into())
            .encrypt_padded::<NoPadding>(block, BLOCK)
            .expect("one whole block");
    } else {
        cbc::Decryptor::<Aes256>::inner_iv_init(cipher, &iv.into())
            .decrypt_padded::<NoPadding>(block)
            .expect("one whole block");
    }
    Ok(())
}

/// [`crypt_block`] for each block of `run`, whole blocks of which the first is block `first`.
fn crypt_blocks(
    cipher: &Aes256,
    mac: &Hmac<Sha1>,
    first: u64,
    run: &mut [u8],
    encrypt: bool,
) -> io::Result<()> {
    for (i, block) in run.as_chunks_mut::<BLOCK>().0.iter_mut().enumerate() {
        crypt_block(cipher, mac, first + i as u64, block, encrypt)?;
    }
    Ok(())
}

/// `n` rounded up to whole blocks.
fn round_up(n: u64) -> io::Result<u64> {
    let blocks = n.div_ceil(B);
    if blocks > MAX_BLOCKS {
        return Err(too_many_blocks());
    }
    Ok(blocks * B)
}

/// The end of the range `off`, `len`, if it can be stored.
fn range_end(off: u64, len: usize) -> io::Result<u64> {
    let end = off
        .checked_add(len as u64)
        .ok_or_else(|| invalid("offset overflow"))?;
    round_up(end)?;
    Ok(end)
}

impl<S: Storage> EncryptedStorage<S> {
    /// The decrypted view of the payload of `inner`, an encrypted image with this header, using
    /// the keys [`unlock`](super::unlock) gave.
    ///
    /// [`Error::Corrupt`] if `inner` is shorter than the data offset or the payload is not a
    /// whole number of blocks; [`Error::Unsupported`] if it holds more than 2^32 blocks.
    pub fn new(inner: S, header: &EncryptionHeader, keys: Keys) -> Result<Self, Error> {
        let len = inner.len()?;
        let offset = header.data_offset;
        let Some(payload) = len.checked_sub(offset) else {
            return Err(Error::Corrupt(format!(
                "encrypted image is {len} bytes long, shorter than its header ({offset} bytes)"
            )));
        };
        if !payload.is_multiple_of(B) {
            return Err(Error::Corrupt(format!(
                "encrypted payload is {payload} bytes long, not a multiple of {BLOCK}"
            )));
        }
        if payload / B > MAX_BLOCKS {
            return Err(Error::Unsupported(
                "encryption: payload larger than 2^32 blocks".into(),
            ));
        }
        Ok(EncryptedStorage {
            inner,
            offset,
            cipher: Aes256::new(keys.aes_key().into()),
            mac: <Hmac<Sha1> as KeyInit>::new_from_slice(keys.hmac_key())
                .expect("HMAC takes keys of any length"),
            resize: RwLock::new(()),
            lazy_end: AtomicU64::new(0),
            stripes: (0..STRIPES).map(|_| RwLock::new(())).collect(),
        })
    }

    /// The outer storage, header included. Space grown into since the last
    /// [`sync_data`](Storage::sync_data) is not written: the inner file ends where it did before
    /// the growth.
    pub fn into_inner(self) -> S {
        self.inner
    }

    /// The IV of block `n`.
    #[cfg(test)]
    fn iv(&self, n: u64) -> io::Result<[u8; 16]> {
        block_iv(&self.mac, n)
    }

    #[cfg(test)]
    fn encrypt(&self, n: u64, block: &mut [u8]) -> io::Result<()> {
        crypt_block(&self.cipher, &self.mac, n, block, true)
    }

    fn decrypt(&self, n: u64, block: &mut [u8]) -> io::Result<()> {
        crypt_block(&self.cipher, &self.mac, n, block, false)
    }

    /// Encrypt or decrypt `run`, whole blocks of which the first is block `first`, in place. A
    /// large run is split over up to [`MAX_THREADS`] threads; every block is independent.
    fn crypt_run(&self, first: u64, run: &mut [u8], encrypt: bool) -> io::Result<()> {
        debug_assert!(run.len().is_multiple_of(BLOCK));
        let blocks = run.len() / BLOCK;
        if first
            .checked_add(blocks as u64)
            .is_none_or(|end| end > MAX_BLOCKS)
        {
            return Err(too_many_blocks());
        }
        // Too short to split: decided before asking for the number of CPUs, which is not cached
        // and costs far more than one block.
        let threads = if run.len() < 2 * PARALLEL_MIN {
            1
        } else {
            std::thread::available_parallelism()
                .map_or(1, usize::from)
                .min(MAX_THREADS)
                .min(run.len() / PARALLEL_MIN)
        };
        self.crypt_run_with(first, run, encrypt, threads, |_| true)
    }

    /// [`crypt_run`](Self::crypt_run) in up to `threads` contiguous parts, each on a thread of
    /// its own. A part whose thread the OS refuses, or `may_spawn` does (given the part's
    /// number; for tests), is done on the calling thread: a panic here would poison the image's
    /// locks.
    fn crypt_run_with(
        &self,
        first: u64,
        run: &mut [u8],
        encrypt: bool,
        threads: usize,
        may_spawn: impl Fn(usize) -> bool,
    ) -> io::Result<()> {
        // Borrowed on their own: the threads must not need `S` to be `Sync`.
        let (cipher, mac) = (&self.cipher, &self.mac);
        if threads <= 1 {
            return crypt_blocks(cipher, mac, first, run, encrypt);
        }
        let per_part = (run.len() / BLOCK).div_ceil(threads);
        // In mutexes, never contended: a part must still be at hand if its spawn fails, which
        // drops the closure that was given to the thread.
        let parts: Vec<_> = run.chunks_mut(per_part * BLOCK).map(Mutex::new).collect();
        std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(parts.len());
            let mut result = Ok(());
            for (i, part) in parts.iter().enumerate() {
                let first = first + (i * per_part) as u64;
                let job = move || {
                    let mut part = part.lock().unwrap_or_else(PoisonError::into_inner);
                    crypt_blocks(cipher, mac, first, &mut part, encrypt)
                };
                let spawned = may_spawn(i)
                    .then(|| std::thread::Builder::new().spawn_scoped(scope, job).ok())
                    .flatten();
                match spawned {
                    Some(handle) => handles.push(handle),
                    None => result = result.and(job()),
                }
            }
            handles.into_iter().fold(result, |result, handle| {
                result.and(
                    handle
                        .join()
                        .unwrap_or_else(|panic| std::panic::resume_unwind(panic)),
                )
            })
        })
    }

    /// Length of the payload, checked to be whole blocks.
    fn payload_len(&self) -> io::Result<u64> {
        let len = self.inner.len()?;
        match len.checked_sub(self.offset) {
            Some(p) if p.is_multiple_of(B) => Ok(p),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("encrypted image is {len} bytes long: not the header and whole blocks"),
            )),
        }
    }

    /// The length of the payload: that of the inner file, or the lazy length past it. The caller
    /// holds `resize`; `materialized` is [`payload_len`](Self::payload_len).
    fn logical_len(&self, materialized: u64) -> u64 {
        materialized.max(self.lazy_end.load(Ordering::Relaxed))
    }

    /// Forget the lazy length if the inner file reaches it. The caller holds `resize`
    /// exclusively.
    fn settle_lazy_end(&self) -> io::Result<()> {
        if self.lazy_end.load(Ordering::Relaxed) <= self.payload_len()? {
            self.lazy_end.store(0, Ordering::Relaxed);
        }
        Ok(())
    }

    fn shared(&self) -> RwLockReadGuard<'_, ()> {
        self.resize.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn exclusive(&self) -> RwLockWriteGuard<'_, ()> {
        self.resize.write().unwrap_or_else(PoisonError::into_inner)
    }

    /// Indexes of the stripe locks of blocks `first..=last`, ascending.
    fn stripes_of(first: u64, last: u64) -> Vec<usize> {
        if last - first + 1 >= STRIPES as u64 {
            return (0..STRIPES).collect();
        }
        let mut v: Vec<usize> = (first..=last)
            .map(|n| (n % STRIPES as u64) as usize)
            .collect();
        v.sort_unstable();
        v
    }

    fn lock_read(&self, first: u64, last: u64) -> Vec<RwLockReadGuard<'_, ()>> {
        Self::stripes_of(first, last)
            .into_iter()
            .map(|i| {
                self.stripes[i]
                    .read()
                    .unwrap_or_else(PoisonError::into_inner)
            })
            .collect()
    }

    fn lock_write(&self, first: u64, last: u64) -> Vec<RwLockWriteGuard<'_, ()>> {
        Self::stripes_of(first, last)
            .into_iter()
            .map(|i| {
                self.stripes[i]
                    .write()
                    .unwrap_or_else(PoisonError::into_inner)
            })
            .collect()
    }

    /// The plaintext of block `i` of a segment that starts with block `n` into `block`:
    /// decrypted from `old`, the ciphertext of the segment's blocks inside the payload, or zeros
    /// if the block lies past its end.
    fn plain_block(&self, old: &[u8], n: u64, i: usize, block: &mut [u8]) -> io::Result<()> {
        match old.get(i * BLOCK..(i + 1) * BLOCK) {
            Some(cipher) => {
                block.copy_from_slice(cipher);
                self.decrypt(n + i as u64, block)
            }
            None => {
                block.fill(0);
                Ok(())
            }
        }
    }

    /// Write `buf` at `off`. The caller holds `resize`; blocks at or past `len` count as zeros.
    /// `buf` is not empty, and its end is checked with [`range_end`].
    ///
    /// A failed write to the inner storage may have stored part of a block, which then decrypts
    /// to garbage, also in bytes outside `buf`. So the old ciphertext of the blocks is read
    /// first, and put back after a failure; what the write added past `len` is cut off again.
    /// If that fails too, the error says so and is never one of "no room": callers that go on
    /// after a full disk must not go on after this.
    fn write_blocks(&self, buf: &[u8], off: u64, len: u64) -> io::Result<()> {
        let end = off + buf.len() as u64;
        let (first, last) = (off / B, (end - 1) / B);
        let _locks = self.lock_write(first, last);
        let mut segment =
            Vec::with_capacity((last - first + 1).min((SEGMENT / BLOCK) as u64) as usize * BLOCK);
        let mut old = Vec::with_capacity(segment.capacity());
        let mut n = first;
        let mut done = 0;
        while n <= last {
            let count = (last - n + 1).min((SEGMENT / BLOCK) as u64);
            segment.clear();
            segment.resize(count as usize * BLOCK, 0);
            let start = n * B;
            old.clear();
            old.resize(
                len.saturating_sub(start).min(segment.len() as u64) as usize,
                0,
            );
            if !old.is_empty() {
                self.inner.read_exact_at(&mut old, self.offset + start)?;
            }
            // Bytes of the segment before and after the part `buf` covers.
            let head = (off.max(start) - start) as usize;
            let take = ((end - start) as usize).min(segment.len()) - head;
            if head > 0 {
                self.plain_block(&old, n, 0, &mut segment[..BLOCK])?;
            }
            if head + take < segment.len() && !(head > 0 && count == 1) {
                let tail = segment.len() - BLOCK;
                self.plain_block(&old, n, count as usize - 1, &mut segment[tail..])?;
            }
            segment[head..head + take].copy_from_slice(&buf[done..done + take]);
            self.crypt_run(n, &mut segment, true)?;
            if let Err(e) = self.inner.write_all_at(&segment, self.offset + start) {
                let grew = start + segment.len() as u64 > len;
                return Err(self.undo(e, start, &old, grew.then_some(len)));
            }
            done += take;
            n += count;
        }
        Ok(())
    }

    /// After `err`, a failed write of the blocks from payload offset `start`: write back their
    /// old ciphertext `old`, and cut the payload back to `cut` if given. Returns `err` if that
    /// worked, else an error that names both and is no "no room" error.
    fn undo(&self, err: io::Error, start: u64, old: &[u8], cut: Option<u64>) -> io::Error {
        let restore = || {
            if !old.is_empty() {
                self.inner.write_all_at(old, self.offset + start)?;
            }
            match cut {
                Some(len) => self.inner.set_len(self.offset + len),
                None => Ok(()),
            }
        };
        match restore() {
            Ok(()) => err,
            Err(again) => io::Error::other(format!(
                "{err}; restoring the encrypted blocks this write may have torn failed: {again}"
            )),
        }
    }

    /// Write zeros over `from..to`, in pieces of at most [`SEGMENT`] bytes; blocks only partly
    /// covered keep their other bytes. Nothing happens if `to <= from`. The caller holds `resize`;
    /// blocks at or past `len` count as zeros.
    fn write_zeros(&self, from: u64, to: u64, len: u64) -> io::Result<()> {
        let zeros = vec![0; to.saturating_sub(from).min(SEGMENT as u64) as usize];
        let mut pos = from;
        while pos < to {
            let n = (to - pos).min(SEGMENT as u64);
            self.write_blocks(&zeros[..n as usize], pos, len)?;
            pos += n;
        }
        Ok(())
    }
}

impl<S: Storage> Storage for EncryptedStorage<S> {
    fn len(&self) -> io::Result<u64> {
        let _resize = self.shared();
        Ok(self.logical_len(self.payload_len()?))
    }

    fn read_exact_at(&self, buf: &mut [u8], off: u64) -> io::Result<()> {
        if buf.is_empty() {
            return Ok(());
        }
        let end = range_end(off, buf.len())?;
        let _resize = self.shared();
        let materialized = self.payload_len()?;
        if end > self.logical_len(materialized) {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        // What lies past the inner file is not written yet: zeros.
        let (buf, lazy) = buf.split_at_mut((materialized.clamp(off, end) - off) as usize);
        lazy.fill(0);
        if buf.is_empty() {
            return Ok(());
        }
        let end = off + buf.len() as u64;
        let (first, last) = (off / B, (end - 1) / B);
        let _locks = self.lock_read(first, last);
        let mut n = first;
        let mut done = 0;
        while done < buf.len() {
            let in_block = ((off + done as u64) % B) as usize;
            let rest = buf.len() - done;
            if in_block == 0 && rest >= BLOCK {
                // A run of whole blocks: decrypt in place.
                let run = &mut buf[done..done + rest / BLOCK * BLOCK];
                self.inner.read_exact_at(run, self.offset + n * B)?;
                self.crypt_run(n, run, false)?;
                done += run.len();
                n += (run.len() / BLOCK) as u64;
            } else {
                let mut block = [0; BLOCK];
                self.inner.read_exact_at(&mut block, self.offset + n * B)?;
                self.decrypt(n, &mut block)?;
                let take = (BLOCK - in_block).min(rest);
                buf[done..done + take].copy_from_slice(&block[in_block..in_block + take]);
                done += take;
                n += 1;
            }
        }
        Ok(())
    }

    fn write_all_at(&self, buf: &[u8], off: u64) -> io::Result<()> {
        if buf.is_empty() {
            return Ok(());
        }
        let end = range_end(off, buf.len())?;
        {
            let _resize = self.shared();
            let len = self.payload_len()?;
            if end <= len {
                return self.write_blocks(buf, off, len);
            }
        }
        // Past the end of the inner file: alone, fill the gap with encrypted zeros, then write.
        let _resize = self.exclusive();
        let mut len = self.payload_len()?;
        let gap_end = off / B * B;
        let result = (|| {
            if gap_end > len {
                self.write_zeros(len, gap_end, len)?;
                len = gap_end;
            }
            self.write_blocks(buf, off, len)
        })();
        // Only tidying up: a lazy length the inner file has reached counts like 0, so failing
        // here must not turn a write that is stored into an error.
        let _ = self.settle_lazy_end();
        result
    }

    fn set_len(&self, new: u64) -> io::Result<()> {
        let new = round_up(new)?;
        let _resize = self.exclusive();
        let materialized = self.payload_len()?;
        if new < materialized {
            self.inner.set_len(self.offset + new)?;
            self.lazy_end.store(0, Ordering::Relaxed);
        } else {
            // Nothing is written: the zeros follow at the next `sync_data`.
            let lazy = if new > materialized { new } else { 0 };
            self.lazy_end.store(lazy, Ordering::Relaxed);
        }
        Ok(())
    }

    fn sync_data(&self) -> io::Result<()> {
        {
            let _resize = self.exclusive();
            let materialized = self.payload_len()?;
            let lazy = self.lazy_end.load(Ordering::Relaxed);
            if lazy > materialized {
                self.write_zeros(materialized, lazy, materialized)?;
            }
            self.lazy_end.store(0, Ordering::Relaxed);
        }
        self.inner.sync_data()
    }

    fn punch_hole(&self, off: u64, len: u64) -> io::Result<()> {
        let _resize = self.shared();
        let size = self.payload_len()?;
        // Only below the end of the inner file: the lazy part is zeros already.
        self.write_zeros(off, off.saturating_add(len).min(size), size)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encrypted::keys::{new_header_with, tests::fixed_secrets};
    use proptest::prelude::*;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::{AtomicU64, Ordering};

    const OFFSET: usize = 0x4000;

    /// In-memory storage; clones share the bytes, the count of bytes written and the limit.
    #[derive(Clone, Default)]
    struct Mem {
        data: Arc<Mutex<Vec<u8>>>,
        /// Bytes passed to `write_all_at`, summed.
        written: Arc<AtomicU64>,
        /// If not 0: writes that end past this outer offset store the part before it, then fail
        /// with `StorageFull`.
        full_at: Arc<AtomicU64>,
        /// If set: `len` fails once something has been written.
        len_fails_after_write: Arc<AtomicBool>,
    }

    impl Mem {
        fn new(bytes: Vec<u8>) -> Mem {
            Mem {
                data: Arc::new(Mutex::new(bytes)),
                ..Mem::default()
            }
        }

        fn bytes(&self) -> Vec<u8> {
            self.data.lock().unwrap().clone()
        }

        fn written(&self) -> u64 {
            self.written.load(Ordering::Relaxed)
        }
    }

    impl Storage for Mem {
        fn len(&self) -> io::Result<u64> {
            if self.len_fails_after_write.load(Ordering::Relaxed) && self.written() > 0 {
                return Err(io::Error::other("len fails"));
            }
            Ok(self.data.lock().unwrap().len() as u64)
        }
        fn read_exact_at(&self, buf: &mut [u8], off: u64) -> io::Result<()> {
            let d = self.data.lock().unwrap();
            let off = off as usize;
            let src = d
                .get(off..off + buf.len())
                .ok_or(io::ErrorKind::UnexpectedEof)?;
            buf.copy_from_slice(src);
            Ok(())
        }
        fn write_all_at(&self, buf: &[u8], off: u64) -> io::Result<()> {
            self.written.fetch_add(buf.len() as u64, Ordering::Relaxed);
            let mut d = self.data.lock().unwrap();
            let full_at = self.full_at.load(Ordering::Relaxed) as usize;
            let (off, mut end) = (off as usize, off as usize + buf.len());
            let full = full_at != 0 && end > full_at;
            if full {
                if off >= full_at {
                    return Err(io::ErrorKind::StorageFull.into());
                }
                end = full_at;
            }
            if d.len() < end {
                d.resize(end, 0);
            }
            d[off..end].copy_from_slice(&buf[..end - off]);
            if full {
                return Err(io::ErrorKind::StorageFull.into());
            }
            Ok(())
        }
        fn set_len(&self, len: u64) -> io::Result<()> {
            self.data.lock().unwrap().resize(len as usize, 0);
            Ok(())
        }
        fn sync_data(&self) -> io::Result<()> {
            Ok(())
        }
        fn punch_hole(&self, off: u64, len: u64) -> io::Result<()> {
            let mut d = self.data.lock().unwrap();
            let end = (off + len).min(d.len() as u64) as usize;
            if (off as usize) < end {
                d[off as usize..end].fill(0);
            }
            Ok(())
        }
    }

    /// An encrypted storage with an empty payload, and the outer bytes under it.
    fn empty() -> (EncryptedStorage<Mem>, Mem) {
        with_payload(0)
    }

    /// An encrypted storage whose outer storage is the header and `payload` zero bytes (which
    /// decrypt to garbage).
    fn with_payload(payload: usize) -> (EncryptedStorage<Mem>, Mem) {
        let (header, keys) = new_header_with(b"pw", 1000, fixed_secrets()).unwrap();
        let mut raw = header.serialize();
        raw.resize(OFFSET + payload, 0);
        let mem = Mem::new(raw);
        (
            EncryptedStorage::new(mem.clone(), &header, keys).unwrap(),
            mem,
        )
    }

    /// A new encrypted storage over the bytes of `mem`, as after reopening the image.
    fn reopen(mem: &Mem) -> EncryptedStorage<Mem> {
        let (header, keys) = new_header_with(b"pw", 1000, fixed_secrets()).unwrap();
        EncryptedStorage::new(mem.clone(), &header, keys).unwrap()
    }

    fn read(s: &impl Storage, off: u64, len: usize) -> Vec<u8> {
        let mut b = vec![0xEE; len];
        s.read_exact_at(&mut b, off).unwrap();
        b
    }

    fn pattern(len: usize, seed: u8) -> Vec<u8> {
        (0..len)
            .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed) | 1)
            .collect()
    }

    fn hex(b: &[u8]) -> String {
        b.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[derive(Debug, Clone)]
    enum Op {
        Write { off: u64, len: usize, seed: u8 },
        SetLen(u64),
        Punch { off: u64, len: u64 },
        Read { off: u64, len: usize },
        Sync,
    }

    fn op() -> impl Strategy<Value = Op> {
        const MIB: u64 = 1 << 20;
        prop_oneof![
            4 => (0..3 * MIB, 1..=70_000usize, any::<u8>())
                .prop_map(|(off, len, seed)| Op::Write { off, len, seed }),
            1 => (0..3 * MIB + 4096).prop_map(Op::SetLen),
            1 => (0..3 * MIB, 0..200_000u64).prop_map(|(off, len)| Op::Punch { off, len }),
            3 => (0..3 * MIB + 70_000, 0..70_000usize).prop_map(|(off, len)| Op::Read { off, len }),
            1 => Just(Op::Sync),
        ]
    }

    fn round(n: u64) -> usize {
        n.div_ceil(512) as usize * 512
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(24))]

        #[test]
        fn decrypted_view_matches_a_plain_model(ops in prop::collection::vec(op(), 1..16)) {
            let (s, mem) = empty();
            let mut model: Vec<u8> = Vec::new();
            for op in ops {
                match op {
                    Op::Write { off, len, seed } => {
                        let data = pattern(len, seed);
                        s.write_all_at(&data, off).unwrap();
                        let end = off as usize + len;
                        if model.len() < end {
                            model.resize(round(end as u64), 0);
                        }
                        model[off as usize..end].copy_from_slice(&data);
                    }
                    Op::SetLen(n) => {
                        s.set_len(n).unwrap();
                        model.resize(round(n), 0);
                    }
                    Op::Punch { off, len } => {
                        s.punch_hole(off, len).unwrap();
                        let end = ((off + len) as usize).min(model.len());
                        if (off as usize) < end {
                            model[off as usize..end].fill(0);
                        }
                    }
                    Op::Read { off, len } => {
                        let mut b = vec![0; len];
                        let r = s.read_exact_at(&mut b, off);
                        let end = off as usize + len;
                        if len > 0 && end > model.len() {
                            prop_assert_eq!(r.unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
                        } else {
                            r.unwrap();
                            prop_assert!(b == model[off as usize..end], "read {off} +{len}");
                        }
                    }
                    Op::Sync => {
                        s.sync_data().unwrap();
                        prop_assert!(read(&reopen(&mem), 0, model.len()) == model);
                    }
                }
                prop_assert_eq!(s.len().unwrap(), model.len() as u64);
            }
            prop_assert!(read(&s, 0, model.len()) == model);
        }
    }

    #[test]
    fn writes_past_the_end_fill_the_gap_with_zeros() {
        let (s, _) = empty();
        s.write_all_at(b"abc", 1000).unwrap();
        assert_eq!(s.len().unwrap(), 1024);
        let b = read(&s, 0, 1024);
        assert!(b[..1000].iter().all(|&x| x == 0));
        assert_eq!(&b[1000..1003], b"abc");
        assert!(b[1003..].iter().all(|&x| x == 0));
    }

    #[test]
    fn set_len_grows_with_zeros_and_shrinks() {
        let (s, mem) = empty();
        s.set_len(4096).unwrap();
        assert_eq!(s.len().unwrap(), 4096);
        s.sync_data().unwrap();
        assert_eq!(mem.bytes().len(), OFFSET + 4096);
        assert_eq!(read(&s, 0, 4096), vec![0; 4096]);
        // Stored as ciphertext: zeros in the outer file would decrypt to garbage.
        assert!(mem.bytes()[OFFSET..].iter().any(|&x| x != 0));
        s.set_len(512).unwrap();
        assert_eq!(s.len().unwrap(), 512);
        assert_eq!(mem.bytes().len(), OFFSET + 512);
        assert_eq!(read(&s, 0, 512), vec![0; 512]);
        // The header is untouched.
        let (header, _) = new_header_with(b"pw", 1000, fixed_secrets()).unwrap();
        assert!(mem.bytes()[..OFFSET] == header.serialize()[..]);
    }

    #[test]
    fn set_len_rounds_up_to_whole_blocks() {
        let (s, _) = empty();
        s.set_len(1000).unwrap();
        assert_eq!(s.len().unwrap(), 1024);
        assert_eq!(read(&s, 0, 1024), vec![0; 1024]);
        s.set_len(513).unwrap();
        assert_eq!(s.len().unwrap(), 1024);
        s.set_len(0).unwrap();
        assert_eq!(s.len().unwrap(), 0);
    }

    #[test]
    fn punch_hole_reads_as_zeros_and_keeps_the_length() {
        let (s, mem) = empty();
        s.write_all_at(&[0xAB; 5000], 0).unwrap();
        s.punch_hole(100, 3000).unwrap();
        assert_eq!(s.len().unwrap(), 5120);
        let b = read(&s, 0, 5000);
        assert!(b[..100].iter().all(|&x| x == 0xAB));
        assert!(b[100..3100].iter().all(|&x| x == 0));
        assert!(b[3100..].iter().all(|&x| x == 0xAB));
        // Past the end it changes nothing, and does not extend.
        s.punch_hole(5000, 1 << 20).unwrap();
        s.punch_hole(1 << 40, u64::MAX).unwrap();
        assert_eq!(s.len().unwrap(), 5120);
        assert_eq!(mem.bytes().len(), OFFSET + 5120);
        assert_eq!(read(&s, 3100, 1900), vec![0xAB; 1900]);
        assert_eq!(read(&s, 5000, 120), vec![0; 120]);
    }

    #[test]
    fn odd_payload_length_is_corrupt() {
        let (header, _) = new_header_with(b"pw", 1000, fixed_secrets()).unwrap();
        for len in [OFFSET + 100, OFFSET - 512, 0] {
            let keys = Keys::from_bytes(&[7; 52]);
            let mem = Mem::new(vec![0; len]);
            let r = EncryptedStorage::new(mem, &header, keys);
            assert!(matches!(r, Err(Error::Corrupt(_))), "length {len}");
        }
    }

    #[test]
    fn block_iv_is_derived_from_the_block_number() {
        let (s, mem) = empty();
        s.write_all_at(&[0x5A; 512], 0).unwrap();
        s.write_all_at(&[0x5A; 512], 5 * 512).unwrap();
        let raw = mem.bytes();
        let block = |n: usize| raw[OFFSET + n * 512..OFFSET + (n + 1) * 512].to_vec();
        assert_ne!(block(0), block(5));
        let before = block(5);
        s.write_all_at(&[0x5A; 512], 5 * 512).unwrap();
        assert_eq!(mem.bytes()[OFFSET + 5 * 512..OFFSET + 6 * 512], before[..]);
    }

    #[test]
    fn block_cipher_known_answer() {
        // Cross-checked with openssl, keys of `fixed_secrets` (AES 0x20.., HMAC 0x40..):
        //   printf '\0\0\0\5' | openssl dgst -sha1 -mac HMAC -macopt hexkey:<HMAC key> -binary
        //   -> first 16 bytes 90cf33f235ddeabe4ba3fbc0b31a975b, the IV of block 5
        //   python3 -c "import sys; sys.stdout.buffer.write(bytes(i % 251 for i in range(512)))" |
        //   openssl enc -aes-256-cbc -nopad -K <AES key> -iv <IV> | xxd -p
        let (s, mem) = empty();
        let plain: Vec<u8> = (0..512).map(|i| (i % 251) as u8).collect();
        s.write_all_at(&plain, 5 * 512).unwrap();
        let raw = mem.bytes();
        let block = &raw[OFFSET + 5 * 512..OFFSET + 6 * 512];
        assert_eq!(
            hex(&block[..32]),
            "56ee2e8b9c4c9d433de0b2eb2c24e1bc0fb6bf1f337118abccbbf33aa76ff425"
        );
        assert_eq!(
            hex(&block[480..]),
            "e136ce3f1fb0053ecd7e4dbf10053f5d831005fd02dc00b255f134a133a2b060"
        );
        assert_eq!(read(&s, 5 * 512, 512), plain);
    }

    #[test]
    fn concurrent_writes_to_one_block_keep_both() {
        let (s, _) = empty();
        s.set_len(8 * 512).unwrap();
        std::thread::scope(|scope| {
            for i in 0..8u64 {
                let s = &s;
                scope.spawn(move || {
                    for round in 0..1000u32 {
                        s.write_all_at(&[round as u8], 7 * 512 + i).unwrap();
                    }
                });
            }
        });
        assert_eq!(read(&s, 7 * 512, 8), vec![999u32 as u8; 8]);
        assert_eq!(read(&s, 7 * 512 + 8, 504), vec![0; 504]);
    }

    #[test]
    fn concurrent_extenders_keep_each_others_blocks() {
        const THREADS: u64 = 6;
        const ROUNDS: u64 = 60;
        /// Block 4 onwards: block `4 + round * THREADS + thread` belongs to `thread`.
        const FIRST: u64 = 4;
        let (s, _) = empty();
        s.set_len(FIRST * B).unwrap();
        let data = |thread: u64, round: u64| pattern(100, (thread * ROUNDS + round) as u8);
        let done = std::sync::atomic::AtomicBool::new(false);
        let rmw_rounds = std::thread::scope(|scope| {
            let (s, done) = (&s, &done);
            let rmw = scope.spawn(move || {
                // Meanwhile, read-modify-write inside the payload.
                let mut round = 0u32;
                while !done.load(std::sync::atomic::Ordering::Relaxed) || round < 100 {
                    s.write_all_at(&[round as u8 | 1; 3], B + 200).unwrap();
                    round += 1;
                }
                round
            });
            let writers: Vec<_> = (0..THREADS)
                .map(|thread| {
                    scope.spawn(move || {
                        for round in 0..ROUNDS {
                            let block = FIRST + round * THREADS + thread;
                            // Inside the block, so its head and tail are kept zeros.
                            s.write_all_at(&data(thread, round), block * B + 7).unwrap();
                        }
                    })
                })
                .collect();
            for w in writers {
                w.join().unwrap();
            }
            done.store(true, std::sync::atomic::Ordering::Relaxed);
            rmw.join().unwrap()
        });
        let end = FIRST + ROUNDS * THREADS;
        assert_eq!(s.len().unwrap(), end * B);
        for round in 0..ROUNDS {
            for thread in 0..THREADS {
                let block = FIRST + round * THREADS + thread;
                let got = read(&s, block * B, BLOCK);
                assert_eq!(got[..7], [0; 7], "block {block}");
                assert!(
                    got[7..107] == data(thread, round),
                    "block {block} lost its data"
                );
                assert!(got[107..].iter().all(|&x| x == 0), "block {block}");
            }
        }
        let first = read(&s, 0, FIRST as usize * BLOCK);
        let last = (rmw_rounds - 1) as u8 | 1;
        assert_eq!(first[BLOCK + 200..BLOCK + 203], [last; 3]);
        let mut zeros = first.clone();
        zeros[BLOCK + 200..BLOCK + 203].fill(0);
        assert!(zeros.iter().all(|&x| x == 0));
    }

    /// `plain`, the blocks from `first` on, encrypted one block after the other.
    fn serially_encrypted(s: &EncryptedStorage<Mem>, first: u64, plain: &[u8]) -> Vec<u8> {
        let mut out = plain.to_vec();
        for (i, b) in out.as_chunks_mut::<BLOCK>().0.iter_mut().enumerate() {
            s.encrypt(first + i as u64, b).unwrap();
        }
        out
    }

    #[test]
    fn parallel_and_serial_crypto_agree() {
        let (s, _) = empty();
        // From this many blocks on a run is split (if there is more than one CPU).
        let split = 2 * PARALLEL_MIN / BLOCK;
        let odd = MAX_THREADS * PARALLEL_MIN / BLOCK * 2 + 3;
        for (first, blocks) in [
            (0, 1),
            (0, split - 1),
            (0, split),
            (0, split + 1),
            (7, split),
            (1000, odd),
        ] {
            let plain = pattern(blocks * BLOCK, first as u8);
            let serial = serially_encrypted(&s, first, &plain);
            let mut parallel = plain.clone();
            s.crypt_run(first, &mut parallel, true).unwrap();
            assert!(serial == parallel, "encrypt {first} +{blocks}");
            s.crypt_run(first, &mut parallel, false).unwrap();
            assert!(parallel == plain, "decrypt {first} +{blocks}");
        }
    }

    #[test]
    fn every_split_gives_the_serial_bytes_also_without_threads() {
        let (s, _) = empty();
        // Which parts get a thread: all, none, every other one.
        let spawns: [fn(usize) -> bool; 3] = [|_| true, |_| false, |i| i % 2 == 1];
        for threads in [2, 3, 4] {
            // Parts of unequal length, and fewer blocks than threads.
            for blocks in [1, 10, 513, 1025] {
                for (which, may_spawn) in spawns.iter().enumerate() {
                    let case = format!("{threads} threads, {blocks} blocks, spawns {which}");
                    let plain = pattern(blocks * BLOCK, threads as u8);
                    let serial = serially_encrypted(&s, 5, &plain);
                    let mut split = plain.clone();
                    s.crypt_run_with(5, &mut split, true, threads, may_spawn)
                        .unwrap();
                    assert!(serial == split, "encrypt: {case}");
                    s.crypt_run_with(5, &mut split, false, threads, may_spawn)
                        .unwrap();
                    assert!(split == plain, "decrypt: {case}");
                }
            }
        }
    }

    #[test]
    fn a_stored_write_succeeds_even_if_tidying_up_fails() {
        let (s, mem) = empty();
        mem.len_fails_after_write.store(true, Ordering::Relaxed);
        s.write_all_at(&[7; BLOCK], 0).unwrap();
        mem.len_fails_after_write.store(false, Ordering::Relaxed);
        assert_eq!(s.len().unwrap(), B);
        assert_eq!(read(&s, 0, BLOCK), [7; BLOCK]);
    }

    #[test]
    fn blocks_beyond_32_bits_are_refused() {
        let (s, mem) = empty();
        let limit = (1u64 << 32) * 512;
        for (off, len) in [(limit, 1), (limit - 1, 2), (u64::MAX, 1)] {
            let e = s.write_all_at(&vec![1; len], off).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidInput, "{off} +{len}");
        }
        let e = s.set_len(limit + 1).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
        let e = s.read_exact_at(&mut [0], u64::MAX).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(mem.bytes().len(), OFFSET, "nothing written");
        assert!(s.iv(u32::MAX as u64).is_ok());
        assert_eq!(
            s.iv(1 << 32).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[test]
    fn reads_past_the_end_and_odd_outer_lengths_are_errors() {
        let (s, mem) = with_payload(1024);
        assert_eq!(
            s.read_exact_at(&mut [0; 2], 1023).unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
        s.read_exact_at(&mut [], 5000).unwrap();
        s.write_all_at(&[], 5000).unwrap();
        assert_eq!(s.len().unwrap(), 1024);
        // Changed under it to a length that is not whole blocks.
        mem.data.lock().unwrap().truncate(OFFSET + 1000);
        assert_eq!(s.len().unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert_eq!(s.into_inner().bytes().len(), OFFSET + 1000);
    }

    #[test]
    fn large_unaligned_writes_cross_segments() {
        let (s, _) = empty();
        let data = pattern(3 * SEGMENT + 777, 9);
        s.write_all_at(&data, 300).unwrap();
        assert_eq!(s.len().unwrap(), round(300 + data.len() as u64) as u64);
        assert_eq!(read(&s, 300, data.len()), data);
        assert_eq!(read(&s, 0, 300), vec![0; 300]);
        let over = pattern(SEGMENT + 3, 4);
        s.write_all_at(&over, 511).unwrap();
        let mut model = vec![0; 300];
        model.extend_from_slice(&data);
        model[511..511 + over.len()].copy_from_slice(&over);
        assert!(read(&s, 0, model.len()) == model);
    }

    #[test]
    fn growing_set_len_writes_nothing_until_sync() {
        let (s, mem) = empty();
        s.set_len(1 << 20).unwrap();
        assert_eq!(s.len().unwrap(), 1 << 20);
        assert_eq!(mem.bytes().len(), OFFSET);
        assert_eq!(read(&s, 4096, 8192), vec![0; 8192]);
        s.sync_data().unwrap();
        assert_eq!(mem.bytes().len(), OFFSET + (1 << 20));
        // The same bytes as zeros written explicitly.
        let (eager, eager_mem) = empty();
        eager.write_all_at(&vec![0; 1 << 20], 0).unwrap();
        assert!(mem.bytes() == eager_mem.bytes());
        assert_eq!(read(&reopen(&mem), 0, 1 << 20), vec![0; 1 << 20]);
    }

    #[test]
    fn new_space_is_encrypted_once() {
        let (s, mem) = empty();
        s.set_len(1 << 20).unwrap();
        s.write_all_at(&pattern(1 << 20, 3), 0).unwrap();
        s.sync_data().unwrap();
        assert_eq!(mem.written(), 1 << 20);
    }

    #[test]
    fn write_after_a_gap_in_the_lazy_range() {
        let (s, mem) = empty();
        s.set_len(1 << 20).unwrap();
        s.write_all_at(b"xyz", 512 * 1024 + 7).unwrap();
        let mut model = vec![0; 1 << 20];
        model[512 * 1024 + 7..512 * 1024 + 10].copy_from_slice(b"xyz");
        assert!(read(&s, 0, 1 << 20) == model);
        s.sync_data().unwrap();
        assert!(read(&reopen(&mem), 0, 1 << 20) == model);
    }

    #[test]
    fn shrinking_inside_the_lazy_range() {
        let (s, mem) = empty();
        s.set_len(1 << 20).unwrap();
        s.write_all_at(&[0xAB; 4096], 0).unwrap();
        s.set_len(8192).unwrap();
        assert_eq!(s.len().unwrap(), 8192);
        assert_eq!(read(&s, 4096, 4096), vec![0; 4096]);
        s.punch_hole(4096, 1 << 20).unwrap();
        assert_eq!(mem.bytes().len(), OFFSET + 4096);
        s.sync_data().unwrap();
        assert_eq!(mem.bytes().len(), OFFSET + 8192);
        assert_eq!(read(&reopen(&mem), 0, 4096), vec![0xAB; 4096]);
    }

    #[test]
    fn a_drop_without_sync_leaves_the_file_as_before_the_growth() {
        let (s, mem) = with_payload(0);
        s.write_all_at(&[1; 1024], 0).unwrap();
        s.set_len(1 << 20).unwrap();
        drop(s);
        assert_eq!(mem.bytes().len(), OFFSET + 1024);
        assert_eq!(reopen(&mem).len().unwrap(), 1024);
    }

    #[test]
    fn sync_failure_is_reported() {
        let (s, mem) = empty();
        s.set_len(1 << 20).unwrap();
        mem.full_at.store((OFFSET + 4096) as u64, Ordering::Relaxed);
        let e = s.sync_data().unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::StorageFull);
        mem.full_at.store(0, Ordering::Relaxed);
        let again = reopen(&mem);
        let len = again.len().unwrap();
        assert_eq!(len % B, 0);
        assert!(read(&again, 0, len as usize).iter().all(|&x| x == 0));
    }
}
