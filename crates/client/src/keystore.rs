//! Where device keys live: the system keyring (Secret Service on Linux, Credential Manager on Windows), or a
//! private file when no keyring is available (`CLEANROOM_KEY_STORE=file`).

use std::path::{Path, PathBuf};

use anyhow::{anyhow, Context, Result};
use data_encoding::BASE64URL_NOPAD;

#[cfg(not(target_os = "android"))]
const SERVICE: &str = "cleanroom";

#[derive(Clone, Debug)]
pub enum KeyStore {
    Keyring,
    /// One file per key, readable by its owner only.
    Files(PathBuf),
}

impl KeyStore {
    /// The store chosen by `CLEANROOM_KEY_STORE` (`keyring` by default, or `file`), files kept in `folder`.
    pub fn from_env(folder: &Path) -> Self {
        match std::env::var("CLEANROOM_KEY_STORE").as_deref() {
            Ok("file") => KeyStore::Files(folder.join("keys")),
            _ => KeyStore::Keyring,
        }
    }

    pub fn save(&self, account: &str, secret: &[u8]) -> Result<()> {
        let text = BASE64URL_NOPAD.encode(secret);
        match self {
            #[cfg(not(target_os = "android"))]
            KeyStore::Keyring => keyring::Entry::new(SERVICE, account)
                .and_then(|e| e.set_password(&text))
                .map_err(|error| anyhow!("system keyring unavailable ({error}); set CLEANROOM_KEY_STORE=file to keep \
                                          the device key in a private file instead")),
            #[cfg(target_os = "android")]
            KeyStore::Keyring => Err(anyhow!("no system keyring on Android")),
            KeyStore::Files(folder) => {
                std::fs::create_dir_all(folder)?;
                write_private(&key_file(folder, account), text.as_bytes())
            }
        }
    }

    pub fn load(&self, account: &str) -> Result<Vec<u8>> {
        let text = match self {
            #[cfg(not(target_os = "android"))]
            KeyStore::Keyring => keyring::Entry::new(SERVICE, account)
                .and_then(|e| e.get_password())
                .map_err(|error| anyhow!("device key not found in the system keyring ({error}): sign in again"))?,
            #[cfg(target_os = "android")]
            KeyStore::Keyring => return Err(anyhow!("no system keyring on Android")),
            KeyStore::Files(folder) => std::fs::read_to_string(key_file(folder, account))
                .context("device key file not found: sign in again")?,
        };
        BASE64URL_NOPAD.decode(text.trim().as_bytes()).context("corrupted device key")
    }

    /// Forgets a key (sign-out, removed remote).
    pub fn forget(&self, account: &str) {
        match self {
            KeyStore::Keyring => {
                #[cfg(not(target_os = "android"))]
                if let Ok(entry) = keyring::Entry::new(SERVICE, account) {
                    let _ = entry.delete_credential();
                }
            }
            KeyStore::Files(folder) => {
                let _ = std::fs::remove_file(key_file(folder, account));
            }
        }
    }
}

fn key_file(folder: &Path, account: &str) -> PathBuf {
    let safe: String = account.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' }).collect();
    folder.join(format!("{safe}.key"))
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    std::io::Write::write_all(&mut options.open(path)?, bytes)?;
    Ok(())
}
