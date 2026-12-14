//! Authentication primitives shared by the Cleanroom server and its clients.
//!
//! - **Device keys** are hybrid: Ed25519 and SLH-DSA-SHA2-128s (FIPS 205). A sign-in is valid only when *both*
//!   signatures verify, so it stays secure as long as either algorithm holds: Ed25519 against today's attacks
//!   (and the `slh-dsa` crate, which has not been independently audited yet), SLH-DSA against quantum computers.
//! - **Passwords** are hashed with Argon2id (OWASP parameters: 19 MiB, 2 passes, 1 lane).
//! - **TOTP** follows RFC 6238 (HMAC-SHA1, 30 s, 6 digits), the format every authenticator app reads.
//! - **Session tokens** are 256 random bits; the server only stores their SHA-256.

use anyhow::{anyhow, bail, Context, Result};
use data_encoding::{BASE32_NOPAD, BASE64URL_NOPAD, HEXLOWER};
use ed25519_dalek::{Signer, Verifier};
use sha2::{Digest, Sha256};
use slh_dsa::Sha2_128s;

/// Domain separation of a device sign-in signature (also the SLH-DSA context string).
const LOGIN_CONTEXT: &[u8] = b"cleanroom-device-login-v1";
/// SLH-DSA-SHA2-128s security parameter n, in bytes.
const N: usize = 16;
const ED_LEN: usize = 32;
const SLH_PUBLIC_LEN: usize = 2 * N;
const SLH_SECRET_LEN: usize = 4 * N;
const ED_SIGNATURE_LEN: usize = 64;

/// Cryptographically secure random bytes from the operating system.
pub fn random_bytes<const LEN: usize>() -> [u8; LEN] {
    let mut bytes = [0u8; LEN];
    getrandom::fill(&mut bytes).expect("the operating system random generator is unavailable");
    bytes
}

// --------------------------------------------------------------------------- device keys

/// Private key of a device: kept on the device only (system keyring), never sent.
pub struct DeviceKey {
    ed25519: ed25519_dalek::SigningKey,
    slh: slh_dsa::SigningKey<Sha2_128s>,
}

/// Public key of a device, registered on the server when the device is enrolled.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DevicePublicKey {
    ed25519: ed25519_dalek::VerifyingKey,
    slh: slh_dsa::VerifyingKey<Sha2_128s>,
}

impl DeviceKey {
    pub fn generate() -> Self {
        let slh = slh_dsa::SigningKey::<Sha2_128s>::slh_keygen_internal(
            &random_bytes::<N>(), &random_bytes::<N>(), &random_bytes::<N>());
        Self { ed25519: ed25519_dalek::SigningKey::from_bytes(&random_bytes::<ED_LEN>()), slh }
    }

    pub fn public_key(&self) -> DevicePublicKey {
        DevicePublicKey { ed25519: self.ed25519.verifying_key(), slh: slh_dsa::signature::Keypair::verifying_key(&self.slh) }
    }

    /// Secret bytes, for storage in the system keyring.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut bytes = self.ed25519.to_bytes().to_vec();
        bytes.extend_from_slice(&self.slh.to_bytes());
        bytes
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        if bytes.len() != ED_LEN + SLH_SECRET_LEN {
            bail!("invalid device key length");
        }
        let ed: [u8; ED_LEN] = bytes[..ED_LEN].try_into()?;
        let slh = slh_dsa::SigningKey::<Sha2_128s>::try_from(&bytes[ED_LEN..])
            .map_err(|_| anyhow!("invalid SLH-DSA key"))?;
        Ok(Self { ed25519: ed25519_dalek::SigningKey::from_bytes(&ed), slh })
    }

    /// Signs a sign-in challenge from the server identified by `server_id`.
    pub fn sign_login(&self, server_id: &str, nonce: &[u8]) -> Result<String> {
        let message = login_message(server_id, nonce);
        let ed = self.ed25519.sign(&message);
        let slh = self.slh
            .try_sign_with_context(&message, LOGIN_CONTEXT, Some(&random_bytes::<N>()))
            .map_err(|_| anyhow!("SLH-DSA signature failed"))?;
        let mut bytes = ed.to_bytes().to_vec();
        bytes.extend_from_slice(&slh.to_bytes());
        Ok(BASE64URL_NOPAD.encode(&bytes))
    }
}

