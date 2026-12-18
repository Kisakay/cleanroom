//! Cleanroom vault: an encrypted library whose plaintext only ever exists in RAM. See `PROTOCOL.md`.

pub mod content;
pub mod daemon;
pub mod mount;
pub mod inbox;
pub mod keys;
pub mod lease;
pub mod manifest;
pub mod names;

use keys::{Cost, Header, Secrets, Slot, Words};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use zeroize::Zeroize;

pub type Result<T, E = Error> = std::result::Result<T, E>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("wrong master key or passphrase")]
    WrongKey,
    #[error("invalid master key: {0}")]
    Words(String),
    #[error("the vault's {0} has been changed or damaged")]
    Tampered(&'static str),
    #[error("{0}")]
    Invalid(String),
}

impl Error {
    /// The errno a file system answers with.
    pub fn errno(&self) -> i32 {
        match self {
            Error::Io(e) => e.raw_os_error().unwrap_or(libc::EIO),
            Error::Invalid(_) => libc::EINVAL,
            _ => libc::EIO,
        }
    }
}

pub(crate) fn random<const N: usize>() -> [u8; N] {
    let mut out = [0u8; N];
    getrandom::fill(&mut out).expect("the system random generator works");
    out
}

pub const HEADER: &str = "vault.cleanroom";
pub const DATA: &str = "data";
pub const INBOX: &str = "inbox";

/// An unlocked vault: its keys, in locked memory.
pub struct Vault {
    root: PathBuf,
    header: Header,
    secrets: Box<Secrets>,
}

impl Vault {
    /// Creates a vault in `root` (missing or empty) and returns it unlocked with its 24 words, to show once.
    pub fn create(root: &Path, passphrase: Option<(&str, Cost)>) -> Result<(Vault, Words)> {
        if root.exists() && fs::read_dir(root)?.next().is_some() {
            return Err(Error::Invalid(format!("{} is not empty", root.display())));
        }
        fs::create_dir_all(root.join(DATA))?;
        fs::create_dir_all(root.join(INBOX))?;
        new_diriv(&root.join(DATA))?;
        let id: [u8; 16] = random();
        let mut entropy: [u8; 32] = random();
        let mut volume: [u8; 32] = random();
        let words = Words::from_entropy(&entropy);
        let secrets = Secrets::derive(&id, &volume);
        let mut slots = vec![keys::recovery_slot(&id, &entropy, &volume)];
        if let Some((passphrase, cost)) = passphrase {
            slots.push(keys::passphrase_slot(&id, passphrase, cost, &volume)?);
        }
        entropy.zeroize();
        volume.zeroize();
        let header = Header {
            format: keys::FORMAT,
            volume_id: keys::encode(&id),
            kem_public: keys::encode(&secrets.kem_public()),
            slots,
            mac: String::new(),
        };
        let mut vault = Vault::from_parts(root, header, secrets);
        vault.save()?;
        Ok((vault, words))
    }

    pub fn is_vault(root: &Path) -> bool {
        root.join(HEADER).is_file()
    }

    pub fn header(root: &Path) -> Result<Header> {
        let header: Header =
            serde_json::from_slice(&fs::read(root.join(HEADER))?).map_err(|_| Error::Tampered("header"))?;
        if header.format != keys::FORMAT {
            return Err(Error::Invalid(format!("vault format {} is not supported", header.format)));
        }
        Ok(header)
    }

    /// Unlocks with the 24 words.
    pub fn unlock_with_words(root: &Path, words: &str) -> Result<Vault> {
        let header = Vault::header(root)?;
        let id = header.id()?;
        let entropy = Words::entropy(words)?;
        let volume = header.unwrap("recovery", |_| Ok(keys::recovery_kek(&id, &entropy)))?;
        Vault::checked(root, header, &id, &volume)
    }

    /// Unlocks with a passphrase slot.
    pub fn unlock_with_passphrase(root: &Path, passphrase: &str) -> Result<Vault> {
        let header = Vault::header(root)?;
        let id = header.id()?;
        let volume = header.unwrap("passphrase", |slot| match slot {
            Slot::Passphrase { salt, cost, .. } => keys::passphrase_kek(passphrase, &keys::decode(salt)?, *cost),
            Slot::Recovery { .. } => Err(Error::WrongKey),
        })?;
        Vault::checked(root, header, &id, &volume)
    }

    /// Whether the vault has a passphrase slot.
    pub fn has_passphrase(root: &Path) -> Result<bool> {
        Ok(Vault::header(root)?.slots.iter().any(|s| s.kind() == "passphrase"))
    }

    fn checked(root: &Path, header: Header, id: &[u8; 16], volume: &[u8; 32]) -> Result<Vault> {
        let secrets = Secrets::derive(id, volume);
        header.verify(&secrets)?;
        Ok(Vault::from_parts(root, header, secrets))
    }

