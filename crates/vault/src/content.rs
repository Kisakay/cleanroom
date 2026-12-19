//! File content in independent 4 KiB blocks (PROTOCOL.md, "File content").

use crate::{random, Error, Result};
use chacha20poly1305::{aead::AeadInPlace, Key, KeyInit, Tag, XChaCha20Poly1305, XNonce};
use std::fs::File;
use std::os::unix::fs::FileExt;
use zeroize::Zeroize;

/// Plaintext bytes per block.
pub const BLOCK: u64 = 4096;
/// Nonce and tag added to each block.
pub const OVERHEAD: u64 = 40;
const SLOT: u64 = BLOCK + OVERHEAD;
const MAGIC: &[u8; 4] = b"CRV1";
/// Magic and file id, before the first block.
pub const HEAD: u64 = 20;
/// Gaps (a write past the end, a truncate that grows) are filled with encrypted zeros this many bytes at a time.
const FILL: u64 = 1 << 20;

static DECRYPTED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// How many blocks this process has decrypted, to check that a read only decrypts the blocks it needs.
pub fn blocks_decrypted() -> u64 {
    DECRYPTED.load(std::sync::atomic::Ordering::Relaxed)
}

/// Plaintext size of a file whose ciphertext is `len` bytes.
pub fn plain_size(len: u64) -> Result<u64> {
    if len == 0 {
        return Ok(0);
    }
    if len < HEAD {
        return Err(Error::Tampered("file content"));
    }
    let body = len - HEAD;
    match (body / SLOT, body % SLOT) {
        (full, 0) => Ok(full * BLOCK),
        (_, rest) if rest <= OVERHEAD => Err(Error::Tampered("file content")),
        (full, rest) => Ok(full * BLOCK + rest - OVERHEAD),
    }
}

/// Ciphertext size of a file of `plain` bytes.
pub fn cipher_size(plain: u64) -> u64 {
    match plain {
        0 => 0,
        _ => HEAD + plain / BLOCK * SLOT + if !plain.is_multiple_of(BLOCK) { plain % BLOCK + OVERHEAD } else { 0 },
    }
}

/// The nonce of a block: it changes on every write, so a file's list of nonces names its exact version (see
/// `manifest`).
pub type Nonce = [u8; 24];

/// Blocks a write or a truncate sealed: (index, nonce).
pub type Sealed = Vec<(u64, Nonce)>;

/// Reads and writes the plaintext of one encrypted file, starting `base` bytes into it. Callers serialise writes
/// to the same file.
pub struct Content<'a> {
    cipher: XChaCha20Poly1305,
    file: &'a File,
    base: u64,
}