impl DevicePublicKey {
    /// Text form (base64url) sent at enrollment and stored by the server.
    pub fn encode(&self) -> String {
        let mut bytes = self.ed25519.to_bytes().to_vec();
        bytes.extend_from_slice(&self.slh.to_bytes());
        BASE64URL_NOPAD.encode(&bytes)
    }

    pub fn decode(text: &str) -> Result<Self> {
        let bytes = BASE64URL_NOPAD.decode(text.as_bytes()).context("public key is not base64url")?;
        if bytes.len() != ED_LEN + SLH_PUBLIC_LEN {
            bail!("invalid public key length");
        }
        let ed: [u8; ED_LEN] = bytes[..ED_LEN].try_into()?;
        Ok(Self {
            ed25519: ed25519_dalek::VerifyingKey::from_bytes(&ed).map_err(|_| anyhow!("invalid Ed25519 key"))?,
            slh: slh_dsa::VerifyingKey::<Sha2_128s>::try_from(&bytes[ED_LEN..])
                .map_err(|_| anyhow!("invalid SLH-DSA key"))?,
        })
    }

    /// Short fingerprint shown to people comparing keys (first 16 bytes of SHA-256, hex).
    pub fn fingerprint(&self) -> String {
        HEXLOWER.encode(&Sha256::digest(self.encode().as_bytes())[..16])
    }

    /// True only when both the Ed25519 and the SLH-DSA signatures of this challenge are valid.
    pub fn verify_login(&self, server_id: &str, nonce: &[u8], signature: &str) -> bool {
        let Ok(bytes) = BASE64URL_NOPAD.decode(signature.as_bytes()) else { return false };
        if bytes.len() <= ED_SIGNATURE_LEN {
            return false;
        }
        let message = login_message(server_id, nonce);
        let Ok(ed) = <[u8; ED_SIGNATURE_LEN]>::try_from(&bytes[..ED_SIGNATURE_LEN]) else { return false };
        let ed = ed25519_dalek::Signature::from_bytes(&ed);
        let ed_ok = self.ed25519.verify(&message, &ed).is_ok() && self.ed25519.verify_strict(&message, &ed).is_ok();
        let slh_ok = slh_dsa::Signature::<Sha2_128s>::try_from(&bytes[ED_SIGNATURE_LEN..])
            .is_ok_and(|sig| self.slh.try_verify_with_context(&message, LOGIN_CONTEXT, &sig).is_ok());
        ed_ok && slh_ok
    }
}

/// What a device signs: a fixed label, the server identity and the server's one-time nonce. Binding the server
/// identity stops a signature made for one server from being replayed against another.
fn login_message(server_id: &str, nonce: &[u8]) -> Vec<u8> {
    let mut message = LOGIN_CONTEXT.to_vec();
    message.push(0);
    message.extend_from_slice(server_id.as_bytes());
    message.push(0);
    message.extend_from_slice(nonce);
    message
}

// --------------------------------------------------------------------------- passwords

fn argon2() -> argon2::Argon2<'static> {
    let params = argon2::Params::new(19 * 1024, 2, 1, None).expect("valid Argon2 parameters");
    argon2::Argon2::new(argon2::Algorithm::Argon2id, argon2::Version::V0x13, params)
}

/// Argon2id hash of a password, as a PHC string (salt and parameters included).
pub fn hash_password(password: &str) -> Result<String> {
    use argon2::password_hash::{PasswordHasher, SaltString};
    let salt = SaltString::encode_b64(&random_bytes::<16>()).map_err(|e| anyhow!("salt: {e}"))?;
    Ok(argon2().hash_password(password.as_bytes(), &salt).map_err(|e| anyhow!("hashing: {e}"))?.to_string())
}

/// Checks a password against its stored hash (constant time).
pub fn verify_password(password: &str, stored: &str) -> bool {
    use argon2::password_hash::{PasswordHash, PasswordVerifier};
    PasswordHash::new(stored).is_ok_and(|hash| argon2().verify_password(password.as_bytes(), &hash).is_ok())
}