    fn from_parts(root: &Path, header: Header, secrets: Box<Secrets>) -> Vault {
        // Keep the keys out of swap. Failing (a low RLIMIT_MEMLOCK) is not fatal: zram swap stays in RAM anyway.
        let _ = unsafe { libc::mlock((&*secrets as *const Secrets).cast(), std::mem::size_of::<Secrets>()) };
        Vault { root: root.to_path_buf(), header, secrets }
    }

    /// Sets, replaces or (`None`) removes the passphrase. The 24 words keep working.
    pub fn set_passphrase(&mut self, passphrase: Option<(&str, Cost)>) -> Result<()> {
        let id = self.header.id()?;
        self.header.slots.retain(|s| s.kind() != "passphrase");
        if let Some((passphrase, cost)) = passphrase {
            self.header.slots.push(keys::passphrase_slot(&id, passphrase, cost, &self.secrets.volume)?);
        }
        self.save()
    }

    fn save(&mut self) -> Result<()> {
        self.header.seal(&self.secrets);
        let path = self.root.join(HEADER);
        let temporary = self.root.join(format!("{HEADER}.new"));
        let mut file = OpenOptions::new().write(true).create(true).truncate(true).open(&temporary)?;
        file.write_all(&serde_json::to_vec_pretty(&self.header).expect("a header serialises"))?;
        file.sync_all()?;
        fs::rename(&temporary, &path)?;
        File::open(&self.root)?.sync_all()?;
        Ok(())
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The vault's random id, from its header.
    pub fn volume_id(&self) -> Result<[u8; 16]> {
        self.header.id()
    }

    pub(crate) fn manifest_key(&self) -> &[u8; 32] {
        &self.secrets.manifest
    }

    pub fn data(&self) -> PathBuf {
        self.root.join(DATA)
    }

    /// The plaintext of one encrypted file.
    pub fn content<'a>(&self, file: &'a File) -> content::Content<'a> {
        content::Content::new(&self.secrets.content, file, 0)
    }

    pub fn encrypt_name(&self, diriv: &[u8; 16], name: &str) -> String {
        names::encrypt(&self.secrets.names, diriv, name)
    }

    pub fn decrypt_name(&self, diriv: &[u8; 16], encoded: &str) -> Result<String> {
        names::decrypt(&self.secrets.names, diriv, encoded)
    }

    /// Opens a file of the sealed inbox.
    pub fn open_sealed(&self, file: File) -> Result<inbox::Sealed> {
        inbox::Sealed::open(&self.secrets.kem_seed, file)
    }

    /// The sealed files waiting in the inbox.
    pub fn sealed_files(&self) -> Result<Vec<PathBuf>> {
        let mut out: Vec<PathBuf> = fs::read_dir(self.root.join(INBOX))?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|x| x == "sealed"))
            .collect();
        out.sort();
        Ok(out)
    }
}

impl Drop for Vault {
    fn drop(&mut self) {
        self.secrets.zeroize();
        unsafe { libc::munlock((&*self.secrets as *const Secrets).cast(), std::mem::size_of::<Secrets>()) };
    }
}

/// Seals a file into a locked vault's inbox, with only its public key (read from the header, unauthenticated:
/// pin it with [`public_key_fingerprint`] when that matters).
pub fn seal_into_inbox(root: &Path, path: &str, source: &mut impl std::io::Read) -> Result<PathBuf> {
    let header = Vault::header(root)?;
    let public = keys::decode(&header.kem_public)?;
    let id: [u8; 16] = random();
    let name: String = id.iter().map(|b| format!("{b:02x}")).collect();
    let dest = root.join(INBOX).join(format!("{name}.sealed"));
    let partial = root.join(INBOX).join(format!("{name}.partial"));
    let file = OpenOptions::new().write(true).read(true).create_new(true).open(&partial)?;
    if let Err(e) = inbox::seal(&public, &inbox::Meta { path: path.to_string() }, source, &file) {
        let _ = fs::remove_file(&partial);
        return Err(e);
    }
    fs::rename(&partial, &dest)?;
    Ok(dest)
}

/// SHA-256 of the vault's public key, to pin outside the vault.
pub fn public_key_fingerprint(root: &Path) -> Result<String> {
    use sha2::{Digest, Sha256};
    let public = keys::decode(&Vault::header(root)?.kem_public)?;
    Ok(Sha256::digest(&public).iter().map(|b| format!("{b:02x}")).collect())
}

/// Writes a new name IV in a directory of the encrypted tree.
pub fn new_diriv(dir: &Path) -> Result<[u8; 16]> {
    let iv: [u8; 16] = random();
    let mut file = OpenOptions::new().write(true).create_new(true).open(dir.join(names::DIRIV))?;
    file.write_all(&iv)?;
    file.sync_all()?;
    Ok(iv)
}

pub fn read_diriv(dir: &Path) -> Result<[u8; 16]> {
    fs::read(dir.join(names::DIRIV))?.try_into().map_err(|_| Error::Tampered("directory IV"))
}

/// Makes the process non-dumpable with no core files, so a crash cannot write keys or plaintext to disk.
pub fn harden_process() {
    unsafe {
        libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0);
        let zero = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        libc::setrlimit(libc::RLIMIT_CORE, &zero);
    }
}
