//! The master words, the key slots and the keys derived from the volume key (see PROTOCOL.md, "Keys").

use crate::{random, Error, Result};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use chacha20poly1305::{aead::AeadInPlace, KeyInit, XChaCha20Poly1305, XNonce};
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha512;
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

pub(crate) const LABEL: &[u8] = b"cleanroom-vault-1";
pub const FORMAT: u32 = 1;

/// Argon2id cost of a passphrase slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cost {
    pub memory_kib: u32,
    pub passes: u32,
    pub lanes: u32,
}

impl Cost {
    /// 256 MiB, 3 passes, 4 lanes: about a second per guess on a desktop.
    pub const STRONG: Cost = Cost { memory_kib: 256 * 1024, passes: 3, lanes: 4 };
    /// For tests only.
    pub const TEST: Cost = Cost { memory_kib: 64, passes: 1, lanes: 1 };
}

/// 24 English words, generated from 256 bits of entropy.
pub struct Words(Zeroizing<String>);

impl Words {
    pub(crate) fn from_entropy(entropy: &[u8; 32]) -> Words {
        let mnemonic = bip39::Mnemonic::from_entropy(entropy).expect("32 bytes is a valid BIP-39 entropy");
        Words(Zeroizing::new(mnemonic.words().collect::<Vec<_>>().join(" ")))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The 32 bytes of entropy behind the words; refuses a wrong word count, an unknown word or a bad checksum.
    pub fn entropy(text: &str) -> Result<Zeroizing<[u8; 32]>> {
        let normalised = Zeroizing::new(text.split_whitespace().map(str::to_lowercase).collect::<Vec<_>>().join(" "));
        if normalised.split(' ').count() != 24 {
            return Err(Error::Words("the master key is 24 words".into()));
        }
        let mnemonic = bip39::Mnemonic::parse_in_normalized(bip39::Language::English, &normalised)
            .map_err(|e| Error::Words(e.to_string()))?;
        let (array, len) = mnemonic.to_entropy_array();
        let mut out = Zeroizing::new([0u8; 32]);
        if len != 32 {
            return Err(Error::Words("the master key is 24 words".into()));
        }
        out.copy_from_slice(&array[..32]);
        Ok(out)
    }
}

/// Keys derived from the volume key. Kept in one `mlock`ed allocation by [`crate::Vault`].
#[derive(Zeroize, ZeroizeOnDrop)]
pub struct Secrets {
    pub(crate) volume: [u8; 32],
    pub(crate) content: [u8; 32],
    pub(crate) names: [u8; 64],
    pub(crate) header: [u8; 64],
    pub(crate) kem_seed: [u8; 32],
    /// Encrypts and authenticates the manifest (PROTOCOL.md, "Manifest").
    pub(crate) manifest: [u8; 32],
}

impl Secrets {
    pub(crate) fn derive(volume_id: &[u8; 16], volume: &[u8; 32]) -> Box<Secrets> {
        let hk = Hkdf::<Sha512>::new(Some(volume_id), volume);
        let mut s = Box::new(Secrets {
            volume: *volume,
            content: [0; 32],
            names: [0; 64],
            header: [0; 64],
            kem_seed: [0; 32],
            manifest: [0; 32],
        });
        hk.expand(b"content", &mut s.content).expect("valid length");
        hk.expand(b"names", &mut s.names).expect("valid length");
        hk.expand(b"header mac", &mut s.header).expect("valid length");
        hk.expand(b"x-wing seed", &mut s.kem_seed).expect("valid length");
        hk.expand(b"manifest", &mut s.manifest).expect("valid length");
        s
    }

    pub(crate) fn kem_public(&self) -> Vec<u8> {
        crate::inbox::public_key(&self.kem_seed)
    }
}

/// One way to unwrap the volume key.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Slot {
    Recovery {
        nonce: String,
        wrapped: String,
    },
    Passphrase {
        salt: String,
        #[serde(flatten)]
        cost: Cost,
        nonce: String,
        wrapped: String,
    },
}

impl Slot {
    pub(crate) fn kind(&self) -> &'static str {
        match self {
            Slot::Recovery { .. } => "recovery",
            Slot::Passphrase { .. } => "passphrase",
        }
    }
}

/// `vault.cleanroom`
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Header {
    pub format: u32,
    pub volume_id: String,
    pub kem_public: String,
    pub slots: Vec<Slot>,
    #[serde(default)]
    pub mac: String,
}