/// Minimum password rules: long enough to resist guessing at Argon2id speed.
pub fn check_password_strength(password: &str) -> Result<()> {
    if password.chars().count() < 12 {
        bail!("The password must be at least 12 characters long");
    }
    Ok(())
}

// --------------------------------------------------------------------------- TOTP

const TOTP_STEP: u64 = 30;
const TOTP_DIGITS: u32 = 6;

/// A new TOTP secret (160 bits), base32 as authenticator apps expect.
pub fn new_totp_secret() -> String {
    BASE32_NOPAD.encode(&random_bytes::<20>())
}

/// `otpauth://` URI to show as a QR code.
pub fn totp_uri(secret: &str, account: &str) -> String {
    let label: String = account.chars().filter(|c| c.is_ascii_alphanumeric() || "._-@".contains(*c)).collect();
    format!("otpauth://totp/Cleanroom:{label}?secret={secret}&issuer=Cleanroom&algorithm=SHA1&digits=6&period=30")
}

fn hotp(key: &[u8], counter: u64, digits: u32) -> u32 {
    use hmac::{Hmac, Mac};
    let mut mac = Hmac::<sha1::Sha1>::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(&counter.to_be_bytes());
    let digest = mac.finalize().into_bytes();
    let offset = usize::from(digest[19] & 0x0f);
    let code = u32::from_be_bytes([digest[offset] & 0x7f, digest[offset + 1], digest[offset + 2], digest[offset + 3]]);
    code % 10u32.pow(digits)
}

/// The code an authenticator app shows at `unix_time`.
pub fn totp_code(secret: &str, unix_time: u64) -> Result<String> {
    let key = BASE32_NOPAD.decode(secret.trim_end_matches('=').as_bytes()).context("TOTP secret is not base32")?;
    Ok(format!("{:0width$}", hotp(&key, unix_time / TOTP_STEP, TOTP_DIGITS), width = TOTP_DIGITS as usize))
}

