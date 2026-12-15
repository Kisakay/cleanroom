//! File names (PROTOCOL.md, "Names").

use crate::{Error, Result};
use aes_siv::{aead::generic_array::GenericArray, siv::Aes256Siv, KeyInit};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64URL, Engine};
use sha2::{Digest, Sha256};

/// The file holding a directory's name IV.
pub const DIRIV: &str = ".cleanroom.diriv";
/// Prefix of the entries whose encrypted name is too long for the file system.
pub const LONG: &str = "cr.long.";
/// Suffix of the file holding such an entry's full encrypted name.
pub const LONG_NAME: &str = ".name";
const PAD: usize = 32;
const MAX: usize = 255;

pub fn encrypt(key: &[u8; 64], diriv: &[u8; 16], name: &str) -> String {
    let mut padded = name.as_bytes().to_vec();
    let pad = PAD - padded.len() % PAD;
    padded.resize(padded.len() + pad, pad as u8);
    let sealed = Aes256Siv::new(GenericArray::from_slice(key)).encrypt([diriv], &padded).expect("a name always encrypts");
    B64URL.encode(sealed)
}

pub fn decrypt(key: &[u8; 64], diriv: &[u8; 16], encoded: &str) -> Result<String> {
    let sealed = B64URL.decode(encoded).map_err(|_| Error::Tampered("file name"))?;
    let mut padded = Aes256Siv::new(GenericArray::from_slice(key))
        .decrypt([diriv], &sealed)
        .map_err(|_| Error::Tampered("file name"))?;
    let pad = *padded.last().ok_or(Error::Tampered("file name"))? as usize;
    if pad == 0 || pad > PAD || pad > padded.len() || padded[padded.len() - pad..].iter().any(|b| *b as usize != pad) {
        return Err(Error::Tampered("file name"));
    }
    padded.truncate(padded.len() - pad);
    String::from_utf8(padded).map_err(|_| Error::Tampered("file name"))
}

/// The name stored on disk for an encrypted name, and whether it needs a `.name` file next to it.
pub fn on_disk(encoded: &str) -> (String, bool) {
    if encoded.len() <= MAX {
        return (encoded.to_string(), false);
    }
    (format!("{LONG}{}", B64URL.encode(Sha256::digest(encoded.as_bytes()))), true)
}

/// Whether a stored entry is one of the vault's own files rather than an encrypted name.
pub fn is_internal(stored: &str) -> bool {
    stored == DIRIV || (stored.starts_with(LONG) && stored.ends_with(LONG_NAME))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_round_trip_hide_their_length_and_depend_on_the_directory() {
        let key = [4u8; 64];
        let (a, b) = ([1u8; 16], [2u8; 16]);
        for name in ["x", "IMG_0001.JPG", "été à Lisbonne.mp4", &"n".repeat(255)] {
            let encoded = encrypt(&key, &a, name);
            assert_eq!(decrypt(&key, &a, &encoded).unwrap(), name);
            assert!(decrypt(&key, &b, &encoded).is_err(), "bound to its directory");
            assert_ne!(encoded, encrypt(&key, &b, name));
            assert_eq!(encoded, encrypt(&key, &a, name), "deterministic, so it can be looked up");
        }
        // Names of 1 to 31 bytes all take the same room.
        let lengths: std::collections::HashSet<usize> = (1..32).map(|n| encrypt(&key, &a, &"a".repeat(n)).len()).collect();
        assert_eq!(lengths.len(), 1);
        assert!(decrypt(&[5u8; 64], &a, &encrypt(&key, &a, "x")).is_err(), "wrong key");
    }

    #[test]
    fn long_names_get_a_short_entry() {
        let encoded = encrypt(&[4u8; 64], &[1u8; 16], &"n".repeat(255));
        assert!(encoded.len() > MAX);
        let (stored, long) = on_disk(&encoded);
        assert!(long && stored.len() <= MAX && stored.starts_with(LONG));
        assert!(!is_internal(&stored) && is_internal(&format!("{stored}{LONG_NAME}")) && is_internal(DIRIV));
        assert_eq!(on_disk("short"), ("short".to_string(), false));
    }
}