impl Header {
    pub(crate) fn id(&self) -> Result<[u8; 16]> {
        decode_array(&self.volume_id)
    }

    fn mac(&self, key: &[u8; 64]) -> Hmac<Sha512> {
        let mut bare = self.clone();
        bare.mac = String::new();
        let mut mac = <Hmac<Sha512> as Mac>::new_from_slice(key).expect("any key length");
        mac.update(&serde_json::to_vec(&bare).expect("a header serialises"));
        mac
    }

    pub(crate) fn seal(&mut self, secrets: &Secrets) {
        self.mac = B64.encode(self.mac(&secrets.header).finalize().into_bytes());
    }

    /// Checks the MAC and that the public key is the vault's own.
    pub(crate) fn verify(&self, secrets: &Secrets) -> Result<()> {
        let given = B64.decode(&self.mac).map_err(|_| Error::Tampered("header MAC"))?;
        self.mac(&secrets.header).verify_slice(&given).map_err(|_| Error::Tampered("header MAC"))?;
        if B64.decode(&self.kem_public).ok().as_deref() != Some(secrets.kem_public().as_slice()) {
            return Err(Error::Tampered("public key"));
        }
        Ok(())
    }

    /// Tries every slot of this kind with the key-encryption key that `kek` derives for it.
    pub(crate) fn unwrap(&self, kind: &str, kek: impl Fn(&Slot) -> Result<Zeroizing<[u8; 32]>>)
                         -> Result<Zeroizing<[u8; 32]>> {
        let id = self.id()?;
        for slot in self.slots.iter().filter(|s| s.kind() == kind) {
            let (nonce, wrapped) = match slot {
                Slot::Recovery { nonce, wrapped } | Slot::Passphrase { nonce, wrapped, .. } => (nonce, wrapped),
            };
            let key = kek(slot)?;
            let nonce: [u8; 24] = decode_array(nonce)?;
            let mut buffer = Zeroizing::new(B64.decode(wrapped).map_err(|_| Error::Tampered("slot"))?);
            if buffer.len() != 48 {
                return Err(Error::Tampered("slot"));
            }
            let tag = buffer.split_off(32);
            let cipher = XChaCha20Poly1305::new((&*key).into());
            if cipher
                .decrypt_in_place_detached(XNonce::from_slice(&nonce), &slot_ad(&id, kind), &mut buffer, tag.as_slice().into())
                .is_ok()
            {
                let mut volume = Zeroizing::new([0u8; 32]);
                volume.copy_from_slice(&buffer);
                return Ok(volume);
            }
        }
        Err(Error::WrongKey)
    }
}

fn slot_ad(id: &[u8; 16], kind: &str) -> Vec<u8> {
    [LABEL, b" slot", id.as_slice(), kind.as_bytes()].concat()
}

fn wrap(kek: &[u8; 32], id: &[u8; 16], kind: &str, volume: &[u8; 32]) -> (String, String) {
    let nonce: [u8; 24] = random();
    let mut buffer = Zeroizing::new(volume.to_vec());
    let tag = XChaCha20Poly1305::new(kek.into())
        .encrypt_in_place_detached(XNonce::from_slice(&nonce), &slot_ad(id, kind), &mut buffer)
        .expect("32 bytes always encrypt");
    let mut out = buffer.to_vec();
    out.extend_from_slice(&tag);
    let wrapped = B64.encode(&out);
    out.zeroize();
    (B64.encode(nonce), wrapped)
}

pub(crate) fn recovery_kek(id: &[u8; 16], entropy: &[u8; 32]) -> Zeroizing<[u8; 32]> {
    let salt = [LABEL, id.as_slice()].concat();
    let mut out = Zeroizing::new([0u8; 32]);
    Hkdf::<Sha512>::new(Some(&salt), entropy).expand(b"recovery slot", out.as_mut()).expect("valid length");
    out
}

pub(crate) fn passphrase_kek(passphrase: &str, salt: &[u8], cost: Cost) -> Result<Zeroizing<[u8; 32]>> {
    let params = argon2::Params::new(cost.memory_kib, cost.passes, cost.lanes, Some(32))
        .map_err(|_| Error::Tampered("passphrase slot"))?;
    let mut stretched = Zeroizing::new([0u8; 32]);
    argon2::Argon2::new(argon2::Algorithm::Argon2id, argon2::Version::V0x13, params)
        .hash_password_into(passphrase.as_bytes(), salt, stretched.as_mut())
        .map_err(|_| Error::Tampered("passphrase slot"))?;
    let mut out = Zeroizing::new([0u8; 32]);
    Hkdf::<Sha512>::new(Some(LABEL), stretched.as_ref()).expand(b"passphrase slot", out.as_mut()).expect("valid length");
    Ok(out)
}

