//! Files imported while the vault is locked, encrypted to its X-Wing public key (PROTOCOL.md, "Sealed inbox").

use crate::content::Content;
use crate::keys::LABEL;
use crate::{random, Error, Result};
use chacha20poly1305::{aead::AeadInPlace, Key, KeyInit, Tag, XChaCha20Poly1305, XNonce};
use hkdf::Hkdf;
use serde::{Deserialize, Serialize};
use sha2::Sha512;
use std::fs::File;
use std::io::{Read, Write};
use std::os::unix::fs::FileExt;
use x_wing::{
    kem::{Decapsulate, Decapsulator, Encapsulate, KeyExport, TryKeyInit},
    Ciphertext, DecapsulationKey, EncapsulationKey, CIPHERTEXT_SIZE,
};
use zeroize::Zeroizing;

const MAGIC: &[u8; 4] = b"CRS1";

/// Where a sealed file goes once the vault is unlocked.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Meta {
    /// Path inside the library, with `/` separators.
    pub path: String,
}

pub(crate) fn public_key(seed: &[u8; 32]) -> Vec<u8> {
    DecapsulationKey::from(*seed).encapsulation_key().to_bytes().to_vec()
}

fn file_key(ciphertext: &[u8], shared: &[u8]) -> Zeroizing<[u8; 32]> {
    let mut key = Zeroizing::new([0u8; 32]);
    Hkdf::<Sha512>::new(Some(ciphertext), shared)
        .expand(&[LABEL, b" inbox"].concat(), key.as_mut())
        .expect("valid length");
    key
}

/// Encrypts `source` to the vault's public key into `dest`. Needs no secret.
pub fn seal(public: &[u8], meta: &Meta, source: &mut impl Read, dest: &File) -> Result<()> {
    let key = EncapsulationKey::new_from_slice(public).map_err(|_| Error::Tampered("public key"))?;
    let (ciphertext, shared) = key.encapsulate();
    let file_key = file_key(ciphertext.as_slice(), shared.as_slice());
    let nonce: [u8; 24] = random();
    let mut meta_bytes = serde_json::to_vec(meta).expect("meta serialises");
    let tag = XChaCha20Poly1305::new(Key::from_slice(file_key.as_ref()))
        .encrypt_in_place_detached(XNonce::from_slice(&nonce), b"meta", &mut meta_bytes)
        .expect("meta encrypts");
    let mut head = Vec::new();
    head.extend_from_slice(MAGIC);
    head.extend_from_slice(ciphertext.as_slice());
    head.extend_from_slice(&nonce);
    head.extend_from_slice(&((meta_bytes.len() + 16) as u32).to_be_bytes());
    head.extend_from_slice(&meta_bytes);
    head.extend_from_slice(&tag);
    (&*dest).write_all(&head)?;
    let content = Content::new(&file_key, dest, head.len() as u64);
    let mut buffer = Zeroizing::new(vec![0u8; 1 << 20]);
    let mut offset = 0u64;
    loop {
        let n = source.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        content.write(offset, &buffer[..n])?;
        offset += n as u64;
    }
    dest.sync_all()?;
    Ok(())
}

/// An opened sealed file.
pub struct Sealed {
    pub meta: Meta,
    file: File,
    key: Zeroizing<[u8; 32]>,
    base: u64,
}

impl Sealed {
    pub fn open(seed: &[u8; 32], file: File) -> Result<Sealed> {
        let mut head = vec![0u8; 4 + CIPHERTEXT_SIZE + 24 + 4];
        file.read_exact_at(&mut head, 0).map_err(|_| Error::Tampered("sealed file"))?;
        if &head[..4] != MAGIC {
            return Err(Error::Tampered("sealed file"));
        }
        let ciphertext = Ciphertext::try_from(&head[4..4 + CIPHERTEXT_SIZE]).map_err(|_| Error::Tampered("sealed file"))?;
        let shared = DecapsulationKey::from(*seed).decapsulate(&ciphertext);
        let key = file_key(ciphertext.as_slice(), shared.as_slice());
        let nonce = &head[4 + CIPHERTEXT_SIZE..4 + CIPHERTEXT_SIZE + 24];
        let len = u32::from_be_bytes(head[head.len() - 4..].try_into().expect("4 bytes")) as usize;
        if !(16..=64 * 1024).contains(&len) {
            return Err(Error::Tampered("sealed file"));
        }
        let mut meta = vec![0u8; len];
        file.read_exact_at(&mut meta, head.len() as u64).map_err(|_| Error::Tampered("sealed file"))?;
        let tag = meta.split_off(len - 16);
        XChaCha20Poly1305::new(Key::from_slice(key.as_ref()))
            .decrypt_in_place_detached(XNonce::from_slice(nonce), b"meta", &mut meta, Tag::from_slice(&tag))
            .map_err(|_| Error::WrongKey)?;
        let meta: Meta = serde_json::from_slice(&meta).map_err(|_| Error::Tampered("sealed file"))?;
        Ok(Sealed { meta, file, key, base: (head.len() + len) as u64 })
    }

    pub fn content(&self) -> Content<'_> {
        Content::new(&self.key, &self.file, self.base)
    }

    /// Copies the plaintext into `dest`.
    pub fn copy_to(&self, dest: &mut impl Write) -> Result<u64> {
        let content = self.content();
        let mut offset = 0u64;
        loop {
            let chunk = Zeroizing::new(content.read(offset, 1 << 20)?);
            if chunk.is_empty() {
                return Ok(offset);
            }
            dest.write_all(&chunk)?;
            offset += chunk.len() as u64;
        }
    }
}