impl<'a> Content<'a> {
    pub fn new(key: &[u8; 32], file: &'a File, base: u64) -> Content<'a> {
        Content { cipher: XChaCha20Poly1305::new(Key::from_slice(key)), file, base }
    }

    /// Plaintext size.
    pub fn len(&self) -> Result<u64> {
        plain_size(self.file.metadata()?.len().saturating_sub(self.base))
    }

    pub fn is_empty(&self) -> Result<bool> {
        Ok(self.len()? == 0)
    }

    /// The file's random id (from its header).
    pub fn id(&self) -> Result<[u8; 16]> {
        let mut head = [0u8; HEAD as usize];
        self.file.read_exact_at(&mut head, self.base)?;
        if &head[..4] != MAGIC {
            return Err(Error::Tampered("file header"));
        }
        Ok(head[4..].try_into().expect("16 bytes"))
    }

    fn id_or_new(&self, size: u64) -> Result<[u8; 16]> {
        if size > 0 {
            return self.id();
        }
        let id: [u8; 16] = random();
        self.file.write_all_at(&[MAGIC.as_slice(), &id].concat(), self.base)?;
        Ok(id)
    }

    fn at(&self, index: u64) -> u64 {
        self.base + HEAD + index * SLOT
    }

    fn ad(id: &[u8; 16], index: u64) -> [u8; 24] {
        let mut ad = [0u8; 24];
        ad[..16].copy_from_slice(id);
        ad[16..].copy_from_slice(&index.to_be_bytes());
        ad
    }

    fn open(&self, id: &[u8; 16], index: u64, sealed: &mut [u8], out: &mut Vec<u8>, expected: Option<&[Nonce]>)
            -> Result<()> {
        if sealed.len() as u64 <= OVERHEAD {
            return Err(Error::Tampered("file content"));
        }
        let (nonce, rest) = sealed.split_at_mut(24);
        // A block of a tracked file must be the version last written: an older one, valid on its own, is a rollback.
        if let Some(expected) = expected {
            if expected.get(index as usize).is_none_or(|e| e.as_slice() != &nonce[..]) {
                return Err(Error::Tampered("file content (an older version of a block)"));
            }
        }
        let (body, tag) = rest.split_at_mut(rest.len() - 16);
        self.cipher
            .decrypt_in_place_detached(XNonce::from_slice(nonce), &Self::ad(id, index), body, Tag::from_slice(tag))
            .map_err(|_| Error::Tampered("file content"))?;
        out.extend_from_slice(body);
        body.zeroize();
        DECRYPTED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    }

    fn seal(&self, id: &[u8; 16], index: u64, plain: &[u8], out: &mut Vec<u8>, sealed: &mut Sealed) {
        let nonce: [u8; 24] = random();
        sealed.push((index, nonce));
        out.extend_from_slice(&nonce);
        let start = out.len();
        out.extend_from_slice(plain);
        let tag = self
            .cipher
            .encrypt_in_place_detached(XNonce::from_slice(&nonce), &Self::ad(id, index), &mut out[start..])
            .expect("a block always encrypts");
        out.extend_from_slice(&tag);
    }

    /// Decrypts blocks `first..=last` of a file of `size` plaintext bytes.
    fn blocks(&self, id: &[u8; 16], first: u64, last: u64, size: u64, expected: Option<&[Nonce]>) -> Result<Vec<u8>> {
        let end = self.at(last + 1).min(self.base + cipher_size(size));
        let mut sealed = vec![0u8; (end - self.at(first)) as usize];
        self.file.read_exact_at(&mut sealed, self.at(first))?;
        let mut plain = Vec::with_capacity(sealed.len());
        for (i, block) in sealed.chunks_mut(SLOT as usize).enumerate() {
            self.open(id, first + i as u64, block, &mut plain, expected)?;
        }
        Ok(plain)
    }

    /// The nonce of every block, in order, read 256 blocks at a time.
    pub fn nonces(&self) -> Result<Vec<Nonce>> {
        let size = self.len()?;
        let count = size.div_ceil(BLOCK);
        let mut out = Vec::with_capacity(count as usize);
        let mut chunk = vec![0u8; (256 * SLOT) as usize];
        let mut index = 0;
        while index < count {
            let end = self.at((index + 256).min(count)).min(self.base + cipher_size(size));
            let part = &mut chunk[..(end - self.at(index)) as usize];
            self.file.read_exact_at(part, self.at(index))?;
            for slot in part.chunks(SLOT as usize) {
                out.push(slot[..24].try_into().expect("24 bytes"));
            }
            index += 256;
        }
        Ok(out)
    }

    /// Up to `len` plaintext bytes from `offset`; fewer at the end of the file.
    pub fn read(&self, offset: u64, len: usize) -> Result<Vec<u8>> {
        self.read_expecting(offset, len, None)
    }

    /// Like [`read`](Self::read), and each block read must carry the nonce at its index in `expected`.
    pub fn read_expecting(&self, offset: u64, len: usize, expected: Option<&[Nonce]>) -> Result<Vec<u8>> {
        let size = self.len()?;
        if offset >= size || len == 0 {
            return Ok(Vec::new());
        }
        let end = (offset + len as u64).min(size);
        let first = offset / BLOCK;
        let mut plain = self.blocks(&self.id()?, first, (end - 1) / BLOCK, size, expected)?;
        let start = (offset - first * BLOCK) as usize;
        let out = plain[start..start + (end - offset) as usize].to_vec();
        plain.zeroize();
        Ok(out)
    }

    /// Writes `data` at `offset`, filling any gap after the current end with zeros. Returns the blocks sealed.
    pub fn write(&self, offset: u64, data: &[u8]) -> Result<Sealed> {
        let mut sealed = Sealed::new();
        if data.is_empty() {
            return Ok(sealed);
        }
        let size = self.len()?;
        let id = self.id_or_new(size)?;
        let size = self.fill(&id, size, offset, &mut sealed)?;
        self.write_within(&id, offset, data, size, &mut sealed)?;
        Ok(sealed)
    }

    /// Grows a file of `size` bytes to `target` with zeros.
    fn fill(&self, id: &[u8; 16], mut size: u64, target: u64, sealed: &mut Sealed) -> Result<u64> {
        while size < target {
            let n = (target - size).min(FILL);
            self.write_within(id, size, &vec![0; n as usize], size, sealed)?;
            size += n;
        }
        Ok(size)
    }

    /// A write starting at or before the end (`offset <= size`).
    fn write_within(&self, id: &[u8; 16], offset: u64, data: &[u8], size: u64, nonces: &mut Sealed) -> Result<()> {
        let end = offset + data.len() as u64;
        let (first, last) = (offset / BLOCK, (end - 1) / BLOCK);
        let base = first * BLOCK;
        // The touched blocks span the write and whatever already exists in them.
        let existing_end = size.min((last + 1) * BLOCK);
        let mut plain = vec![0u8; (end.max(existing_end) - base) as usize];
        // Only the edge blocks the write covers partly are decrypted, to keep the bytes around it: on a network
        // share every read is a round trip, and a write of whole blocks (the kernel's page cache writes pages)
        // needs none.
        let mut keep = |index: u64| -> Result<()> {
            let mut block = self.blocks(id, index, index, size, None)?;
            let at = ((index - first) * BLOCK) as usize;
            plain[at..at + block.len()].copy_from_slice(&block);
            block.zeroize();
            Ok(())
        };
        let head_partial = !offset.is_multiple_of(BLOCK) && base < size;
        if head_partial {
            keep(first)?;
        }
        let tail_partial = !end.is_multiple_of(BLOCK) && end < existing_end;
        if tail_partial && !(head_partial && last == first) {
            keep(last)?;
        }
        let start = (offset - base) as usize;
        plain[start..start + data.len()].copy_from_slice(data);
        let mut sealed = Vec::with_capacity(plain.len() + plain.len().div_ceil(BLOCK as usize) * OVERHEAD as usize);
        for (i, block) in plain.chunks(BLOCK as usize).enumerate() {
            self.seal(id, first + i as u64, block, &mut sealed, nonces);
        }
        plain.zeroize();
        self.file.write_all_at(&sealed, self.at(first))?;
        Ok(())
    }

    /// Cuts or extends (with zeros) the plaintext to `target` bytes. Returns the blocks sealed.
    pub fn truncate(&self, target: u64) -> Result<Sealed> {
        let mut nonces = Sealed::new();
        let size = self.len()?;
        if target == size {
            return Ok(nonces);
        }
        if target > size {
            let id = self.id_or_new(size)?;
            self.fill(&id, size, target, &mut nonces)?;
            return Ok(nonces);
        }
        if !target.is_multiple_of(BLOCK) {
            // The new last block is rewritten shorter.
            let id = self.id()?;
            let index = target / BLOCK;
            let mut plain = self.blocks(&id, index, index, size, None)?;
            let mut sealed = Vec::new();
            self.seal(&id, index, &plain[..(target % BLOCK) as usize], &mut sealed, &mut nonces);
            plain.zeroize();
            self.file.write_all_at(&sealed, self.at(index))?;
        }
        self.file.set_len(self.base + cipher_size(target))?;
        Ok(nonces)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_round_trip() {
        for plain in [0, 1, 40, 41, 4095, 4096, 4097, 8192, 8193, 1 << 30] {
            assert_eq!(plain_size(cipher_size(plain)).unwrap(), plain, "{plain}");
        }
        for bad in [1, 19, 21, 60, 20 + 4136 + 40] {
            assert!(plain_size(bad).is_err(), "{bad}");
        }
    }
}