/// Accepts the current code and the ones just before and after it (clock drift), and returns the time step that
/// matched, so that the caller can refuse a code that was already used.
pub fn verify_totp(secret: &str, code: &str, unix_time: u64) -> Option<u64> {
    let code = code.trim();
    if code.len() != TOTP_DIGITS as usize || !code.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let step = unix_time / TOTP_STEP;
    [step.saturating_sub(1), step, step + 1].into_iter().find(|candidate| {
        totp_code(secret, candidate * TOTP_STEP).is_ok_and(|expected| constant_time_eq(expected.as_bytes(), code.as_bytes()))
    })
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

// --------------------------------------------------------------------------- tokens

/// A new session token (256 random bits, base64url). Shown once to the client.
pub fn new_token() -> String {
    BASE64URL_NOPAD.encode(&random_bytes::<32>())
}

/// What the server stores instead of a token.
pub fn token_hash(token: &str) -> String {
    HEXLOWER.encode(&Sha256::digest(token.as_bytes()))
}

/// A random nonce for a sign-in challenge (base64url).
pub fn new_nonce() -> String {
    BASE64URL_NOPAD.encode(&random_bytes::<32>())
}

pub fn decode_nonce(nonce: &str) -> Result<Vec<u8>> {
    BASE64URL_NOPAD.decode(nonce.as_bytes()).context("nonce is not base64url")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn totp_matches_rfc_6238_vectors() {
        // RFC 6238 appendix B, SHA-1 key "12345678901234567890", 8 digits.
        let key = b"12345678901234567890";
        for (time, expected) in [(59u64, 94287082u32), (1111111109, 7081804), (1111111111, 14050471),
                                 (1234567890, 89005924), (2000000000, 69279037), (20000000000, 65353130)] {
            assert_eq!(hotp(key, time / TOTP_STEP, 8), expected, "t={time}");
        }
        let secret = BASE32_NOPAD.encode(key);
        assert_eq!(totp_code(&secret, 59).unwrap(), "287082");
    }

    #[test]
    fn totp_accepts_one_step_of_drift_only() {
        let secret = new_totp_secret();
        let now = 1_800_000_000;
        let code = totp_code(&secret, now).unwrap();
        assert!(verify_totp(&secret, &code, now).is_some());
        assert!(verify_totp(&secret, &code, now + TOTP_STEP).is_some());
        assert!(verify_totp(&secret, &code, now + 3 * TOTP_STEP).is_none());
        assert!(verify_totp(&secret, "12345", now).is_none());
        assert!(verify_totp(&secret, "abcdef", now).is_none());
    }

    #[test]
    fn passwords() {
        let stored = hash_password("correct horse battery staple").unwrap();
        assert!(stored.starts_with("$argon2id$v=19$m=19456,t=2,p=1$"), "{stored}");
        assert!(verify_password("correct horse battery staple", &stored));
        assert!(!verify_password("correct horse battery stapl", &stored));
        assert!(!verify_password("anything", "not a hash"));
        assert_ne!(stored, hash_password("correct horse battery staple").unwrap(), "salted");
        assert!(check_password_strength("short").is_err());
        assert!(check_password_strength("long enough pass").is_ok());
    }

    #[test]
    fn hybrid_device_login() {
        let key = DeviceKey::generate();
        let public = DevicePublicKey::decode(&key.public_key().encode()).unwrap();
        assert_eq!(public, key.public_key());
        let nonce = random_bytes::<32>();
        let signature = key.sign_login("server-a", &nonce).unwrap();
        assert!(public.verify_login("server-a", &nonce, &signature));
        assert!(!public.verify_login("server-b", &nonce, &signature), "bound to the server");
        assert!(!public.verify_login("server-a", &random_bytes::<32>(), &signature), "bound to the nonce");
        assert!(!DeviceKey::generate().public_key().verify_login("server-a", &nonce, &signature), "bound to the key");

        // Each half alone is not enough.
        let mut bytes = BASE64URL_NOPAD.decode(signature.as_bytes()).unwrap();
        bytes[3] ^= 1;
        assert!(!public.verify_login("server-a", &nonce, &BASE64URL_NOPAD.encode(&bytes)), "Ed25519 half broken");
        let mut bytes = BASE64URL_NOPAD.decode(signature.as_bytes()).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 1;
        assert!(!public.verify_login("server-a", &nonce, &BASE64URL_NOPAD.encode(&bytes)), "SLH-DSA half broken");
        assert!(!public.verify_login("server-a", &nonce, "not base64!"));

        let restored = DeviceKey::from_bytes(&key.to_bytes()).unwrap();
        assert!(public.verify_login("server-a", &nonce, &restored.sign_login("server-a", &nonce).unwrap()));
    }

    /// Timings for the roadmap: `cargo test --release -p cleanroom-auth -- --ignored --nocapture timings`.
    #[test]
    #[ignore]
    fn timings() {
        let time = |label: &str, runs: u32, mut f: Box<dyn FnMut()>| {
            let start = std::time::Instant::now();
            for _ in 0..runs {
                f();
            }
            println!("{label}: {:.1} ms", start.elapsed().as_secs_f64() * 1000.0 / f64::from(runs));
        };
        let key = DeviceKey::generate();
        let public = key.public_key();
        let nonce = random_bytes::<32>();
        let signature = key.sign_login("server", &nonce).unwrap();
        println!("signature size: {} bytes (base64url {} chars)",
                 BASE64URL_NOPAD.decode(signature.as_bytes()).unwrap().len(), signature.len());
        time("key generation", 5, Box::new(|| drop(DeviceKey::generate())));
        time("hybrid sign-in signature", 5, Box::new(|| drop(key.sign_login("server", &nonce).unwrap())));
        time("hybrid verification", 20, Box::new(|| assert!(public.verify_login("server", &nonce, &signature))));
        time("Argon2id hash", 5, Box::new(|| drop(hash_password("correct horse battery staple").unwrap())));
    }

    #[test]
    fn tokens_are_random_and_only_hashes_are_kept() {
        let (a, b) = (new_token(), new_token());
        assert_ne!(a, b);
        assert_eq!(token_hash(&a).len(), 64);
        assert_ne!(token_hash(&a), token_hash(&b));
    }
}