pub(crate) fn recovery_slot(id: &[u8; 16], entropy: &[u8; 32], volume: &[u8; 32]) -> Slot {
    let (nonce, wrapped) = wrap(&recovery_kek(id, entropy), id, "recovery", volume);
    Slot::Recovery { nonce, wrapped }
}

pub(crate) fn passphrase_slot(id: &[u8; 16], passphrase: &str, cost: Cost, volume: &[u8; 32]) -> Result<Slot> {
    let salt: [u8; 32] = random();
    let kek = passphrase_kek(passphrase, &salt, cost)?;
    let (nonce, wrapped) = wrap(&kek, id, "passphrase", volume);
    Ok(Slot::Passphrase { salt: B64.encode(salt), cost, nonce, wrapped })
}

pub(crate) fn decode_array<const N: usize>(text: &str) -> Result<[u8; N]> {
    B64.decode(text).ok().and_then(|v| v.try_into().ok()).ok_or(Error::Tampered("header"))
}

pub(crate) fn decode(text: &str) -> Result<Vec<u8>> {
    B64.decode(text).map_err(|_| Error::Tampered("header"))
}

pub(crate) fn encode(bytes: &[u8]) -> String {
    B64.encode(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_round_trip_and_checksum() {
        let entropy: [u8; 32] = random();
        let words = Words::from_entropy(&entropy);
        assert_eq!(words.as_str().split(' ').count(), 24);
        assert_eq!(*Words::entropy(words.as_str()).unwrap(), entropy);
        // Case and spacing do not matter.
        let messy = format!("  {}\n", words.as_str().to_uppercase().replace(' ', "   "));
        assert_eq!(*Words::entropy(&messy).unwrap(), entropy);
        // One word swapped for another valid word: the checksum catches it (it misses 1 time in 256, so try a few).
        let list: Vec<&str> = words.as_str().split(' ').collect();
        let caught = ["abandon", "zoo", "ability", "zone"].iter().filter(|w| **w != list[3]).any(|w| {
            let mut changed = list.clone();
            changed[3] = w;
            Words::entropy(&changed.join(" ")).is_err()
        });
        assert!(caught);
        assert!(Words::entropy("abandon abandon").is_err(), "too short");
        assert!(Words::entropy(&list[..23].join(" ")).is_err(), "23 words");
        assert!(Words::entropy(&format!("{} notaword", list[..23].join(" "))).is_err());
    }

    #[test]
    fn bip39_reference_vector() {
        // Trezor's BIP-39 test vectors (24 words).
        let zero = Words::from_entropy(&[0; 32]);
        assert_eq!(zero.as_str(), format!("{} art", ["abandon"; 23].join(" ")));
        let sevens = Words::from_entropy(&[0x7f; 32]);
        assert_eq!(sevens.as_str(), "legal winner thank year wave sausage worth useful legal winner thank year wave \
                                      sausage worth useful legal winner thank year wave sausage worth title");
        let ff = Words::from_entropy(&[0xff; 32]);
        assert_eq!(ff.as_str(), format!("{} vote", ["zoo"; 23].join(" ")));
    }

    #[test]
    fn derivation_is_frozen() {
        // A change here would make every existing vault unreadable.
        let id = [7u8; 16];
        let secrets = Secrets::derive(&id, &[9u8; 32]);
        let hex = |b: &[u8]| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
        let recovery = recovery_kek(&id, &[3u8; 32]);
        let passphrase = passphrase_kek("correct horse", &[5u8; 16], Cost::TEST).unwrap();
        let frozen = [hex(&secrets.content), hex(&secrets.names), hex(&secrets.header), hex(&secrets.kem_seed),
                      hex(recovery.as_ref()), hex(passphrase.as_ref()), hex(&secrets.kem_public()[..32])];
        let expected = include_str!("../tests/derivation.txt").lines().collect::<Vec<_>>();
        assert_eq!(frozen.iter().map(String::as_str).collect::<Vec<_>>(), expected, "{frozen:#?}");
    }
}
